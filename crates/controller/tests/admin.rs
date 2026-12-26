//! The other administrators of a device: listed from the device, and removed only when the
//! requester confirmed the very entry the device has now.

use matter_rs_controller::admin::{admins, remove_admin};
use matter_rs_controller::{AdminConfirmation, Error};
use matter_rs_engine::testing::{FakeDevice, block_on};
use matter_rs_engine::{
    ControllerRunning, Error as EngineError, FabricIndex, NodeFabric, NodeId, VendorId,
};

mod common;

use common::{World, bridge};

const GOOGLE: VendorId = VendorId::new(0x6006);
const AMAZON: VendorId = VendorId::new(0x1217);

/// A device of ours that two other administrators joined as well.
struct Bench {
    world: World,
    controller: Box<dyn ControllerRunning>,
    node: NodeId,
    device: FakeDevice,
    google: FabricIndex,
    amazon: FabricIndex,
}

impl Bench {
    fn new() -> Self {
        let world = World::new();
        let controller = world.start();
        let (node, device) = {
            let mut registry = world.registry(&*controller);
            world.commission(&*controller, &mut registry, bridge(0x0A1, &[1]))
        };
        let google = device.add_fabric(GOOGLE, 0x1111, NodeId::new(0x51), "Google Home");
        let amazon = device.add_fabric(AMAZON, 0x2222, NodeId::new(0x52), "Alexa");
        Self {
            world,
            controller,
            node,
            device,
            google,
            amazon,
        }
    }

    fn admins(&self) -> Vec<NodeFabric> {
        block_on(admins(&*self.controller, self.node)).expect("the device lists its fabrics")
    }

    fn remove(&self, confirmation: AdminConfirmation) -> Result<NodeFabric, Error> {
        block_on(remove_admin(&*self.controller, self.node, confirmation))
    }

    fn confirmed(index: FabricIndex, vendor: VendorId, fabric_id: u64) -> AdminConfirmation {
        AdminConfirmation {
            fabric_index: index,
            vendor_id: Some(vendor),
            fabric_id: Some(fabric_id),
        }
    }
}

#[test]
fn administrators_are_listed_with_ours_marked() {
    let bench = Bench::new();
    let listed = bench.admins();
    assert_eq!(listed.len(), 3);
    let ours: Vec<&NodeFabric> = listed.iter().filter(|entry| entry.ours).collect();
    assert_eq!(ours.len(), 1, "exactly one entry is the controller's");
    assert_eq!(ours[0].fabric_id, Some(1));
    assert_eq!(ours[0].vendor_id, Some(VendorId::new(0xFFF1)));
    let google = listed
        .iter()
        .find(|entry| entry.index == bench.google)
        .expect("the entry of the second administrator");
    assert_eq!(google.vendor_id, Some(GOOGLE));
    assert_eq!(google.fabric_id, Some(0x1111));
    assert_eq!(google.label.as_deref(), Some("Google Home"));
    assert!(!google.ours);
    // The list is the device's, read now: an administrator that joins is in the next one.
    let late = bench
        .device
        .add_fabric(VendorId::new(0xFFF3), 0x3333, NodeId::new(0x53), "late");
    assert!(bench.admins().iter().any(|entry| entry.index == late));
    drop(bench.world);
}

#[test]
fn confirmed_administrator_is_removed_and_the_others_stay() {
    let bench = Bench::new();
    let removed = bench
        .remove(Bench::confirmed(bench.google, GOOGLE, 0x1111))
        .expect("the confirmed administrator is removed");
    assert_eq!(removed.index, bench.google);
    assert_eq!(removed.label.as_deref(), Some("Google Home"));
    let left: Vec<FabricIndex> = bench.admins().iter().map(|entry| entry.index).collect();
    assert!(!left.contains(&bench.google));
    assert!(left.contains(&bench.amazon));
    assert_eq!(left.len(), 2);
    assert_eq!(bench.device.fabric_indices().len(), 2);
}

#[test]
fn own_fabric_is_refused() {
    let bench = Bench::new();
    let ours = bench
        .admins()
        .into_iter()
        .find(|entry| entry.ours)
        .expect("our entry");
    let confirmation = AdminConfirmation {
        fabric_index: ours.index,
        vendor_id: ours.vendor_id,
        fabric_id: ours.fabric_id,
    };
    assert_eq!(
        bench.remove(confirmation),
        Err(Error::Engine(EngineError::OwnFabric(bench.node)))
    );
    assert_eq!(
        bench.device.fabric_indices().len(),
        3,
        "nothing was removed"
    );
    assert!(bench.admins().iter().any(|entry| entry.ours));
}

#[test]
fn missing_confirmation_is_refused() {
    let bench = Bench::new();
    for (vendor_id, fabric_id) in [(None, None), (Some(GOOGLE), None), (None, Some(0x1111))] {
        assert_eq!(
            bench.remove(AdminConfirmation {
                fabric_index: bench.google,
                vendor_id,
                fabric_id,
            }),
            Err(Error::ConfirmationMissing {
                node: bench.node,
                fabric: bench.google
            })
        );
    }
    assert_eq!(
        bench.device.fabric_indices().len(),
        3,
        "nothing was removed"
    );
}

#[test]
fn entry_that_changed_meanwhile_is_refused() {
    let bench = Bench::new();
    // What a stale index looks like: the requester confirms one administrator, the entry
    // with that index is another one by now.
    for confirmation in [
        Bench::confirmed(bench.amazon, GOOGLE, 0x1111),
        Bench::confirmed(bench.google, GOOGLE, 0x2222),
        Bench::confirmed(bench.google, AMAZON, 0x1111),
    ] {
        assert_eq!(
            bench.remove(confirmation),
            Err(Error::AdminChanged {
                node: bench.node,
                fabric: confirmation.fabric_index
            })
        );
    }
    assert_eq!(
        bench.device.fabric_indices().len(),
        3,
        "nothing was removed"
    );

    // And an entry that is gone: the list is read again for every removal.
    let confirmation = Bench::confirmed(bench.google, GOOGLE, 0x1111);
    bench.remove(confirmation).expect("removed once");
    assert_eq!(
        bench.remove(confirmation),
        Err(Error::Engine(EngineError::UnknownFabric(bench.google)))
    );
    assert_eq!(bench.device.fabric_indices().len(), 2);
}

#[test]
fn removal_of_an_unknown_node_is_the_engines_error() {
    let bench = Bench::new();
    let stranger = NodeId::new(0x77);
    assert_eq!(
        block_on(remove_admin(
            &*bench.controller,
            stranger,
            Bench::confirmed(bench.google, GOOGLE, 0x1111)
        )),
        Err(Error::Engine(EngineError::NodeUnreachable(stranger)))
    );
}
