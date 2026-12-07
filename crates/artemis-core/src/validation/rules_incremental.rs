//! Validation rules of the incremental delivery proposal (`@defer` and
//! `@stream`), as graphql-js 17 implements them:
//!
//! - `DeferStreamDirectiveOnRootFieldRule`: neither directive on the root
//!   fields of a mutation or subscription (a deferred fragment or streamed
//!   field whose parent type is the mutation or subscription root type).
//! - `DeferStreamDirectiveOnValidOperationsRule`: in subscription operations
//!   (and fragments they use) both directives must be disableable: their
//!   `if` argument must be `false` or a variable, unless the selection or an
//!   enclosing one can be skipped (`@skip` with `if: true` or a variable,
//!   `@include` with `if: false` or a variable; a fragment is checked when a
//!   subscription reaches it through selections that cannot be skipped).
//! - `DeferStreamDirectiveLabelRule`: a `label` is a static string, unique
//!   across every `@defer` and `@stream` of the document.
//! - `StreamDirectiveOnListFieldRule`: `@stream` only on list fields.
//! - Artemis addition: a literal `initialCount` must not be negative (graphql-js
//!   checks this at execution time only; a variable is still checked there).
//!
//! The overlapping-fields rule's `@stream` check ("differing stream
//! directives") lives with the rest of that rule in `rules_fields.rs`.
//!
//! Checked against graphql-js's `17.x.x` branch
//! (`src/validation/rules/DeferStreamDirective*Rule.ts`,
//! `StreamDirectiveOnListFieldRule.ts` and their tests, fetched
//! 2026-12-05): the messages are the same; the `@skip` / `@include`
//! exemption above was missing (PR #39 wrote the rules from memory).
//!
//! The pass only runs when the schema has incremental delivery enabled and the
//! fused walk saw a `@defer` or `@stream` directive, so documents that do not
//! use them pay nothing.

use std::collections::{HashMap, HashSet};

use artemis_parser as ast;

use crate::map::OrderedMap;
use crate::types::TypeDef;
use crate::validation::{FragmentEntry, ValidationContext};

/// Run the incremental delivery rules over every operation and fragment.
pub(crate) fn check_incremental_directives(ctx: &mut ValidationContext<'_>) {
    let schema = ctx.schema;
    let document = ctx.document;

    // Fragments (recursively) used by subscription operations.
    let mut used_on_subscriptions: HashSet<&str> = HashSet::new();
    if !ctx.fragments.is_empty() {
        for &op in ctx.operations.as_slice() {
            if op.operation_type == ast::OperationType::Subscription {
                collect_used_fragments(
                    &op.selection_set,
                    &ctx.fragments,
                    &mut used_on_subscriptions,
                );
            }
        }
    }

    let mut walker = Walker {
        ctx_schema: schema,
        mutation_root: schema.mutation_type_name(),
        subscription_root: schema.subscription_type_name(),
        labels: HashMap::new(),
        errors: Vec::new(),
    };
    for def in &document.definitions {
        match def {
            ast::Definition::Operation(op) => {
                let in_subscription = op.operation_type == ast::OperationType::Subscription;
                let root = schema.root_type_def(op.operation_type);
                walker.walk(root, &op.selection_set, in_subscription);
            }
            ast::Definition::Fragment(frag) => {
                let in_subscription = !used_on_subscriptions.is_empty()
                    && used_on_subscriptions.contains(frag.name.as_str());
                let parent = ctx
                    .fragments
                    .get(frag.name.as_str())
                    .filter(|entry| std::ptr::eq(entry.def, frag))
                    .map_or_else(
                        || {
                            schema
                                .get_type(frag.type_condition.as_str())
                                .filter(|t| t.is_composite_type())
                        },
                        |entry| entry.composite_type,
                    );
                walker.walk(parent, &frag.selection_set, in_subscription);
            }
            _ => {}
        }
    }
    for (message, spans) in walker.errors {
        let mut err = crate::error::GraphQLError::new(message);
        if let Some(source) = ctx.source {
            for span in spans {
                err = err.with_location(crate::error::ErrorLocation::from_span(source, span));
            }
        }
        ctx.errors.push(err);
    }
}

fn collect_used_fragments<'a>(
    ss: &'a ast::SelectionSet,
    fragments: &OrderedMap<&'a str, FragmentEntry<'a>>,
    out: &mut HashSet<&'a str>,
) {
    let mut stack = crate::depth::InlineStack::<&'a ast::SelectionSet, 16>::new(ss);
    stack.push(ss);
    while let Some(cur) = stack.pop() {
        for sel in &cur.selections {
            if can_be_skipped(selection_directives(sel)) {
                continue;
            }
            match sel {
                ast::Selection::Field(field) => {
                    if let Some(sub) = &field.selection_set {
                        stack.push(sub);
                    }
                }
                ast::Selection::InlineFragment(inline) => {
                    stack.push(&inline.selection_set);
                }
                ast::Selection::FragmentSpread(spread) => {
                    let name = spread.fragment_name.as_str();
                    if out.insert(name)
                        && let Some(entry) = fragments.get(name)
                    {
                        stack.push(&entry.def.selection_set);
                    }
                }
            }
        }
    }
}

struct Walker<'a> {
    ctx_schema: &'a crate::types::Schema,
    mutation_root: Option<&'a str>,
    subscription_root: Option<&'a str>,
    /// Label value → span of the first directive using it.
    labels: HashMap<&'a str, ast::Span>,
    errors: Vec<(String, Vec<ast::Span>)>,
}

/// Which incremental directive a directive node is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Defer,
    Stream,
}

impl Kind {
    fn of(directive: &ast::Directive) -> Option<Self> {
        match directive.name.as_str() {
            "defer" => Some(Self::Defer),
            "stream" => Some(Self::Stream),
            _ => None,
        }
    }

    const fn capitalized(self) -> &'static str {
        match self {
            Self::Defer => "Defer",
            Self::Stream => "Stream",
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Defer => "defer",
            Self::Stream => "stream",
        }
    }
}

impl<'a> Walker<'a> {
    fn walk(&mut self, parent: Option<&'a TypeDef>, ss: &'a ast::SelectionSet, in_sub: bool) {
        for sel in &ss.selections {
            // A selection that can be skipped exempts itself and everything
            // under it from the subscription rule (graphql-js 17).
            let in_sub = in_sub && !can_be_skipped(selection_directives(sel));
            match sel {
                ast::Selection::Field(field) => {
                    let mut field_def: Option<Option<&'a crate::types::FieldDef>> = None;
                    let mut resolve_field_def = || {
                        *field_def.get_or_insert_with(|| {
                            parent.and_then(|p| {
                                self.ctx_schema.get_type_field_def(p, field.name.as_str())
                            })
                        })
                    };
                    for dir in &field.directives {
                        let Some(kind) = Kind::of(dir) else { continue };
                        self.common(kind, dir, parent, in_sub);
                        if kind == Kind::Stream {
                            if let (Some(p), Some(fd)) = (parent, resolve_field_def())
                                && !matches!(fd.ty.nullable_type(), crate::types::TypeRef::List(_))
                            {
                                self.errors.push((
                                    format!(
                                        "Directive \"@stream\" cannot be used on non-list field \"{}.{}\".",
                                        p.name(),
                                        fd.name
                                    ),
                                    vec![dir.span],
                                ));
                            }
                            self.initial_count(dir);
                        }
                    }
                    if let Some(sub) = &field.selection_set {
                        let child = resolve_field_def().and_then(|fd| {
                            self.ctx_schema
                                .get_type(fd.ty.named_type())
                                .filter(|t| t.is_composite_type())
                        });
                        self.walk(child, sub, in_sub);
                    }
                }
                ast::Selection::InlineFragment(inline) => {
                    for dir in &inline.directives {
                        if let Some(kind) = Kind::of(dir) {
                            self.common(kind, dir, parent, in_sub);
                        }
                    }
                    let next = match &inline.type_condition {
                        Some(tc) => self
                            .ctx_schema
                            .get_type(tc.as_str())
                            .filter(|t| t.is_composite_type()),
                        None => parent,
                    };
                    self.walk(next, &inline.selection_set, in_sub);
                }
                ast::Selection::FragmentSpread(spread) => {
                    for dir in &spread.directives {
                        if let Some(kind) = Kind::of(dir) {
                            self.common(kind, dir, parent, in_sub);
                        }
                    }
                }
            }
        }
    }

    /// The rules every `@defer` / `@stream` usage is subject to: root
    /// fields, subscription operations and labels.
    fn common(
        &mut self,
        kind: Kind,
        dir: &'a ast::Directive,
        parent: Option<&'a TypeDef>,
        in_sub: bool,
    ) {
        if let Some(p) = parent {
            let name = p.name();
            if self.mutation_root == Some(name) {
                self.errors.push((
                    format!(
                        "{} directive cannot be used on root mutation type \"{name}\".",
                        kind.capitalized()
                    ),
                    vec![dir.span],
                ));
            }
            if self.subscription_root == Some(name) {
                self.errors.push((
                    format!(
                        "{} directive cannot be used on root subscription type \"{name}\".",
                        kind.capitalized()
                    ),
                    vec![dir.span],
                ));
            }
        }
        if in_sub && !if_argument_can_be_false(dir) {
            self.errors.push((
                format!(
                    "{} directive not supported on subscription operations. Disable `@{}` by setting the `if` argument to `false`.",
                    kind.capitalized(),
                    kind.name()
                ),
                vec![dir.span],
            ));
        }
        if let Some(label) = dir.arguments.iter().find(|a| a.name.as_str() == "label") {
            match &label.value.kind {
                ast::ValueKind::String(s) => {
                    let value = s.value.as_str();
                    if let Some(first) = self.labels.get(value) {
                        self.errors.push((
                            "Value for arguments \"defer(label:)\" and \"stream(label:)\" must be unique across all Defer/Stream directive usages.".to_owned(),
                            vec![*first, dir.span],
                        ));
                    } else {
                        self.labels.insert(value, dir.span);
                    }
                }
                _ => self.errors.push((
                    format!(
                        "Argument \"@{}(label:)\" must be a static string.",
                        kind.name()
                    ),
                    vec![dir.span],
                )),
            }
        }
    }

    /// Artemis addition: a literal negative `initialCount`.
    fn initial_count(&mut self, dir: &ast::Directive) {
        if let Some(arg) = dir
            .arguments
            .iter()
            .find(|a| a.name.as_str() == "initialCount")
            && let ast::ValueKind::Int(lexeme) = &arg.value.kind
            && lexeme.as_str().starts_with('-')
            && lexeme.as_str() != "-0"
        {
            self.errors.push((
                "Argument \"@stream(initialCount:)\" must be a non-negative integer.".to_owned(),
                vec![arg.value.span],
            ));
        }
    }
}

/// graphql-js `ifArgumentCanBeFalse`: the `if` argument is the literal
/// `false` or a variable.
fn selection_directives(sel: &ast::Selection) -> &[ast::Directive] {
    match sel {
        ast::Selection::Field(f) => &f.directives,
        ast::Selection::InlineFragment(i) => &i.directives,
        ast::Selection::FragmentSpread(s) => &s.directives,
    }
}

/// graphql-js `canBeSkippedViaSkipDirective` / `canBeSkippedViaIncludeDirective`
/// over the first `@skip` and the first `@include`: `@skip` without `if`
/// (an error reported elsewhere), with `if: true` or a variable; `@include`
/// with `if: false` or a variable.
fn can_be_skipped(directives: &[ast::Directive]) -> bool {
    let arg = |name: &str| {
        directives
            .iter()
            .find(|d| d.name.as_str() == name)
            .map(|d| {
                d.arguments
                    .iter()
                    .find(|a| a.name.as_str() == "if")
                    .map(|a| &a.value.kind)
            })
    };
    let skip = matches!(
        arg("skip"),
        Some(None | Some(ast::ValueKind::Boolean(true) | ast::ValueKind::Variable(_)))
    );
    let include = matches!(
        arg("include"),
        Some(Some(
            ast::ValueKind::Boolean(false) | ast::ValueKind::Variable(_)
        ))
    );
    skip || include
}

fn if_argument_can_be_false(dir: &ast::Directive) -> bool {
    match dir.arguments.iter().find(|a| a.name.as_str() == "if") {
        None => false,
        Some(arg) => match &arg.value.kind {
            ast::ValueKind::Boolean(b) => !*b,
            ast::ValueKind::Variable(_) => true,
            _ => false,
        },
    }
}
