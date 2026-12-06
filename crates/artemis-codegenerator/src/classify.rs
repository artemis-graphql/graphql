//! What a field becomes: a resolver method or a struct field, and which
//! builder call the generated registration makes for it.
//!
//! This is the one place the generator decides it, and it mirrors what
//! `artemis-server` verifies at startup with its default
//! `ResolverRequirements` (root fields and fields with arguments need a
//! resolver, federation `@external` fields never do), so that generated
//! code always starts. The decision table is `spec/Classification.tla`,
//! pinned row by row by `tests::classification_agrees_with_the_model` and,
//! against the real server, by `tests/requirements.rs`.

use crate::config::FieldMode;

/// What the planner knows about a field when it classifies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FieldFacts {
    /// The parent is a root operation type (query, mutation or
    /// subscription).
    pub(crate) root: bool,
    /// The field declares arguments.
    pub(crate) args: bool,
    /// The field is a federation `@external` field of a federation
    /// subgraph (`model::Field::external`, which is only ever set in one).
    pub(crate) external: bool,
}

/// What a field becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FieldRole {
    /// A method of the type's resolver trait, registered with `resolver`
    /// (or `resolver_async`).
    Method {
        /// Configured with `Config::resolve_async` (or
        /// `Config::list_stream_async`).
        is_async: bool,
        /// An async-list resolver (`Config::list_stream`): the method
        /// returns a stream of the list's items, registered with
        /// `list_stream` (or `list_stream_async`).
        stream: bool,
    },
    /// A field of the type's struct, served by the default property
    /// resolver.
    Property {
        /// The field declares arguments and is not `@external`: the server
        /// requires a resolver for it unless it is declared with
        /// `ServerBuilder::default_resolver`, which `register_schema` does.
        default_resolver: bool,
    },
}

impl FieldRole {
    /// A struct field (not a resolver method)?
    pub(crate) const fn is_property(self) -> bool {
        matches!(self, Self::Property { .. })
    }
}

/// Classify a field: roots are always methods (`property` on a root is a
/// configuration error, reported by `validate_config`), then the
/// configured mode, then "no arguments, or `@external`" is a struct field.
/// An async-list mode is always a method (on a field that is not a list,
/// or of the subscription root, it is a configuration error, reported by
/// `validate_config`).
pub(crate) const fn classify(facts: FieldFacts, mode: Option<FieldMode>) -> FieldRole {
    let method = FieldRole::Method {
        is_async: matches!(
            mode,
            Some(FieldMode::AsyncResolver | FieldMode::AsyncListStream)
        ),
        stream: matches!(
            mode,
            Some(FieldMode::ListStream | FieldMode::AsyncListStream)
        ),
    };
    if facts.root {
        return method;
    }
    match mode {
        Some(FieldMode::Property) => FieldRole::Property {
            default_resolver: facts.args && !facts.external,
        },
        None if !facts.args || facts.external => FieldRole::Property {
            default_resolver: false,
        },
        // Configured as a resolver or an async list, or a field with
        // arguments.
        Some(
            FieldMode::Resolver
            | FieldMode::AsyncResolver
            | FieldMode::ListStream
            | FieldMode::AsyncListStream,
        )
        | None => method,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where the field is (`root` in `spec/Classification.tla`; the query
    /// and mutation roots behave alike).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Parent {
        None,
        Query,
        Subscription,
    }

    /// `spec/Classification.tla`, transcribed: `Role`, `isAsync`,
    /// `streamed` and `defaulted` for one row, or `None` for a
    /// configuration error (`ConfigErr`).
    fn model(
        parent: Parent,
        args: bool,
        external: bool,
        list: bool,
        mode: Option<FieldMode>,
    ) -> Option<FieldRole> {
        let root = parent != Parent::None;
        let stream = matches!(
            mode,
            Some(FieldMode::ListStream | FieldMode::AsyncListStream)
        );
        if (root && mode == Some(FieldMode::Property))
            || (stream && (parent == Parent::Subscription || !list))
        {
            return None; // ConfigErr
        }
        let role_is_method = if root {
            true
        } else {
            match mode {
                Some(
                    FieldMode::Resolver
                    | FieldMode::AsyncResolver
                    | FieldMode::ListStream
                    | FieldMode::AsyncListStream,
                ) => true,
                Some(FieldMode::Property) => false,
                None => args && !external,
            }
        };
        Some(if role_is_method {
            FieldRole::Method {
                is_async: matches!(
                    mode,
                    Some(FieldMode::AsyncResolver | FieldMode::AsyncListStream)
                ),
                stream,
            }
        } else {
            FieldRole::Property {
                default_resolver: args && !external,
            }
        })
    }

    /// The server's default requirements (`check_required`), for the
    /// `RequiredIsRegistered` rule.
    fn server_requires(root: bool, args: bool, external: bool) -> bool {
        !external && (root || args)
    }

    #[test]
    fn classification_agrees_with_the_model() {
        let modes = [
            None,
            Some(FieldMode::Resolver),
            Some(FieldMode::AsyncResolver),
            Some(FieldMode::Property),
            Some(FieldMode::ListStream),
            Some(FieldMode::AsyncListStream),
        ];
        let mut rows = 0;
        for parent in [Parent::None, Parent::Query, Parent::Subscription] {
            for args in [false, true] {
                // `external` as the generator sees it: the directive in a
                // federation subgraph (spec: `ext /\ federated`).
                for external in [false, true] {
                    // The shape, as far as classification cares: a list
                    // (`[T!]!`, `[T]`) or not (`T!`, `T`).
                    for list in [false, true] {
                        for mode in modes {
                            rows += 1;
                            let root = parent != Parent::None;
                            let facts = FieldFacts {
                                root,
                                args,
                                external,
                            };
                            let Some(expected) = model(parent, args, external, list, mode) else {
                                continue; // rejected by validate_config
                            };
                            let role = classify(facts, mode);
                            assert_eq!(role, expected, "{facts:?} {mode:?}");
                            let registered = matches!(
                                role,
                                FieldRole::Method { .. }
                                    | FieldRole::Property {
                                        default_resolver: true
                                    }
                            );
                            assert!(
                                !server_requires(root, args, external) || registered,
                                "RequiredIsRegistered: {facts:?} {mode:?}"
                            );
                            // StreamHonoured / StreamOnlyLists.
                            let streamed = matches!(role, FieldRole::Method { stream: true, .. });
                            assert_eq!(
                                streamed,
                                mode.is_some_and(FieldMode::is_stream),
                                "{facts:?} {mode:?}"
                            );
                            assert!(!streamed || (list && parent != Parent::Subscription));
                        }
                    }
                }
            }
        }
        assert_eq!(rows, 3 * 2 * 2 * 2 * 6);
    }
}
