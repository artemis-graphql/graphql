//! Document structure, operation, type-name, and fragment validation rules
//! (GraphQL spec Sections 5.1, 5.2, 5.5).

use std::collections::{HashMap, HashSet};

use artemis_parser as ast;

use crate::types::{Schema, TypeDef};
use crate::validation::ValidationContext;

pub(crate) fn check(ctx: &mut ValidationContext<'_>) {
    executable_definitions(ctx);
    unique_operation_names(ctx);
    lone_anonymous_operation(ctx);
    single_field_subscription(ctx);
    unique_fragment_names(ctx);
    known_type_names(ctx);
    fragments_on_composite_types(ctx);
    known_fragment_names(ctx);
    no_fragment_cycles(ctx);
    no_unused_fragments(ctx);
    possible_fragment_spreads(ctx);
}

/// 5.1.1 Executable Definitions
fn executable_definitions(ctx: &mut ValidationContext<'_>) {
    let errors: Vec<ast::Span> = ctx
        .document
        .definitions
        .iter()
        .filter(|def| !def.is_executable())
        .map(ast::Definition::span)
        .collect();
    for span in errors {
        ctx.report("The document contains a non-executable definition.", span);
    }
}

/// 5.2.1.1 Operation Name Uniqueness
fn unique_operation_names(ctx: &mut ValidationContext<'_>) {
    if ctx.operations.len() <= 1 {
        return;
    }
    let mut seen: HashSet<&str> = HashSet::with_capacity(ctx.operations.len());
    let mut errors = Vec::new();
    for op in &ctx.operations {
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
    for op in &ctx.operations {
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
                    && let Some(&frag) = ctx.fragments.get(fname)
                    && ctx
                        .schema
                        .do_types_overlap(root_type, frag.type_condition.as_str())
                {
                    collect_subscription_root_fields(
                        ctx,
                        root_type,
                        &frag.selection_set,
                        visited_frags,
                        seen_names,
                        out,
                    );
                }
            }
        }
    }
}

/// 5.5.1.1 Fragment Name Uniqueness
fn unique_fragment_names(ctx: &mut ValidationContext<'_>) {
    if ctx.fragments.is_empty() {
        return;
    }
    let mut seen: HashSet<&str> = HashSet::with_capacity(ctx.fragments.len());
    let mut errors = Vec::new();
    for def in &ctx.document.definitions {
        if let ast::Definition::Fragment(frag) = def
            && !seen.insert(frag.name.as_str())
        {
            errors.push((
                format!(
                    "There can be only one fragment named \"{}\".",
                    frag.name.as_str()
                ),
                frag.name.span,
            ));
        }
    }
    for (msg, span) in errors {
        ctx.report(msg, span);
    }
}

/// 5.5.1.2 Fragment Spread Type Existence & Variable Type Existence (`KnownTypeNames`)
fn known_type_names(ctx: &mut ValidationContext<'_>) {
    let mut errors = Vec::new();
    for def in &ctx.document.definitions {
        match def {
            ast::Definition::Operation(op) => {
                for vd in &op.variable_definitions {
                    check_named_type(ctx.schema, &vd.ty, &mut errors);
                }
                check_selection_set_type_names(ctx.schema, &op.selection_set, &mut errors);
            }
            ast::Definition::Fragment(frag) => {
                let tc = &frag.type_condition;
                if ctx.schema.get_type(tc.as_str()).is_none() {
                    errors.push((format!("Unknown type \"{}\".", tc.as_str()), tc.span));
                }
                check_selection_set_type_names(ctx.schema, &frag.selection_set, &mut errors);
            }
            _ => {}
        }
    }
    for (msg, span) in errors {
        ctx.report(msg, span);
    }
}

fn check_named_type(schema: &Schema, ty: &ast::Type, errors: &mut Vec<(String, ast::Span)>) {
    match ty {
        ast::Type::Named(name) => {
            if schema.get_type(name.as_str()).is_none() {
                errors.push((format!("Unknown type \"{}\".", name.as_str()), name.span));
            }
        }
        ast::Type::List { inner, .. } | ast::Type::NonNull { inner, .. } => {
            check_named_type(schema, inner, errors);
        }
    }
}

fn check_selection_set_type_names(
    schema: &Schema,
    ss: &ast::SelectionSet,
    errors: &mut Vec<(String, ast::Span)>,
) {
    for sel in &ss.selections {
        match sel {
            ast::Selection::Field(f) => {
                if let Some(sub) = &f.selection_set {
                    check_selection_set_type_names(schema, sub, errors);
                }
            }
            ast::Selection::InlineFragment(inline) => {
                if let Some(tc) = &inline.type_condition
                    && schema.get_type(tc.as_str()).is_none()
                {
                    errors.push((format!("Unknown type \"{}\".", tc.as_str()), tc.span));
                }
                check_selection_set_type_names(schema, &inline.selection_set, errors);
            }
            ast::Selection::FragmentSpread(_) => {}
        }
    }
}

/// 5.5.1.3 Fragments on Composite Types
fn fragments_on_composite_types(ctx: &mut ValidationContext<'_>) {
    let mut errors = Vec::new();
    for def in &ctx.document.definitions {
        match def {
            ast::Definition::Operation(op) => {
                check_inline_fragments_composite(ctx.schema, &op.selection_set, &mut errors);
            }
            ast::Definition::Fragment(frag) => {
                let tc = &frag.type_condition;
                if let Some(ty) = ctx.schema.get_type(tc.as_str())
                    && !ty.is_composite_type()
                {
                    errors.push((
                        format!(
                            "Fragment \"{}\" cannot condition on non composite type \"{}\".",
                            frag.name.as_str(),
                            tc.as_str()
                        ),
                        tc.span,
                    ));
                }
                check_inline_fragments_composite(ctx.schema, &frag.selection_set, &mut errors);
            }
            _ => {}
        }
    }
    for (msg, span) in errors {
        ctx.report(msg, span);
    }
}

fn check_inline_fragments_composite(
    schema: &Schema,
    ss: &ast::SelectionSet,
    errors: &mut Vec<(String, ast::Span)>,
) {
    for sel in &ss.selections {
        match sel {
            ast::Selection::Field(f) => {
                if let Some(sub) = &f.selection_set {
                    check_inline_fragments_composite(schema, sub, errors);
                }
            }
            ast::Selection::InlineFragment(inline) => {
                if let Some(tc) = &inline.type_condition
                    && let Some(ty) = schema.get_type(tc.as_str())
                    && !ty.is_composite_type()
                {
                    errors.push((
                        format!(
                            "Fragment cannot condition on non composite type \"{}\".",
                            tc.as_str()
                        ),
                        tc.span,
                    ));
                }
                check_inline_fragments_composite(schema, &inline.selection_set, errors);
            }
            ast::Selection::FragmentSpread(_) => {}
        }
    }
}

/// 5.5.2.1 Fragment Spread Target Defined (`KnownFragmentNames`)
fn known_fragment_names(ctx: &mut ValidationContext<'_>) {
    let mut errors = Vec::new();
    for def in &ctx.document.definitions {
        match def {
            ast::Definition::Operation(op) => {
                check_known_spreads(&ctx.fragments, &op.selection_set, &mut errors);
            }
            ast::Definition::Fragment(frag) => {
                check_known_spreads(&ctx.fragments, &frag.selection_set, &mut errors);
            }
            _ => {}
        }
    }
    for (msg, span) in errors {
        ctx.report(msg, span);
    }
}

fn check_known_spreads(
    fragments: &HashMap<&str, &ast::FragmentDefinition>,
    ss: &ast::SelectionSet,
    errors: &mut Vec<(String, ast::Span)>,
) {
    for sel in &ss.selections {
        match sel {
            ast::Selection::Field(f) => {
                if let Some(sub) = &f.selection_set {
                    check_known_spreads(fragments, sub, errors);
                }
            }
            ast::Selection::InlineFragment(inline) => {
                check_known_spreads(fragments, &inline.selection_set, errors);
            }
            ast::Selection::FragmentSpread(spread) => {
                let name = spread.fragment_name.as_str();
                if !fragments.contains_key(name) {
                    errors.push((
                        format!("Unknown fragment \"{name}\"."),
                        spread.fragment_name.span,
                    ));
                }
            }
        }
    }
}

/// Explicit 3-state DFS visit state (`Unvisited` [absent] -> `Visiting(idx)` -> `Visited`).
#[derive(Clone, Copy)]
enum FragmentVisitState {
    Visiting(usize),
    Visited,
}

/// 5.5.2.2 Fragment Spreads Must Not Form Cycles (`NoFragmentCycles`)
fn no_fragment_cycles(ctx: &mut ValidationContext<'_>) {
    if ctx.fragments.is_empty() {
        return;
    }
    let mut state: HashMap<&str, FragmentVisitState> = HashMap::with_capacity(ctx.fragments.len());
    let mut spread_path: Vec<&ast::FragmentSpread> = Vec::new();
    let mut errors = Vec::new();

    for def in &ctx.document.definitions {
        if let ast::Definition::Fragment(frag) = def
            && !state.contains_key(frag.name.as_str())
        {
            detect_fragment_cycle(
                frag,
                &ctx.fragments,
                &mut state,
                &mut spread_path,
                &mut errors,
            );
        }
    }

    for (msg, span) in errors {
        ctx.report(msg, span);
    }
}

fn collect_direct_spreads<'a>(ss: &'a ast::SelectionSet, out: &mut Vec<&'a ast::FragmentSpread>) {
    for sel in &ss.selections {
        match sel {
            ast::Selection::Field(f) => {
                if let Some(sub) = &f.selection_set {
                    collect_direct_spreads(sub, out);
                }
            }
            ast::Selection::InlineFragment(inline) => {
                collect_direct_spreads(&inline.selection_set, out);
            }
            ast::Selection::FragmentSpread(spread) => out.push(spread),
        }
    }
}

fn detect_fragment_cycle<'a>(
    frag: &'a ast::FragmentDefinition,
    fragments: &HashMap<&'a str, &'a ast::FragmentDefinition>,
    state: &mut HashMap<&'a str, FragmentVisitState>,
    spread_path: &mut Vec<&'a ast::FragmentSpread>,
    errors: &mut Vec<(String, ast::Span)>,
) {
    let fname = frag.name.as_str();

    let mut spreads = Vec::new();
    collect_direct_spreads(&frag.selection_set, &mut spreads);
    if spreads.is_empty() {
        state.insert(fname, FragmentVisitState::Visited);
        return;
    }

    state.insert(fname, FragmentVisitState::Visiting(spread_path.len()));

    for spread in spreads {
        let target_name = spread.fragment_name.as_str();
        match state.get(target_name).copied() {
            Some(FragmentVisitState::Visiting(cycle_index)) => {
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
            Some(FragmentVisitState::Visited) => {}
            None => {
                if let Some(&target_frag) = fragments.get(target_name) {
                    spread_path.push(spread);
                    detect_fragment_cycle(target_frag, fragments, state, spread_path, errors);
                    spread_path.pop();
                }
            }
        }
    }

    state.insert(fname, FragmentVisitState::Visited);
}

/// 5.5.1.4 Fragments Must Be Used (`NoUnusedFragments`)
fn no_unused_fragments(ctx: &mut ValidationContext<'_>) {
    if ctx.fragments.is_empty() {
        return;
    }
    let mut used: HashSet<&str> = HashSet::with_capacity(ctx.fragments.len());
    for op in &ctx.operations {
        for frag in ctx.collect_referenced_fragments(&op.selection_set) {
            used.insert(frag.name.as_str());
        }
    }

    let mut unused = Vec::new();
    for def in &ctx.document.definitions {
        if let ast::Definition::Fragment(frag) = def
            && !used.contains(frag.name.as_str())
        {
            unused.push((
                format!("Fragment \"{}\" is never used.", frag.name.as_str()),
                frag.span,
            ));
        }
    }
    for (msg, span) in unused {
        ctx.report(msg, span);
    }
}

/// 5.5.2.3 Fragment Spread Is Possible (`PossibleFragmentSpreads`)
fn possible_fragment_spreads(ctx: &mut ValidationContext<'_>) {
    let mut errors = Vec::new();
    for def in &ctx.document.definitions {
        match def {
            ast::Definition::Operation(op) => {
                if let Some(root) = ctx.schema.root_type(op.operation_type) {
                    check_possible_spreads_ss(
                        ctx.schema,
                        &ctx.fragments,
                        root.name.as_str(),
                        &op.selection_set,
                        &mut errors,
                    );
                }
            }
            ast::Definition::Fragment(frag) => {
                let tc = frag.type_condition.as_str();
                if ctx
                    .schema
                    .get_type(tc)
                    .is_some_and(TypeDef::is_composite_type)
                {
                    check_possible_spreads_ss(
                        ctx.schema,
                        &ctx.fragments,
                        tc,
                        &frag.selection_set,
                        &mut errors,
                    );
                }
            }
            _ => {}
        }
    }
    for (msg, span) in errors {
        ctx.report(msg, span);
    }
}

fn check_possible_spreads_ss(
    schema: &Schema,
    fragments: &HashMap<&str, &ast::FragmentDefinition>,
    parent_type: &str,
    ss: &ast::SelectionSet,
    errors: &mut Vec<(String, ast::Span)>,
) {
    for sel in &ss.selections {
        match sel {
            ast::Selection::Field(f) => {
                if let Some(sub) = &f.selection_set
                    && let Some(fdef) = schema.get_field_def_borrowed(parent_type, f.name.as_str())
                {
                    let field_named = fdef.ty.named_type();
                    if schema
                        .get_type(field_named)
                        .is_some_and(TypeDef::is_composite_type)
                    {
                        check_possible_spreads_ss(schema, fragments, field_named, sub, errors);
                    }
                }
            }
            ast::Selection::InlineFragment(inline) => {
                let next_parent = if let Some(tc) = &inline.type_condition {
                    let tc_name = tc.as_str();
                    if schema
                        .get_type(tc_name)
                        .is_some_and(TypeDef::is_composite_type)
                    {
                        if !schema.do_types_overlap(parent_type, tc_name) {
                            errors.push((
                                format!(
                                    "Fragment cannot be spread here as objects of type \"{parent_type}\" can never be of type \"{tc_name}\"."
                                ),
                                inline.span,
                            ));
                        }
                        tc_name
                    } else {
                        parent_type
                    }
                } else {
                    parent_type
                };
                check_possible_spreads_ss(
                    schema,
                    fragments,
                    next_parent,
                    &inline.selection_set,
                    errors,
                );
            }
            ast::Selection::FragmentSpread(spread) => {
                if let Some(&frag) = fragments.get(spread.fragment_name.as_str()) {
                    let frag_type = frag.type_condition.as_str();
                    if schema
                        .get_type(frag_type)
                        .is_some_and(TypeDef::is_composite_type)
                        && !schema.do_types_overlap(parent_type, frag_type)
                    {
                        errors.push((
                            format!(
                                "Fragment \"{}\" cannot be spread here as objects of type \"{parent_type}\" can never be of type \"{frag_type}\".",
                                frag.name.as_str()
                            ),
                            spread.span,
                        ));
                    }
                }
            }
        }
    }
}
