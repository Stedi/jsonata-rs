use std::cell::OnceCell;
use std::fmt;
use std::hash::BuildHasher;
use std::slice;

use bumpalo::boxed::Box;
use bumpalo::collections::String as BumpString;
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
    fn build(entries: &[(BumpString<'a>, &'a Value<'a>)], arena: &'a Bump) -> Self {
        let hasher = DefaultHashBuilder::default();
        let mut table = HashTable::with_capacity_in(entries.len(), arena);
        for (idx, (key, _)) in entries.iter().enumerate() {
            let hash = hasher.hash_one(key.as_str());
            table.insert_unique(hash, idx, |&existing| {
                entries
                    .get(existing)
                    .map_or(0, |(k, _)| hasher.hash_one(k.as_str()))
            });
        }
        Self { table, hasher }
    }
}

/// Arena-allocated, insertion-ordered map backing [`Value::Object`].
///
/// Entries are stored contiguously in insertion order. Small objects use linear
/// scan with zero hash table overhead; objects exceeding `INDEX_THRESHOLD`
/// entries lazily build a bump-allocated hash index for O(1) lookups.
pub struct ObjectMap<'a> {
    entries: BumpVec<'a, (BumpString<'a>, &'a Value<'a>)>,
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
    pub(crate) fn from_unique_entries(
        entries: BumpVec<'a, (BumpString<'a>, &'a Value<'a>)>,
    ) -> Self {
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
    /// `OnceCell` or allocating into `self.arena`.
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
                        .is_some_and(|(existing, _)| existing.as_str() == key)
                })
                .copied()?
        } else {
            self.entries
                .iter()
                .position(|(existing, _)| existing.as_str() == key)?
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
                .position(|(existing, _)| existing.as_str() == key);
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
                    .is_some_and(|(existing, _)| existing.as_str() == key)
            })
            .copied()
    }

    pub fn get(&self, key: &str) -> Option<&&'a Value<'a>> {
        let idx = self.find_index(key)?;
        self.entries.get(idx).map(|(_, v)| v)
    }

    pub fn insert(&mut self, key: BumpString<'a>, value: &'a Value<'a>) -> Option<&'a Value<'a>> {
        if self.entries.len() > INDEX_THRESHOLD {
            let arena = self.entries.bump();
            let _ = self
                .index
                .get_or_init(|| Box::new_in(ObjectIndex::build(&self.entries, arena), arena));
        }
        if let Some(index) = self.index.get_mut() {
            let hash = index.hasher.hash_one(key.as_str());
            if let Some(&existing_idx) = index.table.find(hash, |&i| {
                self.entries
                    .get(i)
                    .is_some_and(|(existing, _)| existing.as_str() == key.as_str())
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
                entries
                    .get(i)
                    .map_or(0, |(k, _)| hasher.hash_one(k.as_str()))
            });
            return None;
        }

        if let Some((_, slot)) = self
            .entries
            .iter_mut()
            .find(|(existing, _)| existing.as_str() == key.as_str())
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

    pub fn keys(&self) -> ObjectKeys<'_, 'a> {
        ObjectKeys(self.entries.iter())
    }

    pub fn values(&self) -> ObjectValues<'_, 'a> {
        ObjectValues(self.entries.iter())
    }
}

impl fmt::Debug for ObjectMap<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.entries.iter().map(|(k, v)| (k, v)))
            .finish()
    }
}

impl PartialEq for ObjectMap<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self
                .entries
                .iter()
                .all(|(k, v)| other.get(k.as_str()) == Some(v))
    }
}

impl Eq for ObjectMap<'_> {}

impl<'a> Extend<(BumpString<'a>, &'a Value<'a>)> for ObjectMap<'a> {
    fn extend<T: IntoIterator<Item = (BumpString<'a>, &'a Value<'a>)>>(&mut self, iter: T) {
        let iter = iter.into_iter();
        self.reserve(iter.size_hint().0);
        for (k, v) in iter {
            self.insert(k, v);
        }
    }
}

impl<'i, 'a> IntoIterator for &'i ObjectMap<'a> {
    type Item = (&'i BumpString<'a>, &'i &'a Value<'a>);
    type IntoIter = ObjectIter<'i, 'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[derive(Clone, Debug)]
pub struct ObjectIter<'i, 'a>(slice::Iter<'i, (BumpString<'a>, &'a Value<'a>)>);

impl<'i, 'a> Iterator for ObjectIter<'i, 'a> {
    type Item = (&'i BumpString<'a>, &'i &'a Value<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (k, v))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl DoubleEndedIterator for ObjectIter<'_, '_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0.next_back().map(|(k, v)| (k, v))
    }
}

impl ExactSizeIterator for ObjectIter<'_, '_> {
    fn len(&self) -> usize {
        self.0.len()
    }
}

#[derive(Clone, Debug)]
pub struct ObjectKeys<'i, 'a>(slice::Iter<'i, (BumpString<'a>, &'a Value<'a>)>);

impl<'i, 'a> Iterator for ObjectKeys<'i, 'a> {
    type Item = &'i BumpString<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, _)| k)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl DoubleEndedIterator for ObjectKeys<'_, '_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0.next_back().map(|(k, _)| k)
    }
}

impl ExactSizeIterator for ObjectKeys<'_, '_> {
    fn len(&self) -> usize {
        self.0.len()
    }
}

#[derive(Clone, Debug)]
pub struct ObjectValues<'i, 'a>(slice::Iter<'i, (BumpString<'a>, &'a Value<'a>)>);

impl<'i, 'a> Iterator for ObjectValues<'i, 'a> {
    type Item = &'i &'a Value<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(_, v)| v)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl DoubleEndedIterator for ObjectValues<'_, '_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0.next_back().map(|(_, v)| v)
    }
}

impl ExactSizeIterator for ObjectValues<'_, '_> {
    fn len(&self) -> usize {
        self.0.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_object_preserves_insertion_order_on_insert_update_and_remove() {
        let arena = Bump::new();
        let mut map = ObjectMap::new_in(&arena);
        map.insert(
            BumpString::from_str_in("b", &arena),
            Value::number(&arena, 1),
        );
        map.insert(
            BumpString::from_str_in("a", &arena),
            Value::number(&arena, 2),
        );
        map.insert(
            BumpString::from_str_in("c", &arena),
            Value::number(&arena, 3),
        );
        assert!(map.index.get().is_none());

        let prev = map.insert(
            BumpString::from_str_in("a", &arena),
            Value::number(&arena, 20),
        );
        assert_eq!(prev, Some(&*Value::number(&arena, 2)));
        let keys: Vec<&str> = map.keys().map(BumpString::as_str).collect();
        assert_eq!(keys, vec!["b", "a", "c"]);
        assert_eq!(map.get("a"), Some(&&*Value::number(&arena, 20)));

        let removed = map.remove("a");
        assert_eq!(removed, Some(&*Value::number(&arena, 20)));
        assert_eq!(map.remove("missing"), None);
        let keys: Vec<&str> = map.keys().map(BumpString::as_str).collect();
        assert_eq!(keys, vec!["b", "c"]);
    }

    #[test]
    fn large_object_transitions_to_index_and_preserves_order() {
        let arena = Bump::new();
        let total = INDEX_THRESHOLD + 8;
        let mut map = ObjectMap::with_capacity_in(total, &arena);
        for i in 0..INDEX_THRESHOLD {
            let k = format!("k{i:02}");
            map.insert(
                BumpString::from_str_in(&k, &arena),
                Value::number(&arena, i as f64),
            );
        }
        assert!(map.index.get().is_none());
        let k_edge = format!("k{INDEX_THRESHOLD:02}");
        map.insert(
            BumpString::from_str_in(&k_edge, &arena),
            Value::number(&arena, INDEX_THRESHOLD as f64),
        );
        assert!(map.index.get().is_none());
        for i in (INDEX_THRESHOLD + 1)..total {
            let k = format!("k{i:02}");
            map.insert(
                BumpString::from_str_in(&k, &arena),
                Value::number(&arena, i as f64),
            );
            assert!(map.index.get().is_some());
        }
        assert_eq!(map.len(), total);

        let prev = map.insert(
            BumpString::from_str_in("k05", &arena),
            Value::number(&arena, 500.0),
        );
        assert_eq!(prev, Some(&*Value::number(&arena, 5.0)));
        assert_eq!(map.get("k05"), Some(&&*Value::number(&arena, 500.0)));

        let last_k = format!("k{:02}", total - 1);
        let prev_last_k = format!("k{:02}", total - 2);
        assert_eq!(map.remove("k00"), Some(&*Value::number(&arena, 0.0)));
        assert_eq!(map.remove("k10"), Some(&*Value::number(&arena, 10.0)));
        assert_eq!(
            map.remove(&last_k),
            Some(&*Value::number(&arena, (total - 1) as f64))
        );
        assert!(map.index.get().is_none());
        assert_eq!(map.get("k00"), None);
        assert!(map.index.get().is_some());
        assert_eq!(map.get("k10"), None);
        assert_eq!(map.get(&last_k), None);
        assert_eq!(
            map.get(&prev_last_k),
            Some(&&*Value::number(&arena, (total - 2) as f64))
        );

        let expected: Vec<String> = (1..(total - 1))
            .filter(|&i| i != 10)
            .map(|i| format!("k{i:02}"))
            .collect();
        let actual: Vec<&str> = map.keys().map(BumpString::as_str).collect();
        assert_eq!(actual, expected);

        for i in 1..=5 {
            let k = format!("k{i:02}");
            assert!(map.remove(&k).is_some());
        }
        assert_eq!(map.len(), INDEX_THRESHOLD);
        assert!(map.get("k06").is_some());
        assert!(map.index.get().is_none());
    }

    #[test]
    fn reserve_extend_debug_and_iterators() {
        let arena = Bump::new();
        let mut map = ObjectMap::new_in(&arena);
        map.reserve(16);
        assert!(map.entries.capacity() >= 16);

        map.extend([
            (
                BumpString::from_str_in("b", &arena),
                &*Value::number(&arena, 1),
            ),
            (
                BumpString::from_str_in("a", &arena),
                &*Value::number(&arena, 2),
            ),
        ]);
        assert_eq!(map.len(), 2);
        assert!(!map.is_empty());

        let dbg = format!("{map:?}");
        assert!(dbg.contains("\"b\"") && dbg.contains("\"a\""));

        let mut iter = map.iter();
        assert_eq!(iter.size_hint(), (2, Some(2)));
        assert_eq!(iter.len(), 2);
        assert_eq!(
            iter.next_back().map(|(k, v)| (k.as_str(), *v)),
            Some(("a", &*Value::number(&arena, 2)))
        );
        assert_eq!(iter.len(), 1);

        let mut keys = map.keys();
        assert_eq!(keys.size_hint(), (2, Some(2)));
        assert_eq!(keys.len(), 2);
        assert_eq!(keys.next_back().map(BumpString::as_str), Some("a"));
        assert_eq!(keys.len(), 1);

        let mut values = map.values();
        assert_eq!(values.size_hint(), (2, Some(2)));
        assert_eq!(values.len(), 2);
        assert_eq!(
            values.next_back().copied(),
            Some(&*Value::number(&arena, 2))
        );
        assert_eq!(values.len(), 1);
    }

    #[test]
    fn equality_is_order_independent() {
        let arena = Bump::new();
        let mut left = ObjectMap::new_in(&arena);
        left.insert(
            BumpString::from_str_in("a", &arena),
            Value::number(&arena, 1),
        );
        left.insert(
            BumpString::from_str_in("b", &arena),
            Value::number(&arena, 2),
        );

        let mut right = ObjectMap::new_in(&arena);
        right.insert(
            BumpString::from_str_in("b", &arena),
            Value::number(&arena, 2),
        );
        right.insert(
            BumpString::from_str_in("a", &arena),
            Value::number(&arena, 1),
        );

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
                BumpString::from_str_in(&format!("k{i}"), &arena),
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
