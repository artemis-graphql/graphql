//! Bounded, concurrent parse & validation cache ([`DocumentCache`]).
//!
//! Caches validated `Arc<artemis_parser::Document>` ASTs so repeated requests
//! skip both lexing/parsing and built-in GraphQL validation (plus any inner
//! [`ValidationCacheability::DocumentOnly`] rules such as
//! [`crate::MaxDepthInstrumentation`] and [`crate::MaxComplexityInstrumentation`]),
//! while still running [`ValidationCacheability::PerRequest`] validation hooks
//! and the built-in execution depth guard (`ExecutionRequest::max_depth`).
//!
//! Built entirely on the public [`Instrumentation`] hooks (`wrap_parse`
//! returning [`ParseResult::validated`] and `wrap_validate` caching on miss)
//! with zero external dependencies and no `unsafe`.
//!
//! # Concurrency and eviction
//!
//! Entries are partitioned across power-of-two shards (up to 32) behind
//! per-shard [`RwLock`]s and per-shard atomic counters. Cache hits take only a
//! shared read lock and update relaxed atomic access metadata (avoiding cache-line
//! writes once hot), so concurrent hits never serialise behind one lock.
//!
//! Memory is bounded by three limits in [`DocumentCacheConfig`]:
//! - `max_entries`: total entry cap across all shards;
//! - `max_bytes`: total tracked source bytes across all shards;
//! - `max_document_bytes`: single-document size threshold above which documents
//!   are never cached.
//!
//! Only valid documents are cached (parse and validation errors are not cached,
//! preventing negative-cache pollution and cross-request leakage of
//! request-dependent validation rejections). When a shard is full, a
//! TinyLFU-style doorkeeper Bloom filter + 4-bit Count-Min Sketch guards a
//! CLOCK eviction hand: one-shot flood queries are rejected at the doorkeeper
//! without decaying resident frequencies or evicting hot entries, while
//! genuinely repeated new queries age out idle entries and replace them.
//!
//! # Keying for persisted operations / APQ
//!
//! Besides automatic source-text caching via [`Instrumentation`], callers can
//! look up and insert validated documents by a caller-supplied 32-byte SHA-256
//! digest ([`DocumentCache::get_by_sha256`], [`DocumentCache::insert_by_sha256`],
//! [`DocumentKey::Sha256`]), sharing the same memory bounds and eviction policy.

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use artemis_parser as ast;

use crate::instrumentation::{
    Instrumentation, InstrumentationPhases, NextParse, NextValidate, ParseContext, ParseResult,
    ValidateContext, ValidateResult, ValidationCacheability,
};

/// Default maximum number of cached documents (`1,024`).
pub const DEFAULT_DOCUMENT_CACHE_MAX_ENTRIES: usize = 1_024;

/// Default maximum total tracked source bytes across all cached documents
/// (`4 MiB`).
pub const DEFAULT_DOCUMENT_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Default maximum single-document source length eligible for caching
/// (`64 KiB`).
pub const DEFAULT_DOCUMENT_CACHE_MAX_DOCUMENT_BYTES: usize = 64 * 1024;

/// Maximum 4-bit saturating frequency counter value.
const MAX_FREQ: u8 = 15;

/// Maximum number of independent cache shards.
const MAX_SHARDS: usize = 32;

/// Minimum entries per shard before increasing the shard count.
const MIN_ENTRIES_PER_SHARD: usize = 16;

/// Configuration bounds for [`DocumentCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentCacheConfig {
    /// Maximum number of cached documents across all shards (default `1,024`).
    pub max_entries: usize,
    /// Maximum total tracked source bytes across all cached documents
    /// (default `4 MiB`).
    pub max_bytes: usize,
    /// Maximum source size in bytes of any single document that will be cached
    /// (default `64 KiB`). Larger documents bypass the cache so a single huge
    /// query cannot displace hundreds of small ones.
    pub max_document_bytes: usize,
}

impl Default for DocumentCacheConfig {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_DOCUMENT_CACHE_MAX_ENTRIES,
            max_bytes: DEFAULT_DOCUMENT_CACHE_MAX_BYTES,
            max_document_bytes: DEFAULT_DOCUMENT_CACHE_MAX_DOCUMENT_BYTES,
        }
    }
}

impl DocumentCacheConfig {
    /// Create a configuration with the default bounds.
    pub const fn new() -> Self {
        Self {
            max_entries: DEFAULT_DOCUMENT_CACHE_MAX_ENTRIES,
            max_bytes: DEFAULT_DOCUMENT_CACHE_MAX_BYTES,
            max_document_bytes: DEFAULT_DOCUMENT_CACHE_MAX_DOCUMENT_BYTES,
        }
    }

    /// Set the maximum number of cached documents across all shards.
    pub const fn max_entries(mut self, max_entries: usize) -> Self {
        self.max_entries = max_entries;
        self
    }

    /// Set the maximum total tracked source bytes across all cached documents.
    pub const fn max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Set the single-document source byte threshold above which documents are
    /// not cached.
    pub const fn max_document_bytes(mut self, max_document_bytes: usize) -> Self {
        self.max_document_bytes = max_document_bytes;
        self
    }
}

/// Key identifying an entry in [`DocumentCache`].
///
/// Automatic caching through [`Instrumentation`] uses [`DocumentKey::Source`].
/// Persisted operations and APQ extensions can key entries directly by their
/// 32-byte SHA-256 digest via [`DocumentKey::Sha256`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DocumentKey {
    /// Keyed by exact GraphQL document source text.
    Source(Arc<str>),
    /// Keyed by a caller-supplied 32-byte SHA-256 digest.
    Sha256([u8; 32]),
}

impl DocumentKey {
    /// Construct a source-text key.
    pub fn source(source: impl Into<Arc<str>>) -> Self {
        Self::Source(source.into())
    }

    /// Construct a SHA-256 digest key from raw bytes.
    pub const fn sha256(digest: [u8; 32]) -> Self {
        Self::Sha256(digest)
    }

    /// Parse a 64-character ASCII hexadecimal SHA-256 string (case-insensitive)
    /// into a [`DocumentKey::Sha256`]. Returns `None` if `hex` is not 64 valid
    /// hex digits.
    pub fn from_sha256_hex(hex: &str) -> Option<Self> {
        parse_sha256_hex(hex).map(Self::Sha256)
    }

    /// Return the source string if this is [`DocumentKey::Source`].
    pub fn as_source(&self) -> Option<&str> {
        match self {
            Self::Source(s) => Some(s),
            Self::Sha256(_) => None,
        }
    }

    /// Return the 32-byte digest if this is [`DocumentKey::Sha256`].
    pub const fn as_sha256(&self) -> Option<&[u8; 32]> {
        match self {
            Self::Source(_) => None,
            Self::Sha256(h) => Some(h),
        }
    }
}

/// Parse a 64-character ASCII hexadecimal SHA-256 digest into 32 bytes.
pub fn parse_sha256_hex(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = decode_hex_nibble(bytes[i * 2])?;
        let lo = decode_hex_nibble(bytes[i * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

#[inline]
const fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Point-in-time snapshot of [`DocumentCache`] occupancy and counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DocumentCacheStats {
    /// Current number of cached documents.
    pub entries: usize,
    /// Current total tracked source bytes of cached documents.
    pub bytes: usize,
    /// Cumulative cache hits.
    pub hits: u64,
    /// Cumulative cache misses.
    pub misses: u64,
    /// Cumulative admitted insertions (including in-place updates).
    pub insertions: u64,
    /// Cumulative evicted entries.
    pub evictions: u64,
    /// Cumulative insertions skipped because the document exceeded the
    /// configured byte limit (`max_document_bytes` or shard `max_bytes`).
    pub rejected_too_large: u64,
    /// Cumulative insertions declined by the admission filter when full.
    pub rejected_by_admission: u64,
}

/// Bounded, sharded, concurrent parse & validation cache for GraphQL documents.
///
/// Bind one `DocumentCache` instance to a single [`crate::Schema`]: because
/// cached entries skip built-in GraphQL validation (and inner
/// [`ValidationCacheability::DocumentOnly`] hooks), sharing one instance across
/// two different schemas would reuse validation results from the wrong schema.
///
/// See the [module documentation](self) for eviction, concurrency, and
/// validation-reuse guarantees.
pub struct DocumentCache {
    config: DocumentCacheConfig,
    hasher: RandomState,
    shard_mask: usize,
    shards: Vec<CacheShard>,
    /// Fallback counters used only when the cache is configured with zero
    /// capacity (`shards.is_empty()`).
    disabled_misses: AtomicU64,
    disabled_rejected: AtomicU64,
}

impl Default for DocumentCache {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for DocumentCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stats = self.stats();
        f.debug_struct("DocumentCache")
            .field("config", &self.config)
            .field("shards", &self.shards.len())
            .field("entries", &stats.entries)
            .field("bytes", &stats.bytes)
            .field("hits", &stats.hits)
            .field("misses", &stats.misses)
            .finish_non_exhaustive()
    }
}

impl DocumentCache {
    /// Create a cache with the default [`DocumentCacheConfig`].
    pub fn new() -> Self {
        Self::with_config(DocumentCacheConfig::default())
    }

    /// Create a cache with a custom [`DocumentCacheConfig`].
    pub fn with_config(config: DocumentCacheConfig) -> Self {
        let hasher = RandomState::new();
        if config.max_entries == 0 || config.max_bytes == 0 || config.max_document_bytes == 0 {
            return Self {
                config,
                hasher,
                shard_mask: 0,
                shards: Vec::new(),
                disabled_misses: AtomicU64::new(0),
                disabled_rejected: AtomicU64::new(0),
            };
        }

        let effective_max_doc = config.max_document_bytes.min(config.max_bytes);
        let num_shards =
            choose_shard_count(config.max_entries, config.max_bytes, effective_max_doc);
        let base_entries = config.max_entries / num_shards;
        let rem_entries = config.max_entries % num_shards;
        let base_bytes = config.max_bytes / num_shards;
        let rem_bytes = config.max_bytes % num_shards;

        let mut shards = Vec::with_capacity(num_shards);
        for i in 0..num_shards {
            let max_entries = base_entries + usize::from(i < rem_entries);
            let max_bytes = base_bytes + usize::from(i < rem_bytes);
            shards.push(CacheShard::new(max_entries, max_bytes));
        }

        Self {
            config,
            hasher,
            shard_mask: num_shards - 1,
            shards,
            disabled_misses: AtomicU64::new(0),
            disabled_rejected: AtomicU64::new(0),
        }
    }

    /// The cache's configuration.
    #[inline]
    pub const fn config(&self) -> &DocumentCacheConfig {
        &self.config
    }

    /// Look up a cached validated document by its GraphQL source text.
    ///
    /// Takes only a shared read lock on one shard and performs no heap
    /// allocations.
    pub fn get(&self, source: &str) -> Option<Arc<ast::Document>> {
        if self.shards.is_empty() {
            self.disabled_misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if source.len() > self.config.max_document_bytes || source.len() > self.config.max_bytes {
            self.shards[0].misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let hash = hash_source(&self.hasher, source);
        let shard = self.shard_for(hash);
        let guard = shard.read();
        if let Some(&slot_idx) = guard.by_source.get(source)
            && let Some(slot) = &guard.entries[slot_idx]
        {
            slot.record_hit();
            let doc = Arc::clone(&slot.doc);
            drop(guard);
            shard.hits.fetch_add(1, Ordering::Relaxed);
            return Some(doc);
        }
        drop(guard);
        shard.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Look up a cached validated document by a caller-supplied 32-byte SHA-256
    /// digest (for persisted operations and APQ).
    ///
    /// Takes only a shared read lock on one shard and performs no heap
    /// allocations.
    pub fn get_by_sha256(&self, hash: &[u8; 32]) -> Option<Arc<ast::Document>> {
        if self.shards.is_empty() {
            self.disabled_misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let key_hash = hash_sha256(&self.hasher, hash);
        let shard = self.shard_for(key_hash);
        let guard = shard.read();
        if let Some(&slot_idx) = guard.by_sha256.get(hash)
            && let Some(slot) = &guard.entries[slot_idx]
        {
            slot.record_hit();
            let doc = Arc::clone(&slot.doc);
            drop(guard);
            shard.hits.fetch_add(1, Ordering::Relaxed);
            return Some(doc);
        }
        drop(guard);
        shard.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Look up a cached validated document by [`DocumentKey`].
    pub fn get_by_key(&self, key: &DocumentKey) -> Option<Arc<ast::Document>> {
        match key {
            DocumentKey::Source(s) => self.get(s),
            DocumentKey::Sha256(h) => self.get_by_sha256(h),
        }
    }

    /// Check whether `source` is currently cached without recording a hit/miss
    /// or updating eviction frequency metadata.
    pub fn peek(&self, source: &str) -> Option<Arc<ast::Document>> {
        if self.shards.is_empty()
            || source.len() > self.config.max_document_bytes
            || source.len() > self.config.max_bytes
        {
            return None;
        }
        let hash = hash_source(&self.hasher, source);
        let guard = self.shard_for(hash).read();
        let &slot_idx = guard.by_source.get(source)?;
        guard.entries[slot_idx].as_ref().map(|s| Arc::clone(&s.doc))
    }

    /// Check whether a SHA-256 digest is currently cached without recording a
    /// hit/miss or updating eviction frequency metadata.
    pub fn peek_by_sha256(&self, hash: &[u8; 32]) -> Option<Arc<ast::Document>> {
        if self.shards.is_empty() {
            return None;
        }
        let key_hash = hash_sha256(&self.hasher, hash);
        let guard = self.shard_for(key_hash).read();
        let &slot_idx = guard.by_sha256.get(hash)?;
        guard.entries[slot_idx].as_ref().map(|s| Arc::clone(&s.doc))
    }

    /// Insert a validated document keyed by its GraphQL source text.
    ///
    /// Returns `true` if the entry was admitted into the cache, or `false` if
    /// it exceeded the configured size limits or was declined by the admission
    /// filter when the shard was full.
    pub fn insert(&self, source: impl Into<Arc<str>>, document: Arc<ast::Document>) -> bool {
        let source: Arc<str> = source.into();
        let weight = source.len();
        self.insert_by_key(DocumentKey::Source(source), weight, document)
    }

    /// Insert a validated document keyed by a caller-supplied 32-byte SHA-256
    /// digest.
    ///
    /// `source_bytes` is the byte length of the document's source text, charged
    /// against [`DocumentCacheConfig::max_document_bytes`] and
    /// [`DocumentCacheConfig::max_bytes`] consistently with source-keyed
    /// entries.
    pub fn insert_by_sha256(
        &self,
        hash: [u8; 32],
        source_bytes: usize,
        document: Arc<ast::Document>,
    ) -> bool {
        self.insert_by_key(DocumentKey::Sha256(hash), source_bytes, document)
    }

    /// Insert a validated document under an explicit [`DocumentKey`], charging
    /// `weight_bytes` against the cache's byte bounds.
    pub fn insert_by_key(
        &self,
        key: DocumentKey,
        weight_bytes: usize,
        document: Arc<ast::Document>,
    ) -> bool {
        if self.shards.is_empty() {
            self.disabled_rejected.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if weight_bytes > self.config.max_document_bytes || weight_bytes > self.config.max_bytes {
            self.shards[0]
                .rejected_too_large
                .fetch_add(1, Ordering::Relaxed);
            return false;
        }

        let key_hash = match &key {
            DocumentKey::Source(s) => hash_source(&self.hasher, s),
            DocumentKey::Sha256(h) => hash_sha256(&self.hasher, h),
        };
        let shard = self.shard_for(key_hash);
        let mut guard = shard.write();
        if weight_bytes > guard.max_bytes || guard.max_entries == 0 {
            drop(guard);
            shard.rejected_too_large.fetch_add(1, Ordering::Relaxed);
            return false;
        }

        match guard.insert(key, key_hash, weight_bytes, document) {
            InsertOutcome::Admitted { evicted } => {
                drop(guard);
                shard.insertions.fetch_add(1, Ordering::Relaxed);
                if evicted > 0 {
                    shard.evictions.fetch_add(evicted as u64, Ordering::Relaxed);
                }
                true
            }
            InsertOutcome::RejectedByAdmission => {
                drop(guard);
                shard.rejected_by_admission.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// Remove the entry keyed by `source`, returning its document if present.
    pub fn remove(&self, source: &str) -> Option<Arc<ast::Document>> {
        if self.shards.is_empty() {
            return None;
        }
        let hash = hash_source(&self.hasher, source);
        let shard = self.shard_for(hash);
        let mut guard = shard.write();
        let slot_idx = guard.by_source.remove(source)?;
        guard.remove_slot(slot_idx)
    }

    /// Remove the entry keyed by a SHA-256 digest, returning its document if
    /// present.
    pub fn remove_by_sha256(&self, hash: &[u8; 32]) -> Option<Arc<ast::Document>> {
        if self.shards.is_empty() {
            return None;
        }
        let key_hash = hash_sha256(&self.hasher, hash);
        let shard = self.shard_for(key_hash);
        let mut guard = shard.write();
        let slot_idx = guard.by_sha256.remove(hash)?;
        guard.remove_slot(slot_idx)
    }

    /// Remove all cached entries across all shards (cumulative hit/miss
    /// counters are preserved).
    pub fn clear(&self) {
        for shard in &self.shards {
            shard.write().clear();
        }
    }

    /// Current number of cached documents across all shards.
    pub fn len(&self) -> usize {
        self.shards.iter().map(|s| s.read().len).sum()
    }

    /// `true` if no documents are currently cached.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Current total tracked source bytes across all cached documents.
    pub fn bytes(&self) -> usize {
        self.shards.iter().map(|s| s.read().bytes).sum()
    }

    /// Snapshot of current occupancy and cumulative counters across all shards.
    pub fn stats(&self) -> DocumentCacheStats {
        if self.shards.is_empty() {
            return DocumentCacheStats {
                misses: self.disabled_misses.load(Ordering::Relaxed),
                rejected_too_large: self.disabled_rejected.load(Ordering::Relaxed),
                ..DocumentCacheStats::default()
            };
        }
        let mut out = DocumentCacheStats::default();
        for shard in &self.shards {
            let guard = shard.read();
            out.entries += guard.len;
            out.bytes += guard.bytes;
            drop(guard);
            out.hits += shard.hits.load(Ordering::Relaxed);
            out.misses += shard.misses.load(Ordering::Relaxed);
            out.insertions += shard.insertions.load(Ordering::Relaxed);
            out.evictions += shard.evictions.load(Ordering::Relaxed);
            out.rejected_too_large += shard.rejected_too_large.load(Ordering::Relaxed);
            out.rejected_by_admission += shard.rejected_by_admission.load(Ordering::Relaxed);
        }
        out
    }

    #[inline]
    fn shard_for(&self, hash: u64) -> &CacheShard {
        // Use the top bits for shard routing so the shard index is independent
        // of the low bits used by the shard's HashMap, doorkeeper, and sketch.
        #[allow(clippy::cast_possible_truncation)]
        let idx = ((hash >> 56) as usize) & self.shard_mask;
        &self.shards[idx]
    }
}

impl Instrumentation for DocumentCache {
    fn phases(&self) -> InstrumentationPhases {
        InstrumentationPhases::PARSE.union(InstrumentationPhases::VALIDATE)
    }

    fn validation_cacheability(&self) -> ValidationCacheability {
        ValidationCacheability::DocumentOnly
    }

    fn wrap_parse<'a>(&'a self, ctx: ParseContext<'a>, next: NextParse<'a>) -> ParseResult {
        if !ctx.source.is_empty()
            && let Some(doc) = self.get(ctx.source)
        {
            return ParseResult::validated(doc);
        }
        next.run(ctx)
    }

    fn wrap_validate<'a>(
        &'a self,
        ctx: ValidateContext<'a>,
        next: NextValidate<'a>,
    ) -> ValidateResult {
        let result = next.run(ctx);
        // Do not store under `ctx.source` if an inner parse hook (such as a
        // persisted-operations extension resolving a hash-only request whose
        // `ctx.source` is empty) already served a validated document.
        if !ctx.already_validated()
            && result.is_ok()
            && let (Some(source), Some(doc)) = (ctx.source, ctx.document_arc())
            && !source.is_empty()
        {
            self.insert(source, Arc::clone(doc));
        }
        result
    }
}

// ---------------------------------------------------------------------------
// Internal sharded storage, TinyLFU doorkeeper + sketch, and CLOCK eviction
// ---------------------------------------------------------------------------

/// Choose the largest power-of-two shard count in `1..=MAX_SHARDS` such that
/// each shard can hold at least [`MIN_ENTRIES_PER_SHARD`] entries and at least
/// one `max_document_bytes`-sized document.
const fn choose_shard_count(
    max_entries: usize,
    max_bytes: usize,
    max_document_bytes: usize,
) -> usize {
    let by_entries = max_entries / MIN_ENTRIES_PER_SHARD;
    let by_bytes = match max_bytes.checked_div(max_document_bytes) {
        Some(n) => n,
        None => 1,
    };
    let cap = if by_entries < by_bytes {
        by_entries
    } else {
        by_bytes
    };
    let cap = if cap < MAX_SHARDS { cap } else { MAX_SHARDS };
    if cap <= 1 {
        1
    } else {
        1usize << (usize::BITS - 1 - cap.leading_zeros())
    }
}

#[inline]
fn hash_source(hasher: &RandomState, source: &str) -> u64 {
    let mut state = hasher.build_hasher();
    state.write_u8(0);
    source.hash(&mut state);
    state.finish()
}

#[inline]
fn hash_sha256(hasher: &RandomState, digest: &[u8; 32]) -> u64 {
    let mut state = hasher.build_hasher();
    state.write_u8(1);
    digest.hash(&mut state);
    state.finish()
}

struct CacheShard {
    inner: RwLock<ShardState>,
    hits: AtomicU64,
    misses: AtomicU64,
    insertions: AtomicU64,
    evictions: AtomicU64,
    rejected_too_large: AtomicU64,
    rejected_by_admission: AtomicU64,
}

impl CacheShard {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            inner: RwLock::new(ShardState::new(max_entries, max_bytes)),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            insertions: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            rejected_too_large: AtomicU64::new(0),
            rejected_by_admission: AtomicU64::new(0),
        }
    }

    #[inline]
    fn read(&self) -> std::sync::RwLockReadGuard<'_, ShardState> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[inline]
    fn write(&self) -> std::sync::RwLockWriteGuard<'_, ShardState> {
        self.inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct Slot {
    key: DocumentKey,
    doc: Arc<ast::Document>,
    weight: usize,
    visited: AtomicBool,
    freq: AtomicU8,
}

impl Slot {
    fn new(key: DocumentKey, doc: Arc<ast::Document>, weight: usize, initial_freq: u8) -> Self {
        Self {
            key,
            doc,
            weight,
            visited: AtomicBool::new(true),
            freq: AtomicU8::new(initial_freq.clamp(1, MAX_FREQ)),
        }
    }

    /// Record a cache hit under a shared read lock, avoiding dirty writes once
    /// the entry is already marked visited and saturated at [`MAX_FREQ`].
    #[inline]
    fn record_hit(&self) {
        if !self.visited.load(Ordering::Relaxed) {
            self.visited.store(true, Ordering::Relaxed);
        }
        let f = self.freq.load(Ordering::Relaxed);
        if f < MAX_FREQ {
            self.freq.store(f + 1, Ordering::Relaxed);
        }
    }
}

enum InsertOutcome {
    Admitted { evicted: usize },
    RejectedByAdmission,
}

struct ShardState {
    max_entries: usize,
    max_bytes: usize,
    len: usize,
    bytes: usize,
    by_source: HashMap<Arc<str>, usize>,
    by_sha256: HashMap<[u8; 32], usize>,
    entries: Vec<Option<Slot>>,
    free_slots: Vec<usize>,
    clock_hand: usize,
    /// Lazily allocated on the first full-shard admission so cold servers and
    /// shards that never saturate pay zero filter memory or startup allocs.
    admission: Option<Box<TinyLfuFilter>>,
}

impl ShardState {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries,
            max_bytes,
            len: 0,
            bytes: 0,
            by_source: HashMap::new(),
            by_sha256: HashMap::new(),
            entries: Vec::new(),
            free_slots: Vec::new(),
            clock_hand: 0,
            admission: None,
        }
    }

    fn clear(&mut self) {
        self.by_source.clear();
        self.by_sha256.clear();
        self.entries.clear();
        self.free_slots.clear();
        self.len = 0;
        self.bytes = 0;
        self.clock_hand = 0;
        if let Some(filter) = &mut self.admission {
            filter.clear();
        }
    }

    fn lookup_slot(&self, key: &DocumentKey) -> Option<usize> {
        match key {
            DocumentKey::Source(s) => self.by_source.get(s.as_ref()).copied(),
            DocumentKey::Sha256(h) => self.by_sha256.get(h).copied(),
        }
    }

    fn remove_slot(&mut self, slot_idx: usize) -> Option<Arc<ast::Document>> {
        let slot = self.entries.get_mut(slot_idx)?.take()?;
        self.len -= 1;
        self.bytes -= slot.weight;
        self.free_slots.push(slot_idx);
        Some(slot.doc)
    }

    fn evict_slot(&mut self, slot_idx: usize) {
        if let Some(slot) = self.entries[slot_idx].take() {
            match &slot.key {
                DocumentKey::Source(s) => {
                    self.by_source.remove(s.as_ref());
                }
                DocumentKey::Sha256(h) => {
                    self.by_sha256.remove(h);
                }
            }
            self.len -= 1;
            self.bytes -= slot.weight;
            self.free_slots.push(slot_idx);
        }
    }

    fn store_new(&mut self, key: DocumentKey, doc: Arc<ast::Document>, weight: usize, freq: u8) {
        let slot_idx = if let Some(idx) = self.free_slots.pop() {
            idx
        } else {
            let idx = self.entries.len();
            self.entries.push(None);
            idx
        };
        match &key {
            DocumentKey::Source(s) => {
                self.by_source.insert(Arc::clone(s), slot_idx);
            }
            DocumentKey::Sha256(h) => {
                self.by_sha256.insert(*h, slot_idx);
            }
        }
        self.entries[slot_idx] = Some(Slot::new(key, doc, weight, freq));
        self.len += 1;
        self.bytes += weight;
    }

    fn insert(
        &mut self,
        key: DocumentKey,
        key_hash: u64,
        weight: usize,
        doc: Arc<ast::Document>,
    ) -> InsertOutcome {
        // Fast path: key already resident (for example concurrent misses on the
        // same document). Update in place if weight still fits.
        if let Some(slot_idx) = self.lookup_slot(&key) {
            let old_weight = self.entries[slot_idx].as_ref().map_or(0, |s| s.weight);
            if self.bytes - old_weight + weight <= self.max_bytes {
                if let Some(slot) = &mut self.entries[slot_idx] {
                    self.bytes = self.bytes - old_weight + weight;
                    slot.weight = weight;
                    slot.doc = doc;
                    slot.record_hit();
                }
                return InsertOutcome::Admitted { evicted: 0 };
            }
            // Updated weight is larger and requires evicting other entries;
            // remove the old copy first and fall through to normal admission.
            self.evict_slot(slot_idx);
        }

        // Cold path: free capacity available — admit immediately so the very
        // first miss populates the cache.
        if self.len < self.max_entries && self.bytes + weight <= self.max_bytes {
            if let Some(filter) = &mut self.admission {
                filter.note_admitted(key_hash);
            }
            self.store_new(key, doc, weight, 1);
            return InsertOutcome::Admitted { evicted: 0 };
        }

        // Full shard: lazily allocate and consult the TinyLFU doorkeeper +
        // Count-Min Sketch.
        let max_entries = self.max_entries;
        let filter = self
            .admission
            .get_or_insert_with(|| Box::new(TinyLfuFilter::new(max_entries)));
        let (cand_freq, aged) = filter.record_candidate(key_hash);
        if aged {
            for slot in self.entries.iter().flatten() {
                let f = slot.freq.load(Ordering::Relaxed);
                slot.freq.store((f >> 1).max(1), Ordering::Relaxed);
            }
        }

        // Every resident entry has `freq >= 1`, so a one-shot candidate
        // (`cand_freq <= 1`) can never strictly beat a resident entry. Reject
        // immediately without sweeping or disturbing the CLOCK hand.
        if cand_freq <= 1 {
            return InsertOutcome::RejectedByAdmission;
        }

        // Sweep the CLOCK ring (up to 2 full passes: first pass clears
        // `visited`, second pass collects unvisited victims strictly colder
        // than `cand_freq`) until enough slots and bytes are freed.
        let ring_len = self.entries.len();
        if ring_len == 0 {
            return InsertOutcome::RejectedByAdmission;
        }

        let mut victims: Vec<usize> = Vec::new();
        let mut freed_bytes = 0usize;
        let max_steps = ring_len * 2;
        for _ in 0..max_steps {
            if self.len - victims.len() < self.max_entries
                && self.bytes - freed_bytes + weight <= self.max_bytes
            {
                break;
            }
            if self.clock_hand >= ring_len {
                self.clock_hand = 0;
            }
            let idx = self.clock_hand;
            self.clock_hand = (idx + 1) % ring_len;

            let Some(slot) = &self.entries[idx] else {
                continue;
            };
            if slot.visited.load(Ordering::Relaxed) {
                slot.visited.store(false, Ordering::Relaxed);
                continue;
            }
            let victim_freq = slot.freq.load(Ordering::Relaxed);
            if cand_freq > victim_freq && !victims.contains(&idx) {
                freed_bytes += slot.weight;
                victims.push(idx);
            }
        }

        if self.len - victims.len() >= self.max_entries
            || self.bytes - freed_bytes + weight > self.max_bytes
        {
            return InsertOutcome::RejectedByAdmission;
        }

        let evicted = victims.len();
        for idx in victims {
            self.evict_slot(idx);
        }
        self.store_new(key, doc, weight, cand_freq);
        InsertOutcome::Admitted { evicted }
    }
}

/// `TinyLFU` admission filter: a 4-hash doorkeeper Bloom filter fronting a
/// 4-row, 4-bit Count-Min Sketch.
///
/// One-shot keys stop at the doorkeeper (`cand_freq = 1`) and never increment
/// or age the Count-Min Sketch, so a flood of unique junk queries cannot decay
/// hot resident entries. Repeated keys pass the doorkeeper into the sketch;
/// when the sketch reaches its sample budget, it halves all sketch counters and
/// signals the shard to halve resident frequencies so genuinely new working
/// sets can replace idle entries.
struct TinyLfuFilter {
    /// 4-hash Bloom filter (`doorkeeper_bits` bits packed in `u64`s).
    doorkeeper: Vec<u64>,
    doorkeeper_bit_mask: usize,
    doorkeeper_inserts: usize,
    doorkeeper_reset: usize,
    /// 4-row 4-bit Count-Min Sketch packed into one contiguous `Vec<u64>`
    /// (`4 * sketch_row_words` words, 16 counters per `u64`).
    sketch: Vec<u64>,
    sketch_row_words: usize,
    sketch_col_mask: usize,
    sketch_inserts: usize,
    sketch_reset: usize,
}

impl TinyLfuFilter {
    fn new(shard_cap: usize) -> Self {
        let doorkeeper_reset = shard_cap.saturating_mul(8).max(64);
        // 32 bits per expected insert with 4 hashes gives ~0.019% peak FP rate
        // (< 0.002% average), using only 1 KiB per shard at default settings.
        let doorkeeper_bits = doorkeeper_reset
            .saturating_mul(32)
            .max(1024)
            .next_power_of_two();
        let doorkeeper_words = doorkeeper_bits / 64;

        let sketch_width = shard_cap.saturating_mul(4).max(64).next_power_of_two();
        let sketch_row_words = (sketch_width / 16).max(1);
        let sketch_reset = shard_cap.saturating_mul(10).max(64);

        Self {
            doorkeeper: vec![0u64; doorkeeper_words],
            doorkeeper_bit_mask: doorkeeper_bits - 1,
            doorkeeper_inserts: 0,
            doorkeeper_reset,
            sketch: vec![0u64; sketch_row_words * 4],
            sketch_row_words,
            sketch_col_mask: sketch_width - 1,
            sketch_inserts: 0,
            sketch_reset,
        }
    }

    fn clear(&mut self) {
        self.doorkeeper.fill(0);
        self.doorkeeper_inserts = 0;
        self.sketch.fill(0);
        self.sketch_inserts = 0;
    }

    /// Mark a cold-admitted key in the doorkeeper.
    fn note_admitted(&mut self, hash: u64) {
        if !self.doorkeeper_test_and_set(hash) {
            self.doorkeeper_inserts += 1;
            if self.doorkeeper_inserts >= self.doorkeeper_reset {
                self.doorkeeper.fill(0);
                self.doorkeeper_inserts = 0;
            }
        }
    }

    /// Record a candidate access on a full shard. Returns `(estimated_freq,
    /// should_age_residents)`.
    fn record_candidate(&mut self, hash: u64) -> (u8, bool) {
        if !self.doorkeeper_test_and_set(hash) {
            self.doorkeeper_inserts += 1;
            if self.doorkeeper_inserts >= self.doorkeeper_reset {
                self.doorkeeper.fill(0);
                self.doorkeeper_inserts = 0;
            }
            return (1, false);
        }

        let min_sketch = self.sketch_increment(hash);
        self.sketch_inserts += 1;
        let aged = if self.sketch_inserts >= self.sketch_reset {
            for word in &mut self.sketch {
                // Bit-parallel halving of 16 packed 4-bit counters.
                *word = (*word >> 1) & 0x7777_7777_7777_7777;
            }
            self.sketch_inserts = 0;
            true
        } else {
            false
        };
        (min_sketch.saturating_add(1).min(MAX_FREQ), aged)
    }

    fn doorkeeper_test_and_set(&mut self, hash: u64) -> bool {
        const SEEDS: [u64; 4] = [
            0x9E37_79B9_7F4A_7C15,
            0xBF58_476D_1CE4_E5B9,
            0x94D0_49BB_1331_11EB,
            0xD6E8_FEB8_6659_FD93,
        ];
        let mut all_present = true;
        for seed in SEEDS {
            let mixed = mix64(hash ^ seed);
            #[allow(clippy::cast_possible_truncation)]
            let bit = (mixed as usize) & self.doorkeeper_bit_mask;
            let word = bit >> 6;
            let mask = 1u64 << (bit & 63);
            if (self.doorkeeper[word] & mask) == 0 {
                all_present = false;
                self.doorkeeper[word] |= mask;
            }
        }
        all_present
    }

    fn sketch_increment(&mut self, hash: u64) -> u8 {
        const SEEDS: [u64; 4] = [
            0x517C_C1B7_2722_0A95,
            0x2545_F491_4F6C_DD1D,
            0xA076_1D64_78BD_642F,
            0xE703_7ED1_A0B4_28DB,
        ];
        let mut min_val = MAX_FREQ;
        for (row_idx, seed) in SEEDS.iter().enumerate() {
            let mixed = mix64(hash.wrapping_add(*seed));
            #[allow(clippy::cast_possible_truncation)]
            let col = (mixed as usize) & self.sketch_col_mask;
            let word_idx = row_idx * self.sketch_row_words + (col >> 4);
            let shift = (col & 15) * 4;
            let word = &mut self.sketch[word_idx];
            let cur = ((*word >> shift) & 0xF) as u8;
            let next = cur.saturating_add(1).min(MAX_FREQ);
            if next != cur {
                *word = (*word & !(0xFu64 << shift)) | (u64::from(next) << shift);
            }
            if next < min_val {
                min_val = next;
            }
        }
        min_val
    }
}

#[inline]
const fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sha256_hex_accepts_valid_and_rejects_malformed() {
        let valid_lower = "0123456789abcdef".repeat(4);
        let valid_upper = "0123456789ABCDEF".repeat(4);
        let parsed = parse_sha256_hex(&valid_lower).expect("valid lower");
        assert_eq!(parse_sha256_hex(&valid_upper), Some(parsed));
        assert_eq!(parsed[0], 0x01);
        assert_eq!(parsed[7], 0xef);
        assert!(parse_sha256_hex("short").is_none());
        assert!(parse_sha256_hex(&"z".repeat(64)).is_none());
        assert!(parse_sha256_hex(&"0".repeat(65)).is_none());
        assert_eq!(
            DocumentKey::from_sha256_hex(&valid_lower),
            Some(DocumentKey::Sha256(parsed))
        );
    }

    #[test]
    fn choose_shard_count_respects_bounds() {
        assert_eq!(
            choose_shard_count(
                DEFAULT_DOCUMENT_CACHE_MAX_ENTRIES,
                DEFAULT_DOCUMENT_CACHE_MAX_BYTES,
                DEFAULT_DOCUMENT_CACHE_MAX_DOCUMENT_BYTES
            ),
            32
        );
        assert_eq!(choose_shard_count(4, 1024, 256), 1);
        assert_eq!(choose_shard_count(100, 500, 200), 2);
        assert_eq!(choose_shard_count(100, 200, 200), 1);
    }

    #[test]
    fn zero_capacity_cache_is_safe_noop() {
        let doc = Arc::new(ast::parse("{ a }").into_result().unwrap());
        for cfg in [
            DocumentCacheConfig::new().max_entries(0),
            DocumentCacheConfig::new().max_bytes(0),
            DocumentCacheConfig::new().max_document_bytes(0),
        ] {
            let cache = DocumentCache::with_config(cfg);
            assert!(!cache.insert("{ a }", Arc::clone(&doc)));
            assert!(cache.get("{ a }").is_none());
            assert!(cache.is_empty());
            assert_eq!(cache.len(), 0);
            assert_eq!(cache.bytes(), 0);
        }
    }
}
