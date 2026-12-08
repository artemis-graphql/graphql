//! Syntactic analysis of Rust types: what can be decided about a type
//! from its tokens alone (no name resolution), for parameter roles and SDL
//! checks.

use std::fmt;

use syn::{GenericArgument, PathArguments, PathSegment, Type};

/// The last path segment of `ty`, looking through parentheses and groups.
pub(crate) fn last_path_segment(ty: &Type) -> Option<&PathSegment> {
    match ty {
        Type::Path(p) if p.qself.is_none() => p.path.segments.last(),
        Type::Paren(p) => last_path_segment(&p.elem),
        Type::Group(g) => last_path_segment(&g.elem),
        _ => None,
    }
}

/// Count of generic type arguments and the first one, without allocating.
fn first_type_arg(seg: &PathSegment) -> (usize, Option<&Type>) {
    let PathArguments::AngleBracketed(a) = &seg.arguments else {
        return (0, None);
    };
    let mut count = 0;
    let mut first = None;
    // Use `.pairs()` rather than `.iter()`: in syn 2, `punctuated::Iter`
    // boxes its inner iterator (a heap allocation per call, freed again,
    // unless LLVM inlines it and elides the allocation), `Pairs` does not.
    for pair in a.args.pairs() {
        if let GenericArgument::Type(t) = *pair.value() {
            if count == 0 {
                first = Some(t);
            }
            count += 1;
        }
    }
    (count, first)
}

/// Whether `ty` (not a reference) is named `name` (last path segment).
pub(crate) fn is_named(ty: &Type, name: &str) -> bool {
    last_path_segment(ty).is_some_and(|seg| seg.ident == name)
}

/// `T` of `Name<T>` (single type argument).
pub(crate) fn unwrap_named<'a>(ty: &'a Type, name: &str) -> Option<&'a Type> {
    let seg = last_path_segment(ty)?;
    if seg.ident != name {
        return None;
    }
    match first_type_arg(seg) {
        (1, Some(t)) => Some(t),
        _ => None,
    }
}

/// The first type argument of `Name<T, ...>` (one or more type arguments).
pub(crate) fn unwrap_first_arg<'a>(ty: &'a Type, name: &str) -> Option<&'a Type> {
    let seg = last_path_segment(ty)?;
    if seg.ident != name {
        return None;
    }
    first_type_arg(seg).1
}

/// `T` of `&T` / `&mut T`.
pub(crate) fn unwrap_ref(ty: &Type) -> Option<&Type> {
    match ty {
        Type::Reference(r) => Some(&r.elem),
        Type::Paren(p) => unwrap_ref(&p.elem),
        Type::Group(g) => unwrap_ref(&g.elem),
        _ => None,
    }
}

/// Whether `ty` is `Name` or `&Name` (e.g. `Ctx<'_>` / `&Ctx<'_>`), and if
/// so whether it is a reference.
pub(crate) fn named_or_ref(ty: &Type, name: &str) -> Option<bool> {
    if is_named(ty, name) {
        Some(false)
    } else if unwrap_ref(ty).is_some_and(|t| is_named(t, name)) {
        Some(true)
    } else {
        None
    }
}

/// The kind of a built-in GraphQL scalar a Rust type converts to/from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScalarKind {
    Boolean,
    /// One of the five integer types accepted for GraphQL `Int`:
    /// `i32`, `i64`, `u32`, `u64`, `usize`.
    Int,
    /// Another integer primitive (`i8`, `i16`, `u8`, `u16`, `isize`) that does
    /// not implement `FromValue` / `IntoValue`.
    UnsupportedInt,
    Float,
    String,
    /// `artemis_server::Id` (GraphQL `ID`).
    Id,
}

impl ScalarKind {
    pub(crate) const fn describe(self) -> &'static str {
        match self {
            Self::Boolean => "a boolean",
            Self::Int | Self::UnsupportedInt => "an integer",
            Self::Float => "a float",
            Self::String => "a string",
            Self::Id => "an `Id`",
        }
    }
}

/// What the tokens of a Rust type say about its GraphQL shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Shape {
    /// `Option<T>`: nullable.
    Option(Box<Shape>),
    /// `Vec<T>`: a list.
    List(Box<Shape>),
    /// A Rust type with a known built-in scalar mapping.
    Scalar(ScalarKind),
    /// `Value` / `OrderedMap`: any GraphQL value.
    Any,
    /// Anything else (a user type, an alias): only rustc can tell.
    Unknown,
}

impl Shape {
    /// The shape of `ty`.
    pub(crate) fn of(ty: &Type) -> Self {
        if let Some(inner) = unwrap_ref(ty) {
            // `&str`, `&[T]`, `&Value` in return position.
            if let Type::Slice(s) = inner {
                return Self::List(Box::new(Self::of(&s.elem)));
            }
            return Self::of(inner);
        }
        if let Type::Tuple(t) = ty
            && t.elems.is_empty()
        {
            return Self::Unknown;
        }
        let Some(seg) = last_path_segment(ty) else {
            return Self::Unknown;
        };
        let ident = &seg.ident;
        match first_type_arg(seg) {
            (1, Some(inner)) => {
                if ident == "Option" {
                    Self::Option(Box::new(Self::of(inner)))
                } else if ident == "Vec" {
                    Self::List(Box::new(Self::of(inner)))
                } else if ident == "Box"
                    || ident == "Arc"
                    || ident == "Rc"
                    || ident == "Cow"
                    || ident == "WithLocal"
                {
                    Self::of(inner)
                } else if ident == "Value" || ident == "OrderedMap" {
                    Self::Any
                } else {
                    Self::Unknown
                }
            }
            (0, _) => {
                if ident == "String" || ident == "str" || ident == "Cow" {
                    Self::Scalar(ScalarKind::String)
                } else if ident == "Id" {
                    Self::Scalar(ScalarKind::Id)
                } else if ident == "Value" || ident == "OrderedMap" {
                    Self::Any
                } else if ident == "i32"
                    || ident == "i64"
                    || ident == "u32"
                    || ident == "u64"
                    || ident == "usize"
                {
                    Self::Scalar(ScalarKind::Int)
                } else if ident == "isize"
                    || ident == "i16"
                    || ident == "i8"
                    || ident == "u16"
                    || ident == "u8"
                {
                    Self::Scalar(ScalarKind::UnsupportedInt)
                } else if ident == "bool" {
                    Self::Scalar(ScalarKind::Boolean)
                } else if ident == "f64" || ident == "f32" {
                    Self::Scalar(ScalarKind::Float)
                } else {
                    Self::Unknown
                }
            }
            _ => {
                if ident == "Cow" {
                    Self::Scalar(ScalarKind::String)
                } else if ident == "Value" || ident == "OrderedMap" {
                    Self::Any
                } else {
                    Self::Unknown
                }
            }
        }
    }
}

impl fmt::Display for Shape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Option(i) => write!(f, "Option<{i}>"),
            Self::List(i) => write!(f, "Vec<{i}>"),
            Self::Scalar(ScalarKind::Boolean) => f.write_str("bool"),
            Self::Scalar(ScalarKind::Int | ScalarKind::UnsupportedInt) => f.write_str("i64"),
            Self::Scalar(ScalarKind::Float) => f.write_str("f64"),
            Self::Scalar(ScalarKind::String) => f.write_str("String"),
            Self::Scalar(ScalarKind::Id) => f.write_str("Id"),
            Self::Any => f.write_str("Value"),
            Self::Unknown => f.write_str("_"),
        }
    }
}
