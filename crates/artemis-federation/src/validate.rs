//! Federation rules checked against the built schema: `@key`, `@requires`
//! and `@provides` field sets, unknown directives (federation v2), and
//! `@composeDirective`.

use std::fmt;

use artemis_core::{AppliedDirective, FieldDef, Schema, TypeDef, Value, is_introspection_type};

use crate::error::{Diagnostic, DiagnosticCode};
use crate::field_set::{FieldSet, FieldSetUsage};
use crate::link::LINK_SPEC_IDENTITY;
use crate::metadata::SubgraphMetadata;
use crate::spec::{FEDERATION_SPEC_IDENTITY, FederationDirective};

const BUILTIN_DIRECTIVES: [&str; 5] = ["include", "skip", "deprecated", "specifiedBy", "oneOf"];

/// Lazily formatted diagnostic context for `@key`, `@requires`, and `@provides`.
enum FieldSetContext<'a> {
    Type(&'a str),
    Field(&'a str, &'a str),
}

impl fmt::Display for FieldSetContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Type(ty) => write!(f, "On type \"{ty}\""),
            Self::Field(ty, field) => write!(f, "On field \"{ty}.{field}\""),
        }
    }
}

/// Run every schema-level federation check.
pub(crate) fn validate_subgraph(schema: &Schema, metadata: &SubgraphMetadata) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let spec = &metadata.spec;
    let fed2 = spec.is_v2();
    let name_of = |d: FederationDirective| spec.directive_name(d).unwrap_or("");
    let external = name_of(FederationDirective::External);
    let requires = name_of(FederationDirective::Requires);
    let provides = name_of(FederationDirective::Provides);

    let has = |dirs: &[AppliedDirective], name: &str| {
        !name.is_empty() && dirs.iter().any(|d| d.name == name)
    };
    let is_external = |parent: &TypeDef, field: &FieldDef| {
        has(&field.directives, external)
            || parent
                .as_object()
                .is_some_and(|o| has(&o.directives, external))
    };

    for entity in metadata.entities.values() {
        let ctx = FieldSetContext::Type(&entity.name);
        for key in &entity.keys {
            key.fields.validate_into(
                schema,
                &entity.name,
                FieldSetUsage::Key,
                false,
                &is_external,
                &ctx,
                &mut out,
            );
        }
    }

    let mut unknown_diags = Vec::new();
    if fed2 {
        check_applied_directives(
            schema,
            metadata,
            schema.applied_directives(),
            format_args!("the schema"),
            &mut unknown_diags,
        );
    }

    for (type_name, ty) in schema.types() {
        if is_introspection_type(type_name) {
            continue;
        }
        validate_type(
            schema,
            metadata,
            type_name,
            ty,
            requires,
            provides,
            fed2,
            &is_external,
            &mut out,
            &mut unknown_diags,
        );
    }

    if fed2 {
        out.extend(unknown_diags);
        check_compose_directives(schema, metadata, &mut out);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn validate_type(
    schema: &Schema,
    metadata: &SubgraphMetadata,
    type_name: &str,
    ty: &TypeDef,
    requires: &str,
    provides: &str,
    fed2: bool,
    is_external: &dyn Fn(&TypeDef, &FieldDef) -> bool,
    out: &mut Vec<Diagnostic>,
    unknown_diags: &mut Vec<Diagnostic>,
) {
    if fed2 {
        let (directives, loc) = match ty {
            TypeDef::Scalar(t) => (&t.directives, "scalar"),
            TypeDef::Object(t) => (&t.directives, "type"),
            TypeDef::Interface(t) => (&t.directives, "interface"),
            TypeDef::Union(t) => (&t.directives, "union"),
            TypeDef::Enum(t) => (&t.directives, "enum"),
            TypeDef::InputObject(t) => (&t.directives, "input"),
        };
        check_applied_directives(
            schema,
            metadata,
            directives,
            format_args!("{loc} \"{type_name}\""),
            unknown_diags,
        );
    }
    match ty {
        TypeDef::Object(obj) => validate_fields(
            schema,
            metadata,
            type_name,
            &obj.fields,
            requires,
            provides,
            fed2,
            is_external,
            out,
            unknown_diags,
        ),
        TypeDef::Interface(iface) => validate_fields(
            schema,
            metadata,
            type_name,
            &iface.fields,
            requires,
            provides,
            fed2,
            is_external,
            out,
            unknown_diags,
        ),
        TypeDef::Enum(e) if fed2 => {
            for (vname, v) in &e.values {
                check_applied_directives(
                    schema,
                    metadata,
                    &v.directives,
                    format_args!("enum value \"{type_name}.{vname}\""),
                    unknown_diags,
                );
            }
        }
        TypeDef::InputObject(io) if fed2 => {
            for (fname, f) in &io.fields {
                check_applied_directives(
                    schema,
                    metadata,
                    &f.directives,
                    format_args!("input field \"{type_name}.{fname}\""),
                    unknown_diags,
                );
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_fields(
    schema: &Schema,
    metadata: &SubgraphMetadata,
    type_name: &str,
    fields: &artemis_core::OrderedMap<String, FieldDef>,
    requires: &str,
    provides: &str,
    fed2: bool,
    is_external: &dyn Fn(&TypeDef, &FieldDef) -> bool,
    out: &mut Vec<Diagnostic>,
    unknown_diags: &mut Vec<Diagnostic>,
) {
    for (field_name, field) in fields {
        for dir in &field.directives {
            let usage = if dir.name == requires {
                Some(FieldSetUsage::Requires)
            } else if dir.name == provides {
                Some(FieldSetUsage::Provides)
            } else {
                None
            };
            if let Some(usage) = usage {
                validate_field_set_directive(
                    schema,
                    type_name,
                    field_name,
                    field,
                    dir,
                    usage,
                    fed2,
                    is_external,
                    out,
                );
            } else if fed2 && !is_known_directive(schema, &dir.name) {
                push_unknown_directive(
                    metadata,
                    unknown_diags,
                    dir,
                    format_args!("field \"{type_name}.{field_name}\""),
                );
            }
        }
        if fed2 {
            for (aname, a) in &field.arguments {
                for d in &a.directives {
                    if !is_known_directive(schema, &d.name) {
                        push_unknown_directive(
                            metadata,
                            unknown_diags,
                            d,
                            format_args!("argument \"{type_name}.{field_name}({aname}:)\""),
                        );
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_field_set_directive(
    schema: &Schema,
    type_name: &str,
    field_name: &str,
    field: &FieldDef,
    dir: &AppliedDirective,
    usage: FieldSetUsage,
    fed2: bool,
    is_external: &dyn Fn(&TypeDef, &FieldDef) -> bool,
    out: &mut Vec<Diagnostic>,
) {
    let ctx = FieldSetContext::Field(type_name, field_name);
    let src = match field_set_argument(dir) {
        Ok(src) => src,
        Err(msg) => {
            out.push(Diagnostic::new(
                DiagnosticCode::InvalidDirectiveArgument,
                format!("{ctx}: {msg}"),
            ));
            return;
        }
    };
    let target = if usage == FieldSetUsage::Provides {
        let ret = field.ty.type_name();
        if !schema.type_def(ret).is_some_and(TypeDef::is_composite_type) {
            // Preserve exact diagnostic order: parse errors on `fields:`
            // are reported before `ProvidesOnNonObjectField`.
            if let Err(msg) = FieldSet::parse(src) {
                out.push(Diagnostic::new(
                    invalid_code(usage),
                    format!("{ctx}, for @{}: {msg}", dir.name),
                ));
                return;
            }
            out.push(Diagnostic::new(
                DiagnosticCode::ProvidesOnNonObjectField,
                format!(
                    "{ctx}: @{} cannot be used on a field of non-composite type \"{}\"",
                    dir.name, field.ty
                ),
            ));
            return;
        }
        ret
    } else {
        type_name
    };
    if FieldSet::try_validate_flat_str_into(
        src,
        schema,
        target,
        usage,
        fed2,
        is_external,
        &ctx,
        out,
    ) {
        return;
    }
    let fs = match FieldSet::parse(src) {
        Ok(fs) => fs,
        Err(msg) => {
            out.push(Diagnostic::new(
                invalid_code(usage),
                format!("{ctx}, for @{}: {msg}", dir.name),
            ));
            return;
        }
    };
    fs.validate_into(schema, target, usage, fed2, is_external, &ctx, out);
}

const fn invalid_code(usage: FieldSetUsage) -> DiagnosticCode {
    match usage {
        FieldSetUsage::Key => DiagnosticCode::KeyInvalidFields,
        FieldSetUsage::Requires => DiagnosticCode::RequiresInvalidFields,
        FieldSetUsage::Provides => DiagnosticCode::ProvidesInvalidFields,
    }
}

fn field_set_argument(dir: &AppliedDirective) -> Result<&str, String> {
    match dir.arguments.get("fields") {
        Some(Value::String(s)) => Ok(s),
        Some(_) => Err(format!("@{}(fields:) must be a string", dir.name)),
        None => Err(format!(
            "@{} is missing its required \"fields\" argument",
            dir.name
        )),
    }
}

#[inline]
fn is_known_directive(schema: &Schema, name: &str) -> bool {
    schema.directive(name).is_some() || BUILTIN_DIRECTIVES.contains(&name)
}

#[inline]
fn check_applied_directives(
    schema: &Schema,
    metadata: &SubgraphMetadata,
    directives: &[AppliedDirective],
    location: fmt::Arguments<'_>,
    out: &mut Vec<Diagnostic>,
) {
    for dir in directives {
        if !is_known_directive(schema, &dir.name) {
            push_unknown_directive(metadata, out, dir, location);
        }
    }
}

#[cold]
fn push_unknown_directive(
    metadata: &SubgraphMetadata,
    out: &mut Vec<Diagnostic>,
    dir: &AppliedDirective,
    location: fmt::Arguments<'_>,
) {
    let hint = metadata
        .spec
        .unimported_spec_directive(&dir.name)
        .and_then(|d| metadata.spec.directive_name(d))
        .map(|local| {
            format!(
                " If you meant the federation directive, add \"@{}\" to the federation \
                 @link(import:) or use \"@{local}\".",
                dir.name
            )
        })
        .unwrap_or_default();
    out.push(Diagnostic::new(
        DiagnosticCode::UnknownDirective,
        format!("Unknown directive \"@{}\" on {location}.{hint}", dir.name),
    ));
}

fn check_compose_directives(
    schema: &Schema,
    metadata: &SubgraphMetadata,
    out: &mut Vec<Diagnostic>,
) {
    let Some(compose) = metadata
        .spec
        .directive_name(FederationDirective::ComposeDirective)
    else {
        return;
    };
    for dir in schema
        .applied_directives()
        .iter()
        .filter(|d| d.name == compose)
    {
        let err = |msg: String| Diagnostic::new(DiagnosticCode::DirectiveCompositionError, msg);
        let Some(Value::String(name)) = dir.arguments.get("name") else {
            out.push(err(format!(
                "@{compose} requires a string \"name\" argument"
            )));
            continue;
        };
        let Some(bare) = name.strip_prefix('@') else {
            out.push(err(format!(
                "Argument to @{compose} \"{name}\" must have a leading \"@\""
            )));
            continue;
        };
        if schema.directive(bare).is_none() || BUILTIN_DIRECTIVES.contains(&bare) {
            out.push(err(format!(
                "Could not find matching directive definition for argument to @{compose} \"{name}\""
            )));
            continue;
        }
        if metadata.spec.directive_for_local_name(bare).is_some() {
            out.push(err(format!(
                "Directive \"{name}\" in @{compose} is a federation directive and cannot be composed"
            )));
            continue;
        }
        let imported = metadata.links.links.iter().any(|link| {
            link.url.identity != FEDERATION_SPEC_IDENTITY
                && link.url.identity != LINK_SPEC_IDENTITY
                && link
                    .imports
                    .iter()
                    .any(|imp| imp.is_directive() && imp.local_name() == name)
        });
        if !imported {
            out.push(err(format!(
                "Directive \"{name}\" in @{compose} must be imported through a @link to its own spec"
            )));
        }
    }
}
