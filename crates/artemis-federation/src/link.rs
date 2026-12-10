//! The core schemas [`@link` spec](https://specs.apollo.dev/link/v1.0):
//! parsing `@link` applications, link URLs, versions, and imports, and
//! mapping a linked spec's element names to the names they have locally
//! (imported, renamed with `as`, or namespaced as `namespace__name`).

use std::fmt;

use artemis_parser as ast;

use crate::error::{Diagnostic, DiagnosticCode};

/// The link spec's own identity URL (without version).
pub const LINK_SPEC_IDENTITY: &str = "https://specs.apollo.dev/link";

/// A `vMAJOR.MINOR` spec version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    /// Major version.
    pub major: u32,
    /// Minor version.
    pub minor: u32,
}

impl Version {
    /// Create a version.
    pub const fn new(major: u32, minor: u32) -> Self {
        Self { major, minor }
    }

    /// Parse `v2.3` (the leading `v` is required).
    pub fn parse(s: &str) -> Option<Self> {
        let rest = s.strip_prefix('v')?;
        let (major, minor) = rest.split_once('.')?;
        let valid = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
        if !valid(major) || !valid(minor) {
            return None;
        }
        Some(Self {
            major: major.parse().ok()?,
            minor: minor.parse().ok()?,
        })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}.{}", self.major, self.minor)
    }
}

/// A parsed link URL such as `https://specs.apollo.dev/federation/v2.3`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkUrl {
    /// The full URL as written.
    pub url: String,
    /// The URL without its version segment, query, or fragment
    /// (`https://specs.apollo.dev/federation`).
    pub identity: String,
    /// The spec name: the path segment before the version, if it is a valid
    /// GraphQL name (`federation`).
    pub name: Option<String>,
    /// The spec version (`v2.3`), if the last path segment is a version.
    pub version: Option<Version>,
}

impl LinkUrl {
    /// Parse a link URL.
    pub fn parse(url: &str) -> Result<Self, Diagnostic> {
        let (identity, name, version) = split_link_url(url).map_err(|why| {
            Diagnostic::new(
                DiagnosticCode::InvalidLinkIdentifier,
                format!("Invalid @link url \"{url}\": {why}"),
            )
        })?;
        Ok(Self {
            url: url.to_owned(),
            identity: identity.to_owned(),
            name: name.map(str::to_owned),
            version,
        })
    }
}

/// Split a link URL into its identity (the URL without its version segment,
/// query, or fragment), its spec name segment, and its version, borrowing
/// from `url`. Shared by [`LinkUrl::parse`] and the allocation-free
/// [`UrlKind`] classification, so the two always agree.
fn split_link_url(url: &str) -> Result<(&str, Option<&str>, Option<Version>), &'static str> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err("expected an absolute URL");
    };
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+')
    {
        return Err("invalid scheme");
    }
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let rest = rest.trim_end_matches('/');
    if rest.split('/').next().is_none_or(str::is_empty) {
        return Err("missing host");
    }
    let (path, version) = match rest.rsplit_once('/') {
        Some((before, last)) => match Version::parse(last) {
            Some(v) => (before, Some(v)),
            None => (rest, None),
        },
        None => (rest, None),
    };
    let name = path
        .rsplit_once('/')
        .map(|(_, last)| last)
        .filter(|s| is_graphql_name(s));
    Ok((&url[..scheme.len() + 3 + path.len()], name, version))
}

/// One `@link(import:)` entry: a directive (`@key`) or type (`FieldSet`)
/// name, optionally renamed with `as`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkImport {
    /// The element name in the linked spec, with `@` for directives.
    pub name: String,
    /// The local name, with `@` for directives, if renamed.
    pub alias: Option<String>,
}

impl LinkImport {
    /// `true` if this imports a directive.
    pub fn is_directive(&self) -> bool {
        self.name.starts_with('@')
    }

    /// The local name (alias or name), including `@` for directives.
    pub fn local_name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }
}

/// `@link(for:)` purpose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkPurpose {
    /// `SECURITY`.
    Security,
    /// `EXECUTION`.
    Execution,
}

/// A parsed `@link` application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// The linked URL.
    pub url: LinkUrl,
    /// `as:` namespace override.
    pub alias: Option<String>,
    /// `import:` entries.
    pub imports: Vec<LinkImport>,
    /// `for:` purpose.
    pub purpose: Option<LinkPurpose>,
}

impl Link {
    /// Parse a `@link` application from its AST directive.
    pub fn from_directive(directive: &ast::Directive) -> Result<Self, Diagnostic> {
        let usage = |msg: String| Diagnostic::new(DiagnosticCode::InvalidLinkDirectiveUsage, msg);
        let mut url = None;
        let mut alias = None;
        let mut imports = Vec::new();
        let mut purpose = None;
        for arg in &directive.arguments {
            match arg.name.as_str() {
                "url" => match &arg.value.kind {
                    ast::ValueKind::String(s) => url = Some(LinkUrl::parse(s.value.as_str())?),
                    _ => return Err(usage("@link(url:) must be a string".to_owned())),
                },
                "as" => match &arg.value.kind {
                    ast::ValueKind::String(s) => {
                        let s = s.value.as_str();
                        if !is_graphql_name(s) || s.contains("__") {
                            return Err(usage(format!(
                                "@link(as: \"{s}\") must be a valid GraphQL name without \"__\""
                            )));
                        }
                        alias = Some(s.to_owned());
                    }
                    ast::ValueKind::Null => {}
                    _ => return Err(usage("@link(as:) must be a string".to_owned())),
                },
                "import" => imports = parse_imports(&arg.value).map_err(usage)?,
                "for" => {
                    purpose = match &arg.value.kind {
                        ast::ValueKind::Enum(n) => match n.as_str() {
                            "SECURITY" => Some(LinkPurpose::Security),
                            "EXECUTION" => Some(LinkPurpose::Execution),
                            other => {
                                return Err(usage(format!("Unknown @link(for:) purpose {other}")));
                            }
                        },
                        ast::ValueKind::Null => None,
                        _ => return Err(usage("@link(for:) must be a link__Purpose".to_owned())),
                    };
                }
                other => return Err(usage(format!("Unknown @link argument \"{other}\""))),
            }
        }
        let Some(url) = url else {
            return Err(usage(
                "@link is missing its required url argument".to_owned(),
            ));
        };
        Ok(Self {
            url,
            alias,
            imports,
            purpose,
        })
    }

    /// The namespace used for non-imported elements: `as:` or the spec name.
    pub fn namespace(&self) -> Option<&str> {
        self.alias.as_deref().or(self.url.name.as_deref())
    }

    /// The local name of the spec directive `name` (given without `@`).
    ///
    /// Imported directives keep their (possibly renamed) import name; the
    /// spec's eponymous directive (`@link` in the link spec) is named after
    /// the namespace; everything else is `namespace__name`.
    pub fn directive_name(&self, name: &str) -> String {
        for imp in &self.imports {
            if let Some(n) = imp.name.strip_prefix('@')
                && n == name
            {
                return imp.local_name().trim_start_matches('@').to_owned();
            }
        }
        let ns = self.namespace().unwrap_or(name);
        if self.url.name.as_deref() == Some(name) {
            return ns.to_owned();
        }
        format!("{ns}__{name}")
    }

    /// The local name of the spec type `name`.
    pub fn type_name(&self, name: &str) -> String {
        for imp in &self.imports {
            if imp.name == name {
                return imp.local_name().to_owned();
            }
        }
        let ns = self.namespace().unwrap_or(name);
        format!("{ns}__{name}")
    }
}

fn parse_imports(value: &ast::Value) -> Result<Vec<LinkImport>, String> {
    let items: &[ast::Value] = match &value.kind {
        ast::ValueKind::List(items) => items,
        ast::ValueKind::Null => return Ok(Vec::new()),
        // Input coercion: a single value is a one-element list.
        _ => std::slice::from_ref(value),
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let import = match &item.kind {
            ast::ValueKind::String(s) => LinkImport {
                name: s.value.as_str().to_owned(),
                alias: None,
            },
            ast::ValueKind::Object(fields) => {
                let mut name = None;
                let mut alias = None;
                for f in fields {
                    let ast::ValueKind::String(s) = &f.value.kind else {
                        return Err(format!(
                            "@link(import:) field \"{}\" must be a string",
                            f.name.as_str()
                        ));
                    };
                    match f.name.as_str() {
                        "name" => name = Some(s.value.as_str().to_owned()),
                        "as" => alias = Some(s.value.as_str().to_owned()),
                        other => return Err(format!("Unknown @link(import:) field \"{other}\"")),
                    }
                }
                let Some(name) = name else {
                    return Err("@link(import:) object is missing \"name\"".to_owned());
                };
                LinkImport { name, alias }
            }
            _ => return Err("@link(import:) entries must be strings or objects".to_owned()),
        };
        let bare = import.name.strip_prefix('@').unwrap_or(&import.name);
        if !is_graphql_name(bare) {
            return Err(format!("Invalid @link import \"{}\"", import.name));
        }
        if let Some(alias) = &import.alias {
            if alias.starts_with('@') != import.is_directive() {
                return Err(format!(
                    "Invalid @link import renaming of \"{}\" to \"{alias}\": directives must be \
                     renamed to directives (starting with \"@\") and types to types",
                    import.name
                ));
            }
            if !is_graphql_name(alias.trim_start_matches('@')) {
                return Err(format!("Invalid @link import alias \"{alias}\""));
            }
        }
        out.push(import);
    }
    Ok(out)
}

/// Which spec a schema-level directive application's `url:` argument names.
///
/// Only the link and federation specs matter to `@link` resolution: an
/// application of either must be a link, while any other directive with a
/// `url:` argument may be the user's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UrlKind {
    /// `https://specs.apollo.dev/link/vX.Y`.
    LinkSpec,
    /// `https://specs.apollo.dev/federation/vX.Y`.
    Federation,
    /// Any other URL, a non-string `url:`, or none.
    Other,
}

impl UrlKind {
    fn of(directive: &ast::Directive) -> (Self, Option<&str>) {
        let url = directive
            .arguments
            .iter()
            .find_map(|a| match &a.value.kind {
                ast::ValueKind::String(s) if a.name.as_str() == "url" => Some(s.value.as_str()),
                _ => None,
            });
        let kind = match url.and_then(|u| split_link_url(u).ok()) {
            Some((LINK_SPEC_IDENTITY, ..)) => Self::LinkSpec,
            Some((crate::spec::FEDERATION_SPEC_IDENTITY, ..)) => Self::Federation,
            _ => Self::Other,
        };
        (kind, url)
    }
}

/// What one schema-level directive application is, once the link directive's
/// name is known: the transition table of the collection pass of
/// [`Links::collect`] (`Classify` in `spec/LinkResolution.tla`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApplicationRole {
    /// An application of the link directive: parse it as a [`Link`].
    Link,
    /// An application of the link or federation spec under another name: an
    /// error, never skipped (it would silently turn a federation v2 subgraph
    /// into a v1 one).
    Misnamed,
    /// Some other schema directive.
    Other,
}

/// Classify an application named `is_link_name ? <link directive> : <other>`
/// whose `url:` names `url`.
pub(crate) const fn classify_application(is_link_name: bool, url: UrlKind) -> ApplicationRole {
    match (is_link_name, url) {
        (true, _) => ApplicationRole::Link,
        (false, UrlKind::LinkSpec | UrlKind::Federation) => ApplicationRole::Misnamed,
        (false, UrlKind::Other) => ApplicationRole::Other,
    }
}

/// Every `@link` applied to `schema` definitions and extensions in `docs`,
/// plus the local name of the `@link` directive itself.
#[derive(Debug, Clone, Default)]
pub struct Links {
    /// The local name of the link directive (normally `link`).
    pub link_directive_name: String,
    /// The parsed links in source order.
    pub links: Vec<Link>,
}

impl Links {
    /// Collect links from the schema definitions/extensions of `docs`.
    ///
    /// The link directive is `@link` unless the link spec is itself linked
    /// with `as:` (`@mylink(url: ".../link/v1.0", as: "mylink")`); the
    /// application that links the link spec must already use that name.
    /// An application of the link or federation spec under any other name is
    /// reported as [`DiagnosticCode::InvalidLinkDirectiveUsage`].
    pub fn collect(docs: &[ast::Document], diagnostics: &mut Vec<Diagnostic>) -> Self {
        let schema_directives = || {
            docs.iter().flat_map(|doc| {
                doc.definitions.iter().flat_map(|def| match def {
                    ast::Definition::Schema(s) => s.directives.as_slice(),
                    ast::Definition::SchemaExtension(s) => s.directives.as_slice(),
                    _ => &[],
                })
            })
        };

        // Single pass over the AST: cache up to 8 schema-level directives on
        // the stack alongside their `UrlKind` while bootstrapping the link
        // directive name, so the common case avoids scanning every definition
        // and parsing `@link` URLs twice.
        let mut cached: [Option<(&ast::Directive, UrlKind, Option<&str>)>; 8] = [None; 8];
        let mut cached_len = 0usize;
        let mut overflowed = false;
        let mut bootstrapped = false;
        let mut directive_name = "link".to_owned();

        for dir in schema_directives() {
            let (url_kind, url) = UrlKind::of(dir);
            if !bootstrapped && url_kind == UrlKind::LinkSpec {
                bootstrap_name(dir).clone_into(&mut directive_name);
                bootstrapped = true;
            }
            if cached_len < cached.len() {
                cached[cached_len] = Some((dir, url_kind, url));
                cached_len += 1;
            } else {
                overflowed = true;
            }
        }

        let mut links = Vec::new();
        let mut process = |dir: &ast::Directive, url_kind: UrlKind, url: Option<&str>| {
            match classify_application(dir.name.as_str() == directive_name, url_kind) {
                ApplicationRole::Link => match Link::from_directive(dir) {
                    Ok(link) => links.push(link),
                    Err(d) => diagnostics.push(d),
                },
                ApplicationRole::Misnamed => diagnostics.push(misnamed(
                    dir,
                    url.unwrap_or_default(),
                    url_kind,
                    &directive_name,
                )),
                ApplicationRole::Other => {}
            }
        };

        if overflowed {
            for dir in schema_directives() {
                let (url_kind, url) = UrlKind::of(dir);
                process(dir, url_kind, url);
            }
        } else {
            for (dir, url_kind, url) in cached[..cached_len].iter().flatten() {
                process(dir, *url_kind, *url);
            }
        }

        Self {
            link_directive_name: directive_name,
            links,
        }
    }

    /// Return an iterator over all links matching `identity`, in source order.
    pub fn links_for(&self, identity: &str) -> impl Iterator<Item = &Link> {
        self.links
            .iter()
            .filter(move |l| l.url.identity == identity)
    }
}

/// The link directive's name according to the application that links the
/// link spec: its `as:` argument, or `link`.
fn bootstrap_name(dir: &ast::Directive) -> &str {
    dir.arguments
        .iter()
        .find_map(|a| match &a.value.kind {
            ast::ValueKind::String(s) if a.name.as_str() == "as" => Some(s.value.as_str()),
            _ => None,
        })
        .unwrap_or("link")
}

#[cold]
fn misnamed(dir: &ast::Directive, url: &str, kind: UrlKind, link_name: &str) -> Diagnostic {
    let name = dir.name.as_str();
    let message = if kind == UrlKind::LinkSpec && link_name == bootstrap_name(dir) {
        if link_name == "link" {
            format!(
                "@{name}(url: \"{url}\") must be applied as @link: without an as: argument \
                 the link directive keeps its name"
            )
        } else {
            format!(
                "@{name}(url: \"{url}\", as: \"{link_name}\") must be applied as \
                 @{link_name}: its as: argument renames the link directive"
            )
        }
    } else {
        format!(
            "@{name}(url: \"{url}\") links a spec, but the link directive of this schema is \
             @{link_name}"
        )
    };
    Diagnostic::new(DiagnosticCode::InvalidLinkDirectiveUsage, message)
}

/// `true` if `s` is a valid GraphQL name (`/[_A-Za-z][_0-9A-Za-z]*/`).
pub fn is_graphql_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    matches!(bytes.next(), Some(b'_' | b'a'..=b'z' | b'A'..=b'Z'))
        && bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric())
}
