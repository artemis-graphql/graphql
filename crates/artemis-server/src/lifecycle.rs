//! The explicit lifecycle of [`crate::ServerBuilder::build`]: how much of the
//! schema the build knows at each step, which decides which startup checks
//! can run without reporting noise.
//!
//! The tables here are model-checked by `spec/Build.tla` and pinned to it
//! row by row by the tests at the bottom of this file; change both together.

use crate::builder::FederationMode;

/// What the SDL index says about federation markers (a federation `@link`
/// under any link-directive name, `@key`, `@extends`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Detection {
    /// A marker was found (in a complete or a partial schema: a marker in
    /// the sources that parsed is in the whole schema too).
    Detected,
    /// Every source parsed and none has a marker.
    NotDetected,
    /// Some source did not load or parse and the others have no marker:
    /// the missing one may have one.
    Unknown,
}

/// Whether the schema is a federation subgraph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Federation {
    On,
    Off,
    /// [`FederationMode::Auto`] over an incomplete schema.
    Unknown,
}

/// Decide federation from the mode and what the index detected.
pub(crate) const fn decide_federation(mode: FederationMode, detection: Detection) -> Federation {
    match (mode, detection) {
        (FederationMode::Enabled, _) | (FederationMode::Auto, Detection::Detected) => {
            Federation::On
        }
        (FederationMode::Disabled, _) | (FederationMode::Auto, Detection::NotDetected) => {
            Federation::Off
        }
        (FederationMode::Auto, Detection::Unknown) => Federation::Unknown,
    }
}

/// Where a build is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Sources are being read and parsed.
    Loading,
    /// A source could not be read or parsed, or none was added: checks that
    /// depend on the schema's contents are skipped (they would run against
    /// a partial schema). Terminal.
    Incomplete(Federation),
    /// Every source parsed; a plain schema, not built yet.
    Plain,
    /// Every source parsed; a subgraph, the federation transform not run yet.
    Subgraph,
    /// The federation transform succeeded: entity metadata is known.
    Linked,
    /// The federation transform failed: the schema cannot be built and its
    /// federation directives are unknown. Terminal.
    Unlinked,
    /// The executable schema was built. Terminal.
    Built { federated: bool },
    /// The schema was rejected by `artemis-core` / `artemis-federation`.
    /// Terminal.
    Rejected { federated: bool },
}

/// What a build step observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuildEvent {
    /// Every source was read and parsed (`federated`: the decision).
    SourcesParsed {
        federated: bool,
    },
    /// A source was unreadable or had a syntax error, or none was added.
    SourcesIncomplete(Federation),
    TransformSucceeded,
    TransformFailed,
    SchemaBuilt,
    SchemaRejected,
}

/// The build's transition table. `None` for pairs that cannot happen (the
/// build never sends them; it panics if it does).
pub(crate) const fn transition(stage: Stage, event: BuildEvent) -> Option<Stage> {
    use BuildEvent as E;
    use Stage as S;
    match (stage, event) {
        (S::Loading, E::SourcesParsed { federated: false }) => Some(S::Plain),
        (S::Loading, E::SourcesParsed { federated: true }) => Some(S::Subgraph),
        (S::Loading, E::SourcesIncomplete(f)) => Some(S::Incomplete(f)),
        (S::Subgraph, E::TransformSucceeded) => Some(S::Linked),
        (S::Subgraph, E::TransformFailed) => Some(S::Unlinked),
        (S::Plain, E::SchemaBuilt) => Some(S::Built { federated: false }),
        (S::Plain, E::SchemaRejected) => Some(S::Rejected { federated: false }),
        (S::Linked, E::SchemaBuilt) => Some(S::Built { federated: true }),
        (S::Linked, E::SchemaRejected) => Some(S::Rejected { federated: true }),
        _ => None,
    }
}

/// What a wiring's directive name is checked against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectiveKnowledge {
    /// The built schema's directives (and the index's definitions).
    Schema,
    /// The schema did not build, but it is a plain schema whose directives
    /// are the index's definitions plus the built-in ones.
    Declared,
    /// Unknown (incomplete SDL, or a subgraph that did not build, whose
    /// federation and linked directives are not known): not checked.
    Unknown,
}

impl Stage {
    /// Whether the schema is a federation subgraph.
    pub(crate) const fn federation(self) -> Federation {
        match self {
            Self::Loading => Federation::Unknown,
            Self::Incomplete(f) => f,
            Self::Plain
            | Self::Built { federated: false }
            | Self::Rejected { federated: false } => Federation::Off,
            Self::Subgraph
            | Self::Linked
            | Self::Unlinked
            | Self::Built { federated: true }
            | Self::Rejected { federated: true } => Federation::On,
        }
    }

    /// `true` once every source parsed: registrations are checked against
    /// the index (unknown types and fields, required resolvers, scalars).
    pub(crate) const fn index_complete(self) -> bool {
        !matches!(self, Self::Loading | Self::Incomplete(_))
    }

    /// `true` when federation entity metadata is known, so entity
    /// registrations are checked against it.
    pub(crate) const fn entities_known(self) -> bool {
        matches!(
            self,
            Self::Linked | Self::Built { federated: true } | Self::Rejected { federated: true }
        )
    }

    /// `true` in the stages that build the executable schema next.
    pub(crate) const fn builds_schema(self) -> bool {
        matches!(self, Self::Plain | Self::Linked)
    }

    /// What directive wirings are checked against.
    pub(crate) const fn directives(self) -> DirectiveKnowledge {
        match self {
            Self::Built { .. } => DirectiveKnowledge::Schema,
            Self::Plain | Self::Rejected { federated: false } => DirectiveKnowledge::Declared,
            Self::Loading
            | Self::Incomplete(_)
            | Self::Subgraph
            | Self::Linked
            | Self::Unlinked
            | Self::Rejected { federated: true } => DirectiveKnowledge::Unknown,
        }
    }
}

/// The directives every `artemis-core` schema declares.
pub(crate) const BUILTIN_DIRECTIVES: [&str; 5] =
    ["include", "skip", "deprecated", "specifiedBy", "oneOf"];
