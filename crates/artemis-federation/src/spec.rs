//! The federation spec catalog: which directives and types each federation
//! version defines, how they are named in a given subgraph (imported,
//! renamed, or namespaced), and their SDL definitions.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;

use artemis_parser as ast;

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

    const fn index(self) -> usize {
        match self {
            Self::Key => 0,
            Self::Requires => 1,
            Self::Provides => 2,
            Self::External => 3,
            Self::Tag => 4,
            Self::Extends => 5,
            Self::Shareable => 6,
            Self::Inaccessible => 7,
            Self::Override => 8,
            Self::ComposeDirective => 9,
            Self::InterfaceObject => 10,
            Self::Authenticated => 11,
            Self::RequiresScopes => 12,
            Self::Policy => 13,
            Self::Context => 14,
            Self::FromContext => 15,
            Self::Cost => 16,
            Self::ListSize => 17,
        }
    }

    const fn default_namespaced_name(self) -> &'static str {
        match self {
            Self::Key => "federation__key",
            Self::Requires => "federation__requires",
            Self::Provides => "federation__provides",
            Self::External => "federation__external",
            Self::Tag => "federation__tag",
            Self::Extends => "federation__extends",
            Self::Shareable => "federation__shareable",
            Self::Inaccessible => "federation__inaccessible",
            Self::Override => "federation__override",
            Self::ComposeDirective => "federation__composeDirective",
            Self::InterfaceObject => "federation__interfaceObject",
            Self::Authenticated => "federation__authenticated",
            Self::RequiresScopes => "federation__requiresScopes",
            Self::Policy => "federation__policy",
            Self::Context => "federation__context",
            Self::FromContext => "federation__fromContext",
            Self::Cost => "federation__cost",
            Self::ListSize => "federation__listSize",
        }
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

    const fn index(self) -> usize {
        match self {
            Self::FieldSet => 0,
            Self::Scope => 1,
            Self::Policy => 2,
            Self::ContextFieldValue => 3,
        }
    }

    const fn default_namespaced_name(self) -> &'static str {
        match self {
            Self::FieldSet => "federation__FieldSet",
            Self::Scope => "federation__Scope",
            Self::Policy => "federation__Policy",
            Self::ContextFieldValue => "federation__ContextFieldValue",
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
    directives: [Option<Cow<'static, str>>; FederationDirective::ALL.len()],
    types: [Option<Cow<'static, str>>; FederationType::ALL.len()],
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
            let mut directives: [Option<Cow<'static, str>>; FederationDirective::ALL.len()] =
                std::array::from_fn(|_| None);
            for d in FederationDirective::ALL {
                if d.in_fed1() {
                    directives[d.index()] = Some(Cow::Borrowed(d.spec_name()));
                }
            }
            let mut types: [Option<Cow<'static, str>>; FederationType::ALL.len()] =
                std::array::from_fn(|_| None);
            types[FederationType::FieldSet.index()] = Some(Cow::Borrowed("_FieldSet"));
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

        let mut directives: [Option<Cow<'static, str>>; FederationDirective::ALL.len()] =
            std::array::from_fn(|_| None);
        let mut types: [Option<Cow<'static, str>>; FederationType::ALL.len()] =
            std::array::from_fn(|_| None);

        for imp in &link.imports {
            if let Some(name) = imp.name.strip_prefix('@') {
                match FederationDirective::from_spec_name(name) {
                    Some(d) if d.min_version() <= version => {
                        if directives[d.index()].is_none() {
                            let local = match &imp.alias {
                                Some(alias) => Cow::Owned(alias.trim_start_matches('@').to_owned()),
                                None => Cow::Borrowed(d.spec_name()),
                            };
                            directives[d.index()] = Some(local);
                        }
                    }
                    Some(d) => diagnostics.push(Diagnostic::new(
                        ErrorCode::UnknownFederationImport,
                        format!(
                            "Cannot import \"{}\": it requires federation {} but the schema \
                             links federation {version}",
                            imp.name,
                            d.min_version()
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
            } else {
                match FederationType::from_spec_name(&imp.name) {
                    Some(t) if t.min_version() <= version => {
                        if types[t.index()].is_none() {
                            let local = match &imp.alias {
                                Some(alias) => Cow::Owned(alias.clone()),
                                None => Cow::Borrowed(t.spec_name()),
                            };
                            types[t.index()] = Some(local);
                        }
                    }
                    Some(t) => diagnostics.push(Diagnostic::new(
                        ErrorCode::UnknownFederationImport,
                        format!(
                            "Cannot import \"{}\": it requires federation {} but the schema \
                             links federation {version}",
                            imp.name,
                            t.min_version()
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
        }

        if !diagnostics.is_empty() {
            return Err(diagnostics);
        }

        let ns = link.namespace();
        let default_ns = ns == Some("federation");
        for d in FederationDirective::ALL {
            if d.min_version() <= version && directives[d.index()].is_none() {
                let local = if default_ns {
                    Cow::Borrowed(d.default_namespaced_name())
                } else {
                    Cow::Owned(link.directive_name(d.spec_name()))
                };
                directives[d.index()] = Some(local);
            }
        }
        for t in FederationType::ALL {
            if t.min_version() <= version && types[t.index()].is_none() {
                let local = if default_ns {
                    Cow::Borrowed(t.default_namespaced_name())
                } else {
                    Cow::Owned(link.type_name(t.spec_name()))
                };
                types[t.index()] = Some(local);
            }
        }

        Ok(Self {
            linkage: Linkage::V2 { version, link },
            link_directive: links.directive_name.clone(),
            directives,
            types,
        })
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
        self.directives[d.index()].as_deref()
    }

    /// The local name of federation type `t`, or `None` if this version
    /// does not define it.
    pub fn type_name(&self, t: FederationType) -> Option<&str> {
        self.types[t.index()].as_deref()
    }

    /// The federation directive a local directive name refers to.
    pub fn directive_for_local_name(&self, local: &str) -> Option<FederationDirective> {
        FederationDirective::ALL
            .into_iter()
            .find(|&d| self.directives[d.index()].as_deref() == Some(local))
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
        let mut key_buf = String::with_capacity(32);
        self.write_definitions_sdl(
            &mut out,
            |ty| existing.contains(ty),
            |dir| {
                key_buf.clear();
                key_buf.push('@');
                key_buf.push_str(dir);
                existing.contains(&key_buf)
            },
        );
        out
    }

    /// Stream federation definitions into `out`, querying `has_type` (bare type
    /// name) and `has_directive` (bare directive name without `@`) to skip
    /// user-defined elements without allocating temporary lookup strings.
    pub(crate) fn write_definitions_sdl(
        &self,
        out: &mut String,
        mut has_type: impl FnMut(&str) -> bool,
        mut has_directive: impl FnMut(&str) -> bool,
    ) {
        if self.is_fed2() {
            let ns = &self.link_directive;
            let (import_name, purpose_name) = if ns == "link" {
                (
                    Cow::Borrowed("link__Import"),
                    Cow::Borrowed("link__Purpose"),
                )
            } else {
                (
                    Cow::Owned(format!("{ns}__Import")),
                    Cow::Owned(format!("{ns}__Purpose")),
                )
            };
            if !has_type(&import_name) {
                let _ = writeln!(out, "scalar {import_name}");
            }
            if !has_type(&purpose_name) {
                let _ = writeln!(
                    out,
                    "enum {purpose_name} {{\n  \"\"\"`SECURITY` features provide metadata necessary to securely resolve fields.\"\"\"\n  SECURITY\n  \"\"\"`EXECUTION` features provide metadata necessary for operation execution.\"\"\"\n  EXECUTION\n}}"
                );
            }
            if !has_directive(ns) {
                let _ = writeln!(
                    out,
                    "directive @{ns}(url: String, as: String, for: {purpose_name}, import: [{import_name}]) repeatable on SCHEMA"
                );
            }
        }

        for t in FederationType::ALL {
            if let Some(name) = self.type_name(t)
                && !has_type(name)
            {
                let _ = writeln!(out, "scalar {name}");
            }
        }

        let field_set = self
            .type_name(FederationType::FieldSet)
            .unwrap_or("FieldSet");
        let version = self.version().unwrap_or(Version::new(1, 0));
        for d in FederationDirective::ALL {
            let Some(name) = self.directive_name(d) else {
                continue;
            };
            if has_directive(name) {
                continue;
            }
            let _ = write!(out, "directive @{name}");
            self.write_directive_signature(out, d, field_set, version);
            out.push('\n');
        }
    }

    fn write_directive_signature(
        &self,
        out: &mut String,
        d: FederationDirective,
        field_set: &str,
        version: Version,
    ) {
        const TAG_LOCATIONS: &str = "FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION";
        const AUTH_LOCATIONS: &str = "FIELD_DEFINITION | OBJECT | INTERFACE | SCALAR | ENUM";
        let fed2 = self.is_fed2();
        let ty = |t: FederationType| self.type_name(t).unwrap_or(t.spec_name());
        match d {
            FederationDirective::Key if fed2 => {
                let _ = write!(
                    out,
                    "(fields: {field_set}!, resolvable: Boolean = true) repeatable on OBJECT | INTERFACE"
                );
            }
            FederationDirective::Key => {
                let _ = write!(
                    out,
                    "(fields: {field_set}!) repeatable on OBJECT | INTERFACE"
                );
            }
            FederationDirective::Requires | FederationDirective::Provides => {
                let _ = write!(out, "(fields: {field_set}!) on FIELD_DEFINITION");
            }
            FederationDirective::External if fed2 => {
                out.push_str("(reason: String) on OBJECT | FIELD_DEFINITION");
            }
            FederationDirective::External => out.push_str(" on FIELD_DEFINITION"),
            FederationDirective::Tag if fed2 && version >= Version::new(2, 6) => {
                let _ = write!(out, "(name: String!) repeatable on {TAG_LOCATIONS} | SCHEMA");
            }
            FederationDirective::Tag => {
                let _ = write!(out, "(name: String!) repeatable on {TAG_LOCATIONS}");
            }
            FederationDirective::Extends => out.push_str(" on OBJECT | INTERFACE"),
            FederationDirective::Shareable if version >= Version::new(2, 2) => {
                out.push_str(" repeatable on OBJECT | FIELD_DEFINITION");
            }
            FederationDirective::Shareable => out.push_str(" on OBJECT | FIELD_DEFINITION"),
            FederationDirective::Inaccessible => {
                let _ = write!(out, " on {TAG_LOCATIONS}");
            }
            FederationDirective::Override if version >= Version::new(2, 7) => {
                out.push_str("(from: String!, label: String) on FIELD_DEFINITION");
            }
            FederationDirective::Override => {
                out.push_str("(from: String!) on FIELD_DEFINITION");
            }
            FederationDirective::ComposeDirective => {
                out.push_str("(name: String!) repeatable on SCHEMA");
            }
            FederationDirective::InterfaceObject => out.push_str(" on OBJECT"),
            FederationDirective::Authenticated => {
                let _ = write!(out, " on {AUTH_LOCATIONS}");
            }
            FederationDirective::RequiresScopes => {
                let _ = write!(
                    out,
                    "(scopes: [[{}!]!]!) on {AUTH_LOCATIONS}",
                    ty(FederationType::Scope)
                );
            }
            FederationDirective::Policy => {
                let _ = write!(
                    out,
                    "(policies: [[{}!]!]!) on {AUTH_LOCATIONS}",
                    ty(FederationType::Policy)
                );
            }
            FederationDirective::Context => {
                out.push_str("(name: String!) repeatable on INTERFACE | OBJECT | UNION");
            }
            FederationDirective::FromContext => {
                let _ = write!(
                    out,
                    "(field: {}) on ARGUMENT_DEFINITION",
                    ty(FederationType::ContextFieldValue)
                );
            }
            FederationDirective::Cost => out.push_str(
                "(weight: Int!) on ARGUMENT_DEFINITION | ENUM | FIELD_DEFINITION | INPUT_FIELD_DEFINITION | OBJECT | SCALAR",
            ),
            FederationDirective::ListSize => out.push_str(
                "(assumedSize: Int, slicingArguments: [String!], sizedFields: [String!], requireOneSlicingArgument: Boolean = true) on FIELD_DEFINITION",
            ),
        }
    }

    /// Append AST definitions for the link spec (fed v2 only) and every
    /// federation directive and type of this version directly into `out`,
    /// skipping any user-defined elements.
    ///
    /// Equivalent to parsing [`Self::definitions_sdl`], without formatting or
    /// re-parsing SDL text (pinned by `definitions_ast_matches_definitions_sdl`).
    #[allow(clippy::too_many_lines)]
    pub(crate) fn push_definitions_ast(
        &self,
        out: &mut Vec<ast::Definition>,
        mut has_type: impl FnMut(&str) -> bool,
        mut has_directive: impl FnMut(&str) -> bool,
    ) {
        use ast::DirectiveLocationKind as Loc;

        const SPAN: ast::Span = ast::Span::new(0, 0);
        const TAG_LOCS: &[Loc] = &[
            Loc::FieldDefinition,
            Loc::Object,
            Loc::Interface,
            Loc::Union,
            Loc::ArgumentDefinition,
            Loc::Scalar,
            Loc::Enum,
            Loc::EnumValue,
            Loc::InputObject,
            Loc::InputFieldDefinition,
        ];
        const TAG_LOCS_26: &[Loc] = &[
            Loc::FieldDefinition,
            Loc::Object,
            Loc::Interface,
            Loc::Union,
            Loc::ArgumentDefinition,
            Loc::Scalar,
            Loc::Enum,
            Loc::EnumValue,
            Loc::InputObject,
            Loc::InputFieldDefinition,
            Loc::Schema,
        ];
        const AUTH_LOCS: &[Loc] = &[
            Loc::FieldDefinition,
            Loc::Object,
            Loc::Interface,
            Loc::Scalar,
            Loc::Enum,
        ];
        const COST_LOCS: &[Loc] = &[
            Loc::ArgumentDefinition,
            Loc::Enum,
            Loc::FieldDefinition,
            Loc::InputFieldDefinition,
            Loc::Object,
            Loc::Scalar,
        ];

        let name = |s: &str| ast::Name::new(s, SPAN);
        let named = |s: &str| ast::Type::Named(ast::Name::new(s, SPAN));
        let non_null = |inner: ast::Type| ast::Type::NonNull {
            inner: Box::new(inner),
            span: SPAN,
        };
        let list = |inner: ast::Type| ast::Type::List {
            inner: Box::new(inner),
            span: SPAN,
        };
        let arg =
            |n: &str, ty: ast::Type, default_value: Option<ast::Value>| ast::InputValueDefinition {
                description: None,
                name: name(n),
                ty,
                default_value,
                directives: Vec::new(),
                span: SPAN,
            };
        let bool_true = || {
            Some(ast::Value {
                kind: ast::ValueKind::Boolean(true),
                span: SPAN,
            })
        };
        let locs = |ks: &[Loc]| -> Vec<ast::DirectiveLocation> {
            ks.iter()
                .map(|&kind| ast::DirectiveLocation { kind, span: SPAN })
                .collect()
        };
        let scalar = |n: &str| {
            ast::Definition::Type(ast::TypeDefinition::Scalar(ast::ScalarTypeDefinition {
                description: None,
                name: name(n),
                directives: Vec::new(),
                span: SPAN,
            }))
        };
        let directive = |n: &str,
                         arguments: Vec<ast::InputValueDefinition>,
                         repeatable: bool,
                         locations: &[Loc]| {
            ast::Definition::Directive(ast::DirectiveDefinition {
                description: None,
                name: name(n),
                arguments,
                directives: Vec::new(),
                repeatable,
                locations: locs(locations),
                span: SPAN,
            })
        };

        if self.is_fed2() {
            let ns = &self.link_directive;
            let (import_name, purpose_name) = if ns == "link" {
                (
                    Cow::Borrowed("link__Import"),
                    Cow::Borrowed("link__Purpose"),
                )
            } else {
                (
                    Cow::Owned(format!("{ns}__Import")),
                    Cow::Owned(format!("{ns}__Purpose")),
                )
            };
            if !has_type(&import_name) {
                out.push(scalar(&import_name));
            }
            if !has_type(&purpose_name) {
                out.push(ast::Definition::Type(ast::TypeDefinition::Enum(
                    ast::EnumTypeDefinition {
                        description: None,
                        name: name(&purpose_name),
                        directives: Vec::new(),
                        values: vec![
                            ast::EnumValueDefinition {
                                description: Some(ast::StringValue::new(
                                    "`SECURITY` features provide metadata necessary to securely resolve fields.",
                                    true,
                                    SPAN,
                                )),
                                name: name("SECURITY"),
                                directives: Vec::new(),
                                span: SPAN,
                            },
                            ast::EnumValueDefinition {
                                description: Some(ast::StringValue::new(
                                    "`EXECUTION` features provide metadata necessary for operation execution.",
                                    true,
                                    SPAN,
                                )),
                                name: name("EXECUTION"),
                                directives: Vec::new(),
                                span: SPAN,
                            },
                        ],
                        span: SPAN,
                    },
                )));
            }
            if !has_directive(ns) {
                out.push(directive(
                    ns,
                    vec![
                        arg("url", named("String"), None),
                        arg("as", named("String"), None),
                        arg("for", named(&purpose_name), None),
                        arg("import", list(named(&import_name)), None),
                    ],
                    true,
                    &[Loc::Schema],
                ));
            }
        }

        for t in FederationType::ALL {
            if let Some(n) = self.type_name(t)
                && !has_type(n)
            {
                out.push(scalar(n));
            }
        }

        let field_set = self
            .type_name(FederationType::FieldSet)
            .unwrap_or("FieldSet");
        let version = self.version().unwrap_or(Version::new(1, 0));
        let fed2 = self.is_fed2();
        let ty = |t: FederationType| self.type_name(t).unwrap_or(t.spec_name());

        for d in FederationDirective::ALL {
            let Some(n) = self.directive_name(d) else {
                continue;
            };
            if has_directive(n) {
                continue;
            }
            let def = match d {
                FederationDirective::Key if fed2 => directive(
                    n,
                    vec![
                        arg("fields", non_null(named(field_set)), None),
                        arg("resolvable", named("Boolean"), bool_true()),
                    ],
                    true,
                    &[Loc::Object, Loc::Interface],
                ),
                FederationDirective::Key => directive(
                    n,
                    vec![arg("fields", non_null(named(field_set)), None)],
                    true,
                    &[Loc::Object, Loc::Interface],
                ),
                FederationDirective::Requires | FederationDirective::Provides => directive(
                    n,
                    vec![arg("fields", non_null(named(field_set)), None)],
                    false,
                    &[Loc::FieldDefinition],
                ),
                FederationDirective::External if fed2 => directive(
                    n,
                    vec![arg("reason", named("String"), None)],
                    false,
                    &[Loc::Object, Loc::FieldDefinition],
                ),
                FederationDirective::External => {
                    directive(n, Vec::new(), false, &[Loc::FieldDefinition])
                }
                FederationDirective::Tag if fed2 && version >= Version::new(2, 6) => directive(
                    n,
                    vec![arg("name", non_null(named("String")), None)],
                    true,
                    TAG_LOCS_26,
                ),
                FederationDirective::Tag => directive(
                    n,
                    vec![arg("name", non_null(named("String")), None)],
                    true,
                    TAG_LOCS,
                ),
                FederationDirective::Extends => {
                    directive(n, Vec::new(), false, &[Loc::Object, Loc::Interface])
                }
                FederationDirective::Shareable => directive(
                    n,
                    Vec::new(),
                    version >= Version::new(2, 2),
                    &[Loc::Object, Loc::FieldDefinition],
                ),
                FederationDirective::Inaccessible => directive(n, Vec::new(), false, TAG_LOCS),
                FederationDirective::Override if version >= Version::new(2, 7) => directive(
                    n,
                    vec![
                        arg("from", non_null(named("String")), None),
                        arg("label", named("String"), None),
                    ],
                    false,
                    &[Loc::FieldDefinition],
                ),
                FederationDirective::Override => directive(
                    n,
                    vec![arg("from", non_null(named("String")), None)],
                    false,
                    &[Loc::FieldDefinition],
                ),
                FederationDirective::ComposeDirective => directive(
                    n,
                    vec![arg("name", non_null(named("String")), None)],
                    true,
                    &[Loc::Schema],
                ),
                FederationDirective::InterfaceObject => {
                    directive(n, Vec::new(), false, &[Loc::Object])
                }
                FederationDirective::Authenticated => directive(n, Vec::new(), false, AUTH_LOCS),
                FederationDirective::RequiresScopes => directive(
                    n,
                    vec![arg(
                        "scopes",
                        non_null(list(non_null(list(non_null(named(ty(
                            FederationType::Scope,
                        ))))))),
                        None,
                    )],
                    false,
                    AUTH_LOCS,
                ),
                FederationDirective::Policy => directive(
                    n,
                    vec![arg(
                        "policies",
                        non_null(list(non_null(list(non_null(named(ty(
                            FederationType::Policy,
                        ))))))),
                        None,
                    )],
                    false,
                    AUTH_LOCS,
                ),
                FederationDirective::Context => directive(
                    n,
                    vec![arg("name", non_null(named("String")), None)],
                    true,
                    &[Loc::Interface, Loc::Object, Loc::Union],
                ),
                FederationDirective::FromContext => directive(
                    n,
                    vec![arg(
                        "field",
                        named(ty(FederationType::ContextFieldValue)),
                        None,
                    )],
                    false,
                    &[Loc::ArgumentDefinition],
                ),
                FederationDirective::Cost => directive(
                    n,
                    vec![arg("weight", non_null(named("Int")), None)],
                    false,
                    COST_LOCS,
                ),
                FederationDirective::ListSize => directive(
                    n,
                    vec![
                        arg("assumedSize", named("Int"), None),
                        arg("slicingArguments", list(non_null(named("String"))), None),
                        arg("sizedFields", list(non_null(named("String"))), None),
                        arg("requireOneSlicingArgument", named("Boolean"), bool_true()),
                    ],
                    false,
                    &[Loc::FieldDefinition],
                ),
            };
            out.push(def);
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

    #[test]
    fn definitions_ast_matches_definitions_sdl() {
        let mut cases = vec![spec("type Query { a: Int }").unwrap()];
        for minor in 0..=MAX_FEDERATION_VERSION.minor {
            cases.push(
                spec(&format!(
                    r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.{minor}", as: "fed")"#
                ))
                .unwrap(),
            );
            cases.push(
                spec(&format!(
                    r#"extend schema @link(url: "https://specs.apollo.dev/federation/v2.{minor}", import: ["@key", "FieldSet"])"#
                ))
                .unwrap(),
            );
        }
        cases.push(
            spec(
                r#"extend schema
                     @lk(url: "https://specs.apollo.dev/link/v1.0", as: "lk")
                     @lk(url: "https://specs.apollo.dev/federation/v2.9", import: [{ name: "@key", as: "@k" }])"#,
            )
            .unwrap(),
        );
        let empty = HashSet::new();
        for s in cases {
            let parsed = ast::parse_type_system(&s.definitions_sdl(&empty))
                .into_result()
                .unwrap();
            let mut direct = Vec::new();
            s.push_definitions_ast(&mut direct, |_| false, |_| false);
            let direct_doc = ast::Document {
                definitions: direct,
                span: ast::Span::new(0, 0),
            };
            assert_eq!(
                ast::print_document(&direct_doc),
                ast::print_document(&parsed),
                "AST mismatch for {:?}",
                s.version()
            );
        }
    }
}
