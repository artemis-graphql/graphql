//! Which attribute-argument forms mean what: one decision per attribute,
//! on an abstract view of its arguments, so that every combination is
//! decided on purpose (`spec/AttrArgs.tla`, pinned row by row by the
//! tests below).
//!
//! Duplicate keys (`name = "a", name = "b"`) are rejected earlier, by
//! [`Args::check`](crate::args::Args::check); these tables see at most one
//! of each key.

use crate::args::Positional;

/// The first positional argument of a naming attribute.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Pos1 {
    /// None given.
    None,
    /// A string literal: `"productBySku"`.
    Str,
    /// A single identifier: `Product`.
    Type,
    /// A dotted pair: `Product.warehouse`.
    Dotted,
}

impl Pos1 {
    pub(crate) fn of(p: Option<&Positional>) -> Self {
        match p {
            None => Self::None,
            Some(Positional::Str(_)) => Self::Str,
            Some(Positional::Path(p)) if p.len() == 1 => Self::Type,
            Some(Positional::Path(_)) => Self::Dotted,
        }
    }
}

/// Which attribute names something.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum NameRule {
    /// `#[query]` / `#[mutation]`: the field name, positional string or
    /// `name = "..."`.
    RootField,
    /// `#[resolver]`: `Type`, `Type.field` or the enclosing
    /// `#[resolvers(Type)]`'s default type, plus `name = "..."`.
    Resolver {
        /// The enclosing `#[resolvers(Type)]` names a default type.
        default_type: bool,
    },
    /// `#[arg]` / `#[key]` / `#[loader]` / `#[parent]`.
    Helper,
}

/// Where the name comes from, or why the arguments are rejected.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Naming {
    /// The positional argument (`"x"` or the `field` of `Type.field`).
    Positional,
    /// `name = "..."`.
    Key,
    /// Derived from the Rust identifier.
    Default,
    /// Rejected.
    Error(NamingError),
}

/// Why naming arguments are rejected.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum NamingError {
    /// Named both positionally and with `name = "..."`.
    Twice,
    /// `name = "..."` next to `Type.field`.
    FieldTwice,
    /// A path where a string is expected.
    ExpectedString,
    /// A string where a type is expected (`#[resolver("x")]`).
    ExpectedType,
    /// `#[resolver]` without a type and no default.
    NoType,
}

/// `spec/AttrArgs.tla` `Naming`.
pub(crate) const fn decide_naming(rule: NameRule, pos1: Pos1, name_key: bool) -> Naming {
    match rule {
        NameRule::RootField | NameRule::Helper => match (pos1, name_key) {
            (Pos1::Str, true) => Naming::Error(NamingError::Twice),
            (Pos1::Str, false) => Naming::Positional,
            (Pos1::Type | Pos1::Dotted, _) => Naming::Error(NamingError::ExpectedString),
            (Pos1::None, true) => Naming::Key,
            (Pos1::None, false) => Naming::Default,
        },
        NameRule::Resolver { default_type } => match (pos1, name_key) {
            (Pos1::Dotted, true) => Naming::Error(NamingError::FieldTwice),
            (Pos1::Dotted, false) => Naming::Positional,
            (Pos1::Str, _) => Naming::Error(NamingError::ExpectedType),
            (Pos1::None, _) if !default_type => Naming::Error(NamingError::NoType),
            (Pos1::None | Pos1::Type, true) => Naming::Key,
            (Pos1::None | Pos1::Type, false) => Naming::Default,
        },
    }
}

/// A positional argument of a marker that may stream its list's items
/// (`#[query]`, `#[mutation]`, `#[resolver]`), as [`decide_stream`] sees
/// it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum MarkerSym {
    /// A string literal: `"productBySku"`.
    Str,
    /// A single identifier other than `stream`: `Product`.
    Type,
    /// A dotted pair: `Product.reviews`.
    Dotted,
    /// The `stream` keyword.
    Stream,
}

impl MarkerSym {
    pub(crate) fn of(p: &Positional) -> Self {
        match p {
            Positional::Str(_) => Self::Str,
            Positional::Path(p) if p.len() == 1 && p[0] == "stream" => Self::Stream,
            Positional::Path(p) if p.len() == 1 => Self::Type,
            Positional::Path(_) => Self::Dotted,
        }
    }

    const fn pos1(self) -> Pos1 {
        match self {
            Self::Str => Pos1::Str,
            Self::Type | Self::Stream => Pos1::Type,
            Self::Dotted => Pos1::Dotted,
        }
    }
}

/// Why the positional arguments of a streaming marker are rejected.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum StreamError {
    /// `stream` given twice.
    Twice,
    /// A second positional argument that is not `stream`.
    Form,
}

/// `spec/AttrArgs.tla` `StreamSplit`: the `stream` keyword, given last,
/// marks an async-list resolver and is split off; what is left names the
/// field ([`decide_naming`]). `pos` has at most two items (`Args::check`
/// rejects more first). `stream` is a keyword: it never names a type
/// (`#[resolver(stream)]` in `#[resolvers(Product)]` streams a field of
/// `Product`).
pub(crate) const fn decide_stream(pos: &[MarkerSym]) -> Result<(Pos1, bool), StreamError> {
    match pos {
        [] => Ok((Pos1::None, false)),
        [MarkerSym::Stream] => Ok((Pos1::None, true)),
        [first] => Ok((first.pos1(), false)),
        [MarkerSym::Stream, MarkerSym::Stream] => Err(StreamError::Twice),
        [first, MarkerSym::Stream] => Ok((first.pos1(), true)),
        _ => Err(StreamError::Form),
    }
}

/// A positional argument of `#[entity]`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EntitySym {
    /// A type name (any identifier but `batch`).
    Ident,
    /// The `batch` keyword.
    Batch,
    /// Anything else (`a.b`, `"x"`).
    Other,
}

impl EntitySym {
    pub(crate) fn of(p: &Positional) -> Self {
        match p.as_ident() {
            Some(i) if i == "batch" => Self::Batch,
            Some(_) => Self::Ident,
            None => Self::Other,
        }
    }
}

/// How `#[entity]` resolves.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EntityKind {
    /// `#[entity(T)]`: one representation per call.
    Single,
    /// `#[entity(T, batch)]`.
    Batch,
    /// `#[entity(T, loader = L)]`.
    Loader,
}

/// Where the entity type comes from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EntityType {
    /// The first positional argument.
    Positional,
    /// The enclosing `#[resolvers(T)]`.
    Default,
}

/// Why `#[entity]` arguments are rejected.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EntityError {
    /// Not one of `T`, `T, batch` (or `batch` with a default type).
    Form,
    /// No type and no default type.
    NoType,
    /// `batch` with `loader = L`.
    BatchAndLoader,
    /// `loader_name` without `loader = L`.
    LoaderNameWithoutLoader,
}

/// `spec/AttrArgs.tla` `Entity`: `pos` are the positional arguments (more
/// than two are rejected by `Args::check` first).
pub(crate) fn decide_entity(
    pos: &[EntitySym],
    loader: bool,
    loader_name: bool,
    default_type: bool,
) -> Result<(EntityType, EntityKind), EntityError> {
    let (ty, batch) = match pos {
        [] => (None, false),
        [EntitySym::Batch] => (None, true),
        [EntitySym::Ident] => (Some(EntityType::Positional), false),
        [EntitySym::Ident, EntitySym::Batch] => (Some(EntityType::Positional), true),
        _ => return Err(EntityError::Form),
    };
    let ty = match ty {
        Some(t) => t,
        None if default_type => EntityType::Default,
        None => return Err(EntityError::NoType),
    };
    let kind = match (batch, loader, loader_name) {
        (true, true, _) => return Err(EntityError::BatchAndLoader),
        (_, false, true) => return Err(EntityError::LoaderNameWithoutLoader),
        (true, false, false) => EntityKind::Batch,
        (false, true, _) => EntityKind::Loader,
        (false, false, false) => EntityKind::Single,
    };
    Ok((ty, kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Naming` in `spec/AttrArgs.tla`, row by row (3 rules × 4 positional
    /// forms × name key or not, with and without a default type).
    #[test]
    fn naming_agrees_with_the_model() {
        use NamingError as E;
        let rows: &[(&str, Pos1, bool, Naming)] = &[
            ("field", Pos1::None, false, Naming::Default),
            ("field", Pos1::None, true, Naming::Key),
            ("field", Pos1::Str, false, Naming::Positional),
            ("field", Pos1::Str, true, Naming::Error(E::Twice)),
            ("field", Pos1::Type, false, Naming::Error(E::ExpectedString)),
            ("field", Pos1::Type, true, Naming::Error(E::ExpectedString)),
            (
                "field",
                Pos1::Dotted,
                false,
                Naming::Error(E::ExpectedString),
            ),
            (
                "field",
                Pos1::Dotted,
                true,
                Naming::Error(E::ExpectedString),
            ),
            ("resolver", Pos1::None, false, Naming::Error(E::NoType)),
            ("resolver", Pos1::None, true, Naming::Error(E::NoType)),
            ("resolver+default", Pos1::None, false, Naming::Default),
            ("resolver+default", Pos1::None, true, Naming::Key),
            ("resolver", Pos1::Str, false, Naming::Error(E::ExpectedType)),
            ("resolver", Pos1::Str, true, Naming::Error(E::ExpectedType)),
            ("resolver", Pos1::Type, false, Naming::Default),
            ("resolver", Pos1::Type, true, Naming::Key),
            ("resolver", Pos1::Dotted, false, Naming::Positional),
            ("resolver", Pos1::Dotted, true, Naming::Error(E::FieldTwice)),
        ];
        for &(rule, pos1, key, want) in rows {
            let rules: &[NameRule] = match rule {
                "field" => &[NameRule::RootField, NameRule::Helper],
                "resolver" => &[NameRule::Resolver {
                    default_type: false,
                }],
                _ => &[NameRule::Resolver { default_type: true }],
            };
            for &r in rules {
                assert_eq!(decide_naming(r, pos1, key), want, "{r:?} {pos1:?} {key}");
            }
            // A default type only changes the no-type rows.
            if rule == "resolver" && pos1 != Pos1::None {
                assert_eq!(
                    decide_naming(NameRule::Resolver { default_type: true }, pos1, key),
                    want
                );
            }
        }
    }

    /// `Split` in `spec/AttrArgs.tla` for every positional list of up to two
    /// symbols (21 rows).
    #[test]
    fn stream_agrees_with_the_model() {
        use MarkerSym::{Dotted, Str, Stream, Type};
        let syms = [Str, Type, Dotted, Stream];
        let mut lists: Vec<Vec<MarkerSym>> = vec![vec![]];
        for a in syms {
            lists.push(vec![a]);
            for b in syms {
                lists.push(vec![a, b]);
            }
        }
        assert_eq!(lists.len(), 21);
        for pos in &lists {
            // The model, transcribed (`Split`, then the first symbol as
            // `decide_naming` sees it).
            let want = match pos.as_slice() {
                [] => Ok((Pos1::None, false)),
                [Stream] => Ok((Pos1::None, true)),
                [a] => Ok((a.pos1(), false)),
                [a, Stream] if *a != Stream => Ok((a.pos1(), true)),
                [Stream, Stream] => Err(StreamError::Twice),
                _ => Err(StreamError::Form),
            };
            assert_eq!(decide_stream(pos), want, "{pos:?}");
            // `stream` is split off whenever it is given, and never left
            // as the name or type.
            if let Ok((p1, stream)) = decide_stream(pos) {
                assert_eq!(stream, pos.contains(&Stream), "{pos:?}");
                assert!(p1 != Pos1::Type || pos.first() == Some(&Type), "{pos:?}");
            }
        }
    }

    /// `Entity` in `spec/AttrArgs.tla` for every positional list of up to
    /// two symbols × `loader` × `loader_name` × default type (13 × 8 rows).
    #[test]
    fn entity_agrees_with_the_model() {
        use EntitySym::{Batch, Ident, Other};
        let syms = [Ident, Batch, Other];
        let mut lists: Vec<Vec<EntitySym>> = vec![vec![]];
        for a in syms {
            lists.push(vec![a]);
            for b in syms {
                lists.push(vec![a, b]);
            }
        }
        assert_eq!(lists.len(), 13);
        for pos in &lists {
            for bits in 0..8u8 {
                let (loader, loader_name, dflt) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
                // The model, transcribed.
                let form = match pos.as_slice() {
                    [] => Some((None, false)),
                    [Batch] => Some((None, true)),
                    [Ident] => Some((Some(EntityType::Positional), false)),
                    [Ident, Batch] => Some((Some(EntityType::Positional), true)),
                    _ => None,
                };
                let want = match form {
                    None => Err(EntityError::Form),
                    Some((None, _)) if !dflt => Err(EntityError::NoType),
                    Some((ty, batch)) => {
                        let ty = ty.unwrap_or(EntityType::Default);
                        if batch && loader {
                            Err(EntityError::BatchAndLoader)
                        } else if loader_name && !loader {
                            Err(EntityError::LoaderNameWithoutLoader)
                        } else if batch {
                            Ok((ty, EntityKind::Batch))
                        } else if loader {
                            Ok((ty, EntityKind::Loader))
                        } else {
                            Ok((ty, EntityKind::Single))
                        }
                    }
                };
                assert_eq!(
                    decide_entity(pos, loader, loader_name, dflt),
                    want,
                    "{pos:?} loader={loader} loader_name={loader_name} default={dflt}"
                );
                // The rules of the spec, directly.
                if let Ok((ty, kind)) = decide_entity(pos, loader, loader_name, dflt) {
                    assert_eq!(pos.contains(&Batch), kind == EntityKind::Batch);
                    assert!(!loader_name || kind == EntityKind::Loader);
                    assert_eq!(ty == EntityType::Default, !pos.contains(&Ident));
                }
            }
        }
    }
}
