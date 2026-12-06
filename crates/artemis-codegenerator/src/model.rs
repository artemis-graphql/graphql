//! The merged schema the generator works from: every SDL source parsed,
//! definitions and extensions merged (as `artemis-server` merges them,
//! including federation subgraphs that extend types they do not define),
//! references checked, and federation `@key`s and `@external`s recorded.

use std::collections::HashMap;

use artemis_core::Value;
use artemis_parser::{self as ast, OperationType};

use crate::error::{Diagnostic, Location};
use crate::source::Source;

/// A position in one of the sources, resolved to a line and column only
/// when a diagnostic needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pos {
    pub(crate) source: usize,
    pub(crate) offset: u32,
}

/// A type reference (`Named`, `[T]`, `T!`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TypeRef {
    Named(String),
    List(Box<TypeRef>),
    NonNull(Box<TypeRef>),
}

impl TypeRef {
    fn from_ast(ty: &ast::Type) -> Self {
        match ty {
            ast::Type::Named(n) => Self::Named(n.value.as_str().to_owned()),
            ast::Type::List { inner, .. } => Self::List(Box::new(Self::from_ast(inner))),
            ast::Type::NonNull { inner, .. } => Self::NonNull(Box::new(Self::from_ast(inner))),
        }
    }

    /// The named type at the bottom of the wrappers.
    pub(crate) fn base(&self) -> &str {
        match self {
            Self::Named(n) => n,
            Self::List(inner) | Self::NonNull(inner) => inner.base(),
        }
    }

    /// The item type of a list type (`[T]`, `[T]!`), `None` if it is not a
    /// list.
    pub(crate) fn list_item(&self) -> Option<&Self> {
        match self {
            Self::Named(_) => None,
            Self::List(item) => Some(item),
            Self::NonNull(inner) => inner.list_item(),
        }
    }

    /// Does a list wrap the named type?
    pub(crate) fn has_list(&self) -> bool {
        match self {
            Self::Named(_) => false,
            Self::List(_) => true,
            Self::NonNull(inner) => inner.has_list(),
        }
    }
}

impl std::fmt::Display for TypeRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Named(n) => f.write_str(n),
            Self::List(inner) => write!(f, "[{inner}]"),
            Self::NonNull(inner) => write!(f, "{inner}!"),
        }
    }
}

/// An argument or input field.
#[derive(Debug, Clone)]
pub(crate) struct InputValue {
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) ty: TypeRef,
    pub(crate) ty_pos: Pos,
    /// The default value, and its GraphQL text for documentation.
    pub(crate) default: Option<(Value, String)>,
    pub(crate) deprecated: Option<String>,
    pub(crate) pos: Pos,
}

/// A field of an object or interface.
#[derive(Debug, Clone)]
pub(crate) struct Field {
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) args: Vec<InputValue>,
    pub(crate) ty: TypeRef,
    pub(crate) ty_pos: Pos,
    pub(crate) deprecated: Option<String>,
    /// Federation `@external` in a federation subgraph: its value comes
    /// from the representation (always `false` outside one).
    pub(crate) external: bool,
    pub(crate) pos: Pos,
}

/// A value of an enum type.
#[derive(Debug, Clone)]
pub(crate) struct EnumValue {
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) deprecated: Option<String>,
}

/// One federation `@key`.
#[derive(Debug, Clone)]
pub(crate) struct Key {
    pub(crate) fields: String,
    pub(crate) resolvable: bool,
    pub(crate) pos: Pos,
}

/// The kind of a named type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Scalar,
    Object,
    Interface,
    Union,
    Enum,
    InputObject,
}

impl Kind {
    pub(crate) const fn describe(self) -> &'static str {
        match self {
            Self::Scalar => "a scalar",
            Self::Object => "an object type",
            Self::Interface => "an interface",
            Self::Union => "a union",
            Self::Enum => "an enum",
            Self::InputObject => "an input object type",
        }
    }

    const fn is_output(self) -> bool {
        !matches!(self, Self::InputObject)
    }

    const fn is_input(self) -> bool {
        matches!(self, Self::Scalar | Self::Enum | Self::InputObject)
    }
}

/// A named type: its definition merged with every extension.
#[derive(Debug, Clone)]
pub(crate) struct TypeDef {
    pub(crate) name: String,
    pub(crate) kind: Kind,
    pub(crate) description: Option<String>,
    pub(crate) pos: Pos,
    /// A built-in scalar (`Int`, `Float`, `String`, `Boolean`, `ID`).
    pub(crate) builtin: bool,
    /// Seen as a definition (not only extended).
    defined: bool,
    pub(crate) fields: Vec<Field>,
    pub(crate) implements: Vec<(String, Pos)>,
    pub(crate) members: Vec<(String, Pos)>,
    pub(crate) values: Vec<EnumValue>,
    pub(crate) input_fields: Vec<InputValue>,
    pub(crate) keys: Vec<Key>,
    pub(crate) one_of: bool,
}

impl TypeDef {
    fn new(name: &str, kind: Kind, pos: Pos) -> Self {
        Self {
            name: name.to_owned(),
            kind,
            description: None,
            pos,
            builtin: false,
            defined: false,
            fields: Vec::new(),
            implements: Vec::new(),
            members: Vec::new(),
            values: Vec::new(),
            input_fields: Vec::new(),
            keys: Vec::new(),
            one_of: false,
        }
    }

    pub(crate) fn field(&self, name: &str) -> Option<&Field> {
        self.fields.iter().find(|f| f.name == name)
    }

    /// Is this an entity whose representations the router sends here?
    pub(crate) fn is_resolvable_entity(&self) -> bool {
        self.keys.iter().any(|k| k.resolvable)
    }
}

const BUILTIN_SCALARS: [&str; 5] = ["Int", "Float", "String", "Boolean", "ID"];

/// The merged schema.
#[derive(Debug, Default)]
pub(crate) struct Model {
    /// Types in first-seen order (built-in scalars last).
    pub(crate) types: Vec<TypeDef>,
    index: HashMap<String, usize>,
    roots: [Option<String>; 3],
    /// A federation subgraph (links the federation spec or uses `@key`).
    pub(crate) federated: bool,
}

/// The local names of the federation directives the generator reads.
#[derive(Debug, Default)]
struct FederationNames {
    key: Vec<String>,
    external: Vec<String>,
    extends: Vec<String>,
}

/// Is `name` one of `names`?
fn is_one_of(names: &[String], name: &str) -> bool {
    names.iter().any(|n| n == name)
}

const fn op_index(op: OperationType) -> usize {
    match op {
        OperationType::Query => 0,
        OperationType::Mutation => 1,
        OperationType::Subscription => 2,
    }
}

fn string_arg(directive: &ast::Directive, name: &str) -> Option<String> {
    directive
        .arguments
        .iter()
        .find(|a| a.name.value.as_str() == name)
        .and_then(|a| match &a.value.kind {
            ast::ValueKind::String(s) => Some(s.value.as_str().to_owned()),
            _ => None,
        })
}

fn deprecation(directives: &[ast::Directive]) -> Option<String> {
    directives
        .iter()
        .find(|d| d.name.value.as_str() == "deprecated")
        .map(|d| string_arg(d, "reason").unwrap_or_else(|| "No longer supported".to_owned()))
}

fn description(d: Option<&ast::StringValue>) -> Option<String> {
    d.map(|s| s.value.as_str().to_owned())
}

/// Federation directive names: from a federation `@link` (imports,
/// renames and the namespace prefix), or the unprefixed v1 names.
fn federation_names(docs: &[(usize, ast::Document)]) -> (FederationNames, bool) {
    let schema_directives =
        docs.iter()
            .flat_map(|(_, d)| &d.definitions)
            .flat_map(|def| match def {
                ast::Definition::Schema(s) => s.directives.as_slice(),
                ast::Definition::SchemaExtension(s) => s.directives.as_slice(),
                _ => &[],
            });
    let mut names = FederationNames::default();
    let mut linked = false;
    for directive in schema_directives {
        let Some(url) = string_arg(directive, "url") else {
            continue;
        };
        if !url.contains("specs.apollo.dev/federation/") {
            continue;
        }
        linked = true;
        let prefix = string_arg(directive, "as").unwrap_or_else(|| "federation".to_owned());
        for (list, element) in [
            (&mut names.key, "key"),
            (&mut names.external, "external"),
            (&mut names.extends, "extends"),
        ] {
            list.push(format!("{prefix}__{element}"));
        }
        let imports = directive
            .arguments
            .iter()
            .find(|a| a.name.value.as_str() == "import")
            .and_then(|a| Value::from_const_ast(&a.value));
        for import in imports
            .as_ref()
            .and_then(Value::as_list)
            .unwrap_or_default()
        {
            let (name, alias) = match import {
                Value::String(s) => (s.as_str(), s.as_str()),
                Value::Object(o) => {
                    let name = o.get("name").and_then(Value::as_str).unwrap_or_default();
                    (name, o.get("as").and_then(Value::as_str).unwrap_or(name))
                }
                _ => continue,
            };
            let alias = alias.trim_start_matches('@').to_owned();
            match name {
                "@key" => names.key.push(alias),
                "@external" => names.external.push(alias),
                "@extends" => names.extends.push(alias),
                _ => {}
            }
        }
    }
    if !linked {
        names.key.push("key".to_owned());
        names.external.push("external".to_owned());
        names.extends.push("extends".to_owned());
    }
    (names, linked)
}

/// Types the federation transform adds (or that federation v1 subgraphs
/// declare themselves); the generator leaves them alone.
fn is_federation_type(name: &str) -> bool {
    matches!(
        name,
        "_Any"
            | "_Service"
            | "_Entity"
            | "_FieldSet"
            | "FieldSet"
            | "link__Import"
            | "link__Purpose"
    ) || name.starts_with("link__")
        || name.starts_with("federation__")
}

struct Builder<'a> {
    model: Model,
    names: FederationNames,
    sources: &'a [Source],
    diags: Vec<Diagnostic>,
    source: usize,
    explicit_roots: bool,
}

impl Model {
    /// Parse and merge `sources`. Returns the model and every problem
    /// found (syntax errors, conflicting definitions, unknown or misused
    /// types).
    pub(crate) fn build(sources: &[Source]) -> (Self, Vec<Diagnostic>) {
        let mut diags = Vec::new();
        let mut docs = Vec::with_capacity(sources.len());
        for (i, src) in sources.iter().enumerate() {
            let output = ast::parse_type_system(&src.text);
            for e in &output.errors {
                diags.push(Diagnostic::new(
                    Location::Sdl {
                        source: src.name.clone(),
                        line: e.location.line,
                        column: e.location.column,
                    },
                    e.message.clone(),
                ));
            }
            docs.push((i, output.document));
        }
        if !diags.is_empty() {
            return (Self::default(), diags);
        }
        let (names, linked) = federation_names(&docs);
        let mut b = Builder {
            model: Self {
                federated: linked,
                ..Self::default()
            },
            names,
            sources,
            diags,
            source: 0,
            explicit_roots: false,
        };
        for (i, doc) in &docs {
            b.source = *i;
            b.add_document(doc);
        }
        b.finish();
        (b.model, b.diags)
    }

    pub(crate) fn get(&self, name: &str) -> Option<&TypeDef> {
        self.index.get(name).map(|&i| &self.types[i])
    }

    pub(crate) fn root(&self, op: OperationType) -> Option<&str> {
        self.roots[op_index(op)].as_deref()
    }

    /// The operation `name` is the root type of, if any.
    pub(crate) fn root_operation(&self, name: &str) -> Option<OperationType> {
        [
            OperationType::Query,
            OperationType::Mutation,
            OperationType::Subscription,
        ]
        .into_iter()
        .find(|&op| self.root(op) == Some(name))
    }

    /// Object types implementing `interface` (directly; object types list
    /// every interface they implement, transitively).
    pub(crate) fn implementers<'a>(
        &'a self,
        interface: &'a str,
    ) -> impl Iterator<Item = &'a TypeDef> {
        self.types.iter().filter(move |t| {
            t.kind == Kind::Object && t.implements.iter().any(|(i, _)| i == interface)
        })
    }
}

/// Resolve `pos` in `sources` to a diagnostic location.
pub(crate) fn location(sources: &[Source], pos: Pos) -> Location {
    let src = &sources[pos.source];
    let loc = ast::Location::from_offset(&src.text, pos.offset as usize);
    Location::Sdl {
        source: src.name.clone(),
        line: loc.line,
        column: loc.column,
    }
}

impl Builder<'_> {
    const fn pos(&self, span: ast::Span) -> Pos {
        Pos {
            source: self.source,
            offset: span.start,
        }
    }

    fn error(&mut self, pos: Pos, message: impl Into<String>) -> &mut Diagnostic {
        self.diags
            .push(Diagnostic::new(location(self.sources, pos), message));
        self.diags.last_mut().expect("just pushed")
    }

    fn add_document(&mut self, doc: &ast::Document) {
        for def in &doc.definitions {
            match def {
                ast::Definition::Schema(s) => {
                    self.explicit_roots = true;
                    self.add_roots(&s.root_operation_types);
                }
                ast::Definition::SchemaExtension(s) => {
                    self.explicit_roots |= !s.root_operation_types.is_empty();
                    self.add_roots(&s.root_operation_types);
                }
                ast::Definition::Type(t) => self.add_type(t),
                ast::Definition::TypeExtension(t) => self.add_extension(t),
                _ => {}
            }
        }
    }

    fn add_roots(&mut self, roots: &[ast::RootOperationTypeDefinition]) {
        for r in roots {
            self.model.roots[op_index(r.operation_type)] =
                Some(r.named_type.value.as_str().to_owned());
        }
    }

    /// The entry for `name`, checking that a definition or extension of
    /// another kind does not already exist. `None` for federation types.
    fn entry(&mut self, name: &ast::Name, kind: Kind, definition: bool) -> Option<usize> {
        let key = name.value.as_str();
        if self.model.federated && is_federation_type(key) {
            return None;
        }
        let pos = self.pos(name.span);
        if let Some(&i) = self.model.index.get(key) {
            let existing = &self.model.types[i];
            if existing.kind != kind {
                let message = format!(
                    "`{key}` is declared as {} here but as {} elsewhere",
                    kind.describe(),
                    existing.kind.describe()
                );
                self.error(pos, message);
                return None;
            }
            if definition && existing.defined {
                self.error(pos, format!("type `{key}` is defined more than once"))
                    .help = Some(format!(
                    "add fields with an extension instead (`extend {} {key}`)",
                    match kind {
                        Kind::InputObject => "input",
                        Kind::Interface => "interface",
                        Kind::Union => "union",
                        Kind::Enum => "enum",
                        Kind::Scalar => "scalar",
                        Kind::Object => "type",
                    }
                ));
                return None;
            }
            if definition {
                let t = &mut self.model.types[i];
                t.defined = true;
                t.pos = pos;
            }
            return Some(i);
        }
        let mut t = TypeDef::new(key, kind, pos);
        t.defined = definition;
        self.model
            .index
            .insert(key.to_owned(), self.model.types.len());
        self.model.types.push(t);
        Some(self.model.types.len() - 1)
    }

    fn keys(&self, directives: &[ast::Directive]) -> Vec<Key> {
        directives
            .iter()
            .filter(|d| is_one_of(&self.names.key, d.name.value.as_str()))
            .map(|d| Key {
                fields: string_arg(d, "fields").unwrap_or_default(),
                resolvable: !d.arguments.iter().any(|a| {
                    a.name.value.as_str() == "resolvable"
                        && matches!(a.value.kind, ast::ValueKind::Boolean(false))
                }),
                pos: self.pos(d.span),
            })
            .collect()
    }

    fn note_federation(&mut self, directives: &[ast::Directive]) {
        if directives.iter().any(|d| {
            let n = d.name.value.as_str();
            is_one_of(&self.names.key, n) || is_one_of(&self.names.extends, n)
        }) {
            self.model.federated = true;
        }
    }

    fn input_value(&self, v: &ast::InputValueDefinition) -> InputValue {
        InputValue {
            name: v.name.value.as_str().to_owned(),
            description: description(v.description.as_ref()),
            ty: TypeRef::from_ast(&v.ty),
            ty_pos: self.pos(v.ty.span()),
            default: v
                .default_value
                .as_ref()
                .and_then(|d| Value::from_const_ast(d).map(|value| (value, ast::print_value(d)))),
            deprecated: deprecation(&v.directives),
            pos: self.pos(v.name.span),
        }
    }

    fn fields(&self, fields: &[ast::FieldDefinition]) -> Vec<Field> {
        fields
            .iter()
            .map(|f| Field {
                name: f.name.value.as_str().to_owned(),
                description: description(f.description.as_ref()),
                args: f.arguments.iter().map(|a| self.input_value(a)).collect(),
                ty: TypeRef::from_ast(&f.ty),
                ty_pos: self.pos(f.ty.span()),
                deprecated: deprecation(&f.directives),
                external: f
                    .directives
                    .iter()
                    .any(|d| is_one_of(&self.names.external, d.name.value.as_str())),
                pos: self.pos(f.name.span),
            })
            .collect()
    }

    fn push_fields(&mut self, i: usize, fields: Vec<Field>) {
        for f in fields {
            if self.model.types[i].field(&f.name).is_some() {
                let message = format!(
                    "field `{}.{}` is declared more than once",
                    self.model.types[i].name, f.name
                );
                self.error(f.pos, message);
            } else {
                self.model.types[i].fields.push(f);
            }
        }
    }

    fn names(&self, names: &[ast::Name]) -> Vec<(String, Pos)> {
        names
            .iter()
            .map(|n| (n.value.as_str().to_owned(), self.pos(n.span)))
            .collect()
    }

    fn add_type(&mut self, def: &ast::TypeDefinition) {
        let (kind, desc) = match def {
            ast::TypeDefinition::Scalar(s) => (Kind::Scalar, &s.description),
            ast::TypeDefinition::Object(o) => (Kind::Object, &o.description),
            ast::TypeDefinition::Interface(i) => (Kind::Interface, &i.description),
            ast::TypeDefinition::Union(u) => (Kind::Union, &u.description),
            ast::TypeDefinition::Enum(e) => (Kind::Enum, &e.description),
            ast::TypeDefinition::InputObject(i) => (Kind::InputObject, &i.description),
        };
        let Some(i) = self.entry(def.name(), kind, true) else {
            return;
        };
        self.model.types[i].description = description(desc.as_ref());
        self.add_body(i, &def_body(def));
    }

    fn add_extension(&mut self, ext: &ast::TypeExtension) {
        let kind = match ext {
            ast::TypeExtension::Scalar(_) => Kind::Scalar,
            ast::TypeExtension::Object(_) => Kind::Object,
            ast::TypeExtension::Interface(_) => Kind::Interface,
            ast::TypeExtension::Union(_) => Kind::Union,
            ast::TypeExtension::Enum(_) => Kind::Enum,
            ast::TypeExtension::InputObject(_) => Kind::InputObject,
        };
        let Some(i) = self.entry(ext.name(), kind, false) else {
            return;
        };
        self.add_body(i, &ext_body(ext));
    }

    fn add_body(&mut self, i: usize, body: &Body<'_>) {
        self.note_federation(body.directives);
        let keys = self.keys(body.directives);
        let fields = self.fields(body.fields);
        let implements = self.names(body.implements);
        let members = self.names(body.members);
        let input_fields: Vec<_> = body
            .input_fields
            .iter()
            .map(|v| self.input_value(v))
            .collect();
        let one_of = body
            .directives
            .iter()
            .any(|d| d.name.value.as_str() == "oneOf");
        let values: Vec<_> = body
            .values
            .iter()
            .map(|v| EnumValue {
                name: v.name.value.as_str().to_owned(),
                description: description(v.description.as_ref()),
                deprecated: deprecation(&v.directives),
            })
            .collect();
        self.push_fields(i, fields);
        let t = &mut self.model.types[i];
        t.keys.extend(keys);
        t.implements.extend(implements);
        t.members.extend(members);
        t.one_of |= one_of;
        t.values.extend(values);
        for v in input_fields {
            let t = &self.model.types[i];
            if t.input_fields.iter().any(|f| f.name == v.name) {
                let message = format!(
                    "input field `{}.{}` is declared more than once",
                    t.name, v.name
                );
                self.error(v.pos, message);
            } else {
                self.model.types[i].input_fields.push(v);
            }
        }
    }

    fn finish(&mut self) {
        for name in BUILTIN_SCALARS {
            if !self.model.index.contains_key(name) {
                let mut t = TypeDef::new(
                    name,
                    Kind::Scalar,
                    Pos {
                        source: 0,
                        offset: 0,
                    },
                );
                t.builtin = true;
                t.defined = true;
                self.model
                    .index
                    .insert(name.to_owned(), self.model.types.len());
                self.model.types.push(t);
            }
        }
        if !self.explicit_roots {
            for (i, name) in ["Query", "Mutation", "Subscription"]
                .into_iter()
                .enumerate()
            {
                if self.model.get(name).is_some_and(|t| t.kind == Kind::Object) {
                    self.model.roots[i] = Some(name.to_owned());
                }
            }
        }
        // `@external` means something only in a federation subgraph: in a
        // plain schema (one that declares the directive itself) the server
        // treats it as any other directive, and so does classification.
        if !self.model.federated {
            for f in self.model.types.iter_mut().flat_map(|t| &mut t.fields) {
                f.external = false;
            }
        }
        if self.model.federated
            && let Some(query) = self.model.roots[0].clone()
            && let Some(&i) = self.model.index.get(&query)
        {
            self.model.types[i]
                .fields
                .retain(|f| !matches!(f.name.as_str(), "_service" | "_entities"));
        }
        self.check_references();
    }

    fn check_type(
        &self,
        ty: &TypeRef,
        pos: Pos,
        output: bool,
        owner: impl FnOnce() -> String,
        diags: &mut Vec<Diagnostic>,
    ) {
        let name = ty.base();
        let (what, ok) = match self.model.get(name) {
            None => {
                let owner = owner();
                let mut d = Diagnostic::new(
                    location(self.sources, pos),
                    format!("`{owner}` refers to unknown type `{name}`"),
                );
                d.help = self.suggest(name);
                diags.push(d);
                return;
            }
            Some(t) if output => ("an output", t.kind.is_output()),
            Some(t) => ("an input", t.kind.is_input()),
        };
        if !ok {
            let owner = owner();
            let kind = self.model.get(name).map_or("", |t| t.kind.describe());
            diags.push(Diagnostic::new(
                location(self.sources, pos),
                format!("`{owner}` must have {what} type, but `{name}` is {kind}"),
            ));
        }
    }

    fn suggest(&self, name: &str) -> Option<String> {
        crate::plan::did_you_mean(name, self.model.types.iter().map(|t| t.name.as_str()))
    }

    fn check_references(&mut self) {
        let mut new_diags = Vec::new();
        for t in &self.model.types {
            for f in &t.fields {
                self.check_type(
                    &f.ty,
                    f.ty_pos,
                    true,
                    || format!("{}.{}", t.name, f.name),
                    &mut new_diags,
                );
                for a in &f.args {
                    self.check_type(
                        &a.ty,
                        a.ty_pos,
                        false,
                        || format!("{}.{}({}:)", t.name, f.name, a.name),
                        &mut new_diags,
                    );
                }
            }
            for v in &t.input_fields {
                self.check_type(
                    &v.ty,
                    v.ty_pos,
                    false,
                    || format!("{}.{}", t.name, v.name),
                    &mut new_diags,
                );
            }
            for (m, pos) in &t.members {
                match self.model.get(m).map(|d| d.kind) {
                    Some(Kind::Object) => {}
                    Some(k) => {
                        new_diags.push(Diagnostic::new(
                            location(self.sources, *pos),
                            format!(
                                "`{}` refers to `{m}` as {}, but it is {}",
                                t.name,
                                Kind::Object.describe(),
                                k.describe()
                            ),
                        ));
                    }
                    None => {
                        let mut d = Diagnostic::new(
                            location(self.sources, *pos),
                            format!("`{}` refers to unknown type `{m}`", t.name),
                        );
                        d.help = self.suggest(m);
                        new_diags.push(d);
                    }
                }
            }
            for (i, pos) in &t.implements {
                match self.model.get(i).map(|d| d.kind) {
                    Some(Kind::Interface) => {}
                    Some(k) => {
                        new_diags.push(Diagnostic::new(
                            location(self.sources, *pos),
                            format!(
                                "`{}` refers to `{i}` as {}, but it is {}",
                                t.name,
                                Kind::Interface.describe(),
                                k.describe()
                            ),
                        ));
                    }
                    None => {
                        let mut d = Diagnostic::new(
                            location(self.sources, *pos),
                            format!("`{}` refers to unknown type `{i}`", t.name),
                        );
                        d.help = self.suggest(i);
                        new_diags.push(d);
                    }
                }
            }
        }
        self.diags.extend(new_diags);
    }
}

/// The parts of a definition or extension the builder merges.
struct Body<'a> {
    directives: &'a [ast::Directive],
    fields: &'a [ast::FieldDefinition],
    implements: &'a [ast::Name],
    members: &'a [ast::Name],
    values: &'a [ast::EnumValueDefinition],
    input_fields: &'a [ast::InputValueDefinition],
}

impl<'a> Body<'a> {
    const fn new(directives: &'a [ast::Directive]) -> Self {
        Self {
            directives,
            fields: &[],
            implements: &[],
            members: &[],
            values: &[],
            input_fields: &[],
        }
    }
}

fn def_body(def: &ast::TypeDefinition) -> Body<'_> {
    match def {
        ast::TypeDefinition::Scalar(s) => Body::new(&s.directives),
        ast::TypeDefinition::Object(o) => Body {
            fields: &o.fields,
            implements: &o.implements,
            ..Body::new(&o.directives)
        },
        ast::TypeDefinition::Interface(i) => Body {
            fields: &i.fields,
            implements: &i.implements,
            ..Body::new(&i.directives)
        },
        ast::TypeDefinition::Union(u) => Body {
            members: &u.member_types,
            ..Body::new(&u.directives)
        },
        ast::TypeDefinition::Enum(e) => Body {
            values: &e.values,
            ..Body::new(&e.directives)
        },
        ast::TypeDefinition::InputObject(i) => Body {
            input_fields: &i.fields,
            ..Body::new(&i.directives)
        },
    }
}

fn ext_body(ext: &ast::TypeExtension) -> Body<'_> {
    match ext {
        ast::TypeExtension::Scalar(s) => Body::new(&s.directives),
        ast::TypeExtension::Object(o) => Body {
            fields: &o.fields,
            implements: &o.implements,
            ..Body::new(&o.directives)
        },
        ast::TypeExtension::Interface(i) => Body {
            fields: &i.fields,
            implements: &i.implements,
            ..Body::new(&i.directives)
        },
        ast::TypeExtension::Union(u) => Body {
            members: &u.member_types,
            ..Body::new(&u.directives)
        },
        ast::TypeExtension::Enum(e) => Body {
            values: &e.values,
            ..Body::new(&e.directives)
        },
        ast::TypeExtension::InputObject(i) => Body {
            input_fields: &i.fields,
            ..Body::new(&i.directives)
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(sdl: &str) -> (Model, Vec<Diagnostic>) {
        Model::build(&[Source {
            name: "test.graphql".into(),
            text: sdl.into(),
            path: None,
        }])
    }

    #[test]
    fn merges_extensions_in_any_order() {
        let (m, d) = model(
            "extend type Query { b: Int } type Query { a: Int } extend type Query { c: [String!] }",
        );
        assert!(d.is_empty(), "{d:?}");
        let q = m.get("Query").unwrap();
        let names: Vec<_> = q.fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["b", "a", "c"]);
        assert_eq!(m.root(OperationType::Query), Some("Query"));
        assert!(!m.federated);
    }

    #[test]
    fn federation_link_imports_and_renames() {
        let (m, d) = model(
            r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: [{name: "@key", as: "@id"}, "@external"])
               type Query { a: Int }
               type User @id(fields: "id") @federation__key(fields: "email", resolvable: false) { id: ID! email: String! @external }"#,
        );
        assert!(d.is_empty(), "{d:?}");
        assert!(m.federated);
        let user = m.get("User").unwrap();
        assert_eq!(user.keys.len(), 2);
        assert!(user.keys[0].resolvable && !user.keys[1].resolvable);
        assert!(user.field("email").unwrap().external);
    }

    #[test]
    fn reports_unknown_and_misused_types_with_locations() {
        let (_, d) = model("type Query {\n  a: Strin\n  b(x: Query): Int\n}\nunion U = Int");
        let text: Vec<_> = d.iter().map(ToString::to_string).collect();
        assert_eq!(
            text,
            [
                "test.graphql:2:6: `Query.a` refers to unknown type `Strin`\n  help: did you mean `String`?",
                "test.graphql:3:8: `Query.b(x:)` must have an input type, but `Query` is an object type",
                "test.graphql:5:11: `U` refers to `Int` as an object type, but it is a scalar",
            ]
        );
    }

    #[test]
    fn duplicate_definitions() {
        let (_, d) = model("type Query { a: Int } type Query { b: Int } input Query { c: Int }");
        assert_eq!(d.len(), 2);
        assert!(d[0].message.contains("defined more than once"));
        assert!(
            d[1].message
                .contains("declared as an input object type here")
        );
    }

    #[test]
    fn syntax_errors_carry_line_and_column() {
        let (_, d) = model("type Query {\n  a: \n}");
        assert_ne!(d.len(), 0);
        assert!(
            d[0].to_string().starts_with("test.graphql:3:1:"),
            "{}",
            d[0]
        );
    }
}
