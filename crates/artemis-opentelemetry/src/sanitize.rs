//! AST-based GraphQL document sanitizer for `graphql.document`.
//!
//! Replaces string, integer, and floating-point literal values with `?` (while
//! preserving variable references, enum identifiers, field names, aliases,
//! directives, and fragments) so sensitive literal arguments are not exported
//! to tracing backends. Matches the OpenTelemetry semantic convention example:
//! `query findBookById { bookById(id: ?) { name } }`.

use std::fmt::Write;

use artemis_parser as ast;

/// Print an executable GraphQL [`ast::Document`] in compact form with literal
/// values (`String`, `Int`, `Float`) replaced by `?`.
pub fn sanitize_document(document: &ast::Document) -> String {
    let mut out = String::with_capacity(64);
    let mut first = true;
    for def in &document.definitions {
        match def {
            ast::Definition::Operation(op) => {
                if !first {
                    out.push(' ');
                }
                first = false;
                write_operation(&mut out, op);
            }
            ast::Definition::Fragment(frag) => {
                if !first {
                    out.push(' ');
                }
                first = false;
                write_fragment(&mut out, frag);
            }
            _ => {}
        }
    }
    out
}

fn write_operation(out: &mut String, op: &ast::OperationDefinition) {
    if !op.shorthand {
        out.push_str(match op.operation_type {
            ast::OperationType::Query => "query",
            ast::OperationType::Mutation => "mutation",
            ast::OperationType::Subscription => "subscription",
        });
        if let Some(name) = &op.name {
            out.push(' ');
            out.push_str(name.as_str());
        }
        if !op.variable_definitions.is_empty() {
            out.push('(');
            for (i, var) in op.variable_definitions.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push('$');
                out.push_str(var.variable.as_str());
                out.push_str(": ");
                write_type(out, &var.ty);
                if let Some(default) = &var.default_value {
                    out.push_str(" = ");
                    write_value(out, default);
                }
                write_directives(out, &var.directives);
            }
            out.push(')');
        }
        write_directives(out, &op.directives);
        out.push(' ');
    }
    write_selection_set(out, &op.selection_set);
}

fn write_fragment(out: &mut String, frag: &ast::FragmentDefinition) {
    let _ = write!(
        out,
        "fragment {} on {}",
        frag.name.as_str(),
        frag.type_condition.as_str()
    );
    write_directives(out, &frag.directives);
    out.push(' ');
    write_selection_set(out, &frag.selection_set);
}

fn write_selection_set(out: &mut String, ss: &ast::SelectionSet) {
    out.push_str("{ ");
    for (i, sel) in ss.selections.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        match sel {
            ast::Selection::Field(field) => {
                if let Some(alias) = &field.alias {
                    out.push_str(alias.as_str());
                    out.push_str(": ");
                }
                out.push_str(field.name.as_str());
                write_arguments(out, &field.arguments);
                write_directives(out, &field.directives);
                if let Some(sub) = &field.selection_set {
                    out.push(' ');
                    write_selection_set(out, sub);
                }
            }
            ast::Selection::FragmentSpread(spread) => {
                out.push_str("...");
                out.push_str(spread.fragment_name.as_str());
                write_directives(out, &spread.directives);
            }
            ast::Selection::InlineFragment(inline) => {
                out.push_str("...");
                if let Some(tc) = &inline.type_condition {
                    out.push_str(" on ");
                    out.push_str(tc.as_str());
                }
                write_directives(out, &inline.directives);
                out.push(' ');
                write_selection_set(out, &inline.selection_set);
            }
        }
    }
    out.push_str(" }");
}

fn write_arguments(out: &mut String, args: &[ast::Argument]) {
    if args.is_empty() {
        return;
    }
    out.push('(');
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(arg.name.as_str());
        out.push_str(": ");
        write_value(out, &arg.value);
    }
    out.push(')');
}

fn write_directives(out: &mut String, dirs: &[ast::Directive]) {
    for dir in dirs {
        out.push_str(" @");
        out.push_str(dir.name.as_str());
        write_arguments(out, &dir.arguments);
    }
}

fn write_value(out: &mut String, val: &ast::Value) {
    match &val.kind {
        ast::ValueKind::Variable(name) => {
            out.push('$');
            out.push_str(name.as_str());
        }
        ast::ValueKind::Int(_) | ast::ValueKind::Float(_) | ast::ValueKind::String(_) => {
            out.push('?');
        }
        ast::ValueKind::Boolean(b) => {
            out.push_str(if *b { "true" } else { "false" });
        }
        ast::ValueKind::Null => out.push_str("null"),
        ast::ValueKind::Enum(name) => out.push_str(name.as_str()),
        ast::ValueKind::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_value(out, item);
            }
            out.push(']');
        }
        ast::ValueKind::Object(fields) => {
            out.push_str("{ ");
            for (i, field) in fields.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(field.name.as_str());
                out.push_str(": ");
                write_value(out, &field.value);
            }
            out.push_str(" }");
        }
    }
}

fn write_type(out: &mut String, ty: &ast::Type) {
    match ty {
        ast::Type::Named(name) => out.push_str(name.as_str()),
        ast::Type::List { inner, .. } => {
            out.push('[');
            write_type(out, inner);
            out.push(']');
        }
        ast::Type::NonNull { inner, .. } => {
            write_type(out, inner);
            out.push('!');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_document;

    #[test]
    fn redacts_literals_and_preserves_structure() {
        let doc = artemis_parser::parse(
            r#"
            query findBookById($flag: Boolean = true, $token: String = "pw") {
                bookById(id: "42", limit: 10, price: 9.99, filter: { tag: "secret-tag", ids: [1, 2], kind: FICTION }) @include(if: $flag) {
                    name
                }
            }
            "#,
        )
        .into_result()
        .unwrap();
        let sanitized = sanitize_document(&doc);
        assert_eq!(
            sanitized,
            "query findBookById($flag: Boolean = true, $token: String = ?) { bookById(id: ?, limit: ?, price: ?, filter: { tag: ?, ids: [?, ?], kind: FICTION }) @include(if: $flag) { name } }"
        );
        assert!(!sanitized.contains("42"));
        assert!(!sanitized.contains("pw"));
        assert!(!sanitized.contains("secret-tag"));
    }
}
