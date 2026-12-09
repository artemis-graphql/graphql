//! Compatibility of Rust types with SDL types, as far as it is decidable
//! from tokens: nullability (`Option`), list-ness (`Vec`), and the kind of
//! built-in scalar a Rust primitive converts to. User types, aliases and
//! `Value` are accepted (rustc and the server's startup checks cover
//! them).

use artemis_parser as ast;

use crate::sdl::{DisplayAstType, Kind, SchemaIndex, TypeRef};
use crate::types::{ScalarKind, Shape};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Output,
    Input,
}

/// Whether a resolver returning a Rust value of `shape` can serve a field
/// of type `ty`. The error completes "… but …".
pub(crate) fn output(index: &SchemaIndex, ty: &TypeRef, shape: &Shape) -> Result<(), String> {
    output_ast(index, ty.as_ast(), shape)
}

/// Same as [`output`] over a borrowed `artemis_parser::Type` (for list items).
pub(crate) fn output_ast(index: &SchemaIndex, ty: &ast::Type, shape: &Shape) -> Result<(), String> {
    match (ty, shape) {
        (_, Shape::Any | Shape::Unknown) => Ok(()),
        (ast::Type::NonNull { .. }, Shape::Option(_)) => Err(format!(
            "the field is non-null (`{}`) and the Rust type is an `Option`: return the \
             value itself, or make the field nullable in the SDL",
            DisplayAstType(ty)
        )),
        (ast::Type::NonNull { inner, .. }, _) => output_ast(index, inner, shape),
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
    input_ast(index, ty.as_ast(), shape, has_default)
}

fn input_ast(
    index: &SchemaIndex,
    ty: &ast::Type,
    shape: &Shape,
    has_default: bool,
) -> Result<(), String> {
    match (ty, shape) {
        (_, Shape::Any | Shape::Unknown) => Ok(()),
        // An `Option` for a non-null argument is pointless but harmless.
        (ast::Type::NonNull { inner, .. }, Shape::Option(s)) => {
            base(index, inner, s, Direction::Input)
        }
        (ast::Type::NonNull { inner, .. }, _) => base(index, inner, shape, Direction::Input),
        (_, Shape::Option(s)) => base(index, ty, s, Direction::Input),
        _ if has_default => base(index, ty, shape, Direction::Input),
        _ => Err(format!(
            "it is nullable (`{}`), so the Rust type must be an `Option` (or the SDL type \
             non-null, or given a default value)",
            DisplayAstType(ty)
        )),
    }
}

/// `ty` without its top-level `!`, against `shape` without its top-level
/// `Option`.
fn base(index: &SchemaIndex, ty: &ast::Type, shape: &Shape, dir: Direction) -> Result<(), String> {
    match (ty, shape) {
        (_, Shape::Any | Shape::Unknown) | (ast::Type::Named(_), Shape::Option(_)) => Ok(()),
        (ast::Type::NonNull { inner, .. }, _) => base(index, inner, shape, dir),
        (ast::Type::List { inner: item, .. }, Shape::List(s)) => match dir {
            Direction::Output => output_ast(index, item, s),
            Direction::Input => input_ast(index, item, s, false),
        }
        .map_err(|e| format!("list item: {e}")),
        (ast::Type::List { .. }, _) => Err(format!(
            "the SDL type `{}` is a list and the Rust type is not a `Vec`",
            DisplayAstType(ty)
        )),
        (ast::Type::Named(_), Shape::List(_)) => Err(format!(
            "the SDL type `{}` is not a list and the Rust type is a `Vec`",
            DisplayAstType(ty)
        )),
        (ast::Type::Named(name), Shape::Scalar(kind)) => scalar(index, name.as_str(), *kind, dir),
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
            ("String", _) => kind == K::String,
            ("Boolean", _) => kind == K::Boolean,
            ("ID", Direction::Input) => matches!(kind, K::Id | K::String),
            ("ID", Direction::Output) => matches!(kind, K::Id | K::String | K::Int),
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
        (Kind::Scalar, "Int") => "`i32`, `i64`, `u32`, `u64`, or `usize`",
        (Kind::Scalar, "Float") if dir == Direction::Output => "`f64` (or an integer)",
        (Kind::Scalar, "Float") => "`f64`",
        (Kind::Scalar, "Boolean") => "`bool`",
        (Kind::Scalar, "ID") if dir == Direction::Output => "`Id`, `String`, or an integer",
        (Kind::Scalar, "ID") => "`Id` or `String`",
        (Kind::Scalar, "String") => "`String`",
        (Kind::Enum, _) => "a type deriving `Enum` (or `String`)",
        (Kind::InputObject, _) => "a type deriving `InputObject` (or `Value`)",
        _ => "a type deriving `SimpleObject` (or `Value`)",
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
