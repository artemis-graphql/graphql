//! Variable validation rules (GraphQL spec Section 5.8):
//! - 5.8.1 Variable Uniqueness (`UniqueVariableNames`)
//! - 5.8.2 Variables Are Input Types (`VariablesAreInputTypes`)
//! - 5.8.3 All Variable Uses Defined (`NoUndefinedVariables`)
//! - 5.8.4 All Variables Used (`NoUnusedVariables`)
//! - 5.8.5 All Variable Usages are Allowed (`VariablesInAllowedPosition`)

use std::collections::{HashMap, HashSet};

use artemis_parser as ast;

use crate::types::{Schema, TypeDef, TypeRef};
use crate::validation::ValidationContext;

#[derive(Clone, Copy)]
struct VarUsage<'a> {
    name: &'a str,
    span: ast::Span,
    expected_type: Option<&'a TypeRef>,
    has_location_default: bool,
    is_one_of_field: bool,
}

fn ast_named_type(ty: &ast::Type) -> &str {
    match ty {
        ast::Type::Named(n) => n.as_str(),
        ast::Type::List { inner, .. } | ast::Type::NonNull { inner, .. } => ast_named_type(inner),
    }
}

pub(crate) fn check(ctx: &mut ValidationContext<'_>) {
    unique_variable_names(ctx);
    variables_are_input_types(ctx);
    variable_usages(ctx);
}

/// 5.8.1 `UniqueVariableNames`
fn unique_variable_names(ctx: &mut ValidationContext<'_>) {
    let mut errors = Vec::new();
    for op in &ctx.operations {
        if op.variable_definitions.len() <= 1 {
            continue;
        }
        let mut seen: HashSet<&str> = HashSet::with_capacity(op.variable_definitions.len());
        for vd in &op.variable_definitions {
            if !seen.insert(vd.variable.as_str()) {
                errors.push((
                    format!(
                        "There can be only one variable named \"${}\".",
                        vd.variable.as_str()
                    ),
                    vd.variable.span,
                ));
            }
        }
    }
    for (msg, span) in errors {
        ctx.report(msg, span);
    }
}

/// 5.8.2 `VariablesAreInputTypes`
fn variables_are_input_types(ctx: &mut ValidationContext<'_>) {
    let mut errors = Vec::new();
    for op in &ctx.operations {
        for vd in &op.variable_definitions {
            if let Some(named_def) = ctx.schema.get_type(ast_named_type(&vd.ty))
                && !named_def.is_input_type()
            {
                let ty = TypeRef::from_ast(&vd.ty);
                errors.push((
                    format!(
                        "Variable \"${}\" cannot be non-input type \"{ty}\".",
                        vd.variable.as_str()
                    ),
                    vd.ty.span(),
                ));
            }
        }
    }
    for (msg, span) in errors {
        ctx.report(msg, span);
    }
}

/// 5.8.3 `NoUndefinedVariables` + 5.8.4 `NoUnusedVariables` + 5.8.5 `VariablesInAllowedPosition`
#[allow(clippy::too_many_lines)]
fn variable_usages(ctx: &mut ValidationContext<'_>) {
    // Pre-collect variable usages inside each fragment definition.
    let mut frag_usages: HashMap<&str, Vec<VarUsage<'_>>> = HashMap::new();
    if !ctx.fragments.is_empty() {
        for (&fname, &frag) in &ctx.fragments {
            let mut usages = Vec::new();
            let parent = ctx
                .schema
                .get_type(frag.type_condition.as_str())
                .filter(|t| t.is_composite_type())
                .map(TypeDef::name);
            collect_directive_var_usages(ctx.schema, &frag.directives, &mut usages);
            collect_ss_var_usages(ctx.schema, parent, &frag.selection_set, &mut usages);
            if !usages.is_empty() {
                frag_usages.insert(fname, usages);
            }
        }
    }

    let mut errors = Vec::new();

    for op in &ctx.operations {
        let mut all_usages = Vec::new();
        collect_directive_var_usages(ctx.schema, &op.directives, &mut all_usages);
        let parent = ctx
            .schema
            .root_type(op.operation_type)
            .map(|o| o.name.as_str());
        collect_ss_var_usages(ctx.schema, parent, &op.selection_set, &mut all_usages);

        if !frag_usages.is_empty() {
            for frag in ctx.collect_referenced_fragments(&op.selection_set) {
                if let Some(fu) = frag_usages.get(frag.name.as_str()) {
                    all_usages.extend_from_slice(fu);
                }
            }
        }

        if op.variable_definitions.is_empty() && all_usages.is_empty() {
            continue;
        }

        let mut var_defs: HashMap<&str, &ast::VariableDefinition> =
            HashMap::with_capacity(op.variable_definitions.len());
        for vd in &op.variable_definitions {
            var_defs.entry(vd.variable.as_str()).or_insert(vd);
        }

        let mut used_names: HashSet<&str> = HashSet::with_capacity(all_usages.len());
        for usage in &all_usages {
            used_names.insert(usage.name);
            let Some(&var_def) = var_defs.get(usage.name) else {
                let op_suffix = op
                    .name
                    .as_ref()
                    .map_or_else(String::new, |n| format!(" by operation \"{}\"", n.as_str()));
                errors.push((
                    format!("Variable \"${}\" is not defined{op_suffix}.", usage.name),
                    usage.span,
                ));
                continue;
            };

            // 5.8.5 VariablesInAllowedPosition
            if let Some(location_ty) = usage.expected_type {
                let var_ty = TypeRef::from_ast(&var_def.ty);
                if ctx.schema.is_input_type(&var_ty) {
                    if usage.is_one_of_field && !var_ty.is_non_null() {
                        errors.push((
                            format!(
                                "Variable \"${}\" is of type \"{var_ty}\" but must be non-nullable to be used for OneOf Input Object field.",
                                usage.name
                            ),
                            usage.span,
                        ));
                    } else if !is_variable_usage_allowed(
                        ctx.schema,
                        &var_ty,
                        var_def.default_value.as_ref(),
                        location_ty,
                        usage.has_location_default,
                    ) {
                        errors.push((
                            format!(
                                "Variable \"${}\" of type \"{var_ty}\" used in position expecting type \"{location_ty}\".",
                                usage.name
                            ),
                            usage.span,
                        ));
                    }
                }
            }
        }

        // 5.8.4 NoUnusedVariables
        for vd in &op.variable_definitions {
            if !used_names.contains(vd.variable.as_str()) {
                let op_suffix = op
                    .name
                    .as_ref()
                    .map_or_else(String::new, |n| format!(" in operation \"{}\"", n.as_str()));
                errors.push((
                    format!(
                        "Variable \"${}\" is never used{op_suffix}.",
                        vd.variable.as_str()
                    ),
                    vd.span,
                ));
            }
        }
    }

    for (msg, span) in errors {
        ctx.report(msg, span);
    }
}

/// GraphQL spec Section 5.8.5 `IsVariableUsageAllowed`.
fn is_variable_usage_allowed(
    schema: &Schema,
    var_type: &TypeRef,
    var_default: Option<&ast::Value>,
    location_type: &TypeRef,
    has_location_default: bool,
) -> bool {
    if location_type.is_non_null() && !var_type.is_non_null() {
        let has_non_null_var_default =
            var_default.is_some_and(|v| !matches!(v.kind, ast::ValueKind::Null));
        if !has_non_null_var_default && !has_location_default {
            return false;
        }
        let nullable_location = location_type.nullable_type();
        return schema.is_subtype(var_type, nullable_location);
    }
    schema.is_subtype(var_type, location_type)
}

fn collect_ss_var_usages<'a>(
    schema: &'a Schema,
    parent_type: Option<&str>,
    ss: &'a ast::SelectionSet,
    out: &mut Vec<VarUsage<'a>>,
) {
    for sel in &ss.selections {
        match sel {
            ast::Selection::Field(field) => {
                collect_directive_var_usages(schema, &field.directives, out);
                let has_possible_var_arg = field.arguments.iter().any(|a| {
                    matches!(
                        a.value.kind,
                        ast::ValueKind::Variable(_)
                            | ast::ValueKind::List(_)
                            | ast::ValueKind::Object(_)
                    )
                });
                if !has_possible_var_arg && field.selection_set.is_none() {
                    continue;
                }
                let fdef =
                    parent_type.and_then(|p| schema.get_field_def_borrowed(p, field.name.as_str()));

                if has_possible_var_arg {
                    for arg in &field.arguments {
                        if !matches!(
                            arg.value.kind,
                            ast::ValueKind::Variable(_)
                                | ast::ValueKind::List(_)
                                | ast::ValueKind::Object(_)
                        ) {
                            continue;
                        }
                        let arg_def = fdef.and_then(|fd| fd.arguments.get(arg.name.as_str()));
                        let expected_ty = arg_def.map(|d| &d.ty);
                        let has_default = arg_def.is_some_and(|d| {
                            d.default_value.is_some() || d.default_value_ast.is_some()
                        });
                        collect_value_var_usages(
                            schema,
                            &arg.value,
                            expected_ty,
                            has_default,
                            false,
                            out,
                        );
                    }
                }

                if let Some(sub) = &field.selection_set {
                    let child_parent = fdef
                        .and_then(|fd| schema.get_type(fd.ty.named_type()))
                        .filter(|t| t.is_composite_type())
                        .map(TypeDef::name);
                    collect_ss_var_usages(schema, child_parent, sub, out);
                }
            }
            ast::Selection::InlineFragment(inline) => {
                collect_directive_var_usages(schema, &inline.directives, out);
                let next_parent = match &inline.type_condition {
                    Some(tc) => schema
                        .get_type(tc.as_str())
                        .filter(|t| t.is_composite_type())
                        .map(TypeDef::name),
                    None => parent_type,
                };
                collect_ss_var_usages(schema, next_parent, &inline.selection_set, out);
            }
            ast::Selection::FragmentSpread(spread) => {
                collect_directive_var_usages(schema, &spread.directives, out);
            }
        }
    }
}

fn collect_directive_var_usages<'a>(
    schema: &'a Schema,
    directives: &'a [ast::Directive],
    out: &mut Vec<VarUsage<'a>>,
) {
    if directives.is_empty() {
        return;
    }
    for dir in directives {
        if dir.arguments.is_empty() {
            continue;
        }
        let ddef = schema.get_directive(dir.name.as_str());
        for arg in &dir.arguments {
            if !matches!(
                arg.value.kind,
                ast::ValueKind::Variable(_) | ast::ValueKind::List(_) | ast::ValueKind::Object(_)
            ) {
                continue;
            }
            let arg_def = ddef.and_then(|dd| dd.arguments.get(arg.name.as_str()));
            let expected_ty = arg_def.map(|d| &d.ty);
            let has_default =
                arg_def.is_some_and(|d| d.default_value.is_some() || d.default_value_ast.is_some());
            collect_value_var_usages(schema, &arg.value, expected_ty, has_default, false, out);
        }
    }
}

fn collect_value_var_usages<'a>(
    schema: &'a Schema,
    value: &'a ast::Value,
    expected_ty: Option<&'a TypeRef>,
    has_location_default: bool,
    is_one_of_field: bool,
    out: &mut Vec<VarUsage<'a>>,
) {
    match &value.kind {
        ast::ValueKind::Variable(name) => {
            out.push(VarUsage {
                name: name.as_str(),
                span: value.span,
                expected_type: expected_ty,
                has_location_default,
                is_one_of_field,
            });
        }
        ast::ValueKind::List(items) => {
            let item_ty = expected_ty.and_then(|ty| match ty.nullable_type() {
                TypeRef::List(inner) => Some(inner.as_ref()),
                _ => None,
            });
            for item in items {
                collect_value_var_usages(schema, item, item_ty, false, false, out);
            }
        }
        ast::ValueKind::Object(fields) => {
            let input_obj = expected_ty.and_then(|ty| match ty.nullable_type() {
                TypeRef::Named(name) => schema.get_type(name).and_then(TypeDef::as_input_object),
                _ => None,
            });
            let is_one_of = input_obj.is_some_and(|io| io.is_one_of);
            for f in fields {
                let fdef = input_obj.and_then(|io| io.fields.get(f.name.as_str()));
                let fty = fdef.map(|d| &d.ty);
                let f_default = fdef
                    .is_some_and(|d| d.default_value.is_some() || d.default_value_ast.is_some());
                collect_value_var_usages(schema, &f.value, fty, f_default, is_one_of, out);
            }
        }
        _ => {}
    }
}
