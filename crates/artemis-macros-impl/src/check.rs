//! Compatibility of Rust types with SDL types, as far as it is decidable
//! from tokens: nullability (`Option`), list-ness (`Vec`), and the kind of
//! built-in scalar a Rust primitive converts to. User types, aliases and
//! `Value` are accepted (rustc and the server's startup checks cover
//! them).

use crate::sdl::{Kind, SchemaIndex, TypeRef};
use crate::types::{ScalarKind, Shape};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Output,
    Input,
}

/// Whether a resolver returning a Rust value of `shape` can serve a field
/// of type `ty`. The error completes "… but …".
pub(crate) fn output(index: &SchemaIndex, ty: &TypeRef, shape: &Shape) -> Result<(), String> {
    match (ty, shape) {
        (_, Shape::Any | Shape::Unknown) => Ok(()),
        (TypeRef::NonNull(_), Shape::Option(_)) => Err(format!(
            "the field is non-null (`{ty}`) and the Rust type is an `Option`: return the \
             value itself, or make the field nullable in the SDL"
        )),
        (TypeRef::NonNull(inner), _) => output(index, inner, shape),
        (_, Shape::Option(inner)) => base(index, ty, inner, Direction::Output),
        _ => base(index, ty, shape, Direction::Output),
    }
}

/// Whether a Rust parameter of `shape` can receive an argument (or input
/// field) of type `ty`; `has_default` allows a non-`Option` Rust type for
/// a nullable argument with a default value.
pub(crate) fn input(
    index: &SchemaIndex,
    ty: &TypeRef,
    shape: &Shape,
    has_default: bool,
) -> Result<(), String> {
    match (ty, shape) {
        (_, Shape::Any | Shape::Unknown) => Ok(()),
        // An `Option` for a non-null argument is pointless but harmless.
        (TypeRef::NonNull(inner), Shape::Option(s)) => base(index, inner, s, Direction::Input),
        (TypeRef::NonNull(inner), _) => base(index, inner, shape, Direction::Input),
        (_, Shape::Option(s)) => base(index, ty, s, Direction::Input),
        _ if has_default => base(index, ty, shape, Direction::Input),
        _ => Err(format!(
            "it is nullable (`{ty}`), so the Rust type must be an `Option` (or the SDL type \
             non-null, or given a default value)"
        )),
    }
}

/// `ty` without its top-level `!`, against `shape` without its top-level
/// `Option`.
fn base(index: &SchemaIndex, ty: &TypeRef, shape: &Shape, dir: Direction) -> Result<(), String> {
    match (ty, shape) {
        (_, Shape::Any | Shape::Unknown) | (TypeRef::Named(_), Shape::Option(_)) => Ok(()),
        (TypeRef::NonNull(inner), _) => base(index, inner, shape, dir),
        (TypeRef::List(item), Shape::List(s)) => match dir {
            Direction::Output => output(index, item, s),
            Direction::Input => input(index, item, s, false),
        }
        .map_err(|e| format!("list item: {e}")),
        (TypeRef::List(_), _) => Err(format!(
            "the SDL type `{ty}` is a list and the Rust type is not a `Vec`"
        )),
        (TypeRef::Named(_), Shape::List(_)) => Err(format!(
            "the SDL type `{ty}` is not a list and the Rust type is a `Vec`"
        )),
        (TypeRef::Named(name), Shape::Scalar(kind)) => scalar(index, name, *kind, dir),
    }
}

fn scalar(index: &SchemaIndex, name: &str, kind: ScalarKind, dir: Direction) -> Result<(), String> {
    use ScalarKind as K;
    let Some(info) = index.get(name) else {
        return Ok(());
    };
    let ok = match info.kind {
        Kind::Scalar => match (name, dir) {
            ("Int", _) => kind == K::Int,
            ("Float", Direction::Output) => matches!(kind, K::Float | K::Int),
            ("Float", Direction::Input) => kind == K::Float,
            ("String", _) | ("ID", Direction::Input) => kind == K::String,
            ("Boolean", _) => kind == K::Boolean,
            ("ID", Direction::Output) => matches!(kind, K::String | K::Int),
            // A custom scalar's representation is up to its implementation.
            _ => true,
        },
        Kind::Enum => kind == K::String,
        Kind::Object | Kind::Interface | Kind::Union | Kind::InputObject => false,
    };
    if ok {
        return Ok(());
    }
    let expected = match (info.kind, name) {
        (Kind::Scalar, "Int") => "an integer type such as `i32` or `i64`",
        (Kind::Scalar, "Float") if dir == Direction::Output => "`f64` (or an integer)",
        (Kind::Scalar, "Float") => "`f64`",
        (Kind::Scalar, "Boolean") => "`bool`",
        (Kind::Scalar, "ID") if dir == Direction::Output => "`String` (or an integer)",
        (Kind::Scalar, "String" | "ID") => "`String`",
        (Kind::Enum, _) => "a type deriving `Enum` (or `String`)",
        (Kind::InputObject, _) => "a type deriving `InputObject` (or `Value`)",
        _ => "a type converting to an object (such as `Value`)",
    };
    Err(format!(
        "`{name}` is {} and the Rust type is {}; use {expected}",
        if SchemaIndex::is_builtin_scalar(name) {
            "a built-in scalar".to_owned()
        } else {
            info.kind.describe().to_owned()
        },
        kind.describe()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    /// `Accept` in `spec/InputFields.tla`, every row: SDL non-null x SDL
    /// default x Rust `Option` x Rust default.
    #[test]
    fn input_table_agrees_with_the_model() {
        let index = SchemaIndex::parse(&[("s", "type Query { a: Int }")]).unwrap();
        for bits in 0..16u8 {
            let [non_null, sdl_default, option, rust_default] =
                [1u8, 2, 4, 8].map(|b| bits & b != 0);
            let int = TypeRef::Named("Int".to_owned());
            let ty = if non_null {
                TypeRef::NonNull(Box::new(int))
            } else {
                int
            };
            let rust: syn::Type = if option {
                parse_quote!(Option<i32>)
            } else {
                parse_quote!(i32)
            };
            let got = input(&index, &ty, &Shape::of(&rust), sdl_default || rust_default).is_ok();
            let want = non_null || option || sdl_default || rust_default;
            assert_eq!(
                got, want,
                "non_null={non_null} sdl_default={sdl_default} option={option} rust_default={rust_default}"
            );
        }
    }

    fn index() -> SchemaIndex {
        SchemaIndex::parse(&[(
            "s",
            "scalar DateTime enum Status { A B } input Filter { a: Int } type Product { id: ID! }",
        )])
        .unwrap()
    }

    fn ty(src: &str) -> TypeRef {
        let wrapped = format!("type X {{ f: {src} }}");
        let i = SchemaIndex::parse(&[("t", wrapped.as_str())]).unwrap();
        i.get("X").unwrap().fields[0].ty.clone()
    }

    #[allow(clippy::needless_pass_by_value)]
    fn shape(t: syn::Type) -> Shape {
        Shape::of(&t)
    }

    #[test]
    fn outputs() {
        let i = index();
        assert!(output(&i, &ty("String!"), &shape(parse_quote!(String))).is_ok());
        assert!(output(&i, &ty("String"), &shape(parse_quote!(String))).is_ok());
        assert!(output(&i, &ty("String"), &shape(parse_quote!(Option<&str>))).is_ok());
        let e = output(&i, &ty("String!"), &shape(parse_quote!(Option<String>))).unwrap_err();
        assert!(e.contains("non-null"), "{e}");
        assert!(output(&i, &ty("[Product!]!"), &shape(parse_quote!(Vec<Value>))).is_ok());
        let e = output(&i, &ty("[Int!]!"), &shape(parse_quote!(Vec<Option<i64>>))).unwrap_err();
        assert!(e.starts_with("list item: the field is non-null"), "{e}");
        let e = output(&i, &ty("[Int]"), &shape(parse_quote!(i64))).unwrap_err();
        assert!(e.contains("is a list"), "{e}");
        let e = output(&i, &ty("Int"), &shape(parse_quote!(Vec<i64>))).unwrap_err();
        assert!(e.contains("is not a list"), "{e}");
        let e = output(&i, &ty("Int!"), &shape(parse_quote!(String))).unwrap_err();
        assert_eq!(
            e,
            "`Int` is a built-in scalar and the Rust type is a string; use an integer type such as `i32` or `i64`"
        );
        assert!(output(&i, &ty("Float"), &shape(parse_quote!(i32))).is_ok());
        assert!(output(&i, &ty("ID"), &shape(parse_quote!(u64))).is_ok());
        assert!(output(&i, &ty("DateTime"), &shape(parse_quote!(i64))).is_ok());
        assert!(output(&i, &ty("Status"), &shape(parse_quote!(String))).is_ok());
        let e = output(&i, &ty("Product"), &shape(parse_quote!(String))).unwrap_err();
        assert!(e.starts_with("`Product` is an object type"), "{e}");
        assert!(output(&i, &ty("Product"), &shape(parse_quote!(ProductModel))).is_ok());
    }

    #[test]
    fn inputs() {
        let i = index();
        assert!(input(&i, &ty("ID!"), &shape(parse_quote!(String)), false).is_ok());
        assert!(input(&i, &ty("ID!"), &shape(parse_quote!(Option<String>)), false).is_ok());
        let e = input(&i, &ty("Int"), &shape(parse_quote!(i32)), false).unwrap_err();
        assert!(e.contains("must be an `Option`"), "{e}");
        assert!(input(&i, &ty("Int"), &shape(parse_quote!(i32)), true).is_ok());
        assert!(input(&i, &ty("Int"), &shape(parse_quote!(Option<usize>)), false).is_ok());
        let e = input(&i, &ty("ID!"), &shape(parse_quote!(i64)), false).unwrap_err();
        assert!(e.contains("use `String`"), "{e}");
        let e = input(&i, &ty("Float!"), &shape(parse_quote!(i64)), false).unwrap_err();
        assert!(e.contains("use `f64`"), "{e}");
        let e = input(&i, &ty("[Int]!"), &shape(parse_quote!(Vec<i64>)), false).unwrap_err();
        assert!(e.starts_with("list item: it is nullable"), "{e}");
        assert!(input(&i, &ty("[Int!]!"), &shape(parse_quote!(Vec<i64>)), false).is_ok());
        let e = input(&i, &ty("Filter!"), &shape(parse_quote!(String)), false).unwrap_err();
        assert!(e.contains("deriving `InputObject`"), "{e}");
        assert!(input(&i, &ty("Filter!"), &shape(parse_quote!(FilterInput)), false).is_ok());
        assert!(input(&i, &ty("Status!"), &shape(parse_quote!(String)), false).is_ok());
        let e = input(&i, &ty("Status!"), &shape(parse_quote!(bool)), false).unwrap_err();
        assert!(e.starts_with("`Status` is an enum"), "{e}");
        assert!(
            input(
                &i,
                &ty("DateTime"),
                &shape(parse_quote!(Option<i64>)),
                false
            )
            .is_ok()
        );
    }
}
