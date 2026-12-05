//! The federation spec catalog: which directives and types each federation
//! version defines, how they are named in a given subgraph (imported,
//! renamed, or namespaced), and their SDL definitions.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use crate::error::{Diagnostic, ErrorCode};
use crate::link::{Link, Links, Version};

/// The federation spec identity URL (without version).
pub const FEDERATION_SPEC_IDENTITY: &str = "https://specs.apollo.dev/federation";

/// Oldest federation v2 version supported.
pub const MIN_FEDERATION_VERSION: Version = Version::new(2, 0);

/// Newest federation version this crate knows how to define.
pub const MAX_FEDERATION_VERSION: Version = Version::new(2, 11);

/// A federation directive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FederationDirective {
    /// `@key`.
    Key,
    /// `@requires`.
    Requires,
    /// `@provides`.
    Provides,
    /// `@external`.
    External,
    /// `@tag`.
    Tag,
    /// `@extends`.
    Extends,
    /// `@shareable`.
    Shareable,
    /// `@inaccessible`.
    Inaccessible,
    /// `@override`.
    Override,
    /// `@composeDirective` (v2.1+).
    ComposeDirective,
    /// `@interfaceObject` (v2.3+).
    InterfaceObject,
    /// `@authenticated` (v2.5+).
    Authenticated,
    /// `@requiresScopes` (v2.5+).
    RequiresScopes,
    /// `@policy` (v2.6+).
    Policy,
    /// `@context` (v2.8+).
    Context,
    /// `@fromContext` (v2.8+).
    FromContext,
    /// `@cost` (v2.9+).
    Cost,
    /// `@listSize` (v2.9+).
    ListSize,
}

impl FederationDirective {
    /// Every federation directive, in definition order.
    pub const ALL: [Self; 18] = [
        Self::Key,
        Self::Requires,
        Self::Provides,
        Self::External,
        Self::Tag,
        Self::Extends,
        Self::Shareable,
        Self::Inaccessible,
        Self::Override,
        Self::ComposeDirective,
        Self::InterfaceObject,
        Self::Authenticated,
        Self::RequiresScopes,
        Self::Policy,
        Self::Context,
        Self::FromContext,
        Self::Cost,
        Self::ListSize,
    ];

    /// The directive's spec name (without `@`).
    pub const fn spec_name(self) -> &'static str {
        match self {
            Self::Key => "key",
            Self::Requires => "requires",
            Self::Provides => "provides",
            Self::External => "external",
            Self::Tag => "tag",
            Self::Extends => "extends",
            Self::Shareable => "shareable",
            Self::Inaccessible => "inaccessible",
            Self::Override => "override",
            Self::ComposeDirective => "composeDirective",
            Self::InterfaceObject => "interfaceObject",
            Self::Authenticated => "authenticated",
            Self::RequiresScopes => "requiresScopes",
            Self::Policy => "policy",
            Self::Context => "context",
            Self::FromContext => "fromContext",
            Self::Cost => "cost",
            Self::ListSize => "listSize",
        }
    }

    /// The first federation version defining this directive.
    pub const fn min_version(self) -> Version {
        match self {
            Self::ComposeDirective => Version::new(2, 1),
            Self::InterfaceObject => Version::new(2, 3),
            Self::Authenticated | Self::RequiresScopes => Version::new(2, 5),
            Self::Policy => Version::new(2, 6),
            Self::Context | Self::FromContext => Version::new(2, 8),
            Self::Cost | Self::ListSize => Version::new(2, 9),
            _ => Version::new(2, 0),
        }
    }

    /// Whether this directive exists in federation v1 (no `@link`).
    const fn in_fed1(self) -> bool {
        matches!(
            self,
            Self::Key
                | Self::Requires
                | Self::Provides
                | Self::External
                | Self::Tag
                | Self::Extends
        )
    }

    fn from_spec_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.spec_name() == name)
    }
}

/// A federation spec type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FederationType {
    /// `FieldSet` (`_FieldSet` in fed v1).
    FieldSet,
    /// `Scope` (v2.5+).
    Scope,
    /// `Policy` (v2.6+).
    Policy,
    /// `ContextFieldValue` (v2.8+).
    ContextFieldValue,
}

impl FederationType {
    /// Every federation type.
    pub const ALL: [Self; 4] = [
        Self::FieldSet,
        Self::Scope,
        Self::Policy,
        Self::ContextFieldValue,
    ];

    /// The type's spec name.
    pub const fn spec_name(self) -> &'static str {
        match self {
            Self::FieldSet => "FieldSet",
            Self::Scope => "Scope",
            Self::Policy => "Policy",
            Self::ContextFieldValue => "ContextFieldValue",
        }
    }

    /// The first federation version defining this type.
    pub const fn min_version(self) -> Version {
        match self {
            Self::FieldSet => Version::new(2, 0),
            Self::Scope => Version::new(2, 5),
            Self::Policy => Version::new(2, 6),
            Self::ContextFieldValue => Version::new(2, 8),
        }
    }

    fn from_spec_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.spec_name() == name)
    }
}

/// Whether the subgraph links the federation spec: the outcome of `@link`
/// resolution (`spec/LinkResolution.tla`). A version and its link exist
/// together or not at all.
#[derive(Debug, Clone)]
enum Linkage {
    /// No federation `@link`: a federation v1 subgraph.
    V1,
    /// `@link(url: ".../federation/vX.Y")`.
    V2 { version: Version, link: Link },
}

/// How this subgraph uses federation: its version and the local names of
/// every federation element.
#[derive(Debug, Clone)]
pub struct FederationSpec {
    linkage: Linkage,
    /// The local name of the link directive, which is also the link spec's
    /// namespace (`link__Import`): both come from the link spec's `as:`.
    link_directive: String,
    directives: HashMap<FederationDirective, String>,
    types: HashMap<FederationType, String>,
}

impl FederationSpec {
    /// Resolve the federation spec from the subgraph's links.
    ///
    /// With no federation `@link`, the subgraph is a federation v1 subgraph
    /// whose directives are unprefixed (`@key`) and whose field set scalar is
    /// `_FieldSet`.
    #[allow(clippy::too_many_lines)]
    pub fn from_links(links: &Links) -> Result<Self, Vec<Diagnostic>> {
        let mut diagnostics = Vec::new();
        let mut fed_links = links.find(FEDERATION_SPEC_IDENTITY);
        let link = fed_links.next().cloned();
        if fed_links.next().is_some() {
            diagnostics.push(Diagnostic::new(
                ErrorCode::DuplicateFederationLink,
                "The federation spec may only be @link-ed once",
            ));
        }
        let Some(link) = link else {
            let directives = FederationDirective::ALL
                .into_iter()
                .filter(|d| d.in_fed1())
                .map(|d| (d, d.spec_name().to_owned()))
                .collect();
            let types = HashMap::from([(FederationType::FieldSet, "_FieldSet".to_owned())]);
            return if diagnostics.is_empty() {
                Ok(Self {
                    linkage: Linkage::V1,
                    link_directive: links.directive_name.clone(),
                    directives,
                    types,
                })
            } else {
                Err(diagnostics)
            };
        };

        let version = match link.url.version {
            Some(v) if v.major == 2 && v <= MAX_FEDERATION_VERSION => v,
            Some(v) => {
                diagnostics.push(Diagnostic::new(
                    ErrorCode::UnknownFederationLinkVersion,
                    format!(
                        "Unsupported federation version {v}: supported versions are \
                         {MIN_FEDERATION_VERSION} to {MAX_FEDERATION_VERSION}"
                    ),
                ));
                return Err(diagnostics);
            }
            None => {
                diagnostics.push(Diagnostic::new(
                    ErrorCode::UnknownFederationLinkVersion,
                    format!("Federation @link url \"{}\" has no version", link.url.url),
                ));
                return Err(diagnostics);
            }
        };

        for imp in &link.imports {
            let known = if let Some(name) = imp.name.strip_prefix('@') {
                FederationDirective::from_spec_name(name).map(FederationDirective::min_version)
            } else {
                FederationType::from_spec_name(&imp.name).map(FederationType::min_version)
            };
            match known {
                Some(min) if min <= version => {}
                Some(min) => diagnostics.push(Diagnostic::new(
                    ErrorCode::UnknownFederationImport,
                    format!(
                        "Cannot import \"{}\": it requires federation {min} but the schema \
                         links federation {version}",
                        imp.name
                    ),
                )),
                None => diagnostics.push(Diagnostic::new(
                    ErrorCode::UnknownFederationImport,
                    format!(
                        "Cannot import unknown element \"{}\" from federation {version}",
                        imp.name
                    ),
                )),
            }
        }

        let directives = FederationDirective::ALL
            .into_iter()
            .filter(|d| d.min_version() <= version)
            .map(|d| (d, link.directive_name(d.spec_name())))
            .collect();
        let types = FederationType::ALL
            .into_iter()
            .filter(|t| t.min_version() <= version)
            .map(|t| (t, link.type_name(t.spec_name())))
            .collect();

        if diagnostics.is_empty() {
            Ok(Self {
                linkage: Linkage::V2 { version, link },
                link_directive: links.directive_name.clone(),
                directives,
                types,
            })
        } else {
            Err(diagnostics)
        }
    }

    /// The linked federation version, or `None` for a federation v1 subgraph.
    pub const fn version(&self) -> Option<Version> {
        match self.linkage {
            Linkage::V1 => None,
            Linkage::V2 { version, .. } => Some(version),
        }
    }

    /// `true` for federation v2 subgraphs (those that `@link` the federation spec).
    pub const fn is_fed2(&self) -> bool {
        matches!(self.linkage, Linkage::V2 { .. })
    }

    /// The federation `@link`, if any.
    pub const fn link(&self) -> Option<&Link> {
        match &self.linkage {
            Linkage::V1 => None,
            Linkage::V2 { link, .. } => Some(link),
        }
    }

    /// The local name of the `@link` directive.
    pub fn link_directive_name(&self) -> &str {
        &self.link_directive
    }

    /// The local name of federation directive `d`, or `None` if this
    /// version does not define it.
    pub fn directive_name(&self, d: FederationDirective) -> Option<&str> {
        self.directives.get(&d).map(String::as_str)
    }

    /// The local name of federation type `t`, or `None` if this version
    /// does not define it.
    pub fn type_name(&self, t: FederationType) -> Option<&str> {
        self.types.get(&t).map(String::as_str)
    }

    /// The federation directive a local directive name refers to.
    pub fn directive_for_local_name(&self, local: &str) -> Option<FederationDirective> {
        self.directives
            .iter()
            .find_map(|(d, n)| (n == local).then_some(*d))
    }

    /// If `local` is the bare spec name of a federation directive this
    /// subgraph did not import (`@key` in a fed2 schema importing nothing),
    /// return that directive.
    pub fn unimported_spec_directive(&self, local: &str) -> Option<FederationDirective> {
        let d = FederationDirective::from_spec_name(local)?;
        let name = self.directive_name(d)?;
        (name != local).then_some(d)
    }

    /// SDL definitions for the link spec (fed v2 only) and every federation
    /// directive and type of this version, skipping any name in `existing`
    /// (elements the user defined themselves).
    pub fn definitions_sdl(&self, existing: &HashSet<String>) -> String {
        let mut out = String::with_capacity(2048);
        let mut emit = |name: &str, sdl: String| {
            if !existing.contains(name) {
                out.push_str(&sdl);
                out.push('\n');
            }
        };

        if self.is_fed2() {
            let ns = &self.link_directive;
            emit(&format!("{ns}__Import"), format!("scalar {ns}__Import"));
            emit(
                &format!("{ns}__Purpose"),
                format!(
                    "enum {ns}__Purpose {{\n  \"\"\"`SECURITY` features provide metadata necessary to securely resolve fields.\"\"\"\n  SECURITY\n  \"\"\"`EXECUTION` features provide metadata necessary for operation execution.\"\"\"\n  EXECUTION\n}}"
                ),
            );
            let link = &self.link_directive;
            emit(
                &format!("@{link}"),
                format!(
                    "directive @{link}(url: String, as: String, for: {ns}__Purpose, import: [{ns}__Import]) repeatable on SCHEMA"
                ),
            );
        }

        for t in FederationType::ALL {
            if let Some(name) = self.type_name(t) {
                emit(name, format!("scalar {name}"));
            }
        }

        let field_set = self
            .type_name(FederationType::FieldSet)
            .unwrap_or("FieldSet")
            .to_owned();
        let version = self.version().unwrap_or(Version::new(1, 0));
        for d in FederationDirective::ALL {
            let Some(name) = self.directive_name(d) else {
                continue;
            };
            let mut sdl = String::with_capacity(128);
            let _ = write!(sdl, "directive @{name}");
            let body = self.directive_signature(d, &field_set, version);
            sdl.push_str(&body);
            emit(&format!("@{name}"), sdl);
        }
        out
    }

    fn directive_signature(
        &self,
        d: FederationDirective,
        field_set: &str,
        version: Version,
    ) -> String {
        const TAG_LOCATIONS: &str = "FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION";
        const AUTH_LOCATIONS: &str = "FIELD_DEFINITION | OBJECT | INTERFACE | SCALAR | ENUM";
        let fed2 = self.is_fed2();
        let ty = |t: FederationType| self.type_name(t).unwrap_or(t.spec_name()).to_owned();
        match d {
            FederationDirective::Key if fed2 => format!(
                "(fields: {field_set}!, resolvable: Boolean = true) repeatable on OBJECT | INTERFACE"
            ),
            FederationDirective::Key => {
                format!("(fields: {field_set}!) repeatable on OBJECT | INTERFACE")
            }
            FederationDirective::Requires | FederationDirective::Provides => {
                format!("(fields: {field_set}!) on FIELD_DEFINITION")
            }
            FederationDirective::External if fed2 => {
                "(reason: String) on OBJECT | FIELD_DEFINITION".to_owned()
            }
            FederationDirective::External => " on FIELD_DEFINITION".to_owned(),
            FederationDirective::Tag if fed2 && version >= Version::new(2, 6) => {
                format!("(name: String!) repeatable on {TAG_LOCATIONS} | SCHEMA")
            }
            FederationDirective::Tag => format!("(name: String!) repeatable on {TAG_LOCATIONS}"),
            FederationDirective::Extends => " on OBJECT | INTERFACE".to_owned(),
            FederationDirective::Shareable if version >= Version::new(2, 2) => {
                " repeatable on OBJECT | FIELD_DEFINITION".to_owned()
            }
            FederationDirective::Shareable => " on OBJECT | FIELD_DEFINITION".to_owned(),
            FederationDirective::Inaccessible => format!(" on {TAG_LOCATIONS}"),
            FederationDirective::Override if version >= Version::new(2, 7) => {
                "(from: String!, label: String) on FIELD_DEFINITION".to_owned()
            }
            FederationDirective::Override => "(from: String!) on FIELD_DEFINITION".to_owned(),
            FederationDirective::ComposeDirective => {
                "(name: String!) repeatable on SCHEMA".to_owned()
            }
            FederationDirective::InterfaceObject => " on OBJECT".to_owned(),
            FederationDirective::Authenticated => format!(" on {AUTH_LOCATIONS}"),
            FederationDirective::RequiresScopes => format!(
                "(scopes: [[{}!]!]!) on {AUTH_LOCATIONS}",
                ty(FederationType::Scope)
            ),
            FederationDirective::Policy => format!(
                "(policies: [[{}!]!]!) on {AUTH_LOCATIONS}",
                ty(FederationType::Policy)
            ),
            FederationDirective::Context => {
                "(name: String!) repeatable on INTERFACE | OBJECT | UNION".to_owned()
            }
            FederationDirective::FromContext => format!(
                "(field: {}) on ARGUMENT_DEFINITION",
                ty(FederationType::ContextFieldValue)
            ),
            FederationDirective::Cost => "(weight: Int!) on ARGUMENT_DEFINITION | ENUM | FIELD_DEFINITION | INPUT_FIELD_DEFINITION | OBJECT | SCALAR".to_owned(),
            FederationDirective::ListSize => "(assumedSize: Int, slicingArguments: [String!], sizedFields: [String!], requireOneSlicingArgument: Boolean = true) on FIELD_DEFINITION".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use artemis_parser as ast;

    use super::*;

    fn spec(sdl: &str) -> Result<FederationSpec, Vec<Diagnostic>> {
        let doc = ast::parse_type_system(sdl).into_result().unwrap();
        let mut diags = Vec::new();
        let links = Links::collect(std::slice::from_ref(&doc), &mut diags);
        assert!(diags.is_empty(), "{diags:?}");
        FederationSpec::from_links(&links)
    }

    #[test]
    fn fed1_without_link() {
        let s = spec("type Query { a: Int }").unwrap();
        assert!(!s.is_fed2());
        assert_eq!(s.directive_name(FederationDirective::Key), Some("key"));
        assert_eq!(s.directive_name(FederationDirective::Shareable), None);
        assert_eq!(s.type_name(FederationType::FieldSet), Some("_FieldSet"));
        let defs = s.definitions_sdl(&HashSet::new());
        assert!(defs.contains("scalar _FieldSet"));
        assert!(
            defs.contains("directive @key(fields: _FieldSet!) repeatable on OBJECT | INTERFACE")
        );
        assert!(!defs.contains("@link"));
    }

    #[test]
    fn fed2_version_detection_and_names() {
        let s = spec(
            r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key", "FieldSet"])"#,
        )
        .unwrap();
        assert_eq!(s.version(), Some(Version::new(2, 3)));
        assert_eq!(s.directive_name(FederationDirective::Key), Some("key"));
        assert_eq!(
            s.directive_name(FederationDirective::Shareable),
            Some("federation__shareable")
        );
        assert_eq!(
            s.directive_name(FederationDirective::InterfaceObject),
            Some("federation__interfaceObject")
        );
        assert_eq!(s.directive_name(FederationDirective::Authenticated), None);
        assert_eq!(s.type_name(FederationType::FieldSet), Some("FieldSet"));
        assert_eq!(
            s.directive_for_local_name("federation__requires"),
            Some(FederationDirective::Requires)
        );
        assert_eq!(
            s.unimported_spec_directive("shareable"),
            Some(FederationDirective::Shareable)
        );
        assert_eq!(s.unimported_spec_directive("key"), None);
        let defs = s.definitions_sdl(&HashSet::new());
        assert!(defs.contains(
            "directive @key(fields: FieldSet!, resolvable: Boolean = true) repeatable on OBJECT | INTERFACE"
        ));
        assert!(defs.contains("directive @federation__shareable repeatable on OBJECT"));
        assert!(defs.contains("directive @link(url: String"));
        assert!(defs.contains("scalar link__Import"));
        // The generated definitions are valid SDL.
        ast::parse_type_system(&defs).into_result().unwrap();
    }

    #[test]
    fn version_gating() {
        let s = spec(
            r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.0", import: ["@shareable"])"#,
        )
        .unwrap();
        let defs = s.definitions_sdl(&HashSet::new());
        assert!(defs.contains("directive @shareable on OBJECT | FIELD_DEFINITION"));
        assert!(defs.contains("directive @federation__override(from: String!) on"));
        assert!(!defs.contains("composeDirective"));

        let err = spec(
            r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.0", import: ["@interfaceObject"])"#,
        )
        .unwrap_err();
        assert_eq!(err[0].code, ErrorCode::UnknownFederationImport);

        let err = spec(
            r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@nope"])"#,
        )
        .unwrap_err();
        assert_eq!(err[0].code, ErrorCode::UnknownFederationImport);

        let err = spec(r#"extend schema @link(url: "https://specs.apollo.dev/federation/v3.0")"#)
            .unwrap_err();
        assert_eq!(err[0].code, ErrorCode::UnknownFederationLinkVersion);

        let err =
            spec(r#"extend schema @link(url: "https://specs.apollo.dev/federation")"#).unwrap_err();
        assert_eq!(err[0].code, ErrorCode::UnknownFederationLinkVersion);

        let err = spec(
            r#"extend schema
                 @link(url: "https://specs.apollo.dev/federation/v2.0")
                 @link(url: "https://specs.apollo.dev/federation/v2.3")"#,
        )
        .unwrap_err();
        assert_eq!(err[0].code, ErrorCode::DuplicateFederationLink);
    }

    #[test]
    fn all_versions_generate_valid_sdl() {
        for minor in 0..=MAX_FEDERATION_VERSION.minor {
            let s = spec(&format!(
                r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.{minor}", as: "fed")"#
            ))
            .unwrap();
            let defs = s.definitions_sdl(&HashSet::new());
            ast::parse_type_system(&defs)
                .into_result()
                .unwrap_or_else(|e| panic!("v2.{minor}: {e:?}\n{defs}"));
            assert!(defs.contains("directive @fed__key("));
        }
    }

    #[test]
    fn skips_user_defined_elements() {
        let s = spec(
            r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.0", import: ["@key", "FieldSet"])"#,
        )
        .unwrap();
        let existing: HashSet<String> = ["@key".to_owned(), "FieldSet".to_owned()].into();
        let defs = s.definitions_sdl(&existing);
        assert!(!defs.contains("directive @key("));
        assert!(!defs.contains("scalar FieldSet"));
        assert!(defs.contains("directive @federation__requires("));
    }
}
