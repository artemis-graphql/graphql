//! Document structure, operation, and fragment graph validation rules
//! (GraphQL spec Sections 5.2, 5.5).

use std::collections::HashSet;

use artemis_parser as ast;

use crate::error::GraphQLError;
use crate::validation::ValidationContext;

pub(crate) fn check_operations(ctx: &mut ValidationContext<'_>) {
    unique_operation_names(ctx);
    lone_anonymous_operation(ctx);
    single_field_subscription(ctx);
}

pub(crate) fn check_fragment_cycles_and_unused(ctx: &mut ValidationContext<'_>) {
    no_fragment_cycles(ctx);
    no_unused_fragments(ctx);
}

/// 5.2.1.1 Operation Name Uniqueness
fn unique_operation_names(ctx: &mut ValidationContext<'_>) {
    if ctx.operations.len() <= 1 {
        return;
    }
    let mut seen: HashSet<&str> = HashSet::with_capacity(ctx.operations.len());
    let mut errors = Vec::new();
    for &op in ctx.operations.as_slice() {
        if let Some(name) = &op.name
            && !seen.insert(name.as_str())
        {
            errors.push((
                format!(
                    "There can be only one operation named \"{}\".",
                    name.as_str()
                ),
                name.span,
            ));
        }
    }
    for (msg, span) in errors {
        ctx.report(msg, span);
    }
}

/// 5.2.2.1 Lone Anonymous Operation
fn lone_anonymous_operation(ctx: &mut ValidationContext<'_>) {
    if ctx.operations.len() > 1 {
        let spans: Vec<ast::Span> = ctx
            .operations
            .as_slice()
            .iter()
            .filter(|op| op.name.is_none())
            .map(|op| op.span)
            .collect();
        for span in spans {
            ctx.report(
                "This anonymous operation must be the only defined operation.",
                span,
            );
        }
    }
}

/// 5.2.3.1 Single Root Field for Subscriptions (`CollectSubscriptionFields`):
/// a subscription selects exactly one root field (counted by response name,
/// through fragments), which is not an introspection field, and its root
/// selection uses no `@skip` / `@include` (whether the subscription has a
/// field must not depend on variables).
fn single_field_subscription(ctx: &mut ValidationContext<'_>) {
    let mut errors: Vec<GraphQLError> = Vec::new();
    for &op in ctx.operations.as_slice() {
        if op.operation_type != ast::OperationType::Subscription {
            continue;
        }
        let Some(sub_root) = ctx.schema.subscription_type() else {
            continue;
        };
        // Fast path: single plain non-introspection root field with no
        // directives is always valid (zero allocations).
        if op.selection_set.selections.len() == 1
            && let ast::Selection::Field(field) = &op.selection_set.selections[0]
            && field.directives.is_empty()
            && !field.name.as_str().starts_with("__")
        {
            continue;
        }
        let mut collected = SubscriptionRootFields::default();
        collect_subscription_root_fields(
            ctx,
            sub_root.name.as_str(),
            &op.selection_set,
            &mut collected,
        );

        let op_label = || {
            op.name.as_ref().map_or_else(
                || "Anonymous Subscription".to_owned(),
                |n| format!("Subscription \"{}\"", n.as_str()),
            )
        };

        if !collected.conditional.is_empty() {
            let mut err = GraphQLError::new(format!(
                "{} must not use `@skip` or `@include` directives in the top level \
                 selection.",
                op_label()
            ));
            for span in &collected.conditional {
                err = err.with_span(ctx.source, *span);
            }
            errors.push(err);
        }
        if collected.fields.len() > 1 {
            let mut err = GraphQLError::new(format!(
                "{} must select only one top level field.",
                op_label()
            ));
            for (_, field) in &collected.fields[1..] {
                err = err.with_span(ctx.source, field.span);
            }
            errors.push(err);
        }
        for (_, field) in &collected.fields {
            if field.name.as_str().starts_with("__") {
                errors.push(
                    GraphQLError::new(format!(
                        "{} must not select an introspection top level field.",
                        op_label()
                    ))
                    .with_span(ctx.source, field.span),
                );
            }
        }
    }
    ctx.errors.extend(errors);
}

/// The root selection of one subscription operation.
#[derive(Default)]
struct SubscriptionRootFields<'a> {
    /// One entry per response name, first field node, in document order.
    fields: Vec<(&'a str, &'a ast::Field)>,
    seen_names: HashSet<&'a str>,
    visited_frags: HashSet<&'a str>,
    /// Spans of `@skip` / `@include` directives in the root selection.
    conditional: Vec<ast::Span>,
}

fn note_conditional(directives: &[ast::Directive], out: &mut Vec<ast::Span>) {
    out.extend(
        directives
            .iter()
            .filter(|d| matches!(d.name.as_str(), "skip" | "include"))
            .map(|d| d.span),
    );
}

fn collect_subscription_root_fields<'a>(
    ctx: &ValidationContext<'a>,
    root_type: &str,
    selection_set: &'a ast::SelectionSet,
    out: &mut SubscriptionRootFields<'a>,
) {
    let mut stack = crate::depth::SliceStack::new();
    let mut cur: &'a [ast::Selection] = &selection_set.selections;
    loop {
        let mut i = 0;
        while i < cur.len() {
            let sel = &cur[i];
            i += 1;
            match sel {
                ast::Selection::Field(field) => {
                    note_conditional(&field.directives, &mut out.conditional);
                    let response_name = field
                        .alias
                        .as_ref()
                        .map_or_else(|| field.name.as_str(), ast::Name::as_str);
                    if out.seen_names.insert(response_name) {
                        out.fields.push((response_name, field));
                    }
                }
                ast::Selection::InlineFragment(inline) => {
                    note_conditional(&inline.directives, &mut out.conditional);
                    let applies = inline
                        .type_condition
                        .as_ref()
                        .is_none_or(|tc| ctx.schema.do_types_overlap(root_type, tc.as_str()));
                    if applies {
                        if i < cur.len() {
                            stack.push(&cur[i..]);
                        }
                        cur = &inline.selection_set.selections;
                        i = 0;
                    }
                }
                ast::Selection::FragmentSpread(spread) => {
                    note_conditional(&spread.directives, &mut out.conditional);
                    let fname = spread.fragment_name.as_str();
                    if out.visited_frags.insert(fname)
                        && let Some(entry) = ctx.fragments.get(fname)
                        && ctx
                            .schema
                            .do_types_overlap(root_type, entry.def.type_condition.as_str())
                    {
                        if i < cur.len() {
                            stack.push(&cur[i..]);
                        }
                        cur = &entry.def.selection_set.selections;
                        i = 0;
                    }
                }
            }
        }
        match stack.pop() {
            Some(next) => cur = next,
            None => break,
        }
    }
}

/// Explicit 3-state DFS visit state (`Unvisited` -> `Visiting(idx)` -> `Visited`).
#[derive(Clone, Copy)]
enum FragmentVisitState {
    Unvisited,
    Visiting(usize),
    Visited,
}

/// 5.5.2.2 Fragment Spreads Must Not Form Cycles (`NoFragmentCycles`)
fn no_fragment_cycles(ctx: &mut ValidationContext<'_>) {
    let frag_count = ctx.fragments.len();
    let mut inline_state = [FragmentVisitState::Unvisited; 64];
    let mut heap_state = if frag_count > 64 {
        vec![FragmentVisitState::Unvisited; frag_count]
    } else {
        Vec::new()
    };
    let state: &mut [FragmentVisitState] = if frag_count > 64 {
        &mut heap_state
    } else {
        &mut inline_state[..frag_count]
    };
    let mut spread_path: crate::depth::InlineStack<Option<&ast::FragmentSpread>, 32> =
        crate::depth::InlineStack::new(None);
    let mut spread_path_len = 0usize;
    let mut errors = Vec::new();

    let frags_slice = ctx.fragments.as_slice();
    for idx in 0..frag_count {
        if matches!(state[idx], FragmentVisitState::Unvisited) {
            detect_fragment_cycle(
                idx,
                frags_slice,
                state,
                &mut spread_path,
                &mut spread_path_len,
                &mut errors,
            );
        }
    }

    for (msg, span) in errors {
        ctx.report(msg, span);
    }
}

fn detect_fragment_cycle<'a>(
    start_idx: usize,
    fragments: &[(&'a str, crate::validation::FragmentEntry<'a>)],
    state: &mut [FragmentVisitState],
    spread_path: &mut crate::depth::InlineStack<Option<&'a ast::FragmentSpread>, 32>,
    spread_path_len: &mut usize,
    errors: &mut Vec<(String, ast::Span)>,
) {
    if fragments[start_idx].1.spreads.is_empty() {
        state[start_idx] = FragmentVisitState::Visited;
        return;
    }

    state[start_idx] = FragmentVisitState::Visiting(*spread_path_len);
    let mut stack = crate::depth::InlineStack::<(usize, usize), 32>::new((0, 0));
    stack.push((start_idx, 0));

    while let Some(&mut (frag_idx, ref mut next)) = stack.last_mut() {
        let spreads = fragments[frag_idx].1.spreads.as_slice();
        if let Some(&(target_idx, spread)) = spreads.get(*next) {
            *next += 1;
            match state[target_idx] {
                FragmentVisitState::Visiting(cycle_index) => {
                    let target_name = fragments[target_idx].0;
                    let mut all_path: Vec<&ast::FragmentSpread> =
                        Vec::with_capacity(*spread_path_len);
                    while let Some(s) = spread_path.pop() {
                        if let Some(sp) = s {
                            all_path.push(sp);
                        }
                    }
                    all_path.reverse();
                    for &sp in &all_path {
                        spread_path.push(Some(sp));
                    }
                    let cycle_path = &all_path[cycle_index..];
                    let via = if cycle_path.is_empty() {
                        String::new()
                    } else {
                        let names: Vec<&str> = cycle_path
                            .iter()
                            .map(|s| s.fragment_name.as_str())
                            .collect();
                        format!(" via {}", names.join(", "))
                    };
                    errors.push((
                        format!("Cannot spread fragment \"{target_name}\" within itself{via}."),
                        spread.span,
                    ));
                }
                FragmentVisitState::Visited => {}
                FragmentVisitState::Unvisited => {
                    if fragments[target_idx].1.spreads.is_empty() {
                        state[target_idx] = FragmentVisitState::Visited;
                    } else {
                        spread_path.push(Some(spread));
                        *spread_path_len += 1;
                        state[target_idx] = FragmentVisitState::Visiting(*spread_path_len);
                        stack.push((target_idx, 0));
                    }
                }
            }
        } else {
            state[frag_idx] = FragmentVisitState::Visited;
            stack.pop();
            if !stack.is_empty() {
                spread_path.pop();
                *spread_path_len -= 1;
            }
        }
    }
}

/// 5.5.1.4 Fragments Must Be Used (`NoUnusedFragments`)
fn no_unused_fragments(ctx: &mut ValidationContext<'_>) {
    let mut unused = Vec::new();
    for def in &ctx.document.definitions {
        if let ast::Definition::Fragment(frag) = def {
            let fname = frag.name.as_str();
            let is_used = ctx
                .fragments
                .get_full(fname)
                .is_some_and(|(idx, _)| ctx.used_fragments.get(idx));
            if !is_used {
                unused.push((format!("Fragment \"{fname}\" is never used."), frag.span));
            }
        }
    }
    for (msg, span) in unused {
        ctx.report(msg, span);
    }
}
