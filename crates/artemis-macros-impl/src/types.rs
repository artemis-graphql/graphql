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

/// Up to two generic type arguments of a path segment, without allocating.
fn type_args_pair(seg: &PathSegment) -> (usize, Option<&Type>, Option<&Type>) {
    let PathArguments::AngleBracketed(a) = &seg.arguments else {
        return (0, None, None);
    };
    let mut count = 0;
    let mut first = None;
    let mut second = None;
    // Use `.pairs()` rather than `.iter()`: in syn 2, `punctuated::Iter`
    // boxes its inner iterator (a heap allocation per call, freed again,
    // unless LLVM inlines it and elides the allocation), `Pairs` does not.
    // Both yield the same arguments in the same order
    // (`tests::type_args_pair_reads_as_pr46_did`).
    for pair in a.args.pairs() {
        if let GenericArgument::Type(t) = *pair.value() {
            match count {
                0 => first = Some(t),
                1 => second = Some(t),
                _ => {}
            }
            count += 1;
        }
    }
    (count, first, second)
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
    match type_args_pair(seg) {
        (1, Some(t), _) => Some(t),
        _ => None,
    }
}

/// The first type argument of `Name<T, ...>` (one or more type arguments).
pub(crate) fn unwrap_first_arg<'a>(ty: &'a Type, name: &str) -> Option<&'a Type> {
    let seg = last_path_segment(ty)?;
    if seg.ident != name {
        return None;
    }
    type_args_pair(seg).1
}

/// `(K, L)` of `Name<K, L>` (exactly two type arguments).
pub(crate) fn unwrap_pair<'a>(ty: &'a Type, name: &str) -> Option<(&'a Type, &'a Type)> {
    let seg = last_path_segment(ty)?;
    if seg.ident != name {
        return None;
    }
    match type_args_pair(seg) {
        (2, Some(a), Some(b)) => Some((a, b)),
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
        let Some(seg) = last_path_segment(ty) else {
            return Self::Unknown;
        };
        let ident = &seg.ident;
        match type_args_pair(seg) {
            (1, Some(inner), _) => {
                if ident == "Option" {
                    Self::Option(Box::new(Self::of(inner)))
                } else if ident == "Vec" {
                    Self::List(Box::new(Self::of(inner)))
                } else if ident == "Box" || ident == "Arc" || ident == "Rc" || ident == "Cow" {
                    Self::of(inner)
                } else if ident == "Value" || ident == "OrderedMap" {
                    Self::Any
                } else {
                    Self::Unknown
                }
            }
            (0, _, _) => {
                if ident == "String" || ident == "str" || ident == "Cow" {
                    Self::Scalar(ScalarKind::String)
                } else if ident == "Value" || ident == "OrderedMap" {
                    Self::Any
                } else if ident == "i64"
                    || ident == "i32"
                    || ident == "usize"
                    || ident == "u64"
                    || ident == "u32"
                    || ident == "isize"
                    || ident == "i16"
                    || ident == "i8"
                    || ident == "u16"
                    || ident == "u8"
                {
                    Self::Scalar(ScalarKind::Int)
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

    /// PR #46's `type_args_pair` (`Punctuated::iter`), for the comparison
    /// below.
    fn type_args_pair_pr46(seg: &PathSegment) -> (usize, Option<&Type>, Option<&Type>) {
        let PathArguments::AngleBracketed(a) = &seg.arguments else {
            return (0, None, None);
        };
        let mut count = 0;
        let mut first = None;
        let mut second = None;
        for arg in &a.args {
            if let GenericArgument::Type(t) = arg {
                match count {
                    0 => first = Some(t),
                    1 => second = Some(t),
                    _ => {}
                }
                count += 1;
            }
        }
        (count, first, second)
    }

    /// PR #47 walks the generic arguments with `pairs()` instead of
    /// `iter()`: the same arguments in the same order, so the same answer
    /// for every type, lifetimes, consts, bindings and trailing commas
    /// included.
    #[test]
    fn type_args_pair_reads_as_pr46_did() {
        let types: Vec<Type> = [
            "String",
            "Option<i32>",
            "Option<i32,>",
            "Result<T, E>",
            "Result<T, E,>",
            "HashMap<K, V, S>",
            "Foo<'a, T>",
            "Foo<'a, 'b>",
            "Foo<T, 3, U>",
            "Foo<{ N }, T>",
            "Foo<Item = T, U>",
            "Foo<T, Item: Bound, U, V>",
            "Foo<>",
            "Vec<Option<Vec<u8>>>",
            "std::sync::Arc<dyn Fn(u8) -> u8>",
            "a::b::C<D>",
        ]
        .iter()
        .map(|s| syn::parse_str(s).unwrap_or_else(|e| panic!("{s}: {e}")))
        .collect();
        for ty in &types {
            let Type::Path(path) = ty else { unreachable!() };
            for seg in &path.path.segments {
                let now = type_args_pair(seg);
                let before = type_args_pair_pr46(seg);
                let show = |t: Option<&Type>| t.map(|t| quote::quote!(#t).to_string());
                assert_eq!(
                    (now.0, show(now.1), show(now.2)),
                    (before.0, show(before.1), show(before.2)),
                    "{}",
                    quote::quote!(#ty)
                );
                // The very same nodes, not equal copies.
                let same = |x: Option<&Type>, y: Option<&Type>| match (x, y) {
                    (Some(x), Some(y)) => std::ptr::eq(x, y),
                    (x, y) => x.is_none() && y.is_none(),
                };
                assert!(same(now.1, before.1) && same(now.2, before.2));
            }
        }
    }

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
        assert!(unwrap_pair(&t, "DataLoader").is_some());
        let t: Type = parse_quote!(Option<Arc<Viewer>>);
        let inner = unwrap_named(&t, "Option").unwrap();
        assert!(unwrap_named(inner, "Arc").is_some());
        assert!(unwrap_named(&t, "Vec").is_none());
    }
}
