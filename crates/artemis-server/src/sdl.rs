//! SDL sources and the lightweight index the startup verification runs
//! against.
//!
//! Verification uses an index of the user's SDL rather than the built
//! schema so that resolver problems are still reported when the schema
//! itself has errors: one failed build lists everything.

use std::collections::HashSet;
use std::path::Path;

use artemis_core::{OrderedMap, Value};
use artemis_parser as ast;

use crate::diagnostics::{Diagnostic, DiagnosticCode};

/// One SDL text and the name used in diagnostics (a file path, or
/// `"sdl #n"`).
#[derive(Debug, Clone)]
pub(crate) struct SdlSource {
    pub(crate) name: String,
    pub(crate) text: String,
}

/// Read `path`; a directory is read recursively (files ending in
/// `.graphql`, `.graphqls` or `.gql`, in path order).
pub(crate) fn read_path(path: &Path, out: &mut Vec<SdlSource>, errors: &mut Vec<Diagnostic>) {
    let display = path.display().to_string();
    if path.is_dir() {
        let mut entries = match std::fs::read_dir(path) {
            Ok(rd) => rd
                .filter_map(Result::ok)
                .map(|e| e.path())
                .collect::<Vec<_>>(),
            Err(e) => {
                errors.push(
                    Diagnostic::new(
                        DiagnosticCode::SdlRead,
                        format!("cannot read directory: {e}"),
                    )
                    .at(display),
                );
                return;
            }
        };
        entries.sort();
        for entry in entries {
            let is_sdl = entry
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| matches!(e, "graphql" | "graphqls" | "gql"));
            if entry.is_dir() || is_sdl {
                read_path(&entry, out, errors);
            }
        }
        return;
    }
    match std::fs::read_to_string(path) {
        Ok(text) => out.push(SdlSource {
            name: display,
            text,
        }),
        Err(e) => errors.push(
            Diagnostic::new(
                DiagnosticCode::SdlRead,
                format!("cannot read SDL file: {e}"),
            )
            .at(display),
        ),
    }
}

/// Kind of a named type in the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Object,
    Interface,
    Union,
    Scalar,
    Enum,
    InputObject,
}

impl Kind {
    pub(crate) const fn describe(self) -> &'static str {
        match self {
            Self::Object => "an object type",
            Self::Interface => "an interface",
            Self::Union => "a union",
            Self::Scalar => "a scalar",
            Self::Enum => "an enum",
            Self::InputObject => "an input object type",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct IndexedField {
    pub(crate) name: String,
    pub(crate) has_arguments: bool,
    /// `true` if the field's type is a list (`[T]` or `[T]!`).
    pub(crate) is_list: bool,
    pub(crate) directives: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct IndexedType {
    pub(crate) kind: Kind,
    pub(crate) fields: Vec<IndexedField>,
    pub(crate) implements: Vec<String>,
}

impl IndexedType {
    pub(crate) fn field(&self, name: &str) -> Option<&IndexedField> {
        self.fields.iter().find(|f| f.name == name)
    }
}

/// Names, kinds, fields and roots of the user's SDL (definitions and
/// extensions merged across all sources).
#[derive(Debug, Default)]
pub(crate) struct SchemaIndex {
    /// Types in declaration order (one owned name per type).
    types: OrderedMap<String, IndexedType>,
    roots: [Option<String>; 3],
    pub(crate) directive_definitions: HashSet<String>,
    pub(crate) federation_detected: bool,
}

const fn op_index(op: ast::OperationType) -> usize {
    match op {
        ast::OperationType::Query => 0,
        ast::OperationType::Mutation => 1,
        ast::OperationType::Subscription => 2,
    }
}

fn field_list(fields: &[ast::FieldDefinition]) -> impl Iterator<Item = IndexedField> + '_ {
    fields.iter().map(|f| IndexedField {
        name: f.name.value.as_str().to_owned(),
        has_arguments: !f.arguments.is_empty(),
        is_list: match &f.ty {
            ast::Type::List { .. } => true,
            ast::Type::NonNull { inner, .. } => matches!(**inner, ast::Type::List { .. }),
            ast::Type::Named(_) => false,
        },
        directives: f
            .directives
            .iter()
            .map(|d| d.name.value.as_str().to_owned())
            .collect(),
    })
}

/// A schema-level application linking the federation spec, under any name:
/// the link spec may be renamed (`@link(url: ".../link/v1.0", as: "lk")`
/// makes the federation link `@lk(url: ".../federation/v2.3")`), and an
/// application of the federation spec under a name that is not the link
/// directive is an error `artemis-federation` reports, so it must reach the
/// federation transform rather than build a plain schema.
fn is_federation_link(directive: &ast::Directive) -> bool {
    directive.arguments.iter().any(|a| {
        a.name.value.as_str() == "url"
            && Value::from_const_ast(&a.value)
                .as_ref()
                .and_then(Value::as_str)
                .is_some_and(|u| u.contains("specs.apollo.dev/federation/"))
    })
}

fn has_key(directives: &[ast::Directive]) -> bool {
    directives
        .iter()
        .any(|d| matches!(d.name.value.as_str(), "key" | "extends"))
}

impl SchemaIndex {
    pub(crate) fn new(docs: &[ast::Document]) -> Self {
        let mut index = Self {
            types: OrderedMap::with_capacity(docs.iter().map(|d| d.definitions.len()).sum()),
            ..Self::default()
        };
        let mut explicit_roots = false;
        for doc in docs {
            for def in &doc.definitions {
                match def {
                    ast::Definition::Schema(s) => {
                        explicit_roots = true;
                        index.federation_detected |= s.directives.iter().any(is_federation_link);
                        index.add_roots(&s.root_operation_types);
                    }
                    ast::Definition::SchemaExtension(s) => {
                        explicit_roots |= !s.root_operation_types.is_empty();
                        index.federation_detected |= s.directives.iter().any(is_federation_link);
                        index.add_roots(&s.root_operation_types);
                    }
                    ast::Definition::Directive(d) => {
                        index
                            .directive_definitions
                            .insert(d.name.value.as_str().to_owned());
                    }
                    ast::Definition::Type(t) => index.add_type(t),
                    ast::Definition::TypeExtension(t) => index.add_extension(t),
                    _ => {}
                }
            }
        }
        if !explicit_roots {
            for (i, name) in ["Query", "Mutation", "Subscription"]
                .into_iter()
                .enumerate()
            {
                if index.get(name).is_some_and(|t| t.kind == Kind::Object) {
                    index.roots[i] = Some(name.to_owned());
                }
            }
        }
        index
    }

    fn add_roots(&mut self, roots: &[ast::RootOperationTypeDefinition]) {
        for r in roots {
            self.roots[op_index(r.operation_type)] = Some(r.named_type.value.as_str().to_owned());
        }
    }

    fn entry(&mut self, name: &str, kind: Kind) -> &mut IndexedType {
        if !self.types.contains_key(name) {
            self.types.insert(
                name.to_owned(),
                IndexedType {
                    kind,
                    fields: Vec::new(),
                    implements: Vec::new(),
                },
            );
        }
        self.types.get_mut(name).expect("inserted above")
    }

    fn add_type(&mut self, def: &ast::TypeDefinition) {
        let name = def.name().value.as_str();
        match def {
            ast::TypeDefinition::Object(o) => {
                self.federation_detected |= has_key(&o.directives);
                let t = self.entry(name, Kind::Object);
                t.kind = Kind::Object;
                t.fields.extend(field_list(&o.fields));
                t.implements
                    .extend(o.implements.iter().map(|n| n.value.as_str().to_owned()));
            }
            ast::TypeDefinition::Interface(i) => {
                self.federation_detected |= has_key(&i.directives);
                let t = self.entry(name, Kind::Interface);
                t.kind = Kind::Interface;
                t.fields.extend(field_list(&i.fields));
            }
            ast::TypeDefinition::Union(_) => self.entry(name, Kind::Union).kind = Kind::Union,
            ast::TypeDefinition::Scalar(_) => self.entry(name, Kind::Scalar).kind = Kind::Scalar,
            ast::TypeDefinition::Enum(_) => self.entry(name, Kind::Enum).kind = Kind::Enum,
            ast::TypeDefinition::InputObject(_) => {
                self.entry(name, Kind::InputObject).kind = Kind::InputObject;
            }
        }
    }

    fn add_extension(&mut self, ext: &ast::TypeExtension) {
        let name = ext.name().value.as_str();
        // A federation subgraph may extend types it does not define; the
        // extension then stands for the definition (the federation
        // transform promotes it the same way).
        match ext {
            ast::TypeExtension::Object(o) => {
                self.federation_detected |= has_key(&o.directives);
                let t = self.entry(name, Kind::Object);
                t.fields.extend(field_list(&o.fields));
                t.implements
                    .extend(o.implements.iter().map(|n| n.value.as_str().to_owned()));
            }
            ast::TypeExtension::Interface(i) => {
                self.federation_detected |= has_key(&i.directives);
                self.entry(name, Kind::Interface)
                    .fields
                    .extend(field_list(&i.fields));
            }
            ast::TypeExtension::Union(_) => {
                self.entry(name, Kind::Union);
            }
            ast::TypeExtension::Scalar(_) => {
                self.entry(name, Kind::Scalar);
            }
            ast::TypeExtension::Enum(_) => {
                self.entry(name, Kind::Enum);
            }
            ast::TypeExtension::InputObject(_) => {
                self.entry(name, Kind::InputObject);
            }
        }
    }

    pub(crate) fn get(&self, name: &str) -> Option<&IndexedType> {
        self.types.get(name)
    }

    /// Types in declaration order.
    pub(crate) fn types(&self) -> impl Iterator<Item = (&str, &IndexedType)> {
        self.types.iter().map(|(n, t)| (n.as_str(), t))
    }

    pub(crate) fn type_names(&self) -> impl Iterator<Item = &str> {
        self.types.keys().map(String::as_str)
    }

    pub(crate) fn root(&self, op: ast::OperationType) -> Option<&str> {
        self.roots[op_index(op)].as_deref()
    }

    pub(crate) fn is_root(&self, name: &str) -> bool {
        self.roots.iter().flatten().any(|r| r == name)
    }

    /// Object types implementing `interface`.
    pub(crate) fn implementers<'a>(&'a self, interface: &'a str) -> impl Iterator<Item = &'a str> {
        self.types()
            .filter(move |(_, t)| t.implements.iter().any(|i| i == interface))
            .map(|(n, _)| n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(sdl: &str) -> SchemaIndex {
        SchemaIndex::new(&[ast::parse_type_system(sdl).into_result().unwrap()])
    }

    #[test]
    fn merges_definitions_and_extensions() {
        let i = index(
            "type Query { a: Int } extend type Query { b(x: Int): Int } interface Node { id: ID! } \
             type User implements Node { id: ID! }",
        );
        let q = i.get("Query").unwrap();
        assert_eq!(q.fields.len(), 2);
        assert!(q.field("b").unwrap().has_arguments);
        assert_eq!(i.root(ast::OperationType::Query), Some("Query"));
        assert_eq!(i.root(ast::OperationType::Mutation), None);
        assert_eq!(i.implementers("Node").collect::<Vec<_>>(), ["User"]);
        assert!(!i.federation_detected);
    }

    #[test]
    fn explicit_roots_and_federation_detection() {
        let i = index("schema { query: Root } type Root { a: Int } type Query { b: Int }");
        assert_eq!(i.root(ast::OperationType::Query), Some("Root"));
        assert!(!i.is_root("Query"));

        let fed2 = index(
            r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])
               type Query { a: Int }"#,
        );
        assert!(fed2.federation_detected);
        let fed1 = index("type User @key(fields: \"id\") { id: ID! } type Query { a: Int }");
        assert!(fed1.federation_detected);
    }
}
