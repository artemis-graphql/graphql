//! Document structure, operation, and fragment graph validation rules
//! (GraphQL spec Sections 5.2, 5.5).

use std::collections::HashSet;

use artemis_parser as ast;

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

/// 5.2.3.1 Single Root Field for Subscriptions
fn single_field_subscription(ctx: &mut ValidationContext<'_>) {
    let mut errors = Vec::new();
    for &op in ctx.operations.as_slice() {
        if op.operation_type != ast::OperationType::Subscription {
            continue;
        }
        let Some(sub_root) = ctx.schema.subscription_type() else {
            continue;
        };
        let mut response_names: Vec<(&str, &ast::Field)> = Vec::new();
        let mut seen_names: HashSet<&str> = HashSet::new();
        let mut visited_frags: HashSet<&str> = HashSet::new();
        collect_subscription_root_fields(
            ctx,
            sub_root.name.as_str(),
            &op.selection_set,
            &mut visited_frags,
            &mut seen_names,
            &mut response_names,
        );

        let op_label = op.name.as_ref().map_or_else(
            || "Anonymous Subscription".to_owned(),
            |n| format!("Subscription \"{}\"", n.as_str()),
        );

        if response_names.len() > 1 {
            errors.push((
                format!("{op_label} must select only one top level field."),
                response_names[1].1.span,
            ));
        }
        for (_, field) in &response_names {
            if field.name.as_str().starts_with("__") {
                errors.push((
                    format!("{op_label} must not select an introspection top level field."),
                    field.span,
                ));
            }
        }
    }
    for (msg, span) in errors {
        ctx.report(msg, span);
    }
}

fn collect_subscription_root_fields<'a>(
    ctx: &ValidationContext<'a>,
    root_type: &str,
    selection_set: &'a ast::SelectionSet,
    visited_frags: &mut HashSet<&'a str>,
    seen_names: &mut HashSet<&'a str>,
    out: &mut Vec<(&'a str, &'a ast::Field)>,
) {
    for sel in &selection_set.selections {
        match sel {
            ast::Selection::Field(field) => {
                let response_name = field
                    .alias
                    .as_ref()
                    .map_or_else(|| field.name.as_str(), ast::Name::as_str);
                if seen_names.insert(response_name) {
                    out.push((response_name, field));
                }
            }
            ast::Selection::InlineFragment(inline) => {
                let applies = inline
                    .type_condition
                    .as_ref()
                    .is_none_or(|tc| ctx.schema.do_types_overlap(root_type, tc.as_str()));
                if applies {
                    collect_subscription_root_fields(
                        ctx,
                        root_type,
                        &inline.selection_set,
                        visited_frags,
                        seen_names,
                        out,
                    );
                }
            }
            ast::Selection::FragmentSpread(spread) => {
                let fname = spread.fragment_name.as_str();
                if visited_frags.insert(fname)
                    && let Some(entry) = ctx.fragments.get(fname)
                    && ctx
                        .schema
                        .do_types_overlap(root_type, entry.def.type_condition.as_str())
                {
                    collect_subscription_root_fields(
                        ctx,
                        root_type,
                        &entry.def.selection_set,
                        visited_frags,
                        seen_names,
                        out,
                    );
                }
            }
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
    let mut state = vec![FragmentVisitState::Unvisited; frag_count];
    let mut spread_path: Vec<&ast::FragmentSpread> = Vec::new();
    let mut errors = Vec::new();

    let frags_slice = ctx.fragments.as_slice();
    for idx in 0..frag_count {
        if matches!(state[idx], FragmentVisitState::Unvisited) {
            detect_fragment_cycle(idx, frags_slice, &mut state, &mut spread_path, &mut errors);
        }
    }

    for (msg, span) in errors {
        ctx.report(msg, span);
    }
}

fn detect_fragment_cycle<'a>(
    frag_idx: usize,
    fragments: &[(&'a str, crate::validation::FragmentEntry<'a>)],
    state: &mut [FragmentVisitState],
    spread_path: &mut Vec<&'a ast::FragmentSpread>,
    errors: &mut Vec<(String, ast::Span)>,
) {
    let spreads = &fragments[frag_idx].1.spreads;
    if spreads.is_empty() {
        state[frag_idx] = FragmentVisitState::Visited;
        return;
    }

    state[frag_idx] = FragmentVisitState::Visiting(spread_path.len());

    for &(target_idx, spread) in spreads {
        match state[target_idx] {
            FragmentVisitState::Visiting(cycle_index) => {
                let target_name = fragments[target_idx].0;
                let cycle_path = &spread_path[cycle_index..];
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
                spread_path.push(spread);
                detect_fragment_cycle(target_idx, fragments, state, spread_path, errors);
                spread_path.pop();
            }
        }
    }

    state[frag_idx] = FragmentVisitState::Visited;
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
                .is_some_and(|(idx, _)| ctx.used_fragments[idx]);
            if !is_used {
                unused.push((format!("Fragment \"{fname}\" is never used."), frag.span));
            }
        }
    }
    for (msg, span) in unused {
        ctx.report(msg, span);
    }
}
