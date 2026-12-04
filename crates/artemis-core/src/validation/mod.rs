//! GraphQL executable document validation implementing all Section 5 rules of
//! the GraphQL specification.

mod rules_fields;
mod rules_structure;
mod rules_values;
mod rules_variables;

use std::collections::{HashMap, HashSet};

use artemis_parser as ast;

use crate::error::GraphQLError;
use crate::types::Schema;

/// Validate an executable GraphQL [`ast::Document`] against a [`Schema`].
///
/// Returns an empty `Vec` if the document is valid, or all validation diagnostics
/// collected across all specification rules.
pub fn validate(schema: &Schema, document: &ast::Document) -> Vec<GraphQLError> {
    validate_with_source(schema, document, None)
}

/// Validate an executable GraphQL [`ast::Document`] against a [`Schema`],
/// attaching 1-based line/column [`crate::ErrorLocation`]s computed from `source`.
pub fn validate_with_source(
    schema: &Schema,
    document: &ast::Document,
    source: Option<&str>,
) -> Vec<GraphQLError> {
    let mut ctx = ValidationContext::new(schema, document, source);

    // Structural, fragment, and operation rules
    rules_structure::check(&mut ctx);

    // Field selection, leaf, and merging rules
    rules_fields::check(&mut ctx);

    // Argument, literal value, and directive rules
    rules_values::check(&mut ctx);

    // Variable definition, usage, and type compatibility rules
    rules_variables::check(&mut ctx);

    ctx.errors
}

/// Shared validation context passed to every validation rule module.
pub(crate) struct ValidationContext<'a> {
    pub(crate) schema: &'a Schema,
    pub(crate) document: &'a ast::Document,
    pub(crate) source: Option<&'a str>,
    pub(crate) fragments: HashMap<&'a str, &'a ast::FragmentDefinition>,
    pub(crate) operations: Vec<&'a ast::OperationDefinition>,
    pub(crate) errors: Vec<GraphQLError>,
}

impl<'a> ValidationContext<'a> {
    fn new(schema: &'a Schema, document: &'a ast::Document, source: Option<&'a str>) -> Self {
        let mut fragments = HashMap::new();
        let mut operations = Vec::new();
        for def in &document.definitions {
            match def {
                ast::Definition::Operation(op) => operations.push(op),
                ast::Definition::Fragment(frag) => {
                    fragments.entry(frag.name.as_str()).or_insert(frag);
                }
                _ => {}
            }
        }
        Self {
            schema,
            document,
            source,
            fragments,
            operations,
            errors: Vec::new(),
        }
    }

    pub(crate) fn report(&mut self, message: impl Into<String>, span: ast::Span) {
        self.errors
            .push(GraphQLError::new(message).with_span(self.source, span));
    }

    /// Collect all named fragments transitively referenced by `selection_set`.
    pub(crate) fn collect_referenced_fragments(
        &self,
        selection_set: &'a ast::SelectionSet,
    ) -> Vec<&'a ast::FragmentDefinition> {
        let mut visited: HashSet<&'a str> = HashSet::new();
        let mut result = Vec::new();
        self.collect_fragments_rec(selection_set, &mut visited, &mut result);
        result
    }

    fn collect_fragments_rec(
        &self,
        selection_set: &'a ast::SelectionSet,
        visited: &mut HashSet<&'a str>,
        result: &mut Vec<&'a ast::FragmentDefinition>,
    ) {
        for sel in &selection_set.selections {
            match sel {
                ast::Selection::Field(f) => {
                    if let Some(sub) = &f.selection_set {
                        self.collect_fragments_rec(sub, visited, result);
                    }
                }
                ast::Selection::InlineFragment(inline) => {
                    self.collect_fragments_rec(&inline.selection_set, visited, result);
                }
                ast::Selection::FragmentSpread(spread) => {
                    let name = spread.fragment_name.as_str();
                    if visited.insert(name)
                        && let Some(&frag) = self.fragments.get(name)
                    {
                        result.push(frag);
                        self.collect_fragments_rec(&frag.selection_set, visited, result);
                    }
                }
            }
        }
    }
}
