//! The commissioning window of a node whose last ecosystem took it off its fabric over Matter,
//! in process: a node of this engine that no controller lives on, and the engine's controller
//! as the ecosystem. The ecosystem leaves with `RemoveFabric`, as an app does.
//!
//! The same on a node with a controller of its own is in `controller_on_rsmatter`, with
//! Bluetooth in `advertise_on_rsmatter` and with the Wi-Fi of the host in
//! `host_wifi_on_rsmatter`. A fail-safe that runs out is in `fabrics_on_rsmatter`.

use std::sync::Arc;
use std::time::Duration;

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::{
    CommissioningState, ControllerRunning, Event, FabricIndex, MemoryStorage, NodeId,
    PairingTarget, Running, Storage, Window,
};

use crate::contract_on_rsmatter::install_fabric;
use crate::controller_on_rsmatter::{COMMISSION_TIMEOUT, Fixture, accepting, started, stop};
use crate::engine::RsMatterEngine;

/// A node without a fabric whose window is open: what a node nobody has paired shows.
const OPEN: CommissioningState = CommissioningState {
    commissioned: false,
    window: Some(Window::Basic),
};
/// A node in a fabric, with its window closed.
const COMMISSIONED: CommissioningState = CommissioningState {
    commissioned: true,
    window: None,
};

/// A bridge and an ecosystem on the same network.
struct World {
    bridge: Box<dyn Running>,
    ecosystem: Box<dyn ControllerRunning>,
    node: Box<dyn Running>,
    _engines: [Fixture; 2],
}

impl World {
    /// A bridge that starts on `storage`.
    fn new(storage: Arc<dyn Storage>) -> Self {
        let fixture = Fixture::new();
        let (node, ecosystem) = started(&fixture, Arc::new(MemoryStorage::new()));
        let engine = Fixture::named(RsMatterEngine::new(), "left-bridge");
        let bridge = engine.start(storage);
        // A node that starts in a fabric answers nobody before this.
        block_on_within(bridge.endpoints_ready(), COMMISSION_TIMEOUT).expect("the bridge runs");
        Self {
            bridge,
            ecosystem,
            node,
            _engines: [fixture, engine],
        }
    }

    fn state(&self) -> CommissioningState {
        block_on_within(self.bridge.commissioning_state(), COMMISSION_TIMEOUT)
            .expect("the bridge says it")
    }

    /// The next event of the bridge.
    fn event(&self) -> Event {
        block_on_within(self.bridge.next_event(), COMMISSION_TIMEOUT).expect("the bridge runs")
    }

    /// The ecosystem commissions the bridge as `id` with the bridge's own code. Returns the
    /// index of its fabric once the bridge has reported that the window is closed.
    fn pair(&self, id: NodeId) -> FabricIndex {
        let code = block_on_within(self.bridge.pairing_info(), COMMISSION_TIMEOUT)
            .expect("the pairing code")
            .qr_text;
        block_on_within(
            self.ecosystem
                .commission(PairingTarget::Code(code), id, accepting()),
            COMMISSION_TIMEOUT,
        )
        .expect("the bridge is commissioned");
        let mut index = None;
        loop {
            match self.event() {
                Event::FabricAdded(fabric) => index = Some(fabric.index),
                Event::CommissioningChanged(state) if state == COMMISSIONED => {
                    return index.expect("the fabric is reported before the end");
                }
                _ => {}
            }
        }
    }

    /// The ecosystem takes the bridge off its fabric, as when the app removes the bridge.
    fn leave(&self, id: NodeId) {
        block_on_within(self.ecosystem.decommission(id), COMMISSION_TIMEOUT)
            .expect("the bridge is told that the ecosystem leaves");
    }

    /// Stops both nodes. The bridge has nothing more to report than its end.
    fn end(self) {
        block_on_within(self.bridge.stop(), COMMISSION_TIMEOUT).expect("the bridge stops");
        assert!(
            matches!(self.event(), Event::Stopped(_)),
            "the bridge reported something else after the removal"
        );
        stop(&*self.node);
    }
}

/// The bridge opens its window in the same step in which it loses its last fabric, once, and
/// is paired again without a restart; then the same once more.
#[test]
fn a_bridge_its_last_ecosystem_removed_can_be_paired_again() {
    let world = World::new(Arc::new(MemoryStorage::new()));
    assert_eq!(world.state(), OPEN);
    for id in [0xB58_0001, 0xB58_0002] {
        let id = NodeId::new(id);
        let index = world.pair(id);
        assert_eq!(world.state(), COMMISSIONED);

        world.leave(id);
        assert_eq!(world.event(), Event::FabricRemoved(index));
        assert_eq!(world.event(), Event::CommissioningChanged(OPEN));
        assert_eq!(world.state(), OPEN);
    }
    world.end();
}

/// A window that is open when the last ecosystem leaves stays the window it is: here one with
/// a code of its own, which the ecosystem opened to share the bridge.
#[test]
fn a_window_that_is_open_already_is_left_alone() {
    let id = NodeId::new(0xB58_0003);
    let shared = |commissioned| CommissioningState {
        commissioned,
        window: Some(Window::Enhanced),
    };
    let world = World::new(Arc::new(MemoryStorage::new()));
    let index = world.pair(id);
    let _codes = block_on_within(
        world
            .ecosystem
            .open_commissioning_window(id, Duration::from_secs(300)),
        COMMISSION_TIMEOUT,
    )
    .expect("the ecosystem shares the bridge");
    assert_eq!(world.event(), Event::CommissioningChanged(shared(true)));

    world.leave(id);
    assert_eq!(world.event(), Event::FabricRemoved(index));
    assert_eq!(world.event(), Event::CommissioningChanged(shared(false)));
    assert_eq!(world.state(), shared(false));
    world.end();
}

/// While another ecosystem is left the window stays closed. It opens with the last one, also
/// when the product removes that.
#[test]
fn the_window_stays_closed_while_an_ecosystem_is_left() {
    let id = NodeId::new(0xB58_0004);
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let staying = FabricIndex::new(install_fabric(&storage, 0x22BB, 0x5678));
    let world = World::new(storage);
    assert_eq!(world.state(), COMMISSIONED);
    block_on_within(
        world
            .bridge
            .open_commissioning_window(Window::Basic, Duration::from_secs(300)),
        COMMISSION_TIMEOUT,
    )
    .expect("a window for the ecosystem");
    let index = world.pair(id);

    world.leave(id);
    assert_eq!(world.event(), Event::FabricRemoved(index));
    assert_eq!(world.state(), COMMISSIONED);

    block_on_within(world.bridge.remove_fabric(staying), COMMISSION_TIMEOUT)
        .expect("the bridge leaves the last fabric");
    assert_eq!(world.state(), OPEN);
    assert_eq!(world.event(), Event::FabricRemoved(staying));
    assert_eq!(world.event(), Event::CommissioningChanged(OPEN));
    world.end();
}
