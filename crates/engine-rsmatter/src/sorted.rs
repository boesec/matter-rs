//! A small map kept as a sorted vector.
//!
//! An endpoint has a handful of attributes and clusters that are known when it is added and
//! never change in number. A vector sorted by key holds them in one allocation of exactly their
//! size and finds one by binary search; a tree map spends a node of several hundred bytes on
//! the same few entries, once per endpoint.

/// A map from `K` to `V` as a vector sorted by key.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SortedMap<K, V> {
    entries: Vec<(K, V)>,
}

impl<K: Ord, V> SortedMap<K, V> {
    /// A map of `entries`, which name every key once. The vector is kept as it is and sorted in
    /// place, so the map takes exactly the room the entries had.
    pub(crate) fn from_unique(mut entries: Vec<(K, V)>) -> Self {
        entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        debug_assert!(entries.windows(2).all(|pair| pair[0].0 < pair[1].0));
        Self { entries }
    }

    fn position(&self, key: &K) -> Result<usize, usize> {
        self.entries.binary_search_by(|(known, _)| known.cmp(key))
    }

    /// The value of `key`.
    pub(crate) fn get(&self, key: &K) -> Option<&V> {
        self.position(key).ok().map(|index| &self.entries[index].1)
    }

    /// Sets the value of `key` and returns the one it replaces.
    pub(crate) fn insert(&mut self, key: K, value: V) -> Option<V> {
        match self.position(&key) {
            Ok(index) => Some(core::mem::replace(&mut self.entries[index].1, value)),
            Err(index) => {
                self.entries.insert(index, (key, value));
                None
            }
        }
    }

    /// The entries in the order of their keys.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.entries.iter().map(|(key, value)| (key, value))
    }

    /// How many entries the map has.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// How many entries fit without another allocation.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.entries.capacity()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::SortedMap;

    #[test]
    fn entries_are_found_whatever_the_order_they_came_in() {
        let map = SortedMap::from_unique(vec![(8, "level"), (3, "identify"), (6, "on-off")]);
        assert_eq!(map.len(), 3);
        assert_eq!(map.capacity(), 3);
        assert_eq!(map.get(&6), Some(&"on-off"));
        assert_eq!(map.get(&3), Some(&"identify"));
        assert_eq!(map.get(&8), Some(&"level"));
        assert_eq!(map.get(&7), None);
        let keys: Vec<i32> = map.iter().map(|(key, _)| *key).collect();
        assert_eq!(keys, vec![3, 6, 8]);
    }

    #[test]
    fn a_new_value_replaces_the_old_one_in_place() {
        let mut map = SortedMap::from_unique(vec![(8, 1), (6, 0)]);
        assert_eq!(map.insert(6, 5), Some(0));
        assert_eq!(map.len(), 2);
        assert_eq!(map.capacity(), 2);
        assert_eq!(map.get(&6), Some(&5));
        // A key the map did not have finds its place.
        assert_eq!(map.insert(7, 9), None);
        let entries: Vec<(i32, i32)> = map.iter().map(|(key, value)| (*key, *value)).collect();
        assert_eq!(entries, vec![(6, 5), (7, 9), (8, 1)]);
    }

    /// The vector answers like the tree map it replaces, and lists in the same order.
    #[test]
    fn behaves_like_a_tree_map() {
        // A fixed pseudo-random sequence of writes over a small key space.
        let mut state: u32 = 0x2545_F491;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let mut map = SortedMap::from_unique(Vec::new());
        let mut model = BTreeMap::new();
        for _ in 0..500 {
            let (key, value) = (next() % 40, next());
            assert_eq!(map.insert(key, value), model.insert(key, value));
        }
        for key in 0..40 {
            assert_eq!(map.get(&key), model.get(&key));
        }
        let listed: Vec<(u32, u32)> = map.iter().map(|(key, value)| (*key, *value)).collect();
        let expected: Vec<(u32, u32)> = model.into_iter().collect();
        assert_eq!(listed, expected);
    }
}
