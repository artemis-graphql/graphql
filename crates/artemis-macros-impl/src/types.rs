//! Syntactic analysis of Rust types: what can be decided about a type
//! from its tokens alone (no name resolution), for parameter roles and SDL
//! checks.

use std::fmt;

use syn::{GenericArgument, PathArguments, Type};

/// The last path segment's name and its generic type arguments, looking
/// through references and parentheses (`&'a foo::Bar<T>` → `("Bar",
/// [T])`).
pub(crate) fn last_segment(ty: &Type) -> Option<(String, Vec<&Type>)> {
    match ty {
        Type::Path(p) if p.qself.is_none() => {
            let seg = p.path.segments.last()?;
            let args = match &seg.arguments {
                PathArguments::AngleBracketed(a) => a
                    .args
                    .iter()
                    .filter_map(|a| match a {
                        GenericArgument::Type(t) => Some(t),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };
            Some((seg.ident.to_string(), args))
        }
        Type::Paren(p) => last_segment(&p.elem),
        Type::Group(g) => last_segment(&g.elem),
        _ => None,
    }
}

/// Whether `ty` (not a reference) is named `name` (last path segment).
pub(crate) fn is_named(ty: &Type, name: &str) -> bool {
    last_segment(ty).is_some_and(|(n, _)| n == name)
}

/// `T` of `Name<T>` (single type argument).
pub(crate) fn unwrap_named<'a>(ty: &'a Type, name: &str) -> Option<&'a Type> {
    match last_segment(ty) {
        Some((n, args)) if n == name && args.len() == 1 => Some(args[0]),
        _ => None,
    }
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
    Int,
    Float,
    String,
}

impl ScalarKind {
    pub(crate) const fn describe(self) -> &'static str {
        match self {
            Self::Boolean => "a boolean",
            Self::Int => "an integer",
            Self::Float => "a float",
            Self::String => "a string",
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
        let Some((name, args)) = last_segment(ty) else {
            return Self::Unknown;
        };
        match (name.as_str(), args.as_slice()) {
            ("Option", [inner]) => Self::Option(Box::new(Self::of(inner))),
            ("Vec", [inner]) => Self::List(Box::new(Self::of(inner))),
            ("Box" | "Arc" | "Rc" | "Cow", [inner]) => Self::of(inner),
            ("bool", []) => Self::Scalar(ScalarKind::Boolean),
            (
                "i8" | "i16" | "i32" | "i64" | "isize" | "u8" | "u16" | "u32" | "u64" | "usize",
                [],
            ) => Self::Scalar(ScalarKind::Int),
            ("f32" | "f64", []) => Self::Scalar(ScalarKind::Float),
            ("String" | "str", []) | ("Cow", _) => Self::Scalar(ScalarKind::String),
            ("Value" | "OrderedMap", _) => Self::Any,
            _ => Self::Unknown,
        }
    }
}

impl fmt::Display for Shape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Option(i) => write!(f, "Option<{i}>"),
            Self::List(i) => write!(f, "Vec<{i}>"),
            Self::Scalar(ScalarKind::Boolean) => f.write_str("bool"),
            Self::Scalar(ScalarKind::Int) => f.write_str("i64"),
            Self::Scalar(ScalarKind::Float) => f.write_str("f64"),
            Self::Scalar(ScalarKind::String) => f.write_str("String"),
            Self::Any => f.write_str("Value"),
            Self::Unknown => f.write_str("_"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    #[allow(clippy::needless_pass_by_value)]
    fn shape(ty: Type) -> Shape {
        Shape::of(&ty)
    }

    #[test]
    fn shapes() {
        use ScalarKind::*;
        assert_eq!(shape(parse_quote!(String)), Shape::Scalar(String));
        assert_eq!(shape(parse_quote!(&'static str)), Shape::Scalar(String));
        assert_eq!(
            shape(parse_quote!(std::option::Option<i32>)),
            Shape::Option(Box::new(Shape::Scalar(Int)))
        );
        assert_eq!(
            shape(parse_quote!(Vec<Option<f64>>)),
            Shape::List(Box::new(Shape::Option(Box::new(Shape::Scalar(Float)))))
        );
        assert_eq!(
            shape(parse_quote!(&[bool])),
            Shape::List(Box::new(Shape::Scalar(Boolean)))
        );
        assert_eq!(shape(parse_quote!(artemis_server::Value)), Shape::Any);
        assert_eq!(shape(parse_quote!(Product)), Shape::Unknown);
        assert_eq!(shape(parse_quote!(Arc<String>)), Shape::Scalar(String));
        assert_eq!(shape(parse_quote!(())), Shape::Unknown);
        assert_eq!(
            shape(parse_quote!(Option<Vec<usize>>)).to_string(),
            "Option<Vec<i64>>"
        );
    }

    #[test]
    fn names() {
        let t: Type = parse_quote!(&artemis_server::Ctx<'_>);
        assert_eq!(named_or_ref(&t, "Ctx"), Some(true));
        let t: Type = parse_quote!(Ctx<'_>);
        assert_eq!(named_or_ref(&t, "Ctx"), Some(false));
        assert_eq!(named_or_ref(&t, "EntityCtx"), None);
        let t: Type = parse_quote!(DataLoader<String, ProductLoader>);
        assert_eq!(last_segment(&t).unwrap().1.len(), 2);
        let t: Type = parse_quote!(Option<Arc<Viewer>>);
        let inner = unwrap_named(&t, "Option").unwrap();
        assert!(unwrap_named(inner, "Arc").is_some());
        assert!(unwrap_named(&t, "Vec").is_none());
    }
}
