//! Insertion-ordered map with O(1) average lookup, built purely on `std`.
//!
//! GraphQL preserves field order in schemas, input objects, and execution
//! response objects while requiring fast lookup by name. [`OrderedMap`] keeps
//! entries in a contiguous `Vec<(K, V)>` for cache-friendly ordered iteration
//! and uses a compact secondary `HashMap` index only once the map grows past a
//! small linear-scan threshold (so tiny 1–8 field objects pay zero hash-table
//! allocation overhead).

use std::borrow::Borrow;
use std::collections::HashMap;
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher};

/// Small-map linear scan threshold before allocating a hash index.
const INDEX_THRESHOLD: usize = 12;

/// Insertion-ordered map preserving entry order with fast lookup.
#[derive(Clone)]
pub struct OrderedMap<K, V> {
    entries: Vec<(K, V)>,
    /// Maps key hash -> list of entry indices (usually 1, or small bucket on collision).
    /// Lazily populated once `entries.len() > INDEX_THRESHOLD`.
    index: Option<HashMap<u64, Vec<usize>>>,
}

impl<K, V> Default for OrderedMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for OrderedMap<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.entries.iter().map(|(k, v)| (k, v)))
            .finish()
    }
}

impl<K: PartialEq, V: PartialEq> PartialEq for OrderedMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl<K: Eq, V: Eq> Eq for OrderedMap<K, V> {}

/// Deterministic, fast FNV-1a 64-bit hash used only for the internal bucket index.
///
/// Exact equality is always verified against `entries[idx].0`, so collisions are
/// benign and keys in GraphQL objects/schemas are small UTF-8 identifiers.
#[inline]
fn hash_key<Q: Hash + ?Sized>(key: &Q) -> u64 {
    let mut hasher = FnvHasher(0xcbf2_9ce4_8422_2325);
    key.hash(&mut hasher);
    hasher.finish()
}

struct FnvHasher(u64);

impl Hasher for FnvHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
}

/// Dummy marker so we don't accidentally pull in unused traits.
#[allow(dead_code)]
fn _assert_hasher<S: BuildHasher>() {}

impl<K, V> OrderedMap<K, V> {
    /// Create an empty `OrderedMap`.
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
            index: None,
        }
    }

    /// Create an empty `OrderedMap` with preallocated entry capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
            index: None,
        }
    }

    /// Number of key-value pairs in the map.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Return `true` if the map has no entries.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterate over `(&K, &V)` pairs in insertion order.
    #[inline]
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&K, &V)> {
        self.entries.iter().map(|(k, v)| (k, v))
    }

    /// Iterate mutably over `(&K, &mut V)` pairs in insertion order.
    #[inline]
    pub fn iter_mut(&mut self) -> impl ExactSizeIterator<Item = (&K, &mut V)> {
        self.entries.iter_mut().map(|(k, v)| (&*k, v))
    }

    /// Iterate over keys in insertion order.
    #[inline]
    pub fn keys(&self) -> impl ExactSizeIterator<Item = &K> {
        self.entries.iter().map(|(k, _)| k)
    }

    /// Iterate over values in insertion order.
    #[inline]
    pub fn values(&self) -> impl ExactSizeIterator<Item = &V> {
        self.entries.iter().map(|(_, v)| v)
    }

    /// Return the underlying slice of `(K, V)` pairs in insertion order.
    #[inline]
    pub fn as_slice(&self) -> &[(K, V)] {
        &self.entries
    }

    /// Remove all entries from the map.
    pub fn clear(&mut self) {
        self.entries.clear();
        if let Some(idx) = &mut self.index {
            idx.clear();
        }
    }
}

impl<K: Eq + Hash, V> OrderedMap<K, V> {
    fn rebuild_index(&mut self) {
        let mut map: HashMap<u64, Vec<usize>> = HashMap::with_capacity(self.entries.len());
        for (i, (k, _)) in self.entries.iter().enumerate() {
            map.entry(hash_key(k)).or_default().push(i);
        }
        self.index = Some(map);
    }

    fn find_index<Q>(&self, key: &Q) -> Option<usize>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if let Some(idx_map) = &self.index {
            let h = hash_key(key);
            let bucket = idx_map.get(&h)?;
            bucket
                .iter()
                .copied()
                .find(|&i| self.entries[i].0.borrow() == key)
        } else {
            self.entries.iter().position(|(k, _)| k.borrow() == key)
        }
    }

    /// Insert a key-value pair. If the key already exists, its value is replaced
    /// in place (preserving its original insertion position) and the old value is
    /// returned.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        if let Some(pos) = self.find_index(&key) {
            return Some(std::mem::replace(&mut self.entries[pos].1, value));
        }
        let pos = self.entries.len();
        let h = if self.index.is_some() {
            Some(hash_key(&key))
        } else {
            None
        };
        self.entries.push((key, value));
        if let (Some(idx_map), Some(h)) = (&mut self.index, h) {
            idx_map.entry(h).or_default().push(pos);
        } else if self.entries.len() > INDEX_THRESHOLD {
            self.rebuild_index();
        }
        None
    }

    /// Look up a value by key.
    #[inline]
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.find_index(key).map(|i| &self.entries[i].1)
    }

    /// Look up a mutable reference to a value by key.
    #[inline]
    pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let pos = self.find_index(key)?;
        Some(&mut self.entries[pos].1)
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
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let pos = self.find_index(key)?;
        let (_, val) = self.entries.remove(pos);
        if self.index.is_some() {
            if self.entries.len() <= INDEX_THRESHOLD {
                self.index = None;
            } else {
                self.rebuild_index();
            }
        }
        Some(val)
    }
}

impl<K, V> IntoIterator for OrderedMap<K, V> {
    type Item = (K, V);
    type IntoIter = std::vec::IntoIter<(K, V)>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

impl<'a, K, V> IntoIterator for &'a OrderedMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = std::iter::Map<std::slice::Iter<'a, (K, V)>, fn(&'a (K, V)) -> (&'a K, &'a V)>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter().map(|(k, v)| (k, v))
    }
}

impl<K: Eq + Hash, V> FromIterator<(K, V)> for OrderedMap<K, V> {
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        let iter = iter.into_iter();
        let (lower, _) = iter.size_hint();
        let mut map = Self::with_capacity(lower);
        for (k, v) in iter {
            map.insert(k, v);
        }
        map
    }
}
