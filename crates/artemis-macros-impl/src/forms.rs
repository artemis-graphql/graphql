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
    pub(crate) const fn of(p: Option<&Positional>) -> Self {
        match p {
            None => Self::None,
            Some(Positional::Str(_)) => Self::Str,
            Some(Positional::Ident(_)) => Self::Type,
            Some(Positional::Dotted(_, _)) => Self::Dotted,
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
            Positional::Ident(id) if id == "stream" => Self::Stream,
            Positional::Ident(_) => Self::Type,
            Positional::Dotted(_, _) => Self::Dotted,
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

/// A positional argument of `#[entity]` or `#[entity_key]`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EntitySym {
    /// A type name (any identifier other than the keywords `batch` and `from_representation`).
    Ident,
    /// The `batch` keyword.
    Batch,
    /// The `from_representation` keyword.
    FromRepresentation,
    /// Anything else (`a.b`, `"x"`).
    Other,
}

impl EntitySym {
    pub(crate) fn of(p: &Positional) -> Self {
        match p.as_ident() {
            Some(i) if i == "batch" => Self::Batch,
            Some(i) if i == "from_representation" => Self::FromRepresentation,
            Some(_) => Self::Ident,
            None => Self::Other,
        }
    }
}

/// How an `#[entity]` function resolves.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EntityFnKind {
    /// `#[entity(T)]`: one representation per call.
    Single,
    /// `#[entity(T, batch)]`: every representation of a request at once.
    Batch,
}

/// How a declarative `#[entity]` on a `#[resolvers]` impl block or unit struct resolves.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EntityItemKind {
    /// `#[entity(T, key = "sku", loader = L)]` or `key = ["a", "b"]`.
    Loader,
    /// `#[entity(T, from_representation)]`.
    FromRepresentation,
}

/// Where the entity type comes from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EntityType {
    /// The first positional argument.
    Positional,
    /// The enclosing `#[resolvers(T)]`.
    Default,
}

/// Why `#[entity]` on a function is rejected.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EntityFnError {
    /// Not one of `T`, `T, batch` (or empty / `batch` with a default type).
    Form,
    /// No type and no default type.
    NoType,
    /// `from_representation` placed on a function.
    FromRepresentationOnFn,
    /// `loader` / `loader_name` placed on a `#[entity]` function.
    LoaderOnFn,
    /// `key` placed on a `#[entity]` function.
    KeyOnFn,
}

/// Boolean flags passed to the `#[entity]` decision tables.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct EntityFlags {
    pub(crate) loader: bool,
    pub(crate) loader_name: bool,
    pub(crate) key: bool,
    pub(crate) default_type: bool,
}

/// Decision table for `#[entity(...)]` on a function (method or free fn).
/// `pos` has at most two items (`Args::check` rejects more first).
pub(crate) fn decide_entity_fn(
    pos: &[EntitySym],
    flags: EntityFlags,
) -> Result<(EntityType, EntityFnKind), EntityFnError> {
    if pos.contains(&EntitySym::FromRepresentation) {
        return Err(EntityFnError::FromRepresentationOnFn);
    }
    if flags.loader || flags.loader_name {
        return Err(EntityFnError::LoaderOnFn);
    }
    if flags.key {
        return Err(EntityFnError::KeyOnFn);
    }
    let (ty, batch) = match pos {
        [] => (None, false),
        [EntitySym::Batch] => (None, true),
        [EntitySym::Ident] => (Some(EntityType::Positional), false),
        [EntitySym::Ident, EntitySym::Batch] => (Some(EntityType::Positional), true),
        _ => return Err(EntityFnError::Form),
    };
    let ty = match ty {
        Some(t) => t,
        None if flags.default_type => EntityType::Default,
        None => return Err(EntityFnError::NoType),
    };
    let kind = if batch {
        EntityFnKind::Batch
    } else {
        EntityFnKind::Single
    };
    Ok((ty, kind))
}

/// Why declarative `#[entity(...)]` on an `impl` block or unit `struct` is rejected.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EntityItemError {
    /// `batch` placed on an item rather than a function.
    BatchOnItem,
    /// Positional arguments are not `T`, `T, from_representation`, empty, or `from_representation`.
    Form,
    /// No type and no default type.
    NoType,
    /// `from_representation` combined with `loader`, `loader_name`, or `key`.
    FromRepresentationConflict,
    /// `loader = L` without `key = "..."` / `key = [...]`.
    LoaderWithoutKey,
    /// `key = ...` without `loader = L`.
    KeyWithoutLoader,
    /// `loader_name = "..."` without `loader = L`.
    LoaderNameWithoutLoader,
    /// Neither `loader = L, key = ...` nor `from_representation` was given.
    MissingMode,
}

/// Decision table for declarative `#[entity(...)]` on a `#[resolvers]` impl
/// block or unit struct. `pos` has at most two items (`Args::check` rejects more).
pub(crate) fn decide_entity_item(
    pos: &[EntitySym],
    flags: EntityFlags,
) -> Result<(EntityType, EntityItemKind), EntityItemError> {
    if pos.contains(&EntitySym::Batch) {
        return Err(EntityItemError::BatchOnItem);
    }
    let (ty, from_rep) = match pos {
        [] => (None, false),
        [EntitySym::FromRepresentation] => (None, true),
        [EntitySym::Ident] => (Some(EntityType::Positional), false),
        [EntitySym::Ident, EntitySym::FromRepresentation] => (Some(EntityType::Positional), true),
        _ => return Err(EntityItemError::Form),
    };
    let ty = match ty {
        Some(t) => t,
        None if flags.default_type => EntityType::Default,
        None => return Err(EntityItemError::NoType),
    };
    let kind = match (from_rep, flags.loader, flags.loader_name, flags.key) {
        (true, false, false, false) => EntityItemKind::FromRepresentation,
        (true, _, _, _) => return Err(EntityItemError::FromRepresentationConflict),
        (false, true, _, true) => EntityItemKind::Loader,
        (false, true, _, false) => return Err(EntityItemError::LoaderWithoutKey),
        (false, false, _, true) => return Err(EntityItemError::KeyWithoutLoader),
        (false, false, true, false) => return Err(EntityItemError::LoaderNameWithoutLoader),
        (false, false, false, false) => return Err(EntityItemError::MissingMode),
    };
    Ok((ty, kind))
}

/// Why `#[entity_key(...)]` on a function is rejected.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EntityKeyError {
    /// Positional argument is not a type name.
    Form,
    /// No type and no default type.
    NoType,
    /// Missing required `loader = L`.
    MissingLoader,
}

/// Decision table for `#[entity_key(...)]` on a function. `pos` has at most one
/// item (`Args::check` rejects more).
pub(crate) fn decide_entity_key(
    pos: &[EntitySym],
    loader: bool,
    default_type: bool,
) -> Result<EntityType, EntityKeyError> {
    let ty = match pos {
        [] => None,
        [EntitySym::Ident] => Some(EntityType::Positional),
        _ => return Err(EntityKeyError::Form),
    };
    let ty = match ty {
        Some(t) => t,
        None if default_type => EntityType::Default,
        None => return Err(EntityKeyError::NoType),
    };
    if !loader {
        return Err(EntityKeyError::MissingLoader);
    }
    Ok(ty)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_fn_decision_table() {
        let syms = [
            EntitySym::Ident,
            EntitySym::Batch,
            EntitySym::FromRepresentation,
            EntitySym::Other,
        ];
        let mut seqs: Vec<Vec<EntitySym>> = vec![vec![]];
        for &a in &syms {
            seqs.push(vec![a]);
            for &b in &syms {
                seqs.push(vec![a, b]);
            }
        }
        for pos in &seqs {
            for loader in [false, true] {
                for loader_name in [false, true] {
                    for key in [false, true] {
                        for dflt in [false, true] {
                            let res = decide_entity_fn(
                                pos,
                                EntityFlags {
                                    loader,
                                    loader_name,
                                    key,
                                    default_type: dflt,
                                },
                            );
                            if pos.contains(&EntitySym::FromRepresentation) {
                                assert_eq!(res, Err(EntityFnError::FromRepresentationOnFn));
                            } else if loader || loader_name {
                                assert_eq!(res, Err(EntityFnError::LoaderOnFn));
                            } else if key {
                                assert_eq!(res, Err(EntityFnError::KeyOnFn));
                            } else if let Ok((ty, kind)) = res {
                                // `batch` is never a type name and is always honoured.
                                assert_eq!(
                                    pos.contains(&EntitySym::Batch),
                                    kind == EntityFnKind::Batch
                                );
                                if !dflt {
                                    assert_eq!(ty, EntityType::Positional);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn entity_item_decision_table() {
        let syms = [
            EntitySym::Ident,
            EntitySym::Batch,
            EntitySym::FromRepresentation,
            EntitySym::Other,
        ];
        let mut seqs: Vec<Vec<EntitySym>> = vec![vec![]];
        for &a in &syms {
            seqs.push(vec![a]);
            for &b in &syms {
                seqs.push(vec![a, b]);
            }
        }
        for pos in &seqs {
            for loader in [false, true] {
                for loader_name in [false, true] {
                    for key in [false, true] {
                        for dflt in [false, true] {
                            let res = decide_entity_item(
                                pos,
                                EntityFlags {
                                    loader,
                                    loader_name,
                                    key,
                                    default_type: dflt,
                                },
                            );
                            if pos.contains(&EntitySym::Batch) {
                                assert_eq!(res, Err(EntityItemError::BatchOnItem));
                            } else if let Ok((ty, kind)) = res {
                                match kind {
                                    EntityItemKind::FromRepresentation => {
                                        assert!(pos.contains(&EntitySym::FromRepresentation));
                                        assert!(!loader && !loader_name && !key);
                                    }
                                    EntityItemKind::Loader => {
                                        assert!(!pos.contains(&EntitySym::FromRepresentation));
                                        assert!(loader && key);
                                    }
                                }
                                if !dflt {
                                    assert_eq!(ty, EntityType::Positional);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn entity_key_decision_table() {
        for pos in [
            vec![],
            vec![EntitySym::Ident],
            vec![EntitySym::Batch],
            vec![EntitySym::FromRepresentation],
            vec![EntitySym::Other],
        ] {
            for loader in [false, true] {
                for dflt in [false, true] {
                    let res = decide_entity_key(&pos, loader, dflt);
                    match (pos.as_slice(), loader, dflt) {
                        ([EntitySym::Ident], true, _) => {
                            assert_eq!(res, Ok(EntityType::Positional));
                        }
                        ([], true, true) => assert_eq!(res, Ok(EntityType::Default)),
                        ([EntitySym::Ident], false, _) | ([], false, true) => {
                            assert_eq!(res, Err(EntityKeyError::MissingLoader));
                        }
                        ([], _, false) => assert_eq!(res, Err(EntityKeyError::NoType)),
                        _ => assert_eq!(res, Err(EntityKeyError::Form)),
                    }
                }
            }
        }
    }
}
