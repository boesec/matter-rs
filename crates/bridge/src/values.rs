//! The attribute values of one endpoint.
//!
//! An endpoint has a handful of attributes that are known when it is planned and never change
//! in number, only in value. A vector sorted by path holds them in one allocation of exactly
//! their size and finds one by binary search; a tree map would spend a node of several hundred
//! bytes on the same few entries.

use alloc::vec::Vec;

use matter_rs_engine::{AttributeId, ClusterId, Value};

/// The path of an attribute on an endpoint.
pub(crate) type Path = (ClusterId, AttributeId);

/// The values of an endpoint's attributes, sorted by cluster and attribute.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Values {
    entries: Vec<(Path, Value)>,
}

impl Values {
    /// No values, with room for exactly `capacity` of them.
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
        }
    }

    fn position(&self, path: &Path) -> Result<usize, usize> {
        self.entries.binary_search_by(|(known, _)| known.cmp(path))
    }

    /// The value of an attribute.
    pub(crate) fn get(&self, path: &Path) -> Option<&Value> {
        self.position(path).ok().map(|index| &self.entries[index].1)
    }

    /// Sets the value of an attribute and returns the one it replaces.
    pub(crate) fn insert(&mut self, path: Path, value: Value) -> Option<Value> {
        match self.position(&path) {
            Ok(index) => Some(core::mem::replace(&mut self.entries[index].1, value)),
            Err(index) => {
                self.entries.insert(index, (path, value));
                None
            }
        }
    }

    /// The values in the order of their paths.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&Path, &Value)> {
        self.entries.iter().map(|(path, value)| (path, value))
    }

    /// How many attributes have a value.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// How many values fit without another allocation.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.entries.capacity()
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;

    use matter_rs_engine::{AttributeId, ClusterId, Value};
    use proptest::prelude::*;

    use super::{Path, Values};

    fn path(cluster: u32, attribute: u32) -> Path {
        (ClusterId::new(cluster), AttributeId::new(attribute))
    }

    #[test]
    fn values_are_found_whatever_the_order_they_came_in() {
        let mut values = Values::with_capacity(4);
        assert_eq!(values.insert(path(8, 0), Value::U8(1)), None);
        assert_eq!(values.insert(path(6, 0x4003), Value::Null), None);
        assert_eq!(values.insert(path(6, 0), Value::Bool(true)), None);
        assert_eq!(values.insert(path(3, 1), Value::U8(2)), None);
        assert_eq!(values.len(), 4);
        assert_eq!(values.capacity(), 4);
        assert_eq!(values.get(&path(6, 0)), Some(&Value::Bool(true)));
        assert_eq!(values.get(&path(6, 0x4003)), Some(&Value::Null));
        assert_eq!(values.get(&path(8, 0)), Some(&Value::U8(1)));
        assert_eq!(values.get(&path(6, 1)), None);
        assert_eq!(values.get(&path(9, 0)), None);
        let order: Vec<Path> = values.iter().map(|(path, _)| *path).collect();
        assert_eq!(
            order,
            vec![path(3, 1), path(6, 0), path(6, 0x4003), path(8, 0)]
        );
    }

    #[test]
    fn a_new_value_replaces_the_old_one_in_place() {
        let mut values = Values::with_capacity(2);
        values.insert(path(6, 0), Value::Bool(false));
        values.insert(path(8, 0), Value::U8(1));
        assert_eq!(
            values.insert(path(6, 0), Value::Bool(true)),
            Some(Value::Bool(false))
        );
        assert_eq!(values.len(), 2);
        assert_eq!(values.capacity(), 2);
        assert_eq!(values.get(&path(6, 0)), Some(&Value::Bool(true)));
    }

    proptest! {
        /// The vector answers like the tree map it replaces, and lists in the same order.
        #[test]
        fn behaves_like_a_map(
            writes in prop::collection::vec((0_u32..6, 0_u32..6, any::<u8>()), 0..60),
        ) {
            let mut values = Values::default();
            let mut model = alloc::collections::BTreeMap::new();
            for (cluster, attribute, value) in writes {
                let path = path(cluster, attribute);
                prop_assert_eq!(
                    values.insert(path, Value::U8(value)),
                    model.insert(path, Value::U8(value))
                );
            }
            prop_assert_eq!(values.len(), model.len());
            for cluster in 0..6 {
                for attribute in 0..6 {
                    let path = path(cluster, attribute);
                    prop_assert_eq!(values.get(&path), model.get(&path));
                }
            }
            let listed: Vec<(Path, Value)> =
                values.iter().map(|(path, value)| (*path, value.clone())).collect();
            let expected: Vec<(Path, Value)> = model.into_iter().collect();
            prop_assert_eq!(listed, expected);
        }
    }
}
