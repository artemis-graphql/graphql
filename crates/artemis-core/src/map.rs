//! Insertion-ordered map with O(1) average lookup, built purely on `std`.
//!
//! GraphQL preserves field order in schemas, input objects, and execution
//! response objects while requiring fast lookup by name. [`OrderedMap`] keeps
//! small maps in a contiguous `Vec<(K, V)>` for cache-friendly ordered
//! iteration, promotes large maps (`> 12` entries) to a compact open-addressed
//! hash index, and supports copy-on-write shared slices and inline zero-copy
//! field projections so cloning and projecting immutable GraphQL objects
//! avoids per-field heap allocations.

use std::borrow::Borrow;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// Small-map linear scan threshold before allocating a hash index.
pub(crate) const INDEX_THRESHOLD: usize = 12;

/// Maximum number of entries in an inline zero-copy [`MapRepr::Projected`] view.
///
/// 7 `u8` indices + 1 `u8` length = 8 bytes; paired with `Arc<[(K, V)]>` (16 B)
/// this matches `Vec<(K, V)>` (24 B) so [`OrderedMap`] stays 32 bytes.
pub(crate) const PROJECTED_INLINE_CAP: usize = 7;

/// Sentinel value marking an empty slot in [`HashIndex`].
const EMPTY_SLOT: usize = usize::MAX;

/// Flat open-addressed linear-probing hash table mapping `hash -> entry_idx`.
///
/// Uses a single contiguous allocation (zero per-bucket `Vec` allocations and
/// zero `SipHash` overhead) with power-of-two capacity and <= 70% load factor.
#[derive(Clone)]
struct HashIndex {
    slots: Vec<(u64, usize)>,
    mask: usize,
}

impl HashIndex {
    fn with_capacity(entry_count: usize) -> Self {
        let min_slots = ((entry_count.saturating_mul(10)) / 7).saturating_add(1);
        let cap = min_slots.max(16).next_power_of_two();
        Self {
            slots: vec![(0, EMPTY_SLOT); cap],
            mask: cap - 1,
        }
    }

    #[inline]
    fn needs_grow(&self, next_entry_count: usize) -> bool {
        next_entry_count.saturating_mul(10) > self.slots.len().saturating_mul(7)
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn insert_slot(&mut self, hash: u64, entry_idx: usize) {
        let mut pos = (hash as usize) & self.mask;
        loop {
            if self.slots[pos].1 == EMPTY_SLOT {
                self.slots[pos] = (hash, entry_idx);
                return;
            }
            pos = (pos + 1) & self.mask;
        }
    }
}

#[derive(Clone)]
struct HashedMap<K, V> {
    entries: Vec<(K, V)>,
    index: HashIndex,
}

impl<K: Eq + Hash, V> HashedMap<K, V> {
    fn from_entries(entries: Vec<(K, V)>) -> Self {
        let mut index = HashIndex::with_capacity(entries.capacity().max(entries.len()));
        for (i, (k, _)) in entries.iter().enumerate() {
            index.insert_slot(hash_key(k), i);
        }
        Self { entries, index }
    }

    fn rebuild_index(&mut self) {
        let mut table = HashIndex::with_capacity(self.entries.capacity().max(self.entries.len()));
        for (i, (k, _)) in self.entries.iter().enumerate() {
            table.insert_slot(hash_key(k), i);
        }
        self.index = table;
    }

    #[allow(clippy::cast_possible_truncation)]
    #[inline]
    fn find_index<Q>(&self, key: &Q) -> Option<usize>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let h = hash_key(key);
        let mut pos = (h as usize) & self.index.mask;
        loop {
            let (slot_h, idx) = self.index.slots[pos];
            if idx == EMPTY_SLOT {
                return None;
            }
            if slot_h == h && self.entries[idx].0.borrow() == key {
                return Some(idx);
            }
            pos = (pos + 1) & self.index.mask;
        }
    }
}

/// Internal storage representation for [`OrderedMap`].
///
/// Invariants:
/// - `Linear(v)` holds `v.len() <= INDEX_THRESHOLD`.
/// - `Hashed(h)` holds `h.entries.len() > INDEX_THRESHOLD` and every index
///   `0..h.entries.len()` appears exactly once in `h.index`.
/// - `SharedSlice { data, start, end }` satisfies `start <= end <= data.len()`
///   and `end - start <= INDEX_THRESHOLD`.
/// - `Projected { data, indices, len }` satisfies `len <= PROJECTED_INLINE_CAP`
///   and every `indices[i]` (`i < len`) is `< data.len()`.
enum MapRepr<K, V> {
    Linear(Vec<(K, V)>),
    Hashed(Box<HashedMap<K, V>>),
    SharedSlice {
        data: Arc<[(K, V)]>,
        start: u32,
        end: u32,
    },
    Projected {
        data: Arc<[(K, V)]>,
        indices: [u8; PROJECTED_INLINE_CAP],
        len: u8,
    },
}

impl<K: Clone, V: Clone> Clone for MapRepr<K, V> {
    #[inline]
    fn clone(&self) -> Self {
        match self {
            Self::Linear(v) => Self::Linear(v.clone()),
            Self::Hashed(h) => Self::Hashed(h.clone()),
            Self::SharedSlice { data, start, end } => Self::SharedSlice {
                data: Arc::clone(data),
                start: *start,
                end: *end,
            },
            Self::Projected { data, indices, len } => Self::Projected {
                data: Arc::clone(data),
                indices: *indices,
                len: *len,
            },
        }
    }
}

/// Insertion-ordered map preserving entry order with fast lookup.
pub struct OrderedMap<K, V> {
    repr: MapRepr<K, V>,
}

impl<K: Clone, V: Clone> Clone for OrderedMap<K, V> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            repr: self.repr.clone(),
        }
    }
}

impl<K, V> Default for OrderedMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for OrderedMap<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<K: PartialEq, V: PartialEq> PartialEq for OrderedMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        if self.len() != other.len() {
            return false;
        }
        match (self.try_as_slice(), other.try_as_slice()) {
            (Some(a), Some(b)) => a == b,
            _ => self.iter().eq(other.iter()),
        }
    }
}

impl<K: Eq, V: Eq> Eq for OrderedMap<K, V> {}

/// Fast inline string equality avoiding `libc::memcmp` PLT calls for short
/// GraphQL identifiers (`<= 16` bytes), testing the common `<= 8` byte case
/// first so tight inner loops over short field names take a single branch.
#[inline]
pub(crate) fn fast_str_eq(a: &str, b: &str) -> bool {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let len = ab.len();
    if len != bb.len() {
        return false;
    }
    if len <= 8 {
        if let (Some(&a0), Some(&a1), Some(&b0), Some(&b1)) = (
            ab.first_chunk::<4>(),
            ab.last_chunk::<4>(),
            bb.first_chunk::<4>(),
            bb.last_chunk::<4>(),
        ) {
            return ((u32::from_ne_bytes(a0) ^ u32::from_ne_bytes(b0))
                | (u32::from_ne_bytes(a1) ^ u32::from_ne_bytes(b1)))
                == 0;
        }
        if len >= 2 {
            return ab[0] == bb[0] && ab[1] == bb[1] && ab[len - 1] == bb[len - 1];
        }
        return len == 0 || ab[0] == bb[0];
    }
    fast_str_eq_long(ab, bb)
}

#[cold]
#[inline(never)]
fn fast_str_eq_long(ab: &[u8], bb: &[u8]) -> bool {
    if ab.len() <= 16
        && let (Some(&a0), Some(&a1), Some(&b0), Some(&b1)) = (
            ab.first_chunk::<8>(),
            ab.last_chunk::<8>(),
            bb.first_chunk::<8>(),
            bb.last_chunk::<8>(),
        )
    {
        return ((u64::from_ne_bytes(a0) ^ u64::from_ne_bytes(b0))
            | (u64::from_ne_bytes(a1) ^ u64::from_ne_bytes(b1)))
            == 0;
    }
    ab == bb
}

/// Deterministic, fast word-at-a-time 64-bit hash used only for the internal
/// bucket index. Exact equality is always verified against `entries[idx].0`,
/// so collisions are benign.
#[inline]
fn hash_key<Q: Hash + ?Sized>(key: &Q) -> u64 {
    let mut hasher = FastHasher(0);
    key.hash(&mut hasher);
    hasher.finish()
}

struct FastHasher(u64);

const FX_K: u64 = 0x517c_c1b7_2722_0a95;

impl FastHasher {
    #[inline]
    fn add_word(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(FX_K);
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while let Some((chunk, rest)) = bytes.split_first_chunk::<8>() {
            self.add_word(u64::from_ne_bytes(*chunk));
            bytes = rest;
        }
        if let Some((chunk, rest)) = bytes.split_first_chunk::<4>() {
            self.add_word(u64::from(u32::from_ne_bytes(*chunk)));
            bytes = rest;
        }
        if let Some((chunk, rest)) = bytes.split_first_chunk::<2>() {
            self.add_word(u64::from(u16::from_ne_bytes(*chunk)));
            bytes = rest;
        }
        if let Some(&b) = bytes.first() {
            self.add_word(u64::from(b));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add_word(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_word(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_word(i as u64);
    }
}

/// Borrowed view over an [`OrderedMap`]'s entries for tight serialization loops.
pub(crate) enum MapEntriesView<'a, K, V> {
    Slice(&'a [(K, V)]),
    Projected {
        data: &'a [(K, V)],
        indices: &'a [u8],
    },
}

/// Single-dispatch mutable access to an [`OrderedMap`] for hot all-leaf execution.
pub(crate) enum LeafMapAccess<'a, K, V> {
    Owned(&'a mut Vec<(K, V)>),
    UniqueShared {
        slice: &'a mut [(K, V)],
        start: u32,
        end: &'a mut u32,
    },
    ReadOnlyShared {
        data: &'a [(K, V)],
        start: usize,
        end: usize,
    },
    Other,
}

/// Borrowing iterator over `(&K, &V)` pairs of an [`OrderedMap`] in insertion order.
pub struct Iter<'a, K, V> {
    inner: IterInner<'a, K, V>,
}

enum IterInner<'a, K, V> {
    Slice(std::slice::Iter<'a, (K, V)>),
    Projected {
        data: &'a [(K, V)],
        indices: std::slice::Iter<'a, u8>,
    },
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.inner {
            IterInner::Slice(it) => it.next().map(|(k, v)| (k, v)),
            IterInner::Projected { data, indices } => {
                let &idx = indices.next()?;
                let (k, v) = &data[usize::from(idx)];
                Some((k, v))
            }
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self.len();
        (len, Some(len))
    }
}

impl<K, V> ExactSizeIterator for Iter<'_, K, V> {
    #[inline]
    fn len(&self) -> usize {
        match &self.inner {
            IterInner::Slice(it) => it.len(),
            IterInner::Projected { indices, .. } => indices.len(),
        }
    }
}

impl<K, V> OrderedMap<K, V> {
    /// Create an empty `OrderedMap`.
    pub const fn new() -> Self {
        Self {
            repr: MapRepr::Linear(Vec::new()),
        }
    }

    /// Create an empty `OrderedMap` with preallocated entry capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            repr: MapRepr::Linear(Vec::with_capacity(capacity)),
        }
    }

    /// Number of key-value pairs in the map.
    #[inline]
    pub fn len(&self) -> usize {
        match &self.repr {
            MapRepr::Linear(v) => v.len(),
            MapRepr::Hashed(h) => h.entries.len(),
            MapRepr::SharedSlice { start, end, .. } => (*end - *start) as usize,
            MapRepr::Projected { len, .. } => usize::from(*len),
        }
    }

    /// Return `true` if the map has no entries.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Return the entry at insertion position `index`, if in bounds.
    #[inline]
    pub fn get_index(&self, index: usize) -> Option<(&K, &V)> {
        match &self.repr {
            MapRepr::Linear(v) => v.get(index).map(|(k, v)| (k, v)),
            MapRepr::Hashed(h) => h.entries.get(index).map(|(k, v)| (k, v)),
            MapRepr::SharedSlice { data, start, end } => data[*start as usize..*end as usize]
                .get(index)
                .map(|(k, v)| (k, v)),
            MapRepr::Projected { data, indices, len } => {
                if index < usize::from(*len) {
                    let (k, v) = &data[usize::from(indices[index])];
                    Some((k, v))
                } else {
                    None
                }
            }
        }
    }

    /// Iterate over `(&K, &V)` pairs in insertion order.
    #[inline]
    pub fn iter(&self) -> Iter<'_, K, V> {
        let inner = match &self.repr {
            MapRepr::Linear(v) => IterInner::Slice(v.iter()),
            MapRepr::Hashed(h) => IterInner::Slice(h.entries.iter()),
            MapRepr::SharedSlice { data, start, end } => {
                IterInner::Slice(data[*start as usize..*end as usize].iter())
            }
            MapRepr::Projected { data, indices, len } => IterInner::Projected {
                data,
                indices: indices[..usize::from(*len)].iter(),
            },
        };
        Iter { inner }
    }

    /// Iterate over keys in insertion order.
    #[inline]
    pub fn keys(&self) -> impl ExactSizeIterator<Item = &K> {
        self.iter().map(|(k, _)| k)
    }

    /// Iterate over values in insertion order.
    #[inline]
    pub fn values(&self) -> impl ExactSizeIterator<Item = &V> {
        self.iter().map(|(_, v)| v)
    }

    /// Return the underlying contiguous slice of `(K, V)` pairs if this map is
    /// stored contiguously, or `None` if it is a non-contiguous projection.
    #[inline]
    pub fn try_as_slice(&self) -> Option<&[(K, V)]> {
        match &self.repr {
            MapRepr::Linear(v) => Some(v.as_slice()),
            MapRepr::Hashed(h) => Some(h.entries.as_slice()),
            MapRepr::SharedSlice { data, start, end } => {
                Some(&data[*start as usize..*end as usize])
            }
            MapRepr::Projected { .. } => None,
        }
    }

    /// Return a borrowed slice or projection view for hot read loops.
    #[inline]
    pub(crate) fn entries_view(&self) -> MapEntriesView<'_, K, V> {
        match &self.repr {
            MapRepr::Linear(v) => MapEntriesView::Slice(v.as_slice()),
            MapRepr::Hashed(h) => MapEntriesView::Slice(h.entries.as_slice()),
            MapRepr::SharedSlice { data, start, end } => {
                MapEntriesView::Slice(&data[*start as usize..*end as usize])
            }
            MapRepr::Projected { data, indices, len } => MapEntriesView::Projected {
                data,
                indices: &indices[..usize::from(*len)],
            },
        }
    }

    /// Internal contiguous-slice accessor for maps that are guaranteed never to
    /// be [`MapRepr::Projected`] (schema tables, validation tables, etc.).
    #[inline]
    pub(crate) fn as_slice(&self) -> &[(K, V)] {
        self.try_as_slice()
            .expect("as_slice called on projected OrderedMap")
    }

    /// Return the shared slice parts `(Arc, start, end)` if this map is a
    /// [`MapRepr::SharedSlice`] whose `Arc` is shared (`strong_count > 1`) or
    /// read-only.
    #[inline]
    #[allow(clippy::type_complexity)]
    pub(crate) fn as_shared_slice(&self) -> Option<(&Arc<[(K, V)]>, usize, usize)> {
        match &self.repr {
            MapRepr::SharedSlice { data, start, end } => {
                Some((data, *start as usize, *end as usize))
            }
            _ => None,
        }
    }

    /// Construct a contiguous shared slice view over `data[start..end]`.
    #[cfg(test)]
    #[inline]
    pub(crate) fn from_shared_slice(data: Arc<[(K, V)]>, start: u32, end: u32) -> Self {
        debug_assert!(start <= end && (end as usize) <= data.len());
        debug_assert!((end - start) as usize <= INDEX_THRESHOLD);
        Self {
            repr: MapRepr::SharedSlice { data, start, end },
        }
    }

    /// Construct an inline zero-copy projection over `data`.
    #[cfg(test)]
    #[inline]
    pub(crate) fn from_projected(
        data: Arc<[(K, V)]>,
        indices: [u8; PROJECTED_INLINE_CAP],
        len: u8,
    ) -> Self {
        debug_assert!(usize::from(len) <= PROJECTED_INLINE_CAP);
        Self {
            repr: MapRepr::Projected { data, indices, len },
        }
    }

    /// Internal mutable slice accessor for owned (`Linear`/`Hashed`) maps whose
    /// `K`/`V` do not implement `Clone`.
    #[inline]
    pub(crate) fn as_mut_slice_owned(&mut self) -> &mut [(K, V)] {
        match &mut self.repr {
            MapRepr::Linear(v) => v.as_mut_slice(),
            MapRepr::Hashed(h) => h.entries.as_mut_slice(),
            MapRepr::SharedSlice { .. } | MapRepr::Projected { .. } => {
                unreachable!("as_mut_slice_owned called on shared OrderedMap")
            }
        }
    }

    /// Narrow a `SharedSlice` view in place without touching the `Arc` refcount.
    #[inline]
    pub(crate) fn narrow_shared_slice(&mut self, new_start: u32, new_end: u32) {
        if let MapRepr::SharedSlice { data, start, end } = &mut self.repr {
            debug_assert!(new_start <= new_end && (new_end as usize) <= data.len());
            debug_assert!((new_end - new_start) as usize <= INDEX_THRESHOLD);
            *start = new_start;
            *end = new_end;
        }
    }

    /// Convert a `SharedSlice` into a `Projected` view in place, moving its
    /// `Arc` with zero atomic refcount operations.
    #[inline]
    pub(crate) fn convert_shared_to_projected(
        &mut self,
        indices: [u8; PROJECTED_INLINE_CAP],
        len: u8,
    ) {
        debug_assert!(usize::from(len) <= PROJECTED_INLINE_CAP);
        let old = std::mem::replace(&mut self.repr, MapRepr::Linear(Vec::new()));
        if let MapRepr::SharedSlice { data, .. } = old {
            self.repr = MapRepr::Projected { data, indices, len };
        }
    }

    /// Single-match classification of this map for all-leaf object execution.
    #[inline]
    pub(crate) fn leaf_access_mut(&mut self) -> LeafMapAccess<'_, K, V> {
        let is_shared = matches!(
            &self.repr,
            MapRepr::SharedSlice { data, .. }
                if Arc::strong_count(data) > 1 || Arc::weak_count(data) > 0
        );
        if is_shared {
            let MapRepr::SharedSlice { data, start, end } = &self.repr else {
                unreachable!()
            };
            return LeafMapAccess::ReadOnlyShared {
                data,
                start: *start as usize,
                end: *end as usize,
            };
        }
        match &mut self.repr {
            MapRepr::Linear(v) => LeafMapAccess::Owned(v),
            MapRepr::SharedSlice { data, start, end } => {
                if let Some(slice) = Arc::get_mut(data) {
                    LeafMapAccess::UniqueShared {
                        slice,
                        start: *start,
                        end,
                    }
                } else {
                    LeafMapAccess::Other
                }
            }
            MapRepr::Hashed(_) | MapRepr::Projected { .. } => LeafMapAccess::Other,
        }
    }

    /// Remove all entries from the map.
    pub fn clear(&mut self) {
        match &mut self.repr {
            MapRepr::Linear(v) => v.clear(),
            MapRepr::Hashed(h) => {
                let mut entries = std::mem::take(&mut h.entries);
                entries.clear();
                self.repr = MapRepr::Linear(entries);
            }
            MapRepr::SharedSlice { .. } | MapRepr::Projected { .. } => {
                self.repr = MapRepr::Linear(Vec::new());
            }
        }
    }
}

impl<K: Clone, V: Clone> OrderedMap<K, V> {
    /// Materialize a `SharedSlice` or `Projected` representation into a mutable
    /// `Linear` `Vec` (preserving insertion order).
    #[cold]
    #[inline(never)]
    fn materialize_shared(&mut self) {
        let entries: Vec<(K, V)> = match &self.repr {
            MapRepr::Linear(_) | MapRepr::Hashed(_) => return,
            MapRepr::SharedSlice { data, start, end } => {
                data[*start as usize..*end as usize].to_vec()
            }
            MapRepr::Projected { data, indices, len } => indices[..usize::from(*len)]
                .iter()
                .map(|&i| data[usize::from(i)].clone())
                .collect(),
        };
        self.repr = MapRepr::Linear(entries);
    }

    /// Iterate mutably over `(&K, &mut V)` pairs in insertion order.
    #[inline]
    pub fn iter_mut(&mut self) -> impl ExactSizeIterator<Item = (&K, &mut V)> {
        self.as_mut_slice().iter_mut().map(|(k, v)| (&*k, v))
    }

    /// Return the underlying mutable slice of `(K, V)` pairs in insertion order.
    ///
    /// Callers must not mutate keys in a way that invalidates the hash index.
    #[inline]
    pub(crate) fn as_mut_slice(&mut self) -> &mut [(K, V)] {
        let needs_materialize = match &self.repr {
            MapRepr::Linear(_) | MapRepr::Hashed(_) => false,
            MapRepr::SharedSlice { data, .. } => Arc::strong_count(data) > 1,
            MapRepr::Projected { .. } => true,
        };
        if needs_materialize {
            self.materialize_shared();
        }
        match &mut self.repr {
            MapRepr::Linear(v) => v.as_mut_slice(),
            MapRepr::Hashed(h) => h.entries.as_mut_slice(),
            MapRepr::SharedSlice { data, start, end } => {
                let s = *start as usize;
                let e = *end as usize;
                let slice = Arc::get_mut(data).expect("strong_count == 1 checked above");
                &mut slice[s..e]
            }
            MapRepr::Projected { .. } => unreachable!(),
        }
    }

    /// Replace the value at a known entry index without altering keys or index state.
    #[inline]
    pub(crate) fn set_value_at(&mut self, idx: usize, value: V) {
        self.as_mut_slice()[idx].1 = value;
    }

    /// Consume the map into a `Vec<(K, V)>` with at least `min_cap` capacity,
    /// moving entries out without cloning when backed by a uniquely-owned
    /// `SharedSlice` (`Arc::strong_count == 1`).
    #[inline]
    pub(crate) fn into_entries_moving(
        self,
        min_cap: usize,
        mut empty_val: impl FnMut() -> V,
    ) -> Vec<(K, V)>
    where
        K: Default,
    {
        match self.repr {
            MapRepr::Linear(mut v) => {
                if v.capacity() < min_cap {
                    v.reserve(min_cap - v.len());
                }
                v
            }
            MapRepr::Hashed(h) => {
                let mut v = h.entries;
                if v.capacity() < min_cap {
                    v.reserve(min_cap - v.len());
                }
                v
            }
            MapRepr::SharedSlice {
                mut data,
                start,
                end,
            } => {
                let s = start as usize;
                let e = end as usize;
                let len = e - s;
                let mut out = Vec::with_capacity(len.max(min_cap));
                if let Some(slice) = Arc::get_mut(&mut data) {
                    for entry in &mut slice[s..e] {
                        let k = std::mem::take(&mut entry.0);
                        let v = std::mem::replace(&mut entry.1, empty_val());
                        out.push((k, v));
                    }
                } else {
                    out.extend_from_slice(&data[s..e]);
                }
                out
            }
            MapRepr::Projected { data, indices, len } => {
                let n = usize::from(len);
                let mut out = Vec::with_capacity(n.max(min_cap));
                for &i in &indices[..n] {
                    out.push(data[usize::from(i)].clone());
                }
                out
            }
        }
    }

    /// Consume the map and return its underlying insertion-ordered entry vector.
    #[inline]
    pub(crate) fn into_entries(self) -> Vec<(K, V)> {
        match self.repr {
            MapRepr::Linear(v) => v,
            MapRepr::Hashed(h) => h.entries,
            MapRepr::SharedSlice { data, start, end } => {
                data[start as usize..end as usize].to_vec()
            }
            MapRepr::Projected { data, indices, len } => indices[..usize::from(len)]
                .iter()
                .map(|&i| data[usize::from(i)].clone())
                .collect(),
        }
    }

    /// Access uniquely-owned `SharedSlice` backing storage (`Arc::strong_count == 1`).
    #[inline]
    #[allow(clippy::type_complexity)]
    pub(crate) fn try_unique_shared_mut(&mut self) -> Option<(&mut [(K, V)], u32, &mut u32)> {
        if let MapRepr::SharedSlice { data, start, end } = &mut self.repr {
            let slice = Arc::get_mut(data)?;
            Some((slice, *start, end))
        } else {
            None
        }
    }
}

impl<K: Eq + Hash, V> OrderedMap<K, V> {
    /// Construct an `OrderedMap` from a fresh `Arc<[(K, V)]>` of length
    /// `<= INDEX_THRESHOLD`, keeping it as a single-allocation `SharedSlice`
    /// when all keys are distinct and deduplicating with last-value-wins if any
    /// duplicate key is present.
    #[inline]
    pub(crate) fn from_shared_entries_dedup(data: Arc<[(K, V)]>) -> Self
    where
        K: Clone,
        V: Clone,
    {
        let len = data.len();
        debug_assert!(len <= INDEX_THRESHOLD);
        if len == 0 {
            return Self::new();
        }
        let mut has_dup = false;
        'outer: for i in 1..len {
            let key = &data[i].0;
            for j in 0..i {
                if data[j].0 == *key {
                    has_dup = true;
                    break 'outer;
                }
            }
        }
        if !has_dup {
            #[allow(clippy::cast_possible_truncation)]
            return Self {
                repr: MapRepr::SharedSlice {
                    data,
                    start: 0,
                    end: len as u32,
                },
            };
        }
        Self::dedup_shared_slow(&data)
    }

    #[cold]
    #[inline(never)]
    fn dedup_shared_slow(data: &[(K, V)]) -> Self
    where
        K: Clone,
        V: Clone,
    {
        let mut map = Self::with_capacity(data.len());
        for (k, v) in data {
            map.insert(k.clone(), v.clone());
        }
        map
    }

    /// Construct a `SharedSlice` from an `Arc<[(K, V)]>` whose keys are already
    /// known to be unique and `len <= INDEX_THRESHOLD`.
    #[inline]
    pub(crate) fn from_shared_unique(data: Arc<[(K, V)]>) -> Self {
        let len = data.len();
        debug_assert!(len <= INDEX_THRESHOLD);
        if len == 0 {
            return Self::new();
        }
        #[allow(clippy::cast_possible_truncation)]
        Self {
            repr: MapRepr::SharedSlice {
                data,
                start: 0,
                end: len as u32,
            },
        }
    }

    /// Mutate the underlying entry vector directly in place, restoring the
    /// `Linear`/`Hashed` lookup index invariant afterwards.
    ///
    /// Callers must ensure keys in the resulting vector remain unique.
    #[inline]
    pub(crate) fn mutate_entries_unique<R>(&mut self, f: impl FnOnce(&mut Vec<(K, V)>) -> R) -> R
    where
        K: Clone,
        V: Clone,
    {
        if matches!(
            self.repr,
            MapRepr::SharedSlice { .. } | MapRepr::Projected { .. }
        ) {
            self.materialize_shared();
        }
        match &mut self.repr {
            MapRepr::Linear(entries) => {
                let res = f(entries);
                if entries.len() > INDEX_THRESHOLD {
                    let owned = std::mem::take(entries);
                    self.repr = MapRepr::Hashed(Box::new(HashedMap::from_entries(owned)));
                }
                res
            }
            MapRepr::Hashed(h) => {
                let res = f(&mut h.entries);
                if h.entries.len() <= INDEX_THRESHOLD {
                    let owned = std::mem::take(&mut h.entries);
                    self.repr = MapRepr::Linear(owned);
                } else {
                    h.rebuild_index();
                }
                res
            }
            MapRepr::SharedSlice { .. } | MapRepr::Projected { .. } => unreachable!(),
        }
    }

    /// Truncate the map to its first `new_len` entries while preserving the
    /// representation invariant.
    #[inline]
    pub(crate) fn truncate(&mut self, new_len: usize) {
        match &mut self.repr {
            MapRepr::Linear(v) => {
                if new_len < v.len() {
                    v.truncate(new_len);
                }
            }
            MapRepr::Hashed(h) => {
                if new_len >= h.entries.len() {
                    return;
                }
                h.entries.truncate(new_len);
                if h.entries.len() <= INDEX_THRESHOLD {
                    let owned = std::mem::take(&mut h.entries);
                    self.repr = MapRepr::Linear(owned);
                } else {
                    h.rebuild_index();
                }
            }
            MapRepr::SharedSlice { start, end, .. } => {
                let cur = (*end - *start) as usize;
                if new_len < cur {
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        *end = *start + new_len as u32;
                    }
                }
            }
            MapRepr::Projected { len, .. } => {
                if new_len < usize::from(*len) {
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        *len = new_len as u8;
                    }
                }
            }
        }
    }

    #[inline]
    fn find_index<Q>(&self, key: &Q) -> Option<usize>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        match &self.repr {
            MapRepr::Linear(v) => v.iter().position(|(k, _)| k.borrow() == key),
            MapRepr::Hashed(h) => h.find_index(key),
            MapRepr::SharedSlice { data, start, end } => data[*start as usize..*end as usize]
                .iter()
                .position(|(k, _)| k.borrow() == key),
            MapRepr::Projected { data, indices, len } => indices[..usize::from(*len)]
                .iter()
                .position(|&i| data[usize::from(i)].0.borrow() == key),
        }
    }

    /// Insert a key-value pair into an owned map (`Linear` or `Hashed`) without
    /// requiring `K: Clone, V: Clone`. Panics if called on a shared/projected map.
    #[allow(clippy::cast_possible_truncation)]
    fn insert_owned_inner(&mut self, key: K, value: V) -> Option<V> {
        match &mut self.repr {
            MapRepr::Linear(entries) => {
                if let Some(pos) = entries.iter().position(|(k, _)| *k == key) {
                    return Some(std::mem::replace(&mut entries[pos].1, value));
                }
                entries.push((key, value));
                if entries.len() > INDEX_THRESHOLD {
                    let owned = std::mem::take(entries);
                    self.repr = MapRepr::Hashed(Box::new(HashedMap::from_entries(owned)));
                }
                None
            }
            MapRepr::Hashed(h) => {
                let hash = hash_key(&key);
                let mut slot = (hash as usize) & h.index.mask;
                loop {
                    let (slot_h, idx) = h.index.slots[slot];
                    if idx == EMPTY_SLOT {
                        let pos = h.entries.len();
                        h.entries.push((key, value));
                        if h.index.needs_grow(h.entries.len()) {
                            h.rebuild_index();
                        } else {
                            h.index.slots[slot] = (hash, pos);
                        }
                        return None;
                    }
                    if slot_h == hash && h.entries[idx].0 == key {
                        return Some(std::mem::replace(&mut h.entries[idx].1, value));
                    }
                    slot = (slot + 1) & h.index.mask;
                }
            }
            MapRepr::SharedSlice { .. } | MapRepr::Projected { .. } => {
                unreachable!("insert_owned_inner called on shared OrderedMap")
            }
        }
    }

    /// Insert a key-value pair. If the key already exists, its value is replaced
    /// in place (preserving its original insertion position) and the old value is
    /// returned.
    pub fn insert(&mut self, key: K, value: V) -> Option<V>
    where
        K: Clone,
        V: Clone,
    {
        if matches!(
            self.repr,
            MapRepr::SharedSlice { .. } | MapRepr::Projected { .. }
        ) {
            if let MapRepr::SharedSlice { data, start, end } = &mut self.repr
                && Arc::strong_count(data) == 1
                && let Some(slice) = Arc::get_mut(data)
            {
                let active = &mut slice[*start as usize..*end as usize];
                if let Some(pos) = active.iter().position(|(k, _)| *k == key) {
                    return Some(std::mem::replace(&mut active[pos].1, value));
                }
            }
            self.materialize_shared();
        }
        self.insert_owned_inner(key, value)
    }

    /// Append a key-value pair when the caller already knows `key` is not
    /// present in the map (for owned `Linear`/`Hashed` maps).
    pub(crate) fn push_unique(&mut self, key: K, value: V) {
        match &mut self.repr {
            MapRepr::Linear(entries) => {
                entries.push((key, value));
                if entries.len() > INDEX_THRESHOLD {
                    let owned = std::mem::take(entries);
                    self.repr = MapRepr::Hashed(Box::new(HashedMap::from_entries(owned)));
                }
            }
            MapRepr::Hashed(h) => {
                let pos = h.entries.len();
                let hash = hash_key(&key);
                h.entries.push((key, value));
                if h.index.needs_grow(h.entries.len()) {
                    h.rebuild_index();
                } else {
                    h.index.insert_slot(hash, pos);
                }
            }
            MapRepr::SharedSlice { .. } | MapRepr::Projected { .. } => {
                unreachable!("push_unique called on shared OrderedMap")
            }
        }
    }

    /// Construct an `OrderedMap` from a `Vec` whose keys are already known to
    /// be unique, building the hash index once if `entries.len() > INDEX_THRESHOLD`.
    #[inline]
    pub(crate) fn from_unique_entries(entries: Vec<(K, V)>) -> Self {
        if entries.len() > INDEX_THRESHOLD {
            Self {
                repr: MapRepr::Hashed(Box::new(HashedMap::from_entries(entries))),
            }
        } else {
            Self {
                repr: MapRepr::Linear(entries),
            }
        }
    }

    /// Look up a value by key.
    #[inline]
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        match &self.repr {
            MapRepr::Linear(v) => v.iter().find(|(k, _)| k.borrow() == key).map(|(_, v)| v),
            MapRepr::Hashed(h) => h.find_index(key).map(|i| &h.entries[i].1),
            MapRepr::SharedSlice { data, start, end } => data[*start as usize..*end as usize]
                .iter()
                .find(|(k, _)| k.borrow() == key)
                .map(|(_, v)| v),
            MapRepr::Projected { data, indices, len } => {
                for &i in &indices[..usize::from(*len)] {
                    let (k, v) = &data[usize::from(i)];
                    if k.borrow() == key {
                        return Some(v);
                    }
                }
                None
            }
        }
    }

    /// Look up an entry's insertion index and value reference by key.
    #[inline]
    pub(crate) fn get_full<Q>(&self, key: &Q) -> Option<(usize, &V)>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.find_index(key)?;
        self.get_index(idx).map(|(_, v)| (idx, v))
    }

    /// Take `(key, value)` out of an owned map that is being consumed and
    /// immediately dropped (never looked up for the same key twice).
    ///
    /// Checks `hint_idx` first so fields matching insertion order resolve in O(1)
    /// without scanning or hashing. Leaves `(K::default(), replacement)` in the
    /// slot; callers must only query non-empty keys and must drop the map once
    /// draining finishes.
    #[inline]
    pub(crate) fn take_entry_draining(
        &mut self,
        key: &str,
        hint_idx: usize,
        replacement: V,
    ) -> Option<(K, V)>
    where
        K: Borrow<str> + Default + Clone,
        V: Clone,
    {
        let pos = if let Some((k, _)) = self.get_index(hint_idx)
            && k.borrow() == key
        {
            hint_idx
        } else {
            self.find_index(key)?
        };
        let slice = self.as_mut_slice();
        let owned_key = std::mem::take(&mut slice[pos].0);
        let owned_val = std::mem::replace(&mut slice[pos].1, replacement);
        Some((owned_key, owned_val))
    }

    /// Look up a mutable reference to a value by key.
    #[inline]
    pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q> + Clone,
        V: Clone,
        Q: Hash + Eq + ?Sized,
    {
        let pos = self.find_index(key)?;
        Some(&mut self.as_mut_slice()[pos].1)
    }

    /// Return `true` if the map contains `key`.
    #[inline]
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.find_index(key).is_some()
    }

    /// Remove a key-value pair preserving the order of remaining entries.
    pub fn shift_remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q> + Clone,
        V: Clone,
        Q: Hash + Eq + ?Sized,
    {
        let pos = self.find_index(key)?;
        if matches!(
            self.repr,
            MapRepr::SharedSlice { .. } | MapRepr::Projected { .. }
        ) {
            self.materialize_shared();
        }
        match &mut self.repr {
            MapRepr::Linear(v) => Some(v.remove(pos).1),
            MapRepr::Hashed(h) => {
                let (_, val) = h.entries.remove(pos);
                if h.entries.len() <= INDEX_THRESHOLD {
                    let owned = std::mem::take(&mut h.entries);
                    self.repr = MapRepr::Linear(owned);
                } else {
                    h.rebuild_index();
                }
                Some(val)
            }
            MapRepr::SharedSlice { .. } | MapRepr::Projected { .. } => unreachable!(),
        }
    }
}

impl<V> OrderedMap<String, V> {
    /// Look up a value by `&str` key using inline short-string equality
    /// (`fast_str_eq`), avoiding `libc::memcmp` PLT calls on GraphQL identifiers.
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn get_str(&self, key: &str) -> Option<&V> {
        match &self.repr {
            MapRepr::Linear(v) => {
                for (k, val) in v {
                    if fast_str_eq(k, key) {
                        return Some(val);
                    }
                }
                None
            }
            MapRepr::Hashed(h) => {
                let hash = hash_key(key);
                let mut pos = (hash as usize) & h.index.mask;
                loop {
                    let (slot_h, idx) = h.index.slots[pos];
                    if idx == EMPTY_SLOT {
                        return None;
                    }
                    if slot_h == hash && fast_str_eq(&h.entries[idx].0, key) {
                        return Some(&h.entries[idx].1);
                    }
                    pos = (pos + 1) & h.index.mask;
                }
            }
            MapRepr::SharedSlice { data, start, end } => {
                for (k, val) in &data[*start as usize..*end as usize] {
                    if fast_str_eq(k, key) {
                        return Some(val);
                    }
                }
                None
            }
            MapRepr::Projected { data, indices, len } => {
                for &i in &indices[..usize::from(*len)] {
                    let (k, val) = &data[usize::from(i)];
                    if fast_str_eq(k, key) {
                        return Some(val);
                    }
                }
                None
            }
        }
    }

    /// Return `true` if the map contains `&str` `key` using `fast_str_eq`.
    #[inline]
    pub(crate) fn contains_str(&self, key: &str) -> bool {
        self.get_str(key).is_some()
    }
}

impl<K: Clone, V: Clone> IntoIterator for OrderedMap<K, V> {
    type Item = (K, V);
    type IntoIter = std::vec::IntoIter<(K, V)>;

    fn into_iter(self) -> Self::IntoIter {
        self.into_entries().into_iter()
    }
}

impl<'a, K, V> IntoIterator for &'a OrderedMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = Iter<'a, K, V>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<K: Eq + Hash, V> FromIterator<(K, V)> for OrderedMap<K, V> {
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        let iter = iter.into_iter();
        let (lower, _) = iter.size_hint();
        let mut map = Self::with_capacity(lower);
        for (k, v) in iter {
            map.insert_owned_inner(k, v);
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_mode_invariant<K: Eq + Hash, V>(map: &OrderedMap<K, V>) {
        match &map.repr {
            MapRepr::Linear(entries) => assert!(
                entries.len() <= INDEX_THRESHOLD,
                "Linear mode must only hold <= {INDEX_THRESHOLD} entries, got {}",
                entries.len()
            ),
            MapRepr::Hashed(h) => {
                assert!(
                    h.entries.len() > INDEX_THRESHOLD,
                    "Hashed mode must only hold > {INDEX_THRESHOLD} entries, got {}",
                    h.entries.len()
                );
                let occupied: Vec<(u64, usize)> = h
                    .index
                    .slots
                    .iter()
                    .copied()
                    .filter(|&(_, idx)| idx != EMPTY_SLOT)
                    .collect();
                assert_eq!(occupied.len(), h.entries.len());
                for (i, (k, _)) in h.entries.iter().enumerate() {
                    let hash = hash_key(k);
                    assert!(
                        occupied.contains(&(hash, i)),
                        "entry index {i} missing from hash table"
                    );
                }
            }
            MapRepr::SharedSlice { data, start, end } => {
                assert!(*start <= *end && (*end as usize) <= data.len());
                assert!((*end - *start) as usize <= INDEX_THRESHOLD);
            }
            MapRepr::Projected { data, indices, len } => {
                assert!(usize::from(*len) <= PROJECTED_INLINE_CAP);
                for &idx in &indices[..usize::from(*len)] {
                    assert!(usize::from(idx) < data.len());
                }
            }
        }
    }

    #[test]
    fn ordered_map_preserves_size() {
        assert_eq!(
            std::mem::size_of::<OrderedMap<String, crate::Value>>(),
            32,
            "OrderedMap<String, Value> must remain 32 bytes"
        );
    }

    #[test]
    fn ordered_map_preserves_mode_invariant_across_insert_remove_and_clear() {
        let mut map = OrderedMap::new();
        assert_mode_invariant(&map);

        // Grow past INDEX_THRESHOLD: Linear -> Hashed.
        for i in 0..(INDEX_THRESHOLD + 6) {
            assert_eq!(map.insert(format!("k{i}"), i), None);
            assert_mode_invariant(&map);
        }
        assert!(matches!(map.repr, MapRepr::Hashed(_)));

        // Overwrite in Hashed mode preserves order and mode.
        assert_eq!(map.insert("k0".to_owned(), 999), Some(0));
        assert_mode_invariant(&map);
        assert_eq!(map.get("k0"), Some(&999));

        // Shrink back to INDEX_THRESHOLD: Hashed -> Linear.
        for i in 0..6 {
            assert!(map.shift_remove(&format!("k{i}")).is_some());
            assert_mode_invariant(&map);
        }
        assert!(matches!(map.repr, MapRepr::Linear(_)));

        // Grow again, then clear(): must return to Linear mode.
        for i in 0..10 {
            map.insert(format!("extra{i}"), i);
            assert_mode_invariant(&map);
        }
        assert!(matches!(map.repr, MapRepr::Hashed(_)));
        map.clear();
        assert!(matches!(map.repr, MapRepr::Linear(_)));
        assert_mode_invariant(&map);

        // Re-insert one element after clear(): stays Linear and readable.
        map.insert("after_clear".to_owned(), 42);
        assert!(matches!(map.repr, MapRepr::Linear(_)));
        assert_mode_invariant(&map);
        assert_eq!(map.get("after_clear"), Some(&42));
    }

    #[test]
    fn ordered_map_handles_hash_collisions_in_hashed_mode() {
        #[derive(Clone, Debug, PartialEq, Eq)]
        struct Collide(usize);
        impl Hash for Collide {
            fn hash<H: Hasher>(&self, state: &mut H) {
                0u64.hash(state);
            }
        }

        let mut map = OrderedMap::new();
        for i in 0..(INDEX_THRESHOLD + 5) {
            map.insert(Collide(i), i * 10);
            assert_mode_invariant(&map);
        }
        for i in 0..(INDEX_THRESHOLD + 5) {
            assert_eq!(map.get(&Collide(i)), Some(&(i * 10)));
        }
        assert_eq!(map.shift_remove(&Collide(3)), Some(30));
        assert_mode_invariant(&map);
        assert_eq!(map.get(&Collide(3)), None);
        assert_eq!(
            map.get(&Collide(INDEX_THRESHOLD + 4)),
            Some(&((INDEX_THRESHOLD + 4) * 10))
        );
    }

    #[test]
    fn ordered_map_shared_slice_and_projection_behave_identically() {
        let data: Arc<[(String, i32)]> = Arc::from([
            ("a".to_owned(), 1),
            ("b".to_owned(), 2),
            ("c".to_owned(), 3),
            ("d".to_owned(), 4),
        ]);
        let shared = OrderedMap::from_shared_slice(Arc::clone(&data), 0, 3);
        let projected = OrderedMap::from_projected(Arc::clone(&data), [0, 2, 3, 0, 0, 0, 0], 3);

        assert_eq!(shared.len(), 3);
        assert_eq!(shared.get("b"), Some(&2));
        assert_eq!(shared.get("d"), None);
        assert_eq!(
            shared
                .iter()
                .map(|(k, &v)| (k.as_str(), v))
                .collect::<Vec<_>>(),
            vec![("a", 1), ("b", 2), ("c", 3)]
        );

        assert_eq!(projected.len(), 3);
        assert_eq!(projected.get("a"), Some(&1));
        assert_eq!(projected.get("b"), None);
        assert_eq!(projected.get("d"), Some(&4));
        assert_eq!(projected.get_index(1), Some((&"c".to_owned(), &3)));
        assert_eq!(
            projected
                .iter()
                .map(|(k, &v)| (k.as_str(), v))
                .collect::<Vec<_>>(),
            vec![("a", 1), ("c", 3), ("d", 4)]
        );

        // Mutating a clone of a projected map materializes without affecting the original.
        let mut mutated = projected.clone();
        assert_eq!(mutated.insert("c".to_owned(), 30), Some(3));
        assert_eq!(mutated.get("c"), Some(&30));
        assert_eq!(projected.get("c"), Some(&3));
        assert_eq!(mutated.shift_remove("a"), Some(1));
        assert_eq!(mutated.len(), 2);
        assert_eq!(projected.len(), 3);
    }
}
