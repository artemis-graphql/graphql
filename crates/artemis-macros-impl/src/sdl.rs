//! The SDL as the macros see it: loading schema files at expansion time
//! (from a `schema = "..."` argument or the crate's
//! `[package.metadata.artemis]`), parsing them with `artemis-parser`, and
//! an index of types, fields, arguments and enum values to check Rust code
//! against.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use artemis_parser as ast;
use proc_macro2::{Span, TokenStream};
use quote::quote;

use crate::args::{Args, Value};

/// The kind of a named type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `type`.
    Object,
    /// `interface`.
    Interface,
    /// `union`.
    Union,
    /// `scalar` (built-in or custom).
    Scalar,
    /// `enum`.
    Enum,
    /// `input`.
    InputObject,
}

impl Kind {
    /// "an object type", "an enum", ...
    pub const fn describe(self) -> &'static str {
        match self {
            Self::Object => "an object type",
            Self::Interface => "an interface",
            Self::Union => "a union",
            Self::Scalar => "a scalar",
            Self::Enum => "an enum",
            Self::InputObject => "an input object type",
        }
    }
}

/// A GraphQL type reference (`[Product!]!`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeRef {
    /// A named type.
    Named(String),
    /// `[T]`.
    List(Box<TypeRef>),
    /// `T!`.
    NonNull(Box<TypeRef>),
}

impl TypeRef {
    fn from_ast(ty: &ast::Type) -> Self {
        match ty {
            ast::Type::Named(n) => Self::Named(n.as_str().to_owned()),
            ast::Type::List { inner, .. } => Self::List(Box::new(Self::from_ast(inner))),
            ast::Type::NonNull { inner, .. } => Self::NonNull(Box::new(Self::from_ast(inner))),
        }
    }

    /// The innermost named type.
    pub fn named(&self) -> &str {
        match self {
            Self::Named(n) => n,
            Self::List(i) | Self::NonNull(i) => i.named(),
        }
    }

    /// Whether the type is non-null at the top level.
    pub const fn is_non_null(&self) -> bool {
        matches!(self, Self::NonNull(_))
    }
}

impl fmt::Display for TypeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Named(n) => f.write_str(n),
            Self::List(i) => write!(f, "[{i}]"),
            Self::NonNull(i) => write!(f, "{i}!"),
        }
    }
}

/// An argument or input field.
#[derive(Debug, Clone)]
pub struct InputInfo {
    /// Its name.
    pub name: String,
    /// Its type.
    pub ty: TypeRef,
    /// Whether it declares a default value.
    pub has_default: bool,
}

impl InputInfo {
    fn from_ast(v: &ast::InputValueDefinition) -> Self {
        Self {
            name: v.name.as_str().to_owned(),
            ty: TypeRef::from_ast(&v.ty),
            has_default: v.default_value.is_some(),
        }
    }

    /// Non-null without a default: callers must provide it.
    pub const fn is_required(&self) -> bool {
        self.ty.is_non_null() && !self.has_default
    }
}

/// An object or interface field.
#[derive(Debug, Clone)]
pub struct FieldInfo {
    /// Its name.
    pub name: String,
    /// Its arguments.
    pub args: Vec<InputInfo>,
    /// Its type.
    pub ty: TypeRef,
}

/// A named type.
#[derive(Debug, Clone)]
pub struct TypeInfo {
    /// Its kind.
    pub kind: Kind,
    /// Fields of an object or interface.
    pub fields: Vec<FieldInfo>,
    /// Fields of an input object.
    pub input_fields: Vec<InputInfo>,
    /// Values of an enum.
    pub values: Vec<String>,
    /// Whether it carries a federation `@key`.
    pub has_key: bool,
}

impl TypeInfo {
    const fn new(kind: Kind) -> Self {
        Self {
            kind,
            fields: Vec::new(),
            input_fields: Vec::new(),
            values: Vec::new(),
            has_key: false,
        }
    }

    /// Field `name`.
    pub fn field(&self, name: &str) -> Option<&FieldInfo> {
        self.fields.iter().find(|f| f.name == name)
    }

    /// Input field `name`.
    pub fn input_field(&self, name: &str) -> Option<&InputInfo> {
        self.input_fields.iter().find(|f| f.name == name)
    }
}

/// The root operation types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Root {
    /// `query`.
    Query,
    /// `mutation`.
    Mutation,
}

impl Root {
    /// `"query"` / `"mutation"`.
    pub const fn keyword(self) -> &'static str {
        match self {
            Self::Query => "query",
            Self::Mutation => "mutation",
        }
    }
}

/// Types, fields and roots of one or more SDL documents (definitions and
/// extensions merged).
#[derive(Debug, Default)]
pub struct SchemaIndex {
    types: HashMap<String, TypeInfo>,
    order: Vec<String>,
    query: Option<String>,
    mutation: Option<String>,
}

const BUILTIN_SCALARS: [&str; 5] = ["Int", "Float", "String", "Boolean", "ID"];

impl SchemaIndex {
    /// Parse and index SDL `sources` (`(name, text)` pairs; the name is
    /// used in errors).
    ///
    /// ```
    /// use artemis_macros_impl::sdl::{Kind, SchemaIndex};
    /// let index = SchemaIndex::parse(&[("s.graphql", "type Query { hello(name: String!): String }")]).unwrap();
    /// let query = index.get("Query").unwrap();
    /// assert_eq!(query.kind, Kind::Object);
    /// assert_eq!(query.field("hello").unwrap().args[0].ty.to_string(), "String!");
    /// assert_eq!(index.root(artemis_macros_impl::sdl::Root::Query), Some("Query"));
    /// ```
    pub fn parse(sources: &[(&str, &str)]) -> Result<Self, String> {
        let mut docs = Vec::with_capacity(sources.len());
        let mut errors = Vec::new();
        for (name, text) in sources {
            match ast::parse_type_system(text).into_result() {
                Ok(doc) => docs.push(doc),
                Err(errs) => errors.extend(errs.into_iter().map(|e| {
                    format!(
                        "{name}:{}:{}: {}",
                        e.location.line, e.location.column, e.message
                    )
                })),
            }
        }
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        Ok(Self::index(&docs))
    }

    fn index(docs: &[ast::Document]) -> Self {
        let mut index = Self::default();
        for name in BUILTIN_SCALARS {
            index.entry(name, Kind::Scalar);
        }
        for def in docs.iter().flat_map(|d| &d.definitions) {
            match def {
                ast::Definition::Schema(s) => index.roots(&s.root_operation_types),
                ast::Definition::SchemaExtension(s) => index.roots(&s.root_operation_types),
                ast::Definition::Type(t) => index.add_type(t),
                ast::Definition::TypeExtension(t) => index.add_extension(t),
                _ => {}
            }
        }
        if index.query.is_none() && index.types.contains_key("Query") {
            index.query = Some("Query".to_owned());
        }
        if index.mutation.is_none() && index.types.contains_key("Mutation") {
            index.mutation = Some("Mutation".to_owned());
        }
        index
    }

    fn roots(&mut self, roots: &[ast::RootOperationTypeDefinition]) {
        for r in roots {
            let name = Some(r.named_type.as_str().to_owned());
            match r.operation_type {
                ast::OperationType::Query => self.query = name,
                ast::OperationType::Mutation => self.mutation = name,
                ast::OperationType::Subscription => {}
            }
        }
    }

    fn entry(&mut self, name: &str, kind: Kind) -> &mut TypeInfo {
        if !self.types.contains_key(name) {
            self.order.push(name.to_owned());
        }
        self.types
            .entry(name.to_owned())
            .or_insert_with(|| TypeInfo::new(kind))
    }

    fn fields(info: &mut TypeInfo, fields: &[ast::FieldDefinition]) {
        info.fields.extend(fields.iter().map(|f| FieldInfo {
            name: f.name.as_str().to_owned(),
            args: f.arguments.iter().map(InputInfo::from_ast).collect(),
            ty: TypeRef::from_ast(&f.ty),
        }));
    }

    fn keyed(info: &mut TypeInfo, directives: &[ast::Directive]) {
        info.has_key |= directives.iter().any(|d| d.name.as_str() == "key");
    }

    fn add_type(&mut self, t: &ast::TypeDefinition) {
        use ast::TypeDefinition as T;
        match t {
            T::Scalar(s) => {
                self.entry(s.name.as_str(), Kind::Scalar);
            }
            T::Object(o) => {
                let info = self.entry(o.name.as_str(), Kind::Object);
                info.kind = Kind::Object;
                Self::fields(info, &o.fields);
                Self::keyed(info, &o.directives);
            }
            T::Interface(i) => {
                let info = self.entry(i.name.as_str(), Kind::Interface);
                info.kind = Kind::Interface;
                Self::fields(info, &i.fields);
                Self::keyed(info, &i.directives);
            }
            T::Union(u) => {
                self.entry(u.name.as_str(), Kind::Union).kind = Kind::Union;
            }
            T::Enum(e) => {
                let info = self.entry(e.name.as_str(), Kind::Enum);
                info.kind = Kind::Enum;
                info.values
                    .extend(e.values.iter().map(|v| v.name.as_str().to_owned()));
            }
            T::InputObject(i) => {
                let info = self.entry(i.name.as_str(), Kind::InputObject);
                info.kind = Kind::InputObject;
                info.input_fields
                    .extend(i.fields.iter().map(InputInfo::from_ast));
            }
        }
    }

    fn add_extension(&mut self, t: &ast::TypeExtension) {
        use ast::TypeExtension as T;
        match t {
            T::Scalar(s) => {
                self.entry(s.name.as_str(), Kind::Scalar);
            }
            T::Object(o) => {
                let info = self.entry(o.name.as_str(), Kind::Object);
                Self::fields(info, &o.fields);
                Self::keyed(info, &o.directives);
            }
            T::Interface(i) => {
                let info = self.entry(i.name.as_str(), Kind::Interface);
                Self::fields(info, &i.fields);
                Self::keyed(info, &i.directives);
            }
            T::Union(u) => {
                self.entry(u.name.as_str(), Kind::Union);
            }
            T::Enum(e) => {
                self.entry(e.name.as_str(), Kind::Enum)
                    .values
                    .extend(e.values.iter().map(|v| v.name.as_str().to_owned()));
            }
            T::InputObject(i) => {
                self.entry(i.name.as_str(), Kind::InputObject)
                    .input_fields
                    .extend(i.fields.iter().map(InputInfo::from_ast));
            }
        }
    }

    /// Type `name`.
    pub fn get(&self, name: &str) -> Option<&TypeInfo> {
        self.types.get(name)
    }

    /// Every type name, in definition order (built-in scalars first).
    pub fn type_names(&self) -> impl Iterator<Item = &str> {
        self.order.iter().map(String::as_str)
    }

    /// The name of a root operation type.
    pub fn root(&self, root: Root) -> Option<&str> {
        match root {
            Root::Query => self.query.as_deref(),
            Root::Mutation => self.mutation.as_deref(),
        }
    }

    /// Whether `name` is a built-in scalar.
    pub fn is_builtin_scalar(name: &str) -> bool {
        BUILTIN_SCALARS.contains(&name)
    }
}

/// A loaded schema: its index plus the files it came from (which the
/// expansion `include_str!`s so that Cargo rebuilds when they change).
#[derive(Clone)]
pub(crate) struct Schema {
    pub(crate) index: Arc<SchemaIndex>,
    pub(crate) files: Arc<Vec<PathBuf>>,
}

/// What one expansion checks against, and the files it read to decide:
/// the schema (if any) plus the Cargo.toml its location came from.
#[derive(Default)]
pub(crate) struct Loaded {
    /// The schema, when one is configured.
    pub(crate) schema: Option<Schema>,
    /// The crate's Cargo.toml, when the expansion consulted its
    /// `[package.metadata.artemis]` (found or not).
    manifest: Option<PathBuf>,
}

impl Loaded {
    /// `const _: &str = include_str!("...");` for every file the expansion
    /// depends on, so that changing one re-runs the macros (proc macros
    /// have no other way to declare file dependencies on stable Rust, and
    /// Cargo does not rebuild a crate when only its `[package.metadata]`
    /// changes).
    pub(crate) fn tracking(&self) -> TokenStream {
        let files = self
            .manifest
            .iter()
            .chain(self.schema.iter().flat_map(|s| s.files.iter()))
            .filter_map(|f| f.to_str());
        quote! { #( const _: &str = ::core::include_str!(#files); )* }
    }
}

/// Where the schema comes from (`spec/SchemaSource.tla`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Origin {
    /// `schema = ...` on the macro.
    Explicit,
    /// The crate's `[package.metadata.artemis] schema`.
    Crate,
}

/// What the crate's Cargo.toml says about the schema.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Config {
    /// No `[package.metadata.artemis] schema`.
    Absent,
    /// A schema path list.
    Present,
    /// Unreadable, or a `schema` that is not a path or list of paths.
    Invalid,
}

/// How an expansion gets its schema: `Decide` in `spec/SchemaSource.tla`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Resolution {
    /// No SDL checks.
    Unchecked {
        /// Track Cargo.toml (adding a schema there must re-run the macro).
        track_manifest: bool,
    },
    /// Load the paths of `origin`.
    Load {
        /// Where the paths come from.
        origin: Origin,
        /// Track Cargo.toml (changing the paths there must re-run it).
        track_manifest: bool,
    },
    /// A compile error: the configuration of `Origin`.
    Error(ResolveError),
}

/// Why the schema cannot be located.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ResolveError {
    /// `schema = ...` without `CARGO_MANIFEST_DIR` to resolve it against.
    NoManifestDir,
    /// Cargo.toml's `[package.metadata.artemis]` is invalid.
    Config,
}

/// `Decide` in `spec/SchemaSource.tla`: `config` is read only when the
/// crate's configuration is consulted.
pub(crate) fn decide_source(
    origin: Origin,
    manifest_dir: bool,
    config: impl FnOnce() -> Config,
) -> Resolution {
    match (origin, manifest_dir) {
        // An explicit schema is never silently skipped.
        (Origin::Explicit, false) => Resolution::Error(ResolveError::NoManifestDir),
        (Origin::Explicit, true) => Resolution::Load {
            origin,
            track_manifest: false,
        },
        (Origin::Crate, false) => Resolution::Unchecked {
            track_manifest: false,
        },
        (Origin::Crate, true) => match config() {
            Config::Absent => Resolution::Unchecked {
                track_manifest: true,
            },
            Config::Present => Resolution::Load {
                origin,
                track_manifest: true,
            },
            Config::Invalid => Resolution::Error(ResolveError::Config),
        },
    }
}

/// Where a macro gets its schema from.
pub(crate) enum SchemaSource {
    /// `schema = "..."` / `schema = [..]` on the macro (paths relative to
    /// `CARGO_MANIFEST_DIR`).
    Explicit(Vec<String>, Span),
    /// No argument: the crate's `[package.metadata.artemis] schema`, if
    /// any.
    Crate(Span),
}

impl SchemaSource {
    /// The schema source of macro arguments `args` (`schema = ...`).
    pub(crate) fn from_args(args: &Args, default_span: Span) -> syn::Result<Self> {
        match args.get("schema") {
            None => Ok(Self::Crate(default_span)),
            Some(n) => match &n.value {
                Value::Str(s) => Ok(Self::Explicit(vec![s.value()], s.span())),
                Value::StrList(items, span) if !items.is_empty() => Ok(Self::Explicit(
                    items.iter().map(syn::LitStr::value).collect(),
                    *span,
                )),
                other => Err(syn::Error::new(
                    other.span(),
                    "`schema` takes a path or a list of paths (files or directories, \
                     relative to the crate's Cargo.toml), e.g. schema = \"schema/app.graphql\"",
                )),
            },
        }
    }

    /// Load the schema (`schema: None` when no schema is configured).
    pub(crate) fn load(&self) -> syn::Result<Loaded> {
        let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from);
        self.load_from(manifest_dir.as_deref())
    }

    /// [`load`](Self::load) with the crate directory given.
    pub(crate) fn load_from(&self, manifest_dir: Option<&Path>) -> syn::Result<Loaded> {
        let (origin, span) = match self {
            Self::Explicit(_, span) => (Origin::Explicit, *span),
            Self::Crate(span) => (Origin::Crate, *span),
        };
        let mut config = Ok(None);
        let resolution = decide_source(origin, manifest_dir.is_some(), || {
            config = crate_schema(manifest_dir.expect("consulted with a directory"));
            match &config {
                Ok(None) => Config::Absent,
                Ok(Some(_)) => Config::Present,
                Err(_) => Config::Invalid,
            }
        });
        let manifest = |track: bool| manifest_dir.filter(|_| track).map(|d| d.join("Cargo.toml"));
        let (origin, track_manifest) = match resolution {
            Resolution::Unchecked { track_manifest } => {
                return Ok(Loaded {
                    schema: None,
                    manifest: manifest(track_manifest),
                });
            }
            Resolution::Error(ResolveError::NoManifestDir) => {
                return Err(syn::Error::new(
                    span,
                    "`schema`: CARGO_MANIFEST_DIR is not set, so the path cannot be resolved \
                     (paths are relative to the crate's Cargo.toml; build with Cargo)",
                ));
            }
            Resolution::Error(ResolveError::Config) => {
                let e = config.err().unwrap_or_default();
                return Err(syn::Error::new(span, e));
            }
            Resolution::Load {
                origin,
                track_manifest,
            } => (origin, track_manifest),
        };
        let manifest_dir = manifest_dir.expect("decided with a directory");
        let (paths, what) = match (origin, self) {
            (Origin::Explicit, Self::Explicit(paths, _)) => (paths.clone(), "`schema`"),
            _ => (
                config.ok().flatten().unwrap_or_default(),
                "[package.metadata.artemis] schema",
            ),
        };
        let schema = load_cached(manifest_dir, &paths)
            .map_err(|e| syn::Error::new(span, format!("{what}: {e}")))?;
        Ok(Loaded {
            schema: Some(schema),
            manifest: manifest(track_manifest),
        })
    }
}

/// A file's (mtime, size): the same staleness test as Cargo's own
/// fingerprints.
type FileStamp = (Option<SystemTime>, u64);

fn file_stamp(path: &Path) -> FileStamp {
    let meta = std::fs::metadata(path).ok();
    (
        meta.as_ref().and_then(|m| m.modified().ok()),
        meta.map_or(0, |m| m.len()),
    )
}

type ConfigCache = Mutex<HashMap<PathBuf, (FileStamp, Option<Vec<String>>)>>;

/// `schema` from `[package.metadata.artemis]` in `<dir>/Cargo.toml`: a
/// string or a single-line array of strings. Cached per process while
/// Cargo.toml's stamp is unchanged (a long-lived proc-macro server, such
/// as rust-analyzer's, sees edits).
fn crate_schema(manifest_dir: &Path) -> Result<Option<Vec<String>>, String> {
    static CONFIG: OnceLock<ConfigCache> = OnceLock::new();
    let cache = CONFIG.get_or_init(Mutex::default);
    let path = manifest_dir.join("Cargo.toml");
    let stamp = file_stamp(&path);
    if let Ok(cache) = cache.lock()
        && let Some((cached, found)) = cache.get(manifest_dir)
        && *cached == stamp
    {
        return Ok(found.clone());
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let found = parse_crate_config(&text)?;
    if let Ok(mut cache) = cache.lock() {
        cache.insert(manifest_dir.to_owned(), (stamp, found.clone()));
    }
    Ok(found)
}

/// The `schema` key of the `[package.metadata.artemis]` table of a
/// Cargo.toml (a deliberately small reader: a basic string or a one-line
/// array of basic strings).
///
/// ```
/// use artemis_macros_impl::sdl::parse_crate_config;
/// let toml = "[package]\nname = \"x\"\n\n[package.metadata.artemis]\nschema = \"schema/app.graphql\"\n";
/// assert_eq!(parse_crate_config(toml).unwrap(), Some(vec!["schema/app.graphql".to_owned()]));
/// let toml = "[package.metadata.artemis]\nschema = [\"a.graphql\", \"b/\"] # two\n";
/// assert_eq!(parse_crate_config(toml).unwrap().unwrap().len(), 2);
/// assert_eq!(parse_crate_config("[package]\n").unwrap(), None);
/// ```
pub fn parse_crate_config(toml: &str) -> Result<Option<Vec<String>>, String> {
    let mut in_table = false;
    for line in toml.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_table = line.trim_end_matches(|c: char| c != ']') == "[package.metadata.artemis]";
            continue;
        }
        if !in_table {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "schema" {
            continue;
        }
        let value = value.trim();
        let bad = || {
            format!(
                "[package.metadata.artemis] schema must be a string or a one-line array of \
                 strings, found `{value}`"
            )
        };
        let strings = |s: &str| -> Option<Vec<String>> {
            let mut out = Vec::new();
            let mut rest = s.trim();
            while let Some(r) = rest.strip_prefix('"') {
                let end = r.find('"')?;
                out.push(r[..end].to_owned());
                rest = r[end + 1..]
                    .trim_start()
                    .trim_start_matches(',')
                    .trim_start();
            }
            (rest.is_empty() || rest.starts_with('#')).then_some(out)
        };
        if let Some(inner) = value.strip_prefix('[') {
            let end = inner.rfind(']').ok_or_else(bad)?;
            let items = strings(&inner[..end]).ok_or_else(bad)?;
            if items.is_empty() {
                return Err(bad());
            }
            return Ok(Some(items));
        }
        let items = strings(value).ok_or_else(bad)?;
        return match items.len() {
            1 => Ok(Some(items)),
            _ => Err(bad()),
        };
    }
    Ok(None)
}

/// Files of `path`: itself, or every `.graphql` / `.graphqls` / `.gql`
/// file under a directory (recursively, in path order), like
/// `ServerBuilder::sdl_file`.
fn collect_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if path.is_dir() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(path)
            .map_err(|e| format!("cannot read directory {}: {e}", path.display()))?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        entries.sort();
        for entry in entries {
            let is_sdl = entry
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| matches!(e, "graphql" | "graphqls" | "gql"));
            if entry.is_dir() || is_sdl {
                collect_files(&entry, out)?;
            }
        }
        Ok(())
    } else if path.exists() {
        out.push(path.to_owned());
        Ok(())
    } else {
        Err(format!(
            "schema file {} does not exist (paths are relative to the crate's Cargo.toml)",
            path.display()
        ))
    }
}

type Stamp = Vec<(PathBuf, FileStamp)>;
type SchemaCache = Mutex<HashMap<Vec<PathBuf>, (Stamp, Schema)>>;

/// Load and index `paths` (relative to `manifest_dir`), reusing the index
/// of an earlier expansion in the same compilation while no file changed.
fn load_cached(manifest_dir: &Path, paths: &[String]) -> Result<Schema, String> {
    static CACHE: OnceLock<SchemaCache> = OnceLock::new();
    let roots: Vec<PathBuf> = paths.iter().map(|p| manifest_dir.join(p)).collect();
    let mut files = Vec::new();
    // Errors name files the way the user wrote their paths.
    let mut names = Vec::new();
    for (given, root) in paths.iter().zip(&roots) {
        let before = files.len();
        collect_files(root, &mut files).map_err(|e| {
            e.replace(
                &root.display().to_string(),
                &format!("`{given}` ({})", root.display()),
            )
        })?;
        for f in &files[before..] {
            names.push(match f.strip_prefix(root) {
                Ok(rest) if !rest.as_os_str().is_empty() => {
                    format!("{}/{}", given.trim_end_matches('/'), rest.display())
                }
                _ => given.clone(),
            });
        }
    }
    if files.is_empty() {
        return Err(format!(
            "no .graphql files found in {}",
            roots
                .iter()
                .map(|r| r.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let stamp: Stamp = files.iter().map(|f| (f.clone(), file_stamp(f))).collect();
    let cache = CACHE.get_or_init(Mutex::default);
    if let Ok(cache) = cache.lock()
        && let Some((cached_stamp, schema)) = cache.get(&roots)
        && *cached_stamp == stamp
    {
        return Ok(schema.clone());
    }
    let mut texts = Vec::with_capacity(files.len());
    for (f, name) in files.iter().zip(names) {
        let text = std::fs::read_to_string(f)
            .map_err(|e| format!("cannot read schema file {name}: {e}"))?;
        texts.push((name, text));
    }
    let sources: Vec<(&str, &str)> = texts
        .iter()
        .map(|(n, t)| (n.as_str(), t.as_str()))
        .collect();
    let index = SchemaIndex::parse(&sources).map_err(|e| format!("invalid SDL: {e}"))?;
    let schema = Schema {
        index: Arc::new(index),
        files: Arc::new(files),
    };
    if let Ok(mut cache) = cache.lock() {
        cache.insert(roots, (stamp, schema.clone()));
    }
    Ok(schema)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDL: &str = r#"
        extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])
        schema { query: Root }
        scalar DateTime
        type Root { product(sku: ID!): Product products(first: Int = 10): [Product!]! }
        type Product @key(fields: "sku") { sku: ID! name: String! }
        extend type Product { stock: Int! }
        interface Node { id: ID! }
        union Anything = Product
        enum Status { IN_STOCK SOLD_OUT }
        extend enum Status { DISCONTINUED }
        input Filter { status: Status! name: String limit: Int! = 10 }
        extend input Filter { tag: String }
    "#;

    #[test]
    fn indexes_definitions_and_extensions() {
        let index = SchemaIndex::parse(&[("s", SDL)]).unwrap();
        assert_eq!(index.root(Root::Query), Some("Root"));
        assert_eq!(index.root(Root::Mutation), None);
        let product = index.get("Product").unwrap();
        assert_eq!(product.kind, Kind::Object);
        assert!(product.has_key);
        assert_eq!(product.fields.len(), 3);
        let root = index.get("Root").unwrap();
        let products = root.field("products").unwrap();
        assert_eq!(products.ty.to_string(), "[Product!]!");
        assert!(products.args[0].has_default);
        assert!(!products.args[0].is_required());
        assert!(root.field("product").unwrap().args[0].is_required());
        assert_eq!(
            index.get("Status").unwrap().values,
            ["IN_STOCK", "SOLD_OUT", "DISCONTINUED"]
        );
        let filter = index.get("Filter").unwrap();
        assert_eq!(filter.input_fields.len(), 4);
        assert!(!filter.input_field("limit").unwrap().is_required());
        assert_eq!(index.get("Node").unwrap().kind, Kind::Interface);
        assert_eq!(index.get("Anything").unwrap().kind, Kind::Union);
        assert_eq!(index.get("DateTime").unwrap().kind, Kind::Scalar);
        assert_eq!(index.get("ID").unwrap().kind, Kind::Scalar);
        assert!(index.type_names().any(|n| n == "Filter"));
    }

    #[test]
    fn reports_syntax_errors_with_locations() {
        let err = SchemaIndex::parse(&[("bad.graphql", "type Query {")]).unwrap_err();
        assert!(err.starts_with("bad.graphql:1:"), "{err}");
    }

    #[test]
    fn crate_config() {
        assert_eq!(parse_crate_config("").unwrap(), None);
        assert_eq!(
            parse_crate_config("[package.metadata.artemis] # cfg\nschema = \"a.graphql\"").unwrap(),
            Some(vec!["a.graphql".to_owned()])
        );
        assert_eq!(
            parse_crate_config("[package.metadata.other]\nschema = \"a.graphql\"").unwrap(),
            None
        );
        assert!(parse_crate_config("[package.metadata.artemis]\nschema = 3").is_err());
        assert!(parse_crate_config("[package.metadata.artemis]\nschema = []").is_err());
        assert!(parse_crate_config("[package.metadata.artemis]\nschema = [\"a\"").is_err());
    }

    /// `Decide` in `spec/SchemaSource.tla`, every row: origin x
    /// `CARGO_MANIFEST_DIR` x what Cargo.toml says (read only when consulted).
    #[test]
    fn decide_source_agrees_with_the_model() {
        use Resolution::{Error, Load, Unchecked};
        let rows = [
            (
                Origin::Explicit,
                false,
                None,
                Error(ResolveError::NoManifestDir),
            ),
            (
                Origin::Explicit,
                true,
                None,
                Load {
                    origin: Origin::Explicit,
                    track_manifest: false,
                },
            ),
            (
                Origin::Crate,
                false,
                None,
                Unchecked {
                    track_manifest: false,
                },
            ),
            (
                Origin::Crate,
                true,
                Some(Config::Absent),
                Unchecked {
                    track_manifest: true,
                },
            ),
            (
                Origin::Crate,
                true,
                Some(Config::Present),
                Load {
                    origin: Origin::Crate,
                    track_manifest: true,
                },
            ),
            (
                Origin::Crate,
                true,
                Some(Config::Invalid),
                Error(ResolveError::Config),
            ),
        ];
        for (origin, dir, config, want) in rows {
            let mut read = false;
            let got = decide_source(origin, dir, || {
                read = true;
                config.expect("consulted only when the model reads Cargo.toml")
            });
            assert_eq!(got, want, "{origin:?} {dir} {config:?}");
            assert_eq!(read, config.is_some(), "{origin:?} {dir}");
        }
    }

    fn temp_crate(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("artemis-macros-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.graphql"), "type Query { a: Int }").unwrap();
        std::fs::write(dir.join("b.graphql"), "type Query { b: Int }").unwrap();
        dir
    }

    /// `ExplicitNeverIgnored` (spec/asis/SchemaSourceAsIs.tla): without
    /// `CARGO_MANIFEST_DIR` an explicit `schema = ...` was silently skipped
    /// (`load` returned `Ok(None)`: no SDL checks at all).
    #[test]
    fn an_explicit_schema_without_a_manifest_dir_is_an_error() {
        let source = SchemaSource::Explicit(vec!["a.graphql".to_owned()], Span::call_site());
        let err = source.load_from(None).err().expect("an error");
        assert!(err.to_string().contains("CARGO_MANIFEST_DIR"), "{err}");
        // Without an explicit schema there is nothing to resolve.
        let loaded = SchemaSource::Crate(Span::call_site())
            .load_from(None)
            .unwrap();
        assert!(loaded.schema.is_none());
        assert!(loaded.tracking().is_empty());
    }

    /// `IdeUpToDate` (spec/asis/SchemaSourceAsIs.tla): the Cargo.toml
    /// config was cached for the life of the process, so a long-lived
    /// proc-macro server (rust-analyzer) kept checking against the old
    /// `[package.metadata.artemis] schema` after an edit.
    #[test]
    fn an_edited_crate_config_is_seen_by_the_same_process() {
        let dir = temp_crate("config");
        let toml = |schema: &str| {
            format!(
                "[package]\nname = \"x\"\n\n[package.metadata.artemis]\nschema = \"{schema}\"\n"
            )
        };
        std::fs::write(dir.join("Cargo.toml"), toml("a.graphql")).unwrap();
        let source = SchemaSource::Crate(Span::call_site());
        let first = source.load_from(Some(&dir)).unwrap();
        assert!(
            first
                .schema
                .unwrap()
                .index
                .get("Query")
                .unwrap()
                .field("a")
                .is_some()
        );
        // A different size, so the stamp changes whatever the mtime
        // granularity of the file system.
        std::fs::write(dir.join("Cargo.toml"), toml("b.graphql") + "# edited\n").unwrap();
        let second = source.load_from(Some(&dir)).unwrap();
        let schema = second.schema.unwrap();
        assert!(schema.index.get("Query").unwrap().field("b").is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `CargoUpToDate` (spec/asis/SchemaSourceAsIs.tla): Cargo does not
    /// rebuild a crate when only its `[package.metadata]` changes, so the
    /// expansion must track Cargo.toml whenever it consulted it, found or
    /// not, and only then.
    #[test]
    fn cargo_toml_is_tracked_when_consulted() {
        let dir = temp_crate("tracking");
        let manifest = dir.join("Cargo.toml");
        let manifest = manifest.to_str().unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let none = SchemaSource::Crate(Span::call_site())
            .load_from(Some(&dir))
            .unwrap();
        assert!(none.schema.is_none());
        assert!(none.tracking().to_string().contains(manifest));
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"x\"\n[package.metadata.artemis]\nschema = \"a.graphql\"\n",
        )
        .unwrap();
        let some = SchemaSource::Crate(Span::call_site())
            .load_from(Some(&dir))
            .unwrap();
        let tracking = some.tracking().to_string();
        assert!(
            tracking.contains(manifest) && tracking.contains("a.graphql"),
            "{tracking}"
        );
        let explicit = SchemaSource::Explicit(vec!["b.graphql".to_owned()], Span::call_site())
            .load_from(Some(&dir))
            .unwrap();
        let tracking = explicit.tracking().to_string();
        assert!(
            !tracking.contains(manifest) && tracking.contains("b.graphql"),
            "{tracking}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn loads_files_and_directories_with_caching() {
        let dir = std::env::temp_dir().join(format!("artemis-macros-sdl-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("a.graphql"), "type Query { a: Int }").unwrap();
        std::fs::write(dir.join("nested/b.gql"), "extend type Query { b: Int }").unwrap();
        std::fs::write(dir.join("ignored.txt"), "not sdl").unwrap();
        let schema = load_cached(&dir, &[".".to_owned()]).unwrap();
        assert_eq!(schema.files.len(), 2);
        assert_eq!(schema.index.get("Query").unwrap().fields.len(), 2);
        let again = load_cached(&dir, &[".".to_owned()]).unwrap();
        assert!(Arc::ptr_eq(&schema.index, &again.index));
        let err = load_cached(&dir, &["missing.graphql".to_owned()])
            .err()
            .unwrap();
        assert!(err.contains("does not exist"), "{err}");
        std::fs::write(dir.join("a.graphql"), "type Query {").unwrap();
        let err = load_cached(&dir, &["a.graphql".to_owned()]).err().unwrap();
        assert!(err.starts_with("invalid SDL"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
