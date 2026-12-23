//! The node ids the controller gives the devices it commissions.
//!
//! The engine leaves the choice of a device's node id to the product. The controller hands
//! them out in ascending order, starting at the smallest operational node id, never its own
//! and never the same id twice, not even after the device that had it was removed: a device
//! that was removed without being told still holds credentials for its old id, and a new
//! device under that id would be mistaken for it.
//!
//! The next id to hand out is kept in the storage under [`NODE_ID_KEY`] and written before an
//! id is used, so that a crash between allocation and commissioning loses an id, never reuses
//! one.

use alloc::sync::Arc;

use matter_rs_engine::{NodeId, Storage};

use crate::error::Error;

/// The storage key of the allocator's record: the next node id to hand out, as eight bytes
/// in big-endian order.
pub const NODE_ID_KEY: &str = "controller/node-ids/next";

/// Hands out node ids for commissioning.
pub struct NodeIdAllocator {
    storage: Arc<dyn Storage>,
    own: NodeId,
    /// The next id to hand out; one past the operational range when none is left.
    next: u64,
}

impl core::fmt::Debug for NodeIdAllocator {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NodeIdAllocator")
            .field("own", &self.own)
            .field("next", &self.next)
            .finish_non_exhaustive()
    }
}

impl NodeIdAllocator {
    /// Opens the allocator on `storage` for a controller whose own node id is `own`.
    ///
    /// Without a record the first id is the smallest operational node id.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidNodeId`] when `own` is no operational node id, [`Error::Storage`] when
    /// the record cannot be loaded, [`Error::CorruptRecord`] when it is not a record of this
    /// allocator. A corrupt record is left untouched: starting over could hand out an id a
    /// device already has.
    pub fn load(storage: Arc<dyn Storage>, own: NodeId) -> Result<Self, Error> {
        if !own.is_operational() {
            return Err(Error::InvalidNodeId(own));
        }
        let next = match storage.load(NODE_ID_KEY)? {
            None => NodeId::MIN_OPERATIONAL.raw(),
            Some(record) => {
                let bytes: [u8; 8] = record
                    .as_slice()
                    .try_into()
                    .map_err(|_| Error::CorruptRecord { key: NODE_ID_KEY })?;
                let next = u64::from_be_bytes(bytes);
                // One past the range is the record of an allocator that has no id left.
                if next < NodeId::MIN_OPERATIONAL.raw() || next > NodeId::MAX_OPERATIONAL.raw() + 1
                {
                    return Err(Error::CorruptRecord { key: NODE_ID_KEY });
                }
                next
            }
        };
        Ok(Self { storage, own, next })
    }

    /// Hands out a node id that was never handed out before and is not the controller's own.
    ///
    /// The id is recorded as used before it is returned.
    ///
    /// # Errors
    ///
    /// [`Error::NodeIdsExhausted`] when no operational node id is left, [`Error::Storage`]
    /// when the record cannot be written; no id is used up then.
    pub fn allocate(&mut self) -> Result<NodeId, Error> {
        let mut candidate = self.next;
        if candidate == self.own.raw() {
            candidate += 1;
        }
        if candidate > NodeId::MAX_OPERATIONAL.raw() {
            return Err(Error::NodeIdsExhausted);
        }
        self.persist(candidate + 1)?;
        Ok(NodeId::new(candidate))
    }

    /// Records that `node` is in use, so that it and every smaller id are never handed out:
    /// for a node the controller learns of from elsewhere, for example from a restored list
    /// of its devices.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidNodeId`] when `node` is no operational node id, [`Error::Storage`]
    /// when the record cannot be written.
    pub fn mark_used(&mut self, node: NodeId) -> Result<(), Error> {
        if !node.is_operational() {
            return Err(Error::InvalidNodeId(node));
        }
        if node.raw() >= self.next {
            self.persist(node.raw() + 1)?;
        }
        Ok(())
    }

    /// Writes `next` to the storage, then takes it over.
    fn persist(&mut self, next: u64) -> Result<(), Error> {
        self.storage.store(NODE_ID_KEY, &next.to_be_bytes())?;
        self.next = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::String;
    use alloc::sync::Arc;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicBool, Ordering};

    use matter_rs_engine::{MemoryStorage, NodeId, Storage, StorageError};
    use proptest::prelude::*;

    use super::{NODE_ID_KEY, NodeIdAllocator};
    use crate::error::Error;

    const OWN: NodeId = NodeId::new(0x0001_B669);

    fn storage() -> Arc<MemoryStorage> {
        Arc::new(MemoryStorage::new())
    }

    fn allocator(storage: &Arc<MemoryStorage>, own: NodeId) -> NodeIdAllocator {
        NodeIdAllocator::load(Arc::clone(storage) as Arc<dyn Storage>, own)
            .expect("the allocator opens")
    }

    fn record(storage: &MemoryStorage) -> Option<u64> {
        storage
            .load(NODE_ID_KEY)
            .unwrap()
            .map(|bytes| u64::from_be_bytes(bytes.try_into().expect("eight bytes")))
    }

    /// A storage whose writes can be made to fail.
    struct Failing {
        inner: MemoryStorage,
        fail: AtomicBool,
    }

    impl Storage for Failing {
        fn load(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
            self.inner.load(key)
        }

        fn store(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(StorageError::Backend {
                    message: String::from("disk full"),
                });
            }
            self.inner.store(key, value)
        }

        fn remove(&self, key: &str) -> Result<(), StorageError> {
            self.inner.remove(key)
        }
    }

    #[test]
    fn ids_ascend_from_the_smallest_operational_id() {
        let storage = storage();
        let mut allocator = allocator(&storage, OWN);
        assert_eq!(record(&storage), None, "opening writes nothing");
        assert_eq!(allocator.allocate(), Ok(NodeId::new(1)));
        assert_eq!(allocator.allocate(), Ok(NodeId::new(2)));
        assert_eq!(allocator.allocate(), Ok(NodeId::new(3)));
    }

    #[test]
    fn the_controllers_own_id_is_skipped() {
        let storage = storage();
        let mut allocator = allocator(&storage, NodeId::new(2));
        let ids: Vec<u64> = (0..3)
            .map(|_| allocator.allocate().unwrap().raw())
            .collect();
        assert_eq!(ids, [1, 3, 4]);

        let mut first = self::allocator(&self::storage(), NodeId::new(1));
        assert_eq!(first.allocate(), Ok(NodeId::new(2)));
    }

    #[test]
    fn an_id_is_recorded_before_it_is_returned_and_survives_a_restart() {
        let storage = storage();
        let mut allocator = allocator(&storage, OWN);
        assert_eq!(allocator.allocate(), Ok(NodeId::new(1)));
        assert_eq!(record(&storage), Some(2));
        assert_eq!(allocator.allocate(), Ok(NodeId::new(2)));
        assert_eq!(record(&storage), Some(3));
        drop(allocator);

        let mut reopened = self::allocator(&storage, OWN);
        assert_eq!(reopened.allocate(), Ok(NodeId::new(3)));
    }

    #[test]
    fn a_failed_write_uses_up_no_id() {
        let storage = Arc::new(Failing {
            inner: MemoryStorage::new(),
            fail: AtomicBool::new(false),
        });
        let mut allocator =
            NodeIdAllocator::load(Arc::clone(&storage) as Arc<dyn Storage>, OWN).unwrap();
        assert_eq!(allocator.allocate(), Ok(NodeId::new(1)));

        storage.fail.store(true, Ordering::SeqCst);
        assert!(matches!(allocator.allocate(), Err(Error::Storage(_))));
        assert!(matches!(
            allocator.mark_used(NodeId::new(50)),
            Err(Error::Storage(_))
        ));
        storage.fail.store(false, Ordering::SeqCst);
        assert_eq!(
            allocator.allocate(),
            Ok(NodeId::new(2)),
            "the id of the failed call was not handed out and is not lost"
        );
    }

    #[test]
    fn the_last_operational_id_is_handed_out_and_then_none() {
        let storage = storage();
        storage
            .store(NODE_ID_KEY, &NodeId::MAX_OPERATIONAL.raw().to_be_bytes())
            .unwrap();
        let mut allocator = allocator(&storage, OWN);
        assert_eq!(allocator.allocate(), Ok(NodeId::MAX_OPERATIONAL));
        assert_eq!(allocator.allocate(), Err(Error::NodeIdsExhausted));
        assert_eq!(allocator.allocate(), Err(Error::NodeIdsExhausted));
        drop(allocator);
        // The record of an exhausted allocator is valid and stays exhausted.
        let mut reopened = self::allocator(&storage, OWN);
        assert_eq!(reopened.allocate(), Err(Error::NodeIdsExhausted));

        // When the last id is the controller's own, none is left before it.
        let storage = self::storage();
        storage
            .store(NODE_ID_KEY, &NodeId::MAX_OPERATIONAL.raw().to_be_bytes())
            .unwrap();
        let mut last = self::allocator(&storage, NodeId::MAX_OPERATIONAL);
        assert_eq!(last.allocate(), Err(Error::NodeIdsExhausted));
    }

    #[test]
    fn a_node_id_outside_the_operational_range_is_refused() {
        for own in [NodeId::new(0), NodeId::new(0xFFFF_FFF0_0000_0000)] {
            let refused = NodeIdAllocator::load(storage() as Arc<dyn Storage>, own);
            assert!(matches!(refused, Err(Error::InvalidNodeId(id)) if id == own));
        }
        let mut allocator = allocator(&storage(), OWN);
        assert_eq!(
            allocator.mark_used(NodeId::new(0)),
            Err(Error::InvalidNodeId(NodeId::new(0)))
        );
    }

    #[test]
    fn a_corrupt_record_is_refused_and_left_alone() {
        let records: [&[u8]; 5] = [
            b"",
            b"\x00\x00\x00\x02",
            b"\x00\x00\x00\x00\x00\x00\x00\x02\x00",
            // 0: before the first operational id.
            &[0; 8],
            // Beyond one past the last operational id.
            &[0xFF; 8],
        ];
        for bytes in records {
            let storage = storage();
            storage.store(NODE_ID_KEY, bytes).unwrap();
            let refused = NodeIdAllocator::load(Arc::clone(&storage) as Arc<dyn Storage>, OWN);
            assert!(
                matches!(refused, Err(Error::CorruptRecord { key }) if key == NODE_ID_KEY),
                "{bytes:?}"
            );
            assert_eq!(
                storage.load(NODE_ID_KEY).unwrap().as_deref(),
                Some(bytes),
                "the record is left for the operator"
            );
        }
    }

    #[test]
    fn a_node_marked_as_used_moves_the_counter_past_it() {
        let storage = storage();
        let mut allocator = allocator(&storage, OWN);
        allocator.mark_used(NodeId::new(40)).unwrap();
        assert_eq!(record(&storage), Some(41));
        assert_eq!(allocator.allocate(), Ok(NodeId::new(41)));
        // An id below the counter changes nothing.
        allocator.mark_used(NodeId::new(7)).unwrap();
        assert_eq!(allocator.allocate(), Ok(NodeId::new(42)));
        allocator.mark_used(NodeId::MAX_OPERATIONAL).unwrap();
        assert_eq!(allocator.allocate(), Err(Error::NodeIdsExhausted));
    }

    #[test]
    fn debug_output_names_the_counter() {
        let allocator = allocator(&storage(), OWN);
        let output = alloc::format!("{allocator:?}");
        assert!(output.contains("next: 1"), "{output}");
    }

    proptest! {
        /// Whatever record the storage holds, opening the allocator answers and never panics,
        /// and an allocator that opens hands out operational ids only.
        #[test]
        fn any_record_is_handled(bytes in proptest::collection::vec(any::<u8>(), 0..12)) {
            let storage = storage();
            storage.store(NODE_ID_KEY, &bytes).unwrap();
            if let Ok(mut allocator) =
                NodeIdAllocator::load(Arc::clone(&storage) as Arc<dyn Storage>, OWN)
                && let Ok(node) = allocator.allocate()
            {
                prop_assert!(node.is_operational());
            }
        }

        /// Across restarts and marked nodes no id is handed out twice, none is the
        /// controller's own, none was marked as used, and all are operational.
        #[test]
        fn ids_are_unique_across_restarts(
            own in 1_u64..40,
            steps in proptest::collection::vec((0_u8..3, 1_u64..60), 1..60),
        ) {
            let own = NodeId::new(own);
            let storage = storage();
            let mut allocator = allocator(&storage, own);
            let mut handed_out = Vec::new();
            let mut marked = Vec::new();
            for (action, value) in steps {
                match action {
                    0 => {
                        let node = allocator.allocate().unwrap();
                        prop_assert!(node.is_operational());
                        prop_assert_ne!(node, own);
                        prop_assert!(!handed_out.contains(&node), "{} twice", node);
                        prop_assert!(!marked.contains(&node), "{} was in use", node);
                        handed_out.push(node);
                    }
                    1 => {
                        allocator.mark_used(NodeId::new(value)).unwrap();
                        marked.push(NodeId::new(value));
                    }
                    _ => allocator = self::allocator(&storage, own),
                }
            }
        }
    }
}
