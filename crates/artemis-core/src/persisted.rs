//! Automatic Persisted Queries (APQ) and trusted operation stores (with
//! allow-list mode).
//!
//! Built entirely on the public [`Instrumentation`] hooks
//! (`on_request_start`, `wrap_parse`, `wrap_validate`) and [`DocumentCache`],
//! with zero external dependencies and no `unsafe`.
//!
//! # Two modes
//!
//! 1. **Automatic Persisted Queries (APQ)** ([`ApqConfig`],
//!    [`PersistedOperations::apq`]): implements the Apollo APQ v1 protocol
//!    (`extensions.persistedQuery = { version: 1, sha256Hash }`). Hash-only
//!    misses respond with `PersistedQueryNotFound` (`PERSISTED_QUERY_NOT_FOUND`);
//!    follow-up requests carrying both hash and query text verify the SHA-256
//!    digest, parse and validate the document (including depth/complexity and
//!    per-request validation hooks), and only then admit the validated
//!    `Arc<ast::Document>` into a bounded [`DocumentCache`] keyed by its
//!    32-byte SHA-256 digest.
//! 2. **Trusted operation store** ([`OperationManifest`], [`OperationStore`],
//!    [`TrustedOperationsConfig`], [`PersistedOperations::trusted`]): resolves
//!    pre-registered operations by ID (via `extensions.persistedQuery` or
//!    GraphQL-over-HTTP Appendix A `documentId`). In **allow-list mode** (the
//!    default for trusted stores), any request carrying a `query` string is
//!    rejected before parsing with `PersistedQueryOnly` (`PERSISTED_QUERY_ONLY`),
//!    even if its text matches a stored document. Trusted entries and their
//!    validated ASTs are never evicted by client traffic.
//!
//! # Validation reuse and depth guard
//!
//! Both modes serve validated `Arc<ast::Document>`s via
//! [`ParseResult::validated`] and declare [`InstrumentationPhases::REQUEST`] |
//! [`InstrumentationPhases::PARSE`] | [`InstrumentationPhases::VALIDATE`],
//! keeping execution, field resolution, compiled subscriptions, and incremental
//! delivery on their uninstrumented fast paths. Following
//! [`ValidationCacheability`], custom [`ValidationCacheability::PerRequest`]
//! validation hooks and the built-in `ExecutionRequest::max_depth` guard still
//! run on every persisted hit.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use artemis_parser as ast;

use crate::cache::{DocumentCache, DocumentCacheConfig};
use crate::depth::measure_document_depth;
use crate::error::GraphQLError;
use crate::executor::ExecutionResponse;
use crate::instrumentation::{
    Instrumentation, InstrumentationPhases, NextParse, NextValidate, ParseContext, ParseResult,
    RequestAction, RequestContext, ValidateContext, ValidateResult, ValidationCacheability,
};
use crate::json;
use crate::map::OrderedMap;
use crate::sha256::{ct_eq_digest, parse_sha256_hex_fast as parse_sha256_hex, sha256, sha256_hex};
use crate::value::Value;

/// Supported APQ protocol version (`1`).
pub const APQ_VERSION: i64 = 1;

/// Apollo persisted query manifest `format` field value.
pub const APOLLO_MANIFEST_FORMAT: &str = "apollo-persisted-query-manifest";

/// Supported Apollo persisted query manifest `version` field value.
pub const APOLLO_MANIFEST_VERSION: i64 = 1;

/// Error message for an unknown APQ hash or unlisted persisted operation.
pub const PERSISTED_QUERY_NOT_FOUND_MESSAGE: &str = "PersistedQueryNotFound";

/// Extension `code` for an APQ cache miss (triggers client retry with query text).
pub const PERSISTED_QUERY_NOT_FOUND_CODE: &str = "PERSISTED_QUERY_NOT_FOUND";

/// Error message when persisted queries / APQ are not supported by the server.
pub const PERSISTED_QUERY_NOT_SUPPORTED_MESSAGE: &str = "PersistedQueryNotSupported";

/// Extension `code` when persisted queries / APQ are not supported by the server.
pub const PERSISTED_QUERY_NOT_SUPPORTED_CODE: &str = "PERSISTED_QUERY_NOT_SUPPORTED";

/// Error message when a client-supplied `sha256Hash` does not match `query`.
pub const PERSISTED_QUERY_HASH_MISMATCH_MESSAGE: &str = "provided sha does not match query";

/// Extension `code` when a client-supplied `sha256Hash` does not match `query`.
pub const PERSISTED_QUERY_HASH_MISMATCH_CODE: &str = "PERSISTED_QUERY_HASH_MISMATCH";

/// Error message when `extensions.persistedQuery.version` is not `1`.
pub const PERSISTED_QUERY_UNSUPPORTED_VERSION_MESSAGE: &str = "Unsupported persisted query version";

/// Error message when an allow-list server rejects an arbitrary query document.
pub const PERSISTED_QUERY_ONLY_MESSAGE: &str = "PersistedQueryOnly";

/// Extension `code` when an allow-list server rejects an arbitrary query document.
pub const PERSISTED_QUERY_ONLY_CODE: &str = "PERSISTED_QUERY_ONLY";

/// Extension `code` when an operation ID is not found in a trusted store (and
/// APQ is disabled).
pub const PERSISTED_QUERY_NOT_IN_LIST_CODE: &str = "PERSISTED_QUERY_NOT_IN_LIST";

/// Error message when both an operation ID and a query body are sent while APQ
/// is disabled.
pub const CANNOT_SEND_PQ_ID_AND_BODY_MESSAGE: &str =
    "Sending a persisted query ID and a body in the same request is disallowed";

/// Extension `code` when both an operation ID and a query body are sent while
/// APQ is disabled.
pub const CANNOT_SEND_PQ_ID_AND_BODY_CODE: &str = "CANNOT_SEND_PQ_ID_AND_BODY";

/// Build the standard `PersistedQueryNotFound` APQ miss response.
pub fn persisted_query_not_found_response() -> ExecutionResponse {
    ExecutionResponse::from_errors(vec![
        GraphQLError::new(PERSISTED_QUERY_NOT_FOUND_MESSAGE)
            .with_extension("code", Value::from(PERSISTED_QUERY_NOT_FOUND_CODE)),
    ])
}

/// Build the standard `PersistedQueryNotSupported` response.
pub fn persisted_query_not_supported_response() -> ExecutionResponse {
    ExecutionResponse::from_errors(vec![
        GraphQLError::new(PERSISTED_QUERY_NOT_SUPPORTED_MESSAGE)
            .with_extension("code", Value::from(PERSISTED_QUERY_NOT_SUPPORTED_CODE)),
    ])
}

fn persisted_query_not_in_list_response() -> ExecutionResponse {
    ExecutionResponse::from_errors(vec![
        GraphQLError::new(PERSISTED_QUERY_NOT_FOUND_MESSAGE)
            .with_extension("code", Value::from(PERSISTED_QUERY_NOT_IN_LIST_CODE)),
    ])
}

fn persisted_query_only_response() -> ExecutionResponse {
    ExecutionResponse::from_errors(vec![
        GraphQLError::new(PERSISTED_QUERY_ONLY_MESSAGE)
            .with_extension("code", Value::from(PERSISTED_QUERY_ONLY_CODE)),
    ])
}

fn hash_mismatch_response() -> ExecutionResponse {
    ExecutionResponse::from_errors(vec![
        GraphQLError::new(PERSISTED_QUERY_HASH_MISMATCH_MESSAGE)
            .with_extension("code", Value::from(PERSISTED_QUERY_HASH_MISMATCH_CODE)),
    ])
}

fn unsupported_version_response() -> ExecutionResponse {
    ExecutionResponse::from_errors(vec![GraphQLError::new(
        PERSISTED_QUERY_UNSUPPORTED_VERSION_MESSAGE,
    )])
}

fn cannot_send_id_and_body_response() -> ExecutionResponse {
    ExecutionResponse::from_errors(vec![
        GraphQLError::new(CANNOT_SEND_PQ_ID_AND_BODY_MESSAGE)
            .with_extension("code", Value::from(CANNOT_SEND_PQ_ID_AND_BODY_CODE)),
    ])
}

fn ambiguous_id_response() -> ExecutionResponse {
    ExecutionResponse::from_errors(vec![
        GraphQLError::new("Request must not specify both documentId and extensions.persistedQuery")
            .with_extension("code", Value::from("BAD_REQUEST")),
    ])
}

// ---------------------------------------------------------------------------
// Trusted operation store trait & manifest
// ---------------------------------------------------------------------------

/// An operation returned by an [`OperationStore`].
#[derive(Debug, Clone)]
pub enum StoredOperation {
    /// Raw GraphQL document source text. Artemis parses and validates it on
    /// execution (using [`DocumentCache`] when enabled).
    Source(Arc<str>),
    /// A pre-validated AST (for example from a manifest's un-evictable cache
    /// or a caller-managed store). Built-in GraphQL validation and inner
    /// [`ValidationCacheability::DocumentOnly`] hooks are skipped, while
    /// [`ValidationCacheability::PerRequest`] hooks and the built-in
    /// `max_depth` guard still run.
    Validated(Arc<ast::Document>),
}

impl StoredOperation {
    /// Construct a [`StoredOperation::Source`] from any string-like value.
    pub fn source(body: impl Into<Arc<str>>) -> Self {
        Self::Source(body.into())
    }

    /// Construct a [`StoredOperation::Validated`] from a validated AST.
    pub const fn validated(doc: Arc<ast::Document>) -> Self {
        Self::Validated(doc)
    }
}

/// Backend trait for a trusted persisted operation store.
///
/// Implement this trait to load trusted operations from your own backing store
/// (for example an embedded map, hot-reloaded manifest, or local snapshot).
/// Artemis never writes client-supplied documents to an `OperationStore` and
/// never evicts entries from it.
pub trait OperationStore: Send + Sync {
    /// Look up a trusted operation by its client-supplied identifier.
    ///
    /// Returns `None` if `id` is not registered.
    fn get(&self, id: &str) -> Option<StoredOperation>;

    /// Convert into a shared trait object without double-wrapping an existing
    /// [`Arc`].
    #[doc(hidden)]
    #[inline]
    fn into_shared(self) -> Arc<dyn OperationStore>
    where
        Self: Sized + 'static,
    {
        Arc::new(self)
    }
}

impl<T: OperationStore> OperationStore for Arc<T> {
    #[inline]
    fn get(&self, id: &str) -> Option<StoredOperation> {
        (**self).get(id)
    }

    #[inline]
    fn into_shared(self) -> Arc<dyn OperationStore>
    where
        Self: Sized + 'static,
    {
        self
    }
}

impl OperationStore for Arc<dyn OperationStore> {
    #[inline]
    fn get(&self, id: &str) -> Option<StoredOperation> {
        (**self).get(id)
    }

    #[inline]
    fn into_shared(self) -> Arc<dyn OperationStore>
    where
        Self: Sized + 'static,
    {
        self
    }
}

/// One entry in an [`OperationManifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestOperation {
    /// Unique operation identifier (typically the lowercase SHA-256 hex digest
    /// of `body`, or a custom build-time ID).
    pub id: String,
    /// GraphQL executable document text.
    pub body: Arc<str>,
    /// Optional operation name (informational, as emitted by Apollo manifest
    /// generators).
    pub name: Option<String>,
    /// Optional operation type (`"query"`, `"mutation"`, `"subscription"`).
    pub operation_type: Option<String>,
}

/// Error returned when loading or parsing an [`OperationManifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestError {
    message: String,
}

impl ManifestError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ManifestError {}

/// An in-memory manifest of trusted persisted operations.
///
/// Can be built programmatically ([`OperationManifest::new`],
/// [`OperationManifest::insert`], [`OperationManifest::insert_hashed`]), or
/// loaded from:
/// - **Apollo persisted query manifest v1 JSON**
///   (`"format": "apollo-persisted-query-manifest"`, `"version": 1`,
///   `"operations": [{ "id", "body", ... }]`) via
///   [`OperationManifest::from_apollo_json`] /
///   [`OperationManifest::from_apollo_file`];
/// - **Flat ID-to-document JSON maps** (`{ "<id>": "<query>", ... }`, used by
///   GraphQL Yoga, Relay, and `gql.tada`) via
///   [`OperationManifest::from_id_map_json`] /
///   [`OperationManifest::from_id_map_file`].
///
/// When installed in [`PersistedOperations`], each manifest entry's validated
/// `Arc<ast::Document>` is cached in a dedicated, server-local, un-evictable
/// slot on first valid execution so client traffic can never evict trusted
/// operations.
#[derive(Debug, Clone, Default)]
pub struct OperationManifest {
    entries: Vec<ManifestOperation>,
    by_id: HashMap<String, usize>,
}

impl OperationManifest {
    /// Create an empty manifest.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or replace an operation with an explicit `id` and GraphQL `body`.
    pub fn insert(&mut self, id: impl Into<String>, body: impl Into<String>) -> &mut Self {
        let id = id.into();
        let body: Arc<str> = Arc::from(body.into());
        if let Some(&idx) = self.by_id.get(&id) {
            self.entries[idx].body = body;
        } else {
            let idx = self.entries.len();
            self.by_id.insert(id.clone(), idx);
            self.entries.push(ManifestOperation {
                id,
                body,
                name: None,
                operation_type: None,
            });
        }
        self
    }

    /// Insert `body` keyed by its lowercase SHA-256 hex digest, returning the
    /// computed ID.
    pub fn insert_hashed(&mut self, body: impl Into<String>) -> String {
        let body = body.into();
        let id = sha256_hex(body.as_bytes());
        self.insert(id.clone(), body);
        id
    }

    /// Chainable version of [`OperationManifest::insert`].
    pub fn with_operation(mut self, id: impl Into<String>, body: impl Into<String>) -> Self {
        self.insert(id, body);
        self
    }

    /// Chainable version of [`OperationManifest::insert_hashed`].
    pub fn with_hashed_operation(mut self, body: impl Into<String>) -> Self {
        self.insert_hashed(body);
        self
    }

    /// Parse an Apollo persisted query manifest v1 JSON string:
    ///
    /// ```json
    /// {
    ///   "format": "apollo-persisted-query-manifest",
    ///   "version": 1,
    ///   "operations": [
    ///     { "id": "<sha256-or-id>", "body": "query ...", "name": "...", "type": "query" }
    ///   ]
    /// }
    /// ```
    pub fn from_apollo_json(input: &str) -> Result<Self, ManifestError> {
        let value = json::parse(input)
            .map_err(|e| ManifestError::new(format!("invalid manifest JSON: {e}")))?;
        let Some(root) = value.as_object() else {
            return Err(ManifestError::new("manifest root must be a JSON object"));
        };
        let Some(format) = root.get("format").and_then(Value::as_str) else {
            return Err(ManifestError::new(
                "manifest is missing string field \"format\"",
            ));
        };
        if format != APOLLO_MANIFEST_FORMAT {
            return Err(ManifestError::new(format!(
                "unsupported manifest format \"{format}\" (expected \"{APOLLO_MANIFEST_FORMAT}\")"
            )));
        }
        let Some(version) = root.get("version").and_then(Value::as_i64) else {
            return Err(ManifestError::new(
                "manifest is missing integer field \"version\"",
            ));
        };
        if version != APOLLO_MANIFEST_VERSION {
            return Err(ManifestError::new(format!(
                "unsupported manifest version {version} (expected {APOLLO_MANIFEST_VERSION})"
            )));
        }
        let Some(ops) = root.get("operations").and_then(Value::as_list) else {
            return Err(ManifestError::new(
                "manifest is missing array field \"operations\"",
            ));
        };

        let mut manifest = Self {
            entries: Vec::with_capacity(ops.len()),
            by_id: HashMap::with_capacity(ops.len()),
        };
        for (i, item) in ops.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                return Err(ManifestError::new(format!(
                    "manifest operations[{i}] must be a JSON object"
                )));
            };
            let Some(id) = obj.get("id").and_then(Value::as_str) else {
                return Err(ManifestError::new(format!(
                    "manifest operations[{i}] is missing string field \"id\""
                )));
            };
            if id.is_empty() {
                return Err(ManifestError::new(format!(
                    "manifest operations[{i}] has an empty \"id\""
                )));
            }
            let Some(body) = obj.get("body").and_then(Value::as_str) else {
                return Err(ManifestError::new(format!(
                    "manifest operations[{i}] is missing string field \"body\""
                )));
            };
            if body.is_empty() {
                return Err(ManifestError::new(format!(
                    "manifest operations[{i}] has an empty \"body\""
                )));
            }
            let name = match obj.get("name") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => {
                    return Err(ManifestError::new(format!(
                        "manifest operations[{i}] field \"name\" must be a string or null"
                    )));
                }
            };
            let operation_type = match obj.get("type") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => {
                    return Err(ManifestError::new(format!(
                        "manifest operations[{i}] field \"type\" must be a string or null"
                    )));
                }
            };
            if manifest.by_id.contains_key(id) {
                return Err(ManifestError::new(format!(
                    "duplicate operation id \"{id}\" in manifest"
                )));
            }
            let idx = manifest.entries.len();
            manifest.by_id.insert(id.to_owned(), idx);
            manifest.entries.push(ManifestOperation {
                id: id.to_owned(),
                body: Arc::from(body),
                name,
                operation_type,
            });
        }
        Ok(manifest)
    }

    /// Load an Apollo persisted query manifest v1 JSON file from disk.
    pub fn from_apollo_file(path: impl AsRef<Path>) -> Result<Self, ManifestError> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path).map_err(|e| {
            ManifestError::new(format!("failed to read manifest {}: {e}", path.display()))
        })?;
        Self::from_apollo_json(&content)
    }

    /// Parse a flat `{ "<id>": "<query>", ... }` JSON manifest (as produced by
    /// Relay, GraphQL Yoga, and `gql.tada`).
    pub fn from_id_map_json(input: &str) -> Result<Self, ManifestError> {
        let value = json::parse(input)
            .map_err(|e| ManifestError::new(format!("invalid manifest JSON: {e}")))?;
        let Some(root) = value.as_object() else {
            return Err(ManifestError::new("manifest root must be a JSON object"));
        };
        let mut manifest = Self {
            entries: Vec::with_capacity(root.len()),
            by_id: HashMap::with_capacity(root.len()),
        };
        for (id, body_val) in root {
            if id.is_empty() {
                return Err(ManifestError::new(
                    "manifest contains an empty operation id",
                ));
            }
            let Some(body) = body_val.as_str() else {
                return Err(ManifestError::new(format!(
                    "manifest entry for \"{id}\" must be a GraphQL string"
                )));
            };
            if body.is_empty() {
                return Err(ManifestError::new(format!(
                    "manifest entry for \"{id}\" has an empty body"
                )));
            }
            let idx = manifest.entries.len();
            manifest.by_id.insert(id.clone(), idx);
            manifest.entries.push(ManifestOperation {
                id: id.clone(),
                body: Arc::from(body),
                name: None,
                operation_type: None,
            });
        }
        Ok(manifest)
    }

    /// Load a flat `{ "<id>": "<query>", ... }` JSON manifest file from disk.
    pub fn from_id_map_file(path: impl AsRef<Path>) -> Result<Self, ManifestError> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path).map_err(|e| {
            ManifestError::new(format!("failed to read manifest {}: {e}", path.display()))
        })?;
        Self::from_id_map_json(&content)
    }

    /// Serialize this manifest in Apollo persisted query manifest v1 JSON
    /// format.
    pub fn to_apollo_json(&self) -> String {
        let ops = self
            .entries
            .iter()
            .map(|entry| {
                let mut obj = OrderedMap::with_capacity(4);
                obj.push_unique("id".to_owned(), Value::from(entry.id.as_str()));
                obj.push_unique("body".to_owned(), Value::from(entry.body.as_ref()));
                if let Some(name) = &entry.name {
                    obj.push_unique("name".to_owned(), Value::from(name.as_str()));
                }
                if let Some(op_type) = &entry.operation_type {
                    obj.push_unique("type".to_owned(), Value::from(op_type.as_str()));
                }
                Value::Object(obj)
            })
            .collect();
        let mut root = OrderedMap::with_capacity(3);
        root.push_unique("format".to_owned(), Value::from(APOLLO_MANIFEST_FORMAT));
        root.push_unique("version".to_owned(), Value::Int(APOLLO_MANIFEST_VERSION));
        root.push_unique("operations".to_owned(), Value::List(ops));
        Value::Object(root).to_json_string()
    }

    /// Number of operations in this manifest.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// `true` if the manifest contains no operations.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Look up the GraphQL body for `id`.
    #[inline]
    pub fn get(&self, id: &str) -> Option<&str> {
        self.by_id
            .get(id)
            .map(|&idx| self.entries[idx].body.as_ref())
    }

    /// `true` if `id` is present in the manifest.
    #[inline]
    pub fn contains_id(&self, id: &str) -> bool {
        self.by_id.contains_key(id)
    }

    /// Iterate over all entries in insertion order.
    pub fn operations(&self) -> &[ManifestOperation] {
        &self.entries
    }

    #[inline]
    fn index_of(&self, id: &str) -> Option<usize> {
        self.by_id.get(id).copied()
    }
}

impl OperationStore for OperationManifest {
    fn get(&self, id: &str) -> Option<StoredOperation> {
        self.by_id
            .get(id)
            .map(|&idx| StoredOperation::Source(Arc::clone(&self.entries[idx].body)))
    }
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for OperationManifest {
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        let mut manifest = Self::new();
        for (id, body) in iter {
            manifest.insert(id, body);
        }
        manifest
    }
}

// ---------------------------------------------------------------------------
// Configuration types
// ---------------------------------------------------------------------------

/// Configuration for Automatic Persisted Queries (APQ).
///
/// By default, APQ stores registered validated documents in its own bounded
/// [`DocumentCache`] (sized by [`DocumentCacheConfig::default`]) keyed by
/// 32-byte SHA-256 digests so that:
/// - clients cannot exhaust memory via unbounded registrations,
/// - one-shot junk registration floods are rejected by `TinyLFU` doorkeeper
///   admission without evicting hot APQ entries, and
/// - normal non-APQ traffic and APQ traffic do not compete for eviction slots.
///
/// Call [`ApqConfig::with_shared_cache`] to share an explicit
/// `Arc<DocumentCache>` (for example the server's document cache) if you prefer
/// a single combined memory cap.
#[derive(Debug, Clone)]
pub struct ApqConfig {
    cache_config: DocumentCacheConfig,
    shared_cache: Option<Arc<DocumentCache>>,
}

impl Default for ApqConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl ApqConfig {
    /// Create an APQ configuration with [`DocumentCacheConfig::default`] bounds.
    pub const fn new() -> Self {
        Self {
            cache_config: DocumentCacheConfig::new(),
            shared_cache: None,
        }
    }

    /// Set the maximum number of APQ-registered documents (default `1,024`).
    pub const fn max_entries(mut self, max_entries: usize) -> Self {
        self.cache_config = self.cache_config.max_entries(max_entries);
        self
    }

    /// Set the maximum total tracked source bytes of APQ-registered documents
    /// (default `4 MiB`).
    pub const fn max_bytes(mut self, max_bytes: usize) -> Self {
        self.cache_config = self.cache_config.max_bytes(max_bytes);
        self
    }

    /// Set the maximum source byte length of any single document eligible for
    /// APQ registration (default `64 KiB`).
    pub const fn max_document_bytes(mut self, max_document_bytes: usize) -> Self {
        self.cache_config = self.cache_config.max_document_bytes(max_document_bytes);
        self
    }

    /// Set all APQ cache bounds from a [`DocumentCacheConfig`].
    pub const fn cache_config(mut self, config: DocumentCacheConfig) -> Self {
        self.cache_config = config;
        self
    }

    /// Store APQ registrations in a caller-supplied shared [`DocumentCache`]
    /// instead of allocating a dedicated APQ cache.
    pub fn with_shared_cache(mut self, cache: Arc<DocumentCache>) -> Self {
        self.shared_cache = Some(cache);
        self
    }

    /// The configured cache bounds (ignored when [`Self::with_shared_cache`] is
    /// set).
    pub const fn bounds(&self) -> DocumentCacheConfig {
        self.cache_config
    }

    fn build_cache(self) -> Arc<DocumentCache> {
        self.shared_cache
            .unwrap_or_else(|| Arc::new(DocumentCache::with_config(self.cache_config)))
    }
}

enum TrustedStoreBackend {
    Manifest(OperationManifest),
    Custom(Arc<dyn OperationStore>),
}

/// Configuration for a trusted persisted operation store (with allow-list mode
/// on by default).
///
/// In **allow-list mode** (`allow_arbitrary == false`, the default), every
/// request carrying a GraphQL `query` string is rejected before lexing or
/// parsing with `PersistedQueryOnly` (`PERSISTED_QUERY_ONLY`), even if its
/// text matches a stored document. Clients must reference trusted operations by
/// ID via `extensions.persistedQuery` or `documentId`.
///
/// In **permissive mode** (`allow_arbitrary == true`), trusted IDs are resolved
/// from the store (never evicted by client traffic) while freeform GraphQL
/// queries are also accepted.
pub struct TrustedOperationsConfig {
    backend: TrustedStoreBackend,
    allow_arbitrary: bool,
}

impl fmt::Debug for TrustedOperationsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("TrustedOperationsConfig");
        match &self.backend {
            TrustedStoreBackend::Manifest(m) => s.field("manifest_entries", &m.len()),
            TrustedStoreBackend::Custom(_) => s.field("store", &"custom"),
        };
        s.field("allow_arbitrary", &self.allow_arbitrary).finish()
    }
}

impl TrustedOperationsConfig {
    /// Strict allow-list mode backed by an in-memory [`OperationManifest`].
    pub const fn allow_list(manifest: OperationManifest) -> Self {
        Self {
            backend: TrustedStoreBackend::Manifest(manifest),
            allow_arbitrary: false,
        }
    }

    /// Strict allow-list mode backed by a custom [`OperationStore`] (owned,
    /// `Arc<S>`, or `Arc<dyn OperationStore>`).
    pub fn allow_list_store(store: impl OperationStore + 'static) -> Self {
        Self {
            backend: TrustedStoreBackend::Custom(store.into_shared()),
            allow_arbitrary: false,
        }
    }

    /// Permissive trusted store backed by an [`OperationManifest`]: trusted IDs
    /// resolve from the manifest and freeform queries are also accepted.
    pub const fn permissive(manifest: OperationManifest) -> Self {
        Self {
            backend: TrustedStoreBackend::Manifest(manifest),
            allow_arbitrary: true,
        }
    }

    /// Permissive trusted store backed by a custom [`OperationStore`] (owned,
    /// `Arc<S>`, or `Arc<dyn OperationStore>`).
    pub fn permissive_store(store: impl OperationStore + 'static) -> Self {
        Self {
            backend: TrustedStoreBackend::Custom(store.into_shared()),
            allow_arbitrary: true,
        }
    }

    /// Control whether arbitrary (non-persisted) GraphQL documents are accepted
    /// (`false` = strict allow-list mode).
    pub const fn allow_arbitrary(mut self, allow: bool) -> Self {
        self.allow_arbitrary = allow;
        self
    }

    /// `true` when strict allow-list enforcement is active.
    #[inline]
    pub const fn is_allow_list(&self) -> bool {
        !self.allow_arbitrary
    }
}

// ---------------------------------------------------------------------------
// Internal runtime state & instrumentation
// ---------------------------------------------------------------------------

struct CachedManifestEntry {
    doc: Arc<ast::Document>,
    /// Pre-wrapped `PARSE`-only instrumentation slice returning
    /// `ParseResult::validated(doc)` so `artemis-server` can serve manifest
    /// hits on the unboxed fast path with zero per-request `Arc`/`Vec`
    /// allocations via `ExecutionRequest::with_shared_instrumentations`.
    parse_hit: Arc<[Arc<dyn Instrumentation>]>,
}

/// Minimal `PARSE`-only [`Instrumentation`] returning a pre-validated
/// `Arc<ast::Document>` via [`ParseResult::validated`].
///
/// Declaring only [`InstrumentationPhases::PARSE`] keeps `artemis_core::execute`
/// on its unboxed parse/validate-only fast path while preserving
/// `validated_by = Some(0)`, `max_depth`, and source-location semantics.
struct PreValidatedDoc(Arc<ast::Document>);

impl Instrumentation for PreValidatedDoc {
    #[inline]
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::PARSE
    }

    #[inline]
    fn validation_cacheability(&self) -> ValidationCacheability {
        ValidationCacheability::DocumentOnly
    }

    #[inline]
    fn wrap_parse<'a>(&'a self, _ctx: ParseContext<'a>, _next: NextParse<'a>) -> ParseResult {
        ParseResult::validated(Arc::clone(&self.0))
    }
}

enum TrustedRuntime {
    Manifest {
        manifest: OperationManifest,
        /// Server-local, fixed-size, un-evictable validated AST cache indexed
        /// 1:1 with `manifest.entries`. Populated on first valid execution.
        validated: Box<[OnceLock<CachedManifestEntry>]>,
    },
    Custom(Arc<dyn OperationStore>),
}

impl TrustedRuntime {
    fn from_backend(backend: TrustedStoreBackend) -> Self {
        match backend {
            TrustedStoreBackend::Manifest(manifest) => {
                let mut slots = Vec::with_capacity(manifest.len());
                slots.resize_with(manifest.len(), OnceLock::new);
                Self::Manifest {
                    manifest,
                    validated: slots.into_boxed_slice(),
                }
            }
            TrustedStoreBackend::Custom(store) => Self::Custom(store),
        }
    }

    /// Look up `id` in the trusted store. Checks exact `id` first; if `id` is a
    /// GraphQL-over-HTTP Appendix A `"sha256:<64 hex>"` identifier and the exact
    /// string is not present, falls back to the bare 64-char hex digest so
    /// Appendix A clients work seamlessly against Apollo manifests.
    fn lookup(&self, id: &str) -> Option<TrustedHit> {
        if let Some(hit) = self.lookup_exact(id) {
            return Some(hit);
        }
        if let Some(hex) = strip_sha256_prefix(id) {
            return self.lookup_exact(hex);
        }
        None
    }

    fn lookup_exact(&self, id: &str) -> Option<TrustedHit> {
        match self {
            Self::Manifest {
                manifest,
                validated,
            } => {
                let idx = manifest.index_of(id)?;
                if let Some(entry) = validated[idx].get() {
                    Some(TrustedHit::ManifestValidated {
                        doc: Arc::clone(&entry.doc),
                        parse_hit: Arc::clone(&entry.parse_hit),
                    })
                } else {
                    Some(TrustedHit::ManifestCold {
                        index: idx,
                        body: Arc::clone(&manifest.entries[idx].body),
                    })
                }
            }
            Self::Custom(store) => match store.get(id)? {
                StoredOperation::Validated(doc) => Some(TrustedHit::Validated(doc)),
                StoredOperation::Source(body) => Some(TrustedHit::CustomSource(body)),
            },
        }
    }

    fn cache_manifest_doc(&self, index: usize, doc: Arc<ast::Document>) {
        if let Self::Manifest { validated, .. } = self
            && let Some(slot) = validated.get(index)
        {
            let inst: Arc<dyn Instrumentation> = Arc::new(PreValidatedDoc(Arc::clone(&doc)));
            let parse_hit: Arc<[Arc<dyn Instrumentation>]> = Arc::from([inst]);
            let _ = slot.set(CachedManifestEntry { doc, parse_hit });
        }
    }
}

enum TrustedHit {
    ManifestValidated {
        doc: Arc<ast::Document>,
        parse_hit: Arc<[Arc<dyn Instrumentation>]>,
    },
    Validated(Arc<ast::Document>),
    ManifestCold {
        index: usize,
        body: Arc<str>,
    },
    CustomSource(Arc<str>),
}

/// Deferred APQ admission metadata (boxed inside [`PersistedState`] so the
/// common `ValidatedHit` variant stays 16 bytes instead of 48 bytes).
struct PendingApqRegistration {
    digest: [u8; 32],
    source_bytes: usize,
}

/// Per-request state passed from `on_request_start` to `wrap_parse` /
/// `wrap_validate`.
enum PersistedState {
    /// Hit in the APQ cache or trusted store with a validated AST ready to
    /// execute without parsing or built-in validation.
    ValidatedHit(Arc<ast::Document>),
    /// APQ registration (`query` + verified `sha256Hash`) waiting for
    /// validation and built-in depth checks to succeed before admission.
    PendingApqRegister(Box<PendingApqRegistration>),
    /// First execution of a trusted manifest entry; store its validated AST in
    /// the un-evictable `OnceLock` slot once validation succeeds.
    PendingManifestCache { index: usize },
}

enum PersistedExt<'a> {
    Absent,
    UnsupportedVersion,
    Malformed,
    V1 { id: &'a str },
}

fn parse_persisted_query_ext(extensions: &OrderedMap<String, Value>) -> PersistedExt<'_> {
    let Some(pq_val) = extensions.get("persistedQuery") else {
        return PersistedExt::Absent;
    };
    let Some(obj) = pq_val.as_object() else {
        return PersistedExt::Malformed;
    };
    match obj.get("version") {
        Some(Value::Int(APQ_VERSION)) => {}
        Some(_) => return PersistedExt::UnsupportedVersion,
        None => return PersistedExt::Malformed,
    }
    match obj.get("sha256Hash") {
        Some(Value::String(id)) if !id.is_empty() => PersistedExt::V1 { id: id.as_str() },
        _ => PersistedExt::Malformed,
    }
}

/// Strip a GraphQL-over-HTTP Appendix A `"sha256:<64 hex>"` prefix when
/// present, returning the bare 64-character hex string.
fn strip_sha256_prefix(id: &str) -> Option<&str> {
    let hex = id.strip_prefix("sha256:")?;
    parse_sha256_hex(hex).map(|_| hex)
}

/// Persisted operations [`Instrumentation`] supporting Automatic Persisted
/// Queries (APQ), trusted operation stores (with allow-list or permissive
/// mode), or an explicit `PersistedQueryNotSupported` responder.
///
/// Bind one `PersistedOperations` instance to a single [`crate::Schema`]:
/// validated ASTs cached in APQ or trusted manifest slots are validated against
/// that schema.
pub struct PersistedOperations {
    trusted: Option<TrustedRuntime>,
    allow_arbitrary: bool,
    apq: Option<Arc<DocumentCache>>,
    explicit_not_supported: bool,
}

impl fmt::Debug for PersistedOperations {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PersistedOperations")
            .field("trusted", &self.trusted.is_some())
            .field("allow_arbitrary", &self.allow_arbitrary)
            .field("apq", &self.apq.is_some())
            .field("explicit_not_supported", &self.explicit_not_supported)
            .finish()
    }
}

impl PersistedOperations {
    /// Enable Automatic Persisted Queries (APQ) only.
    pub fn apq(config: ApqConfig) -> Self {
        Self {
            trusted: None,
            allow_arbitrary: true,
            apq: Some(config.build_cache()),
            explicit_not_supported: false,
        }
    }

    /// Explicitly answer `PersistedQueryNotSupported`
    /// (`PERSISTED_QUERY_NOT_SUPPORTED`) to any request carrying
    /// `extensions.persistedQuery` (or a hash-only `documentId`), while letting
    /// normal queries pass through unchanged.
    ///
    /// Useful for subgraphs behind an Apollo Router with APQ enabled that want
    /// the router to disable subgraph APQ and retry with plain query strings.
    pub const fn apq_not_supported() -> Self {
        Self {
            trusted: None,
            allow_arbitrary: true,
            apq: None,
            explicit_not_supported: true,
        }
    }

    /// Enable a trusted operation store (in allow-list or permissive mode)
    /// without APQ.
    pub fn trusted(config: TrustedOperationsConfig) -> Self {
        Self {
            trusted: Some(TrustedRuntime::from_backend(config.backend)),
            allow_arbitrary: config.allow_arbitrary,
            apq: None,
            explicit_not_supported: false,
        }
    }

    /// Combine a **permissive** trusted operation store with APQ fallback.
    ///
    /// Returns `Err` if `trusted` is in allow-list mode (`allow_arbitrary ==
    /// false`), because allow-list enforcement and dynamic APQ registration are
    /// mutually exclusive.
    pub fn trusted_and_apq(
        trusted: TrustedOperationsConfig,
        apq: ApqConfig,
    ) -> Result<Self, &'static str> {
        if !trusted.allow_arbitrary {
            return Err(
                "cannot combine allow-list mode with Automatic Persisted Queries (APQ): \
                 disable APQ for an allow-list, or use TrustedOperationsConfig::permissive",
            );
        }
        Ok(Self {
            trusted: Some(TrustedRuntime::from_backend(trusted.backend)),
            allow_arbitrary: true,
            apq: Some(apq.build_cache()),
            explicit_not_supported: false,
        })
    }

    /// The bounded [`DocumentCache`] backing APQ registrations, if APQ is
    /// enabled.
    #[inline]
    pub const fn apq_cache(&self) -> Option<&Arc<DocumentCache>> {
        self.apq.as_ref()
    }

    /// `true` if Automatic Persisted Queries (APQ) are enabled.
    #[inline]
    pub const fn has_apq(&self) -> bool {
        self.apq.is_some()
    }

    /// `true` if a trusted operation store is configured.
    #[inline]
    pub const fn has_trusted_store(&self) -> bool {
        self.trusted.is_some()
    }

    /// `true` if strict allow-list mode is active.
    #[inline]
    pub const fn is_allow_list(&self) -> bool {
        self.trusted.is_some() && !self.allow_arbitrary
    }

    /// Non-mutating lookup of a persisted operation identified by `document_id`
    /// or `extensions.persistedQuery`.
    ///
    /// Used by transports (such as `artemis-axum`'s GET mutation guard) to
    /// inspect whether a hash/ID-only GET request resolves to a mutation
    /// without altering APQ cache statistics or eviction metadata.
    pub fn peek_operation(
        &self,
        document_id: Option<&str>,
        extensions: &OrderedMap<String, Value>,
    ) -> Option<StoredOperation> {
        let doc_id = document_id.filter(|id| !id.is_empty());
        let pq_ext = parse_persisted_query_ext(extensions);

        if doc_id.is_some() && !matches!(pq_ext, PersistedExt::Absent) {
            return None;
        }

        if let Some(id) = doc_id {
            return self.peek_trusted(id);
        }

        if let PersistedExt::V1 { id } = pq_ext {
            if let Some(op) = self.peek_trusted(id) {
                return Some(op);
            }
            if let Some(apq) = &self.apq
                && let Some(digest) = parse_sha256_hex(id)
                && let Some(doc) = apq.peek_by_sha256(&digest)
            {
                return Some(StoredOperation::Validated(doc));
            }
        }
        None
    }

    fn peek_trusted(&self, id: &str) -> Option<StoredOperation> {
        let trusted = self.trusted.as_ref()?;
        match trusted.lookup(id)? {
            TrustedHit::ManifestValidated { doc, .. } | TrustedHit::Validated(doc) => {
                Some(StoredOperation::Validated(doc))
            }
            TrustedHit::ManifestCold { body, .. } | TrustedHit::CustomSource(body) => {
                Some(StoredOperation::Source(body))
            }
        }
    }

    /// Internal fast-path resolution for `artemis-server`'s `Server::execute`
    /// when no user-installed `Instrumentation` is active.
    ///
    /// Resolves validated trusted-store / APQ hits, plain freeform queries, and
    /// short-circuit rejections without entering the boxed `REQUEST`-phase
    /// instrumentation executor; cold manifest entries and APQ registrations
    /// return [`ServerPersistedResolution::NeedsFullPipeline`] so the normal
    /// parse/validate/admit chain runs unchanged.
    #[doc(hidden)]
    pub fn __resolve_for_server(
        &self,
        query: &str,
        document_id: Option<&str>,
        extensions: &OrderedMap<String, Value>,
    ) -> ServerPersistedResolution {
        // Decide once: a request that needs the full pipeline carries this
        // decision to `on_request_start`, which reuses it instead of hashing
        // the query or calling the `OperationStore` again.
        match self.decide_parts(query, document_id, extensions) {
            StartAction::Continue => ServerPersistedResolution::PlainQuery,
            StartAction::Respond(resp) => ServerPersistedResolution::Respond(resp),
            StartAction::ValidatedManifestHit { parse_hit, .. } => {
                ServerPersistedResolution::ValidatedSharedHit(parse_hit)
            }
            StartAction::ValidatedDocHit(doc) => {
                ServerPersistedResolution::ValidatedHit(Arc::new(PreValidatedDoc(doc)))
            }
            action @ (StartAction::SetState(_) | StartAction::SetQueryAndState { .. }) => {
                ServerPersistedResolution::NeedsFullPipeline(PersistedDecision {
                    owner: self.id(),
                    action,
                })
            }
        }
    }

    /// Identity of this instance while it is alive (a carried decision is
    /// only reused by the instance that made it).
    #[inline]
    fn id(&self) -> usize {
        std::ptr::from_ref(self).addr()
    }

    /// The decision for this request: the one `__resolve_for_server` made
    /// and carried in the request's data, or a fresh one.
    fn decide_request(&self, ctx: &RequestContext<'_>) -> StartAction {
        let carried = ctx
            .data()
            .get::<CarriedDecision>()
            .filter(|c| c.owner == self.id())
            .and_then(|c| {
                c.action
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
            });
        match carried {
            Some(action) => action,
            None => self.decide_parts(ctx.query(), ctx.document_id(), ctx.extensions()),
        }
    }

    fn apply_trusted_hit(hit: TrustedHit) -> StartAction {
        match hit {
            TrustedHit::ManifestValidated { doc, parse_hit } => {
                StartAction::ValidatedManifestHit { doc, parse_hit }
            }
            TrustedHit::Validated(doc) => StartAction::ValidatedDocHit(doc),
            TrustedHit::ManifestCold { index, body } => StartAction::SetQueryAndState {
                query: body,
                state: Some(PersistedState::PendingManifestCache { index }),
            },
            TrustedHit::CustomSource(body) => StartAction::SetQueryAndState {
                query: body,
                state: None,
            },
        }
    }

    #[allow(clippy::too_many_lines)]
    fn decide_parts(
        &self,
        query: &str,
        document_id: Option<&str>,
        extensions: &OrderedMap<String, Value>,
    ) -> StartAction {
        let has_query = !query.is_empty();
        let doc_id = document_id.filter(|id| !id.is_empty());
        let pq_ext = if extensions.is_empty() {
            PersistedExt::Absent
        } else {
            parse_persisted_query_ext(extensions)
        };

        // 0. Explicit `PersistedQueryNotSupported` responder.
        if self.explicit_not_supported {
            if !matches!(pq_ext, PersistedExt::Absent) || (!has_query && doc_id.is_some()) {
                return StartAction::Respond(persisted_query_not_supported_response());
            }
            return StartAction::Continue;
        }

        // 1. Strict allow-list mode: reject ANY request carrying a query body
        //    before parsing, hashing, or inspecting the store.
        if !self.allow_arbitrary {
            if has_query {
                return StartAction::Respond(persisted_query_only_response());
            }
            if doc_id.is_some() && !matches!(pq_ext, PersistedExt::Absent) {
                return StartAction::Respond(ambiguous_id_response());
            }
            let id = if let Some(id) = doc_id {
                id
            } else {
                match pq_ext {
                    PersistedExt::V1 { id } => id,
                    PersistedExt::UnsupportedVersion => {
                        return StartAction::Respond(unsupported_version_response());
                    }
                    PersistedExt::Malformed => {
                        return StartAction::Respond(persisted_query_not_in_list_response());
                    }
                    PersistedExt::Absent => {
                        return StartAction::Respond(persisted_query_only_response());
                    }
                }
            };
            let Some(trusted) = &self.trusted else {
                return StartAction::Respond(persisted_query_not_in_list_response());
            };
            return match trusted.lookup(id) {
                Some(hit) => Self::apply_trusted_hit(hit),
                None => StartAction::Respond(persisted_query_not_in_list_response()),
            };
        }

        // 2. Permissive trusted store and/or APQ mode.
        if doc_id.is_some() && !matches!(pq_ext, PersistedExt::Absent) {
            return StartAction::Respond(ambiguous_id_response());
        }

        // 2a. GraphQL-over-HTTP Appendix A `documentId`.
        if let Some(id) = doc_id {
            if has_query {
                return StartAction::Respond(cannot_send_id_and_body_response());
            }
            if let Some(trusted) = &self.trusted {
                return match trusted.lookup(id) {
                    Some(hit) => Self::apply_trusted_hit(hit),
                    None => StartAction::Respond(persisted_query_not_in_list_response()),
                };
            }
            // APQ-only server without a trusted store does not resolve bare `documentId`.
            return StartAction::Respond(persisted_query_not_supported_response());
        }

        // 2b. Apollo `extensions.persistedQuery`.
        match pq_ext {
            PersistedExt::Absent => StartAction::Continue,
            PersistedExt::UnsupportedVersion => {
                StartAction::Respond(unsupported_version_response())
            }
            PersistedExt::Malformed => {
                if self.apq.is_some() {
                    if has_query {
                        StartAction::Respond(hash_mismatch_response())
                    } else {
                        StartAction::Respond(persisted_query_not_found_response())
                    }
                } else if has_query {
                    StartAction::Respond(cannot_send_id_and_body_response())
                } else {
                    StartAction::Respond(persisted_query_not_in_list_response())
                }
            }
            PersistedExt::V1 { id } => {
                if !has_query {
                    // Hash/ID-only lookup: check un-evictable trusted store first.
                    if let Some(trusted) = &self.trusted
                        && let Some(hit) = trusted.lookup(id)
                    {
                        return Self::apply_trusted_hit(hit);
                    }
                    // Fall back to bounded APQ cache if enabled.
                    if let Some(apq) = &self.apq {
                        if let Some(digest) = parse_sha256_hex(id)
                            && let Some(doc) = apq.get_by_sha256(&digest)
                        {
                            return StartAction::ValidatedDocHit(doc);
                        }
                        return StartAction::Respond(persisted_query_not_found_response());
                    }
                    return StartAction::Respond(persisted_query_not_in_list_response());
                }

                // Both `query` and `extensions.persistedQuery` were sent.
                let Some(apq) = &self.apq else {
                    return StartAction::Respond(cannot_send_id_and_body_response());
                };
                let Some(provided_digest) = parse_sha256_hex(id) else {
                    return StartAction::Respond(hash_mismatch_response());
                };
                let computed = sha256(query.as_bytes());
                if !ct_eq_digest(&provided_digest, &computed) {
                    return StartAction::Respond(hash_mismatch_response());
                }
                // Already registered and validated in the APQ cache: reuse directly.
                if let Some(doc) = apq.get_by_sha256(&provided_digest) {
                    return StartAction::ValidatedDocHit(doc);
                }
                // Defer APQ admission until `wrap_validate` succeeds.
                StartAction::SetState(PersistedState::PendingApqRegister(Box::new(
                    PendingApqRegistration {
                        digest: provided_digest,
                        source_bytes: query.len(),
                    },
                )))
            }
        }
    }
}

/// Internal result of [`PersistedOperations::__resolve_for_server`].
#[doc(hidden)]
#[allow(clippy::large_enum_variant)]
pub enum ServerPersistedResolution {
    /// Request does not use persisted operations (plain freeform query).
    PlainQuery,
    /// Immediate error response (allow-list rejection, APQ miss, bad version, etc.).
    Respond(ExecutionResponse),
    /// Validated manifest hit pre-wrapped as a shared `PARSE`-only
    /// [`Instrumentation`] slice for zero-allocation unboxed execution.
    ValidatedSharedHit(Arc<[Arc<dyn Instrumentation>]>),
    /// Validated AST hit wrapped as a `PARSE`-only [`Instrumentation`] for
    /// unboxed fast-path execution.
    ValidatedHit(Arc<dyn Instrumentation>),
    /// Cold manifest entry or APQ registration that needs the full
    /// `REQUEST`/`PARSE`/`VALIDATE` instrumentation pipeline. Attach the
    /// carried decision to the request ([`PersistedDecision::attach`]) so
    /// `on_request_start` does not decide (hash, look up the store) again.
    NeedsFullPipeline(PersistedDecision),
}

/// A decision [`PersistedOperations::__resolve_for_server`] already made for a
/// request that needs the full pipeline.
#[doc(hidden)]
pub struct PersistedDecision {
    owner: usize,
    action: StartAction,
}

impl PersistedDecision {
    /// Carry this decision in `request`'s data to the same
    /// `PersistedOperations`' `on_request_start`.
    pub fn attach(self, request: &mut crate::ExecutionRequest) {
        request.data.insert(CarriedDecision {
            owner: self.owner,
            action: std::sync::Mutex::new(Some(self.action)),
        });
    }
}

/// [`PersistedDecision`] in a request's [`crate::RequestData`], taken by the
/// first `on_request_start` of its owner.
struct CarriedDecision {
    owner: usize,
    action: std::sync::Mutex<Option<StartAction>>,
}

enum StartAction {
    Continue,
    Respond(ExecutionResponse),
    ValidatedManifestHit {
        doc: Arc<ast::Document>,
        parse_hit: Arc<[Arc<dyn Instrumentation>]>,
    },
    ValidatedDocHit(Arc<ast::Document>),
    SetState(PersistedState),
    SetQueryAndState {
        query: Arc<str>,
        state: Option<PersistedState>,
    },
}

impl Instrumentation for PersistedOperations {
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::REQUEST
            .union(InstrumentationPhases::PARSE)
            .union(InstrumentationPhases::VALIDATE)
    }

    /// `PerRequest`: the validate hook never rejects, but it admits this
    /// request's pending APQ registration or manifest slot
    /// (`PersistedState`), so it must run even when an outer parse cache
    /// served the document (`spec/PersistedApq.tla`, `RegistrationSticks`).
    fn validation_cacheability(&self) -> ValidationCacheability {
        ValidationCacheability::PerRequest
    }

    /// `true` when this instance resolves hashes or ids (APQ or a trusted
    /// store); `false` for [`Self::apq_not_supported`].
    fn supplies_documents(&self) -> bool {
        self.apq.is_some() || self.trusted.is_some()
    }

    fn on_request_start(&self, ctx: &mut RequestContext<'_>) -> RequestAction {
        match self.decide_request(ctx) {
            StartAction::Continue => RequestAction::Continue,
            StartAction::Respond(resp) => RequestAction::Respond(resp),
            StartAction::ValidatedManifestHit { doc, .. } | StartAction::ValidatedDocHit(doc) => {
                ctx.set_state(PersistedState::ValidatedHit(doc));
                RequestAction::Continue
            }
            StartAction::SetState(state) => {
                ctx.set_state(state);
                RequestAction::Continue
            }
            StartAction::SetQueryAndState { query, state } => {
                ctx.set_query(query.as_ref());
                if let Some(state) = state {
                    ctx.set_state(state);
                }
                RequestAction::Continue
            }
        }
    }

    fn wrap_parse<'a>(&'a self, ctx: ParseContext<'a>, next: NextParse<'a>) -> ParseResult {
        if let Some(PersistedState::ValidatedHit(doc)) = ctx.state::<PersistedState>() {
            return ParseResult::validated(Arc::clone(doc));
        }
        next.run(ctx)
    }

    fn wrap_validate<'a>(
        &'a self,
        ctx: ValidateContext<'a>,
        next: NextValidate<'a>,
    ) -> ValidateResult {
        let result = next.run(ctx);
        if !result.is_ok() {
            return result;
        }
        let Some(state) = ctx.state::<PersistedState>() else {
            return result;
        };
        let Some(doc) = ctx.document_arc() else {
            return result;
        };
        // Also ensure the document obeys the built-in `max_depth` guard before
        // registering it in APQ or caching it in the manifest slot.
        if let Some(limit) = ctx.max_depth()
            && measure_document_depth(ctx.document, false) > limit
        {
            return result;
        }
        match state {
            PersistedState::PendingApqRegister(pending) => {
                if let Some(apq) = &self.apq {
                    apq.insert_by_sha256(pending.digest, pending.source_bytes, Arc::clone(doc));
                }
            }
            PersistedState::PendingManifestCache { index } => {
                if let Some(trusted) = &self.trusted {
                    trusted.cache_manifest_doc(*index, Arc::clone(doc));
                }
            }
            PersistedState::ValidatedHit(_) => {}
        }
        result
    }
}

#[cfg(test)]
mod arc_unwrap_tests {
    use super::*;

    struct DummyStore;
    impl OperationStore for DummyStore {
        fn get(&self, _id: &str) -> Option<StoredOperation> {
            None
        }
    }

    #[test]
    fn operation_store_constructors_unwrap_arc_without_double_wrapping() {
        let concrete = Arc::new(DummyStore);
        let dyn_arc: Arc<dyn OperationStore> = Arc::new(DummyStore);
        let concrete_ptr = Arc::as_ptr(&concrete).cast::<()>();
        let dyn_ptr = Arc::as_ptr(&dyn_arc).cast::<()>();

        let cfg_allow = TrustedOperationsConfig::allow_list_store(Arc::clone(&concrete));
        let cfg_perm = TrustedOperationsConfig::permissive_store(Arc::clone(&dyn_arc));
        let _cfg_owned = TrustedOperationsConfig::allow_list_store(DummyStore);

        let TrustedStoreBackend::Custom(stored_concrete) = cfg_allow.backend else {
            panic!("expected custom store");
        };
        let TrustedStoreBackend::Custom(stored_dyn) = cfg_perm.backend else {
            panic!("expected custom store");
        };

        assert_eq!(Arc::as_ptr(&stored_concrete).cast::<()>(), concrete_ptr);
        assert_eq!(Arc::as_ptr(&stored_dyn).cast::<()>(), dyn_ptr);
        assert_eq!(Arc::strong_count(&concrete), 2);
        assert_eq!(Arc::strong_count(&dyn_arc), 2);
    }
}
