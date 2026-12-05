//! The `FieldSet` scalar: parsing the selection strings used by `@key`,
//! `@requires`, and `@provides`, validating them against the schema, and
//! projecting representations onto them.

use std::fmt;

use artemis_core::{FieldDef, OrderedMap, Schema, TypeDef, Value};
use artemis_parser as ast;

use crate::error::{Diagnostic, ErrorCode};

/// A parsed field set such as `"sku variation { id }"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldSet {
    source: String,
    selections: Vec<FieldSetSelection>,
}

/// One selection in a [`FieldSet`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldSetSelection {
    /// A field, with its sub-selections for composite fields.
    Field {
        /// Field name.
        name: String,
        /// `true` if the selection passes arguments (never valid in a field set,
        /// kept so validation can report it precisely).
        has_arguments: bool,
        /// Sub-selections (empty for leaf fields).
        selections: Vec<FieldSetSelection>,
    },
    /// An inline fragment (`... on T { ... }`).
    InlineFragment {
        /// Type condition, if any.
        type_condition: Option<String>,
        /// Sub-selections.
        selections: Vec<FieldSetSelection>,
    },
}

/// Which directive a field set belongs to; selects validation rules and error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldSetUsage {
    /// `@key(fields:)`.
    Key,
    /// `@requires(fields:)`.
    Requires,
    /// `@provides(fields:)`.
    Provides,
}

impl FieldSetUsage {
    const fn invalid_code(self) -> ErrorCode {
        match self {
            Self::Key => ErrorCode::KeyInvalidFields,
            Self::Requires => ErrorCode::RequiresInvalidFields,
            Self::Provides => ErrorCode::ProvidesInvalidFields,
        }
    }

    const fn directive(self) -> &'static str {
        match self {
            Self::Key => "key",
            Self::Requires => "requires",
            Self::Provides => "provides",
        }
    }
}

impl FieldSet {
    /// Parse a field set (a selection set without the outer braces).
    pub fn parse(source: &str) -> Result<Self, String> {
        if let Some(selections) = try_parse_flat_field_set(source) {
            return Ok(Self {
                source: source.to_owned(),
                selections,
            });
        }
        let wrapped = format!("{{{source}}}");
        let doc = ast::parse_executable(&wrapped)
            .into_result()
            .map_err(|errs| {
                let msg = errs
                    .first()
                    .map_or_else(|| "syntax error".to_owned(), |e| e.message.clone());
                format!("Invalid field set \"{source}\": {msg}")
            })?;
        let [ast::Definition::Operation(op)] = doc.definitions.as_slice() else {
            return Err(format!(
                "Invalid field set \"{source}\": expected a single selection set"
            ));
        };
        if !op.shorthand {
            return Err(format!(
                "Invalid field set \"{source}\": expected a single selection set"
            ));
        }
        let selections = convert_selections(&op.selection_set, source)?;
        if selections.is_empty() {
            return Err(format!(
                "Invalid field set \"{source}\": it selects nothing"
            ));
        }
        Ok(Self {
            source: source.to_owned(),
            selections,
        })
    }

    /// The source text.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The top-level selections.
    pub fn selections(&self) -> &[FieldSetSelection] {
        &self.selections
    }

    /// Validate this field set against `parent_type` in `schema`.
    ///
    /// `is_external(parent, field)` decides whether a field counts as
    /// `@external`; when `require_external` is set (federation v2 `@requires`
    /// and `@provides`), every top-level field must be external.
    pub fn validate(
        &self,
        schema: &Schema,
        parent_type: &str,
        usage: FieldSetUsage,
        require_external: bool,
        is_external: &dyn Fn(&TypeDef, &FieldDef) -> bool,
        context: &str,
    ) -> Vec<Diagnostic> {
        let mut out = Vec::new();
        self.validate_into(
            schema,
            parent_type,
            usage,
            require_external,
            is_external,
            &context,
            &mut out,
        );
        out
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn validate_into(
        &self,
        schema: &Schema,
        parent_type: &str,
        usage: FieldSetUsage,
        require_external: bool,
        is_external: &dyn Fn(&TypeDef, &FieldDef) -> bool,
        context: &dyn fmt::Display,
        out: &mut Vec<Diagnostic>,
    ) {
        let Some(parent) = schema.get_type(parent_type) else {
            out.push(Diagnostic::new(
                usage.invalid_code(),
                format!("{context}: unknown type \"{parent_type}\""),
            ));
            return;
        };
        let v = Validator {
            schema,
            usage,
            require_external,
            is_external,
            context,
            source: &self.source,
        };
        v.selections(parent, &self.selections, 0, out);
    }

    /// Project `value` (typically an entity representation) onto this field
    /// set, keeping only the selected fields. Returns `None` if a selected
    /// field is missing.
    ///
    /// This yields a canonical key object, e.g. for use as a dataloader key.
    pub fn select(&self, value: &Value) -> Option<Value> {
        self.select_fields(value.as_object()?)
    }

    /// [`FieldSet::select`] on an object's field map.
    pub fn select_fields(&self, obj: &OrderedMap<String, Value>) -> Option<Value> {
        let mut out = OrderedMap::with_capacity(self.selections.len());
        select_into(&self.selections, obj, &mut out)?;
        Some(Value::Object(out))
    }
}

impl fmt::Display for FieldSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.source)
    }
}

/// Fast path for flat whitespace-separated GraphQL field names (e.g. `"id"`,
/// `"sku package"`), avoiding allocating a `{source}` wrapper string and
/// invoking the full executable document parser. Any punctuation, comments,
/// sub-selections, fragments, directives, or syntax errors return `None` to
/// fall back to `ast::parse_executable`.
fn try_parse_flat_field_set(source: &str) -> Option<Vec<FieldSetSelection>> {
    let bytes = source.as_bytes();
    let mut i = 0;
    let mut count = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r') {
            i += 1;
        }
        if i == bytes.len() {
            break;
        }
        if !matches!(bytes[i], b'_' | b'a'..=b'z' | b'A'..=b'Z') {
            return None;
        }
        i += 1;
        while i < bytes.len() && (bytes[i] == b'_' || bytes[i].is_ascii_alphanumeric()) {
            i += 1;
        }
        if i < bytes.len() && !matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r') {
            return None;
        }
        count += 1;
    }
    if count == 0 {
        return None;
    }
    let mut selections = Vec::with_capacity(count);
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r') {
            i += 1;
        }
        if i == bytes.len() {
            break;
        }
        let start = i;
        i += 1;
        while i < bytes.len() && (bytes[i] == b'_' || bytes[i].is_ascii_alphanumeric()) {
            i += 1;
        }
        selections.push(FieldSetSelection::Field {
            name: source[start..i].to_owned(),
            has_arguments: false,
            selections: Vec::new(),
        });
    }
    Some(selections)
}

fn convert_selections(
    set: &ast::SelectionSet,
    source: &str,
) -> Result<Vec<FieldSetSelection>, String> {
    let mut out = Vec::with_capacity(set.selections.len());
    for sel in &set.selections {
        match sel {
            ast::Selection::Field(f) => {
                if f.alias.is_some() {
                    return Err(format!(
                        "Invalid field set \"{source}\": aliases are not allowed"
                    ));
                }
                if !f.directives.is_empty() {
                    return Err(format!(
                        "Invalid field set \"{source}\": directives are not allowed"
                    ));
                }
                let selections = match &f.selection_set {
                    Some(s) => convert_selections(s, source)?,
                    None => Vec::new(),
                };
                out.push(FieldSetSelection::Field {
                    name: f.name.as_str().to_owned(),
                    has_arguments: !f.arguments.is_empty(),
                    selections,
                });
            }
            ast::Selection::InlineFragment(frag) => {
                if !frag.directives.is_empty() {
                    return Err(format!(
                        "Invalid field set \"{source}\": directives are not allowed"
                    ));
                }
                out.push(FieldSetSelection::InlineFragment {
                    type_condition: frag.type_condition.as_ref().map(|n| n.as_str().to_owned()),
                    selections: convert_selections(&frag.selection_set, source)?,
                });
            }
            ast::Selection::FragmentSpread(_) => {
                return Err(format!(
                    "Invalid field set \"{source}\": named fragment spreads are not allowed"
                ));
            }
        }
    }
    Ok(out)
}

fn select_into(
    selections: &[FieldSetSelection],
    obj: &OrderedMap<String, Value>,
    out: &mut OrderedMap<String, Value>,
) -> Option<()> {
    for sel in selections {
        match sel {
            FieldSetSelection::Field {
                name, selections, ..
            } => {
                let v = obj.get(name.as_str())?;
                let projected = if selections.is_empty() {
                    v.clone()
                } else {
                    project(selections, v)?
                };
                out.insert(name.clone(), projected);
            }
            FieldSetSelection::InlineFragment {
                type_condition,
                selections,
            } => {
                let applies = type_condition
                    .as_deref()
                    .is_none_or(|cond| obj.get("__typename").and_then(Value::as_str) == Some(cond));
                if applies {
                    select_into(selections, obj, out)?;
                }
            }
        }
    }
    Some(())
}

fn project(selections: &[FieldSetSelection], v: &Value) -> Option<Value> {
    match v {
        Value::Null => Some(Value::Null),
        Value::List(items) => items
            .iter()
            .map(|i| project(selections, i))
            .collect::<Option<Vec<_>>>()
            .map(Value::List),
        Value::Object(obj) => {
            let mut out = OrderedMap::with_capacity(selections.len());
            select_into(selections, obj, &mut out)?;
            Some(Value::Object(out))
        }
        _ => None,
    }
}

struct Validator<'a> {
    schema: &'a Schema,
    usage: FieldSetUsage,
    require_external: bool,
    is_external: &'a dyn Fn(&TypeDef, &FieldDef) -> bool,
    context: &'a dyn fmt::Display,
    source: &'a str,
}

impl Validator<'_> {
    fn err(&self, out: &mut Vec<Diagnostic>, code: ErrorCode, msg: impl fmt::Display) {
        out.push(Diagnostic::new(
            code,
            format!(
                "{}, for @{}(fields: \"{}\"): {msg}",
                self.context,
                self.usage.directive(),
                self.source
            ),
        ));
    }

    fn selections(
        &self,
        parent: &TypeDef,
        selections: &[FieldSetSelection],
        depth: usize,
        out: &mut Vec<Diagnostic>,
    ) {
        for sel in selections {
            match sel {
                FieldSetSelection::Field {
                    name,
                    has_arguments,
                    selections,
                } => self.field(parent, name, *has_arguments, selections, depth, out),
                FieldSetSelection::InlineFragment {
                    type_condition,
                    selections,
                } => {
                    let target = match type_condition {
                        None => parent,
                        Some(cond) => match self.schema.get_type(cond) {
                            Some(t) if t.is_composite_type() => {
                                if !self.schema.do_types_overlap(parent.name(), cond) {
                                    self.err(
                                        out,
                                        self.usage.invalid_code(),
                                        format_args!(
                                            "Fragment on \"{cond}\" can never apply to type \"{}\"",
                                            parent.name()
                                        ),
                                    );
                                    continue;
                                }
                                t
                            }
                            _ => {
                                self.err(
                                    out,
                                    self.usage.invalid_code(),
                                    format_args!("Unknown composite type \"{cond}\""),
                                );
                                continue;
                            }
                        },
                    };
                    self.selections(target, selections, depth, out);
                }
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn field(
        &self,
        parent: &TypeDef,
        name: &str,
        has_arguments: bool,
        selections: &[FieldSetSelection],
        depth: usize,
        out: &mut Vec<Diagnostic>,
    ) {
        let invalid = self.usage.invalid_code();
        if name == "__typename" {
            if !selections.is_empty() {
                self.err(out, invalid, "\"__typename\" cannot have a selection");
            }
            return;
        }
        let Some(field) = parent.fields().and_then(|f| f.get(name)) else {
            self.err(
                out,
                invalid,
                format_args!(
                    "Cannot query field \"{name}\" on type \"{}\"",
                    parent.name()
                ),
            );
            return;
        };
        if has_arguments {
            let code = match self.usage {
                FieldSetUsage::Key => ErrorCode::KeyFieldsHasArgs,
                _ => invalid,
            };
            self.err(
                out,
                code,
                format_args!(
                    "field \"{}.{name}\" cannot be included because it has arguments",
                    parent.name()
                ),
            );
        } else if !field.arguments.is_empty() && self.usage == FieldSetUsage::Key {
            self.err(
                out,
                ErrorCode::KeyFieldsHasArgs,
                format_args!(
                    "field \"{}.{name}\" cannot be included because it has arguments",
                    parent.name()
                ),
            );
        }
        if depth == 0 && self.require_external && !(self.is_external)(parent, field) {
            let code = match self.usage {
                FieldSetUsage::Requires => ErrorCode::RequiresFieldsMissingExternal,
                FieldSetUsage::Provides => ErrorCode::ProvidesFieldsMissingExternal,
                FieldSetUsage::Key => invalid,
            };
            self.err(
                out,
                code,
                format_args!(
                    "field \"{}.{name}\" should not be part of a @{} since it is already \
                     provided by this subgraph (it is not marked @external)",
                    parent.name(),
                    self.usage.directive()
                ),
            );
        }
        let Some(target) = self.schema.get_type(field.ty.named_type()) else {
            return;
        };
        if self.usage == FieldSetUsage::Key && target.is_abstract_type() {
            self.err(
                out,
                ErrorCode::KeyFieldsSelectInvalidType,
                format_args!(
                    "field \"{}.{name}\" is a {} type which is not allowed in @key",
                    parent.name(),
                    if target.as_union().is_some() {
                        "Union"
                    } else {
                        "Interface"
                    }
                ),
            );
        }
        if target.is_composite_type() {
            if selections.is_empty() {
                self.err(
                    out,
                    invalid,
                    format_args!(
                        "Field \"{}.{name}\" of type \"{}\" must have a selection of subfields",
                        parent.name(),
                        field.ty
                    ),
                );
            } else {
                self.selections(target, selections, depth + 1, out);
            }
        } else if !selections.is_empty() {
            self.err(
                out,
                invalid,
                format_args!(
                    "Leaf field \"{}.{name}\" of type \"{}\" cannot have a selection",
                    parent.name(),
                    field.ty
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDL: &str = r"
        type Query { p: Product }
        type Product {
            id: ID!
            sku: String
            variation: Variation
            node: Node
            search(term: String): String
            ext: Int @external
        }
        type Variation { id: ID! }
        interface Node { id: ID! }
        type Impl implements Node { id: ID! extra: Int }
    ";

    fn schema() -> Schema {
        Schema::from_sdl(SDL).unwrap()
    }

    fn check(fs: &str, usage: FieldSetUsage, require_external: bool) -> Vec<ErrorCode> {
        let parsed = FieldSet::parse(fs).unwrap();
        let ext = |_: &TypeDef, f: &FieldDef| f.directives.iter().any(|d| d.name == "external");
        parsed
            .validate(
                &schema(),
                "Product",
                usage,
                require_external,
                &ext,
                "On type \"Product\"",
            )
            .into_iter()
            .map(|d| d.code)
            .collect()
    }

    #[test]
    fn parses_selections() {
        let fs = FieldSet::parse("sku variation { id } ... on Product { id }").unwrap();
        assert_eq!(fs.source(), "sku variation { id } ... on Product { id }");
        assert_eq!(fs.selections().len(), 3);
        assert!(matches!(
            &fs.selections()[1],
            FieldSetSelection::Field { name, selections, .. } if name == "variation" && selections.len() == 1
        ));
        assert!(matches!(
            &fs.selections()[2],
            FieldSetSelection::InlineFragment { type_condition: Some(t), .. } if t == "Product"
        ));
    }

    #[test]
    fn rejects_bad_syntax() {
        assert!(FieldSet::parse("").is_err());
        assert!(FieldSet::parse("id {").is_err());
        assert!(FieldSet::parse("a: id").is_err());
        assert!(FieldSet::parse("id @skip(if: true)").is_err());
        assert!(FieldSet::parse("...Frag").is_err());
        assert!(FieldSet::parse("id } query { id").is_err());
    }

    #[test]
    fn validates_against_schema() {
        {
            let found = check("id", FieldSetUsage::Key, false);
            assert!(found.is_empty(), "{found:?}");
        }
        {
            let found = check("sku variation { id }", FieldSetUsage::Key, false);
            assert!(found.is_empty(), "{found:?}");
        }
        {
            let found = check("__typename id", FieldSetUsage::Key, false);
            assert!(found.is_empty(), "{found:?}");
        }
        assert_eq!(
            check("upc", FieldSetUsage::Key, false),
            [ErrorCode::KeyInvalidFields]
        );
        assert_eq!(
            check("variation", FieldSetUsage::Key, false),
            [ErrorCode::KeyInvalidFields]
        );
        assert_eq!(
            check("id { x }", FieldSetUsage::Key, false),
            [ErrorCode::KeyInvalidFields]
        );
        assert_eq!(
            check("variation { nope }", FieldSetUsage::Key, false),
            [ErrorCode::KeyInvalidFields]
        );
        assert_eq!(
            check("search", FieldSetUsage::Key, false),
            [ErrorCode::KeyFieldsHasArgs]
        );
        assert_eq!(
            check("search(term: \"x\")", FieldSetUsage::Requires, false),
            [ErrorCode::RequiresInvalidFields]
        );
        assert_eq!(
            check("node { id }", FieldSetUsage::Key, false),
            [ErrorCode::KeyFieldsSelectInvalidType]
        );
        {
            let found = check(
                "node { id ... on Impl { extra } }",
                FieldSetUsage::Requires,
                false,
            );
            assert!(found.is_empty(), "{found:?}");
        }
        assert_eq!(
            check(
                "node { ... on Variation { id } }",
                FieldSetUsage::Requires,
                false
            ),
            [ErrorCode::RequiresInvalidFields]
        );
        assert_eq!(
            check("... on Nope { id }", FieldSetUsage::Provides, false),
            [ErrorCode::ProvidesInvalidFields]
        );
    }

    #[test]
    fn external_requirement() {
        {
            let found = check("ext", FieldSetUsage::Requires, true);
            assert!(found.is_empty(), "{found:?}");
        }
        assert_eq!(
            check("sku", FieldSetUsage::Requires, true),
            [ErrorCode::RequiresFieldsMissingExternal]
        );
        assert_eq!(
            check("sku", FieldSetUsage::Provides, true),
            [ErrorCode::ProvidesFieldsMissingExternal]
        );
        // Only top-level fields need to be external.
        assert_eq!(
            check("variation { id }", FieldSetUsage::Requires, true),
            [ErrorCode::RequiresFieldsMissingExternal]
        );
    }

    #[test]
    fn selects_key_from_representation() {
        let fs = FieldSet::parse("sku variation { id }").unwrap();
        let rep = Value::object([
            ("__typename", Value::from("Product")),
            ("sku", Value::from("federation")),
            ("package", Value::from("@apollo/federation")),
            (
                "variation",
                Value::object([("id", Value::from("OSS")), ("x", Value::Int(1))]),
            ),
        ]);
        let key = fs.select(&rep).unwrap();
        assert_eq!(
            key,
            Value::object([
                ("sku", Value::from("federation")),
                ("variation", Value::object([("id", Value::from("OSS"))])),
            ])
        );
        let missing = Value::object([("sku", Value::from("x"))]);
        assert_eq!(fs.select(&missing), None);
        let typed = FieldSet::parse("... on Product { sku } ... on Other { id }").unwrap();
        assert_eq!(
            typed.select(&rep),
            Some(Value::object([("sku", Value::from("federation"))]))
        );
    }
}
