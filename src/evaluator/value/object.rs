use std::cell::OnceCell;
use std::fmt;
use std::hash::BuildHasher;
use std::slice;

use bumpalo::boxed::Box;
use bumpalo::collections::Vec as BumpVec;
use bumpalo::Bump;
use hashbrown::{DefaultHashBuilder, HashTable};

use super::Value;

/// Entries up to this length use linear scan over the contiguous slice to avoid
/// allocating or hashing a separate lookup table for typical JSON objects.
const INDEX_THRESHOLD: usize = 32;

struct ObjectIndex<'a> {
    table: HashTable<usize, &'a Bump>,
    hasher: DefaultHashBuilder,
}

// `ObjectMap::get_readonly` shares `&ObjectIndex` across worker threads.
const _: fn() = || {
    fn assert_sync<T: Sync>() {}
    assert_sync::<DefaultHashBuilder>();
};

impl<'a> ObjectIndex<'a> {
    fn build(entries: &[(&'a str, &'a Value<'a>)], arena: &'a Bump) -> Self {
        let hasher = DefaultHashBuilder::default();
        let mut table = HashTable::with_capacity_in(entries.len(), arena);
        for (idx, &(key, _)) in entries.iter().enumerate() {
            let hash = hasher.hash_one(key);
            table.insert_unique(hash, idx, |&existing| {
                entries
                    .get(existing)
                    .map_or(0, |&(k, _)| hasher.hash_one(k))
            });
        }
        Self { table, hasher }
    }
}

/// Arena-allocated, insertion-ordered map backing [`Value::Object`].
///
/// Entries are stored contiguously in insertion order as arena-allocated `(&str, &Value)`
/// pairs (24 bytes per entry). Small objects use linear scan with zero hash table overhead;
/// objects exceeding `INDEX_THRESHOLD` entries lazily build a bump-allocated hash index for
/// O(1) lookups.
pub(crate) struct ObjectMap<'a> {
    entries: BumpVec<'a, (&'a str, &'a Value<'a>)>,
    index: OnceCell<Box<'a, ObjectIndex<'a>>>,
}

impl<'a> ObjectMap<'a> {
    pub fn new_in(arena: &'a Bump) -> Self {
        Self {
            entries: BumpVec::new_in(arena),
            index: OnceCell::new(),
        }
    }

    pub fn with_capacity_in(capacity: usize, arena: &'a Bump) -> Self {
        Self {
            entries: BumpVec::with_capacity_in(capacity, arena),
            index: OnceCell::new(),
        }
    }

    /// Constructs an [`ObjectMap`] from pre-validated unique entries without
    /// eagerly building a hash index; the index is built lazily on first lookup
    /// if `entries.len() > INDEX_THRESHOLD`.
    pub(crate) fn from_unique_entries(entries: BumpVec<'a, (&'a str, &'a Value<'a>)>) -> Self {
        Self {
            entries,
            index: OnceCell::new(),
        }
    }

    #[inline]
    pub(crate) fn has_index(&self) -> bool {
        self.index.get().is_some()
    }

    /// Read-only lookup safe to invoke concurrently across threads without mutating
    /// `OnceCell` or allocating into the arena.
    #[cfg(not(target_arch = "wasm32"))]
    #[inline]
    pub(crate) fn get_readonly(&self, key: &str) -> Option<&&'a Value<'a>> {
        let idx = if let Some(index) = self.index.get() {
            let hash = index.hasher.hash_one(key);
            index
                .table
                .find(hash, |&i| {
                    self.entries
                        .get(i)
                        .is_some_and(|&(existing, _)| existing == key)
                })
                .copied()?
        } else {
            self.entries
                .iter()
                .position(|&(existing, _)| existing == key)?
        };
        self.entries.get(idx).map(|(_, v)| v)
    }

    pub fn allocator(&self) -> &'a Bump {
        self.entries.bump()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn reserve(&mut self, additional: usize) {
        self.entries.reserve(additional);
    }

    fn find_index(&self, key: &str) -> Option<usize> {
        if self.entries.len() <= INDEX_THRESHOLD {
            return self
                .entries
                .iter()
                .position(|&(existing, _)| existing == key);
        }
        let arena = self.entries.bump();
        let index = self
            .index
            .get_or_init(|| Box::new_in(ObjectIndex::build(&self.entries, arena), arena));
        let hash = index.hasher.hash_one(key);
        index
            .table
            .find(hash, |&i| {
                self.entries
                    .get(i)
                    .is_some_and(|&(existing, _)| existing == key)
            })
            .copied()
    }

    pub fn get(&self, key: &str) -> Option<&&'a Value<'a>> {
        let idx = self.find_index(key)?;
        self.entries.get(idx).map(|(_, v)| v)
    }

    pub fn insert(&mut self, key: &'a str, value: &'a Value<'a>) -> Option<&'a Value<'a>> {
        if self.entries.len() > INDEX_THRESHOLD {
            let arena = self.entries.bump();
            let _ = self
                .index
                .get_or_init(|| Box::new_in(ObjectIndex::build(&self.entries, arena), arena));
        }
        if let Some(index) = self.index.get_mut() {
            let hash = index.hasher.hash_one(key);
            if let Some(&existing_idx) = index.table.find(hash, |&i| {
                self.entries
                    .get(i)
                    .is_some_and(|&(existing, _)| existing == key)
            }) {
                if let Some((_, slot)) = self.entries.get_mut(existing_idx) {
                    return Some(std::mem::replace(slot, value));
                }
            }
            let new_idx = self.entries.len();
            self.entries.push((key, value));
            let ObjectIndex { table, hasher } = &mut **index;
            let entries = &self.entries;
            table.insert_unique(hash, new_idx, |&i| {
                entries.get(i).map_or(0, |&(k, _)| hasher.hash_one(k))
            });
            return None;
        }

        if let Some((_, slot)) = self
            .entries
            .iter_mut()
            .find(|&&mut (existing, _)| existing == key)
        {
            return Some(std::mem::replace(slot, value));
        }

        self.entries.push((key, value));
        None
    }

    pub fn remove(&mut self, key: &str) -> Option<&'a Value<'a>> {
        let pos = self.find_index(key)?;
        let (_, removed) = self.entries.remove(pos);
        // Drop any cached index so it is rebuilt lazily only if a future lookup needs it.
        let _ = self.index.take();
        Some(removed)
    }

    pub fn iter(&self) -> ObjectIter<'_, 'a> {
        ObjectIter(self.entries.iter())
    }

    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &'a str> + ExactSizeIterator + '_ {
        self.entries.iter().map(|&(k, _)| k)
    }
}

impl fmt::Debug for ObjectMap<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.entries.iter().map(|&(k, v)| (k, v)))
            .finish()
    }
}

impl<'a, 'b> PartialEq<ObjectMap<'b>> for ObjectMap<'a> {
    fn eq(&self, other: &ObjectMap<'b>) -> bool {
        self.len() == other.len()
            && self
                .entries
                .iter()
                .all(|&(k, v)| other.get(k).is_some_and(|ov| *v == **ov))
    }
}

impl Eq for ObjectMap<'_> {}

impl<'a> Extend<(&'a str, &'a Value<'a>)> for ObjectMap<'a> {
    fn extend<T: IntoIterator<Item = (&'a str, &'a Value<'a>)>>(&mut self, iter: T) {
        let iter = iter.into_iter();
        self.reserve(iter.size_hint().0);
        for (k, v) in iter {
            self.insert(k, v);
        }
    }
}

impl<'i, 'a> IntoIterator for &'i ObjectMap<'a> {
    type Item = (&'a str, &'i &'a Value<'a>);
    type IntoIter = ObjectIter<'i, 'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ObjectIter<'i, 'a>(slice::Iter<'i, (&'a str, &'a Value<'a>)>);

impl<'i, 'a> Iterator for ObjectIter<'i, 'a> {
    type Item = (&'a str, &'i &'a Value<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (*k, v))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl DoubleEndedIterator for ObjectIter<'_, '_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0.next_back().map(|(k, v)| (*k, v))
    }
}

impl ExactSizeIterator for ObjectIter<'_, '_> {
    fn len(&self) -> usize {
        self.0.len()
    }
}

#[cfg(test)]
mod tests {
    use bumpalo::Bump;

    use super::*;

    #[test]
    fn small_object_preserves_insertion_order_and_updates_in_place() {
        let arena = Bump::new();
        let mut map = ObjectMap::new_in(&arena);
        assert!(std::ptr::eq(map.allocator(), &arena));
        map.insert(arena.alloc_str("b"), Value::number(&arena, 1));
        map.insert(arena.alloc_str("a"), Value::number(&arena, 2));
        map.insert(arena.alloc_str("c"), Value::number(&arena, 3));

        assert_eq!(map.len(), 3);
        assert_eq!(map.get("a").map(|v| v.as_f64()), Some(2.0));
        assert!(map.get("missing").is_none());

        // Re-inserting an existing key updates in place without changing order.
        let prev = map.insert(arena.alloc_str("a"), Value::number(&arena, 20));
        assert_eq!(prev.map(Value::as_f64), Some(2.0));
        assert_eq!(map.len(), 3);
        let keys: Vec<&str> = map.keys().collect();
        assert_eq!(keys, vec!["b", "a", "c"]);
        assert_eq!(map.get("a").map(|v| v.as_f64()), Some(20.0));

        // Removing a key shifts subsequent entries while preserving order.
        let removed = map.remove("a");
        assert_eq!(removed.map(Value::as_f64), Some(20.0));
        let keys: Vec<&str> = map.keys().collect();
        assert_eq!(keys, vec!["b", "c"]);
        assert!(map.remove("a").is_none());
    }

    #[test]
    fn large_object_builds_lazy_hash_index_and_handles_updates_and_removals() {
        let arena = Bump::new();
        let total = INDEX_THRESHOLD + 24;
        let mut map = ObjectMap::with_capacity_in(total, &arena);
        for i in 0..total {
            map.insert(
                arena.alloc_str(&format!("key_{i:03}")),
                Value::number(&arena, i as f64),
            );
            if i <= INDEX_THRESHOLD {
                assert!(
                    !map.has_index(),
                    "index must not be built eagerly at len <= INDEX_THRESHOLD + 1 (i={i})"
                );
            } else {
                assert!(
                    map.has_index(),
                    "index must be built once len exceeds INDEX_THRESHOLD (i={i})"
                );
            }
        }

        // First lookup above threshold builds the index lazily.
        assert_eq!(map.get("key_000").map(|v| v.as_f64()), Some(0.0));
        assert_eq!(
            map.get(&format!("key_{:03}", total - 1))
                .map(|v| v.as_f64()),
            Some((total - 1) as f64)
        );
        assert!(map.get("nonexistent").is_none());

        // Inserting a new key after index is built updates the index too.
        map.insert(arena.alloc_str("extra"), Value::number(&arena, 999.0));
        assert_eq!(map.get("extra").map(|v| v.as_f64()), Some(999.0));

        // Overwriting an existing key after index is built updates in place.
        let prev = map.insert(arena.alloc_str("key_005"), Value::number(&arena, 505.0));
        assert_eq!(prev.map(Value::as_f64), Some(5.0));
        assert_eq!(map.get("key_005").map(|v| v.as_f64()), Some(505.0));

        // Removing invalidates the index and subsequent lookups still succeed.
        let removed = map.remove("key_010");
        assert_eq!(removed.map(Value::as_f64), Some(10.0));
        assert!(map.get("key_010").is_none());
        assert_eq!(map.get("key_011").map(|v| v.as_f64()), Some(11.0));
        assert_eq!(map.get("extra").map(|v| v.as_f64()), Some(999.0));

        // Insertion order is strictly preserved across index builds, updates, and removals.
        let mut expected: Vec<String> = (0..total)
            .filter(|&i| i != 10)
            .map(|i| format!("key_{i:03}"))
            .collect();
        expected.push("extra".to_string());
        let actual: Vec<&str> = map.keys().collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn iterators_support_double_ended_and_exact_size_and_debug() {
        let arena = Bump::new();
        let mut map = ObjectMap::new_in(&arena);
        map.extend([
            (
                arena.alloc_str("a") as &str,
                Value::number(&arena, 1) as &Value<'_>,
            ),
            (arena.alloc_str("b"), Value::number(&arena, 2)),
            (arena.alloc_str("a"), Value::number(&arena, 10)),
        ]);

        assert_eq!(map.len(), 2);
        assert!(format!("{map:?}").contains("\"a\": 10"));

        let mut iter = (&map).into_iter();
        assert_eq!(iter.size_hint(), (2, Some(2)));
        assert_eq!(iter.len(), 2);
        assert_eq!(
            iter.next_back().map(|(k, v)| (k, *v)),
            Some(("b", &*Value::number(&arena, 2)))
        );
        assert_eq!(iter.len(), 1);
        assert_eq!(
            iter.next().map(|(k, v)| (k, *v)),
            Some(("a", &*Value::number(&arena, 10)))
        );
        assert_eq!(iter.len(), 0);

        let mut keys = map.keys();
        assert_eq!(keys.size_hint(), (2, Some(2)));
        assert_eq!(keys.len(), 2);
        assert_eq!(keys.next_back(), Some("b"));
        assert_eq!(keys.len(), 1);
    }

    #[test]
    fn equality_is_order_independent() {
        let arena = Bump::new();
        let mut left = ObjectMap::new_in(&arena);
        left.insert(arena.alloc_str("a"), Value::number(&arena, 1));
        left.insert(arena.alloc_str("b"), Value::number(&arena, 2));

        let mut right = ObjectMap::new_in(&arena);
        right.insert(arena.alloc_str("b"), Value::number(&arena, 2));
        right.insert(arena.alloc_str("a"), Value::number(&arena, 1));

        assert_eq!(left, right);
    }

    #[test]
    fn has_index_tracks_lazy_index_and_allocator_roundtrips() {
        let arena = Bump::new();
        let mut map = ObjectMap::new_in(&arena);
        assert!(std::ptr::eq(map.allocator(), &arena));
        assert!(!map.has_index());
        for i in 0..=INDEX_THRESHOLD {
            map.insert(
                arena.alloc_str(&format!("k{i}")),
                Value::number(&arena, i as f64),
            );
        }
        assert!(!map.has_index());
        assert_eq!(map.get("k0").map(|v| v.as_f64()), Some(0.0));
        assert!(map.has_index());
        let _ = map.remove("k0");
        assert!(!map.has_index());
    }
}
