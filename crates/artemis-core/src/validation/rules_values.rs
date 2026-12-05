//! Argument, input value literal, and directive validation rules
//! (GraphQL spec Sections 5.4, 5.6, 5.7).

use std::collections::HashSet;

use artemis_parser as ast;

use crate::coerce::{ast_contains_variable, coerce_scalar_literal};
use crate::map::OrderedMap;
use crate::types::{InputValueDef, Schema, TypeDef, TypeRef, is_builtin_scalar};
use crate::validation::ValidationContext;

pub(crate) fn check(ctx: &mut ValidationContext<'_>) {
    let mut errors = Vec::new();
    for def in &ctx.document.definitions {
        match def {
            ast::Definition::Operation(op) => {
                let op_loc = match op.operation_type {
                    ast::OperationType::Query => ast::DirectiveLocationKind::Query,
                    ast::OperationType::Mutation => ast::DirectiveLocationKind::Mutation,
                    ast::OperationType::Subscription => ast::DirectiveLocationKind::Subscription,
                };
                check_directives(ctx.schema, &op.directives, op_loc, &mut errors);

                for vd in &op.variable_definitions {
                    check_directives(
                        ctx.schema,
                        &vd.directives,
                        ast::DirectiveLocationKind::VariableDefinition,
                        &mut errors,
                    );
                    if let Some(default_val) = &vd.default_value {
                        check_unique_input_field_names(default_val, &mut errors);
                        let var_ty = TypeRef::from_ast(&vd.ty);
                        if ctx.schema.is_input_type(&var_ty) {
                            check_value_of_correct_type(
                                ctx.schema,
                                default_val,
                                &var_ty,
                                &mut errors,
                            );
                        }
                    }
                }

                let parent = ctx
                    .schema
                    .root_type(op.operation_type)
                    .map(|o| o.name.as_str());
                walk_selection_set(ctx.schema, parent, &op.selection_set, &mut errors);
            }
            ast::Definition::Fragment(frag) => {
                check_directives(
                    ctx.schema,
                    &frag.directives,
                    ast::DirectiveLocationKind::FragmentDefinition,
                    &mut errors,
                );
                let parent = ctx
                    .schema
                    .get_type(frag.type_condition.as_str())
                    .filter(|t| t.is_composite_type())
                    .map(TypeDef::name);
                walk_selection_set(ctx.schema, parent, &frag.selection_set, &mut errors);
            }
            _ => {}
        }
    }
    for (msg, span) in errors {
        ctx.report(msg, span);
    }
}

fn walk_selection_set(
    schema: &Schema,
    parent_type: Option<&str>,
    ss: &ast::SelectionSet,
    errors: &mut Vec<(String, ast::Span)>,
) {
    for sel in &ss.selections {
        match sel {
            ast::Selection::Field(field) => {
                check_directives(
                    schema,
                    &field.directives,
                    ast::DirectiveLocationKind::Field,
                    errors,
                );
                check_unique_argument_names(&field.arguments, errors);
                for arg in &field.arguments {
                    check_unique_input_field_names(&arg.value, errors);
                }

                let mut child_parent: Option<&str> = None;
                if let Some(parent_name) = parent_type
                    && let Some(fdef) =
                        schema.get_field_def_borrowed(parent_name, field.name.as_str())
                {
                    if !field.arguments.is_empty() || !fdef.arguments.is_empty() {
                        check_arguments_against_defs(
                            schema,
                            ArgOwner::Field(parent_name, field.name.as_str()),
                            &fdef.arguments,
                            &field.arguments,
                            field.span,
                            errors,
                        );
                    }
                    if let Some(t) = schema.get_type(fdef.ty.named_type())
                        && t.is_composite_type()
                    {
                        child_parent = Some(t.name());
                    }
                }

                if let Some(sub) = &field.selection_set {
                    walk_selection_set(schema, child_parent, sub, errors);
                }
            }
            ast::Selection::InlineFragment(inline) => {
                check_directives(
                    schema,
                    &inline.directives,
                    ast::DirectiveLocationKind::InlineFragment,
                    errors,
                );
                let next_parent = match &inline.type_condition {
                    Some(tc) => schema
                        .get_type(tc.as_str())
                        .filter(|t| t.is_composite_type())
                        .map(TypeDef::name),
                    None => parent_type,
                };
                walk_selection_set(schema, next_parent, &inline.selection_set, errors);
            }
            ast::Selection::FragmentSpread(spread) => {
                check_directives(
                    schema,
                    &spread.directives,
                    ast::DirectiveLocationKind::FragmentSpread,
                    errors,
                );
            }
        }
    }
}

/// 5.7.1 `KnownDirectives` + 5.7.2 `DirectivesAreInValidLocations` + 5.7.3 `UniqueDirectivesPerLocation`
fn check_directives(
    schema: &Schema,
    directives: &[ast::Directive],
    location: ast::DirectiveLocationKind,
    errors: &mut Vec<(String, ast::Span)>,
) {
    if directives.is_empty() {
        return;
    }
    let mut seen_non_repeatable: HashSet<&str> = HashSet::new();
    for dir in directives {
        let name = dir.name.as_str();
        check_unique_argument_names(&dir.arguments, errors);
        for arg in &dir.arguments {
            check_unique_input_field_names(&arg.value, errors);
        }

        let Some(def) = schema.get_directive(name) else {
            errors.push((format!("Unknown directive \"@{name}\"."), dir.span));
            continue;
        };

        if !def.locations.contains(&location) {
            errors.push((
                format!("Directive \"@{name}\" may not be used on {location}."),
                dir.span,
            ));
        }

        if !def.is_repeatable && !seen_non_repeatable.insert(name) {
            errors.push((
                format!("The directive \"@{name}\" can only be used once at this location."),
                dir.span,
            ));
        }

        if !dir.arguments.is_empty() || !def.arguments.is_empty() {
            check_arguments_against_defs(
                schema,
                ArgOwner::Directive(name),
                &def.arguments,
                &dir.arguments,
                dir.span,
                errors,
            );
        }
    }
}

/// 5.4.2 `UniqueArgumentNames`
fn check_unique_argument_names(args: &[ast::Argument], errors: &mut Vec<(String, ast::Span)>) {
    if args.len() <= 1 {
        return;
    }
    let mut seen: HashSet<&str> = HashSet::with_capacity(args.len());
    for arg in args {
        if !seen.insert(arg.name.as_str()) {
            errors.push((
                format!(
                    "There can be only one argument named \"{}\".",
                    arg.name.as_str()
                ),
                arg.name.span,
            ));
        }
    }
}

#[derive(Clone, Copy)]
enum ArgOwner<'a> {
    Field(&'a str, &'a str),
    Directive(&'a str),
}

impl ArgOwner<'_> {
    fn lower_label(self) -> String {
        match self {
            Self::Field(parent, field) => format!("field \"{parent}.{field}\""),
            Self::Directive(name) => format!("directive \"@{name}\""),
        }
    }

    fn upper_label(self) -> String {
        match self {
            Self::Field(parent, field) => format!("Field \"{parent}.{field}\""),
            Self::Directive(name) => format!("Directive \"@{name}\""),
        }
    }
}

/// 5.4.1 `KnownArgumentNames` + 5.4.2.1 `ProvidedRequiredArguments` + 5.6.1 `ValuesOfCorrectType`
fn check_arguments_against_defs(
    schema: &Schema,
    owner: ArgOwner<'_>,
    arg_defs: &OrderedMap<String, InputValueDef>,
    args: &[ast::Argument],
    owner_span: ast::Span,
    errors: &mut Vec<(String, ast::Span)>,
) {
    for arg in args {
        let aname = arg.name.as_str();
        let Some(def) = arg_defs.get(aname) else {
            errors.push((
                format!("Unknown argument \"{aname}\" on {}.", owner.lower_label()),
                arg.span,
            ));
            continue;
        };
        check_value_of_correct_type(schema, &arg.value, &def.ty, errors);
    }

    for (aname, def) in arg_defs {
        if def.ty.is_non_null() && def.default_value.is_none() && def.default_value_ast.is_none() {
            let provided = args.iter().any(|a| a.name.as_str() == aname);
            if !provided {
                errors.push((
                    format!(
                        "{} argument \"{aname}\" of type \"{}\" is required, but it was not provided.",
                        owner.upper_label(),
                        def.ty
                    ),
                    owner_span,
                ));
            }
        }
    }
}

/// 5.6.3 `UniqueInputFieldNames`
fn check_unique_input_field_names(value: &ast::Value, errors: &mut Vec<(String, ast::Span)>) {
    match &value.kind {
        ast::ValueKind::List(items) => {
            for item in items {
                check_unique_input_field_names(item, errors);
            }
        }
        ast::ValueKind::Object(fields) => {
            if fields.len() <= 1 {
                if let Some(f) = fields.first() {
                    check_unique_input_field_names(&f.value, errors);
                }
                return;
            }
            let mut seen: HashSet<&str> = HashSet::with_capacity(fields.len());
            for f in fields {
                if !seen.insert(f.name.as_str()) {
                    errors.push((
                        format!(
                            "There can be only one input field named \"{}\".",
                            f.name.as_str()
                        ),
                        f.name.span,
                    ));
                }
                check_unique_input_field_names(&f.value, errors);
            }
        }
        _ => {}
    }
}

/// 5.6.1 `ValuesOfCorrectType`
#[allow(clippy::too_many_lines)]
fn check_value_of_correct_type(
    schema: &Schema,
    value: &ast::Value,
    expected_ty: &TypeRef,
    errors: &mut Vec<(String, ast::Span)>,
) {
    // Variable type checking is handled by VariablesInAllowedPosition (5.8.5).
    if matches!(value.kind, ast::ValueKind::Variable(_)) {
        return;
    }

    match expected_ty {
        TypeRef::NonNull(inner) => {
            if matches!(value.kind, ast::ValueKind::Null) {
                errors.push((
                    format!("Expected value of type \"{expected_ty}\", found null."),
                    value.span,
                ));
                return;
            }
            check_value_of_correct_type(schema, value, inner, errors);
        }
        TypeRef::List(inner) => {
            if matches!(value.kind, ast::ValueKind::Null) {
                return;
            }
            match &value.kind {
                ast::ValueKind::List(items) => {
                    for item in items {
                        check_value_of_correct_type(schema, item, inner, errors);
                    }
                }
                _ => {
                    // Single non-list value is valid for list input types if it matches the item type.
                    check_value_of_correct_type(schema, value, inner, errors);
                }
            }
        }
        TypeRef::Named(name) => {
            if matches!(value.kind, ast::ValueKind::Null) {
                return;
            }
            let Some(type_def) = schema.get_type(name) else {
                return;
            };
            match type_def {
                TypeDef::Scalar(scalar) => {
                    // Untyped custom scalar literals may embed variables (checked at execution).
                    if scalar.coercer.is_none()
                        && !is_builtin_scalar(&scalar.name)
                        && ast_contains_variable(value)
                    {
                        return;
                    }
                    if let Err(err) = coerce_scalar_literal(scalar, value) {
                        errors.push((err.message, value.span));
                    }
                }
                TypeDef::Enum(enum_ty) => match &value.kind {
                    ast::ValueKind::Enum(ev) => {
                        if !enum_ty.values.contains_key(ev.as_str()) {
                            errors.push((
                                format!(
                                    "Value \"{}\" does not exist in \"{}\" enum.",
                                    ev.as_str(),
                                    enum_ty.name
                                ),
                                value.span,
                            ));
                        }
                    }
                    _ => errors.push((
                        format!("Enum \"{}\" cannot represent non-enum value.", enum_ty.name),
                        value.span,
                    )),
                },
                TypeDef::InputObject(input_obj) => {
                    let ast::ValueKind::Object(fields) = &value.kind else {
                        errors.push((
                            format!(
                                "Expected value of type \"{}\", found non-object value.",
                                input_obj.name
                            ),
                            value.span,
                        ));
                        return;
                    };

                    for f in fields {
                        if let Some(fdef) = input_obj.fields.get(f.name.as_str()) {
                            check_value_of_correct_type(schema, &f.value, &fdef.ty, errors);
                        } else {
                            errors.push((
                                format!(
                                    "Field \"{}\" is not defined by type \"{}\".",
                                    f.name.as_str(),
                                    input_obj.name
                                ),
                                f.span,
                            ));
                        }
                    }

                    for (fname, fdef) in &input_obj.fields {
                        if fdef.ty.is_non_null()
                            && fdef.default_value.is_none()
                            && fdef.default_value_ast.is_none()
                            && !fields.iter().any(|f| f.name.as_str() == fname)
                        {
                            errors.push((
                                format!(
                                    "Field \"{}.{fname}\" of required type \"{}\" was not provided.",
                                    input_obj.name, fdef.ty
                                ),
                                value.span,
                            ));
                        }
                    }

                    if input_obj.is_one_of {
                        if fields.len() != 1 {
                            errors.push((
                                format!(
                                    "OneOf Input Object \"{}\" must specify exactly one key.",
                                    input_obj.name
                                ),
                                value.span,
                            ));
                        } else if let Some(only) = fields.first()
                            && matches!(only.value.kind, ast::ValueKind::Null)
                        {
                            errors.push((
                                format!(
                                    "Field \"{}.{}\" must be non-null.",
                                    input_obj.name,
                                    only.name.as_str()
                                ),
                                only.value.span,
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
    }
}
