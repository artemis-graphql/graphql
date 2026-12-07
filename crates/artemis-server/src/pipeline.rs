//! The explicit instrumentation pipeline of a built [`crate::Server`]: which
//! persisted-operations setters [`crate::ServerBuilder::build`] accepts, what
//! the assembled instrumentation list is made of, what the server says about
//! it, and which route a request takes through it.
//!
//! Before this module the pipeline was five values derived in three places
//! (`has_request_hooks`, `has_custom_instrumentations`,
//! `has_federated_tracing`, and the `persisted_operations` and
//! `document_cache` options), added by three pull requests, and
//! `Server::execute`, `execution_request` and
//! `Server::handles_persisted_requests` each reconstructed the case they
//! needed from them. `has_request_hooks` counted federated tracing as an
//! instrumentation that can resolve a request without `query` text (bug P-1
//! in `spec/README.md`).
//!
//! The tables here are model-checked by `spec/Pipeline.tla` and pinned to it
//! row by row by the tests at the bottom of this file; change both together.

/// The persisted-operations setters as `build` sees them:
/// [`crate::ServerBuilder::persisted_operations`] (`explicit`),
/// [`crate::ServerBuilder::trusted_operations`] and
/// [`crate::ServerBuilder::automatic_persisted_queries`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrustedSetting {
    None,
    /// [`artemis_core::TrustedOperationsConfig::allow_list`] (and `_store`).
    AllowList,
    /// [`artemis_core::TrustedOperationsConfig::permissive`] (and `_store`).
    Permissive,
}

/// What `build` installs for persisted operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PersistedDecision {
    Off,
    /// The caller's own `PersistedOperations` instance.
    Explicit,
    Trusted,
    Apq,
    /// A permissive trusted store with APQ fallback.
    TrustedAndApq,
    /// `persisted_operations` together with `trusted_operations` or
    /// `automatic_persisted_queries`: `INVALID_PERSISTED_OPERATIONS`.
    RejectExplicitCombined,
    /// An allow-list with APQ: `INVALID_PERSISTED_OPERATIONS`.
    RejectAllowListWithApq,
}

/// Decide the persisted-operations configuration (`DecidePersisted` in
/// `spec/Pipeline.tla`).
pub(crate) const fn decide_persisted(
    explicit: bool,
    trusted: TrustedSetting,
    apq: bool,
) -> PersistedDecision {
    match (explicit, trusted, apq) {
        (true, TrustedSetting::None, false) => PersistedDecision::Explicit,
        (true, _, _) => PersistedDecision::RejectExplicitCombined,
        (false, TrustedSetting::AllowList, true) => PersistedDecision::RejectAllowListWithApq,
        (false, TrustedSetting::Permissive, true) => PersistedDecision::TrustedAndApq,
        (false, TrustedSetting::AllowList | TrustedSetting::Permissive, false) => {
            PersistedDecision::Trusted
        }
        (false, TrustedSetting::None, true) => PersistedDecision::Apq,
        (false, TrustedSetting::None, false) => PersistedDecision::Off,
    }
}

/// What the instrumentations the caller installed
/// ([`crate::ServerBuilder::instrumentation`] and `instrumentation_arc`)
/// observe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserHooks {
    None,
    /// At least one, none with a `REQUEST`-phase hook.
    Observing,
    /// At least one with a `REQUEST`-phase hook: it may resolve a request
    /// without `query` text (`RequestContext::set_query`).
    Request,
}

/// The assembled instrumentation list, outermost first: federated tracing,
/// persisted operations, the document cache, then the caller's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pipeline {
    /// Nothing installed: `artemis-core`'s uninstrumented path.
    Bare,
    /// Only the built-in document cache.
    Cached,
    /// Built-in persisted operations (and possibly the document cache),
    /// nothing else: `Server::execute` resolves persisted requests before
    /// the instrumentation chain (the fast path), since no other hook would
    /// observe the request.
    Persisted,
    /// Federated tracing or the caller's instrumentations (with any of the
    /// built-ins): every request runs the whole chain.
    Instrumented {
        persisted: bool,
        tracing: bool,
        user: UserHooks,
    },
}

/// Which instrumentations `build` installs (`Assemble` in
/// `spec/Pipeline.tla`).
pub(crate) const fn assemble(
    tracing: bool,
    persisted: bool,
    cache: bool,
    user: UserHooks,
) -> Pipeline {
    if tracing || !matches!(user, UserHooks::None) {
        Pipeline::Instrumented {
            persisted,
            tracing,
            user,
        }
    } else if persisted {
        Pipeline::Persisted
    } else if cache {
        Pipeline::Cached
    } else {
        Pipeline::Bare
    }
}

/// The route [`crate::Server::execute`] starts a request on.
/// [`crate::Server::subscribe`] and [`crate::Server::execute_incremental`]
/// always take [`Route::Full`]: the full route is the reference the fast
/// path must agree with, so they lose only its speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    /// Ask the persisted operations first (`__resolve_for_server`): answer,
    /// execute a validated document or a plain query with only the built-ins
    /// it needs, or fall back to [`Route::Full`].
    Resolve,
    /// The whole instrumentation list.
    Full,
}

impl Pipeline {
    /// The route `Server::execute` starts a request on (`RouteOf` in
    /// `spec/Pipeline.tla`).
    #[inline]
    pub(crate) const fn execute_route(self) -> Route {
        match self {
            Self::Persisted => Route::Resolve,
            Self::Bare | Self::Cached | Self::Instrumented { .. } => Route::Full,
        }
    }

    /// An installed instrumentation may resolve a request without `query`
    /// text: the built-in persisted operations, or a caller's `REQUEST`-phase
    /// hook. Federated tracing has a `REQUEST` hook but never does.
    #[inline]
    pub(crate) const fn handles_persisted_requests(self) -> bool {
        match self {
            Self::Persisted => true,
            Self::Instrumented {
                persisted, user, ..
            } => persisted || matches!(user, UserHooks::Request),
            Self::Bare | Self::Cached => false,
        }
    }

    /// The full route copies the request's `extensions` into the
    /// `ExecutionRequest`: an installed instrumentation can read them (the
    /// document cache never does).
    #[inline]
    pub(crate) const fn copies_extensions(self) -> bool {
        matches!(self, Self::Persisted | Self::Instrumented { .. })
    }

    /// Federated tracing is installed.
    #[inline]
    pub(crate) const fn has_federated_tracing(self) -> bool {
        matches!(self, Self::Instrumented { tracing: true, .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRUSTED: [TrustedSetting; 3] = [
        TrustedSetting::None,
        TrustedSetting::AllowList,
        TrustedSetting::Permissive,
    ];
    const USERS: [UserHooks; 3] = [UserHooks::None, UserHooks::Observing, UserHooks::Request];

    /// `DecidePersisted(explicit, trusted, apq)` in `spec/Pipeline.tla`, all
    /// 12 rows.
    #[test]
    fn decide_persisted_agrees_with_the_model() {
        use PersistedDecision as D;
        use TrustedSetting as T;
        #[rustfmt::skip]
        let rows: [(bool, TrustedSetting, bool, PersistedDecision); 12] = [
            (false, T::None,       false, D::Off),
            (false, T::None,       true,  D::Apq),
            (false, T::AllowList,  false, D::Trusted),
            (false, T::AllowList,  true,  D::RejectAllowListWithApq),
            (false, T::Permissive, false, D::Trusted),
            (false, T::Permissive, true,  D::TrustedAndApq),
            (true,  T::None,       false, D::Explicit),
            (true,  T::None,       true,  D::RejectExplicitCombined),
            (true,  T::AllowList,  false, D::RejectExplicitCombined),
            (true,  T::AllowList,  true,  D::RejectExplicitCombined),
            (true,  T::Permissive, false, D::RejectExplicitCombined),
            (true,  T::Permissive, true,  D::RejectExplicitCombined),
        ];
        let mut seen = 0;
        for explicit in [false, true] {
            for trusted in TRUSTED {
                for apq in [false, true] {
                    let want = rows
                        .iter()
                        .find(|r| r.0 == explicit && r.1 == trusted && r.2 == apq)
                        .expect("a row per input")
                        .3;
                    let got = decide_persisted(explicit, trusted, apq);
                    assert_eq!(got, want, "{explicit} {trusted:?} {apq}");
                    seen += 1;
                }
            }
        }
        assert_eq!(seen, rows.len());
    }

    /// `Assemble`, `RouteOf`, `Handles`, `CopiesExtensions` and `Tracing` in
    /// `spec/Pipeline.tla`, for all 24 inputs.
    #[test]
    fn assemble_and_queries_agree_with_the_model() {
        for tracing in [false, true] {
            for persisted in [false, true] {
                for cache in [false, true] {
                    for user in USERS {
                        let p = assemble(tracing, persisted, cache, user);
                        let instrumented = tracing || user != UserHooks::None;
                        let want = if instrumented {
                            Pipeline::Instrumented {
                                persisted,
                                tracing,
                                user,
                            }
                        } else if persisted {
                            Pipeline::Persisted
                        } else if cache {
                            Pipeline::Cached
                        } else {
                            Pipeline::Bare
                        };
                        let row = format!("{tracing} {persisted} {cache} {user:?}");
                        assert_eq!(p, want, "{row}");
                        // The fast path only when nothing but built-in
                        // persisted operations and the cache is installed.
                        let fast = persisted && !instrumented;
                        assert_eq!(p.execute_route() == Route::Resolve, fast, "{row}");
                        assert_eq!(
                            p.handles_persisted_requests(),
                            persisted || user == UserHooks::Request,
                            "{row}"
                        );
                        assert_eq!(p.copies_extensions(), persisted || instrumented, "{row}");
                        assert_eq!(p.has_federated_tracing(), tracing, "{row}");
                    }
                }
            }
        }
    }

    struct Observing;
    impl artemis_core::Instrumentation for Observing {
        fn phases(&self) -> artemis_core::InstrumentationPhases {
            artemis_core::InstrumentationPhases::FIELD
        }
    }
    struct RequestHook;
    impl artemis_core::Instrumentation for RequestHook {
        fn phases(&self) -> artemis_core::InstrumentationPhases {
            artemis_core::InstrumentationPhases::REQUEST
        }
    }

    /// `build` stores the pipeline `assemble` describes, and the list it
    /// installs is that pipeline's (`ListOf` in `spec/Pipeline.tla`): the
    /// value the routes read cannot disagree with what runs.
    #[test]
    fn build_installs_the_pipeline_it_records() {
        for tracing in [false, true] {
            for persisted in [false, true] {
                for cache in [false, true] {
                    for user in USERS {
                        let mut b = crate::Server::builder()
                            .sdl("type Query { a: Int }")
                            .query("a", |_| Ok(1))
                            .federated_tracing(tracing);
                        if persisted {
                            b = b.automatic_persisted_queries(artemis_core::ApqConfig::default());
                        }
                        if !cache {
                            b = b.document_cache(None);
                        }
                        b = match user {
                            UserHooks::None => b,
                            UserHooks::Observing => b.instrumentation(Observing),
                            UserHooks::Request => {
                                b.instrumentation(Observing).instrumentation(RequestHook)
                            }
                        };
                        let server = b.build().expect("valid server");
                        let inner = server.inner();
                        let row = format!("{tracing} {persisted} {cache} {user:?}");
                        assert_eq!(
                            inner.pipeline,
                            assemble(tracing, persisted, cache, user),
                            "{row}"
                        );
                        let users = match user {
                            UserHooks::None => 0,
                            UserHooks::Observing => 1,
                            UserHooks::Request => 2,
                        };
                        let len = usize::from(tracing)
                            + usize::from(persisted)
                            + usize::from(cache)
                            + users;
                        assert_eq!(
                            inner.instrumentations.as_ref().map_or(0, |l| l.len()),
                            len,
                            "{row}"
                        );
                        assert_eq!(inner.persisted_operations.is_some(), persisted, "{row}");
                        assert_eq!(inner.document_cache.is_some(), cache, "{row}");
                        assert_eq!(server.has_instrumentations(), len > 0, "{row}");
                    }
                }
            }
        }
    }
}
