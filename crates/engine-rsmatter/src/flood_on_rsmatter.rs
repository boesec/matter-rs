//! A node whose sockets never run empty, in process: more packets arrive than it can handle,
//! and it goes on doing everything else.

use std::sync::Arc;
use std::time::{Duration, Instant};

use matter_rs_engine::contract::{block_on_within, drop_within};
use matter_rs_engine::{Error, MemoryStorage};

use crate::contract_on_rsmatter::{capture, start};
use crate::engine::RsMatterEngine;
use crate::flood::{Flood, Floods};

/// How long the node may take for one request: far more than it needs, because the test asks
/// whether it answers at all while the flood goes on, not how fast.
const LIMIT: Duration = Duration::from_secs(60);

/// A flood that goes on until this is dropped, also by a test that fails: a node that is
/// flooded could otherwise not be stopped.
struct Flooding<'a>(Vec<&'a Flood>);

impl<'a> Flooding<'a> {
    fn new(floods: impl IntoIterator<Item = &'a Flood>) -> Self {
        let floods = Vec::from_iter(floods);
        for flood in &floods {
            flood.start_with(u64::MAX);
        }
        Self(floods)
    }

    /// Whether the node has met the flood of every socket.
    fn met(&self) -> bool {
        self.0.iter().all(|flood| flood.taken() > 0)
    }

    /// Calls `work` until the node has met the flood of every socket, for `LIMIT` at most.
    ///
    /// When the node meets a flood is not fixed: a flood fills a socket only while no real
    /// datagram is waiting, and other nodes of the test binary send such datagrams. A node
    /// that has nothing to do also waits for its sockets, not for the flood, and `work` makes
    /// it look.
    fn until_met(&self, mut work: impl FnMut()) {
        let deadline = Instant::now() + LIMIT;
        while !self.met() {
            assert!(Instant::now() < deadline, "the node does not see the flood");
            work();
        }
    }
}

impl Drop for Flooding<'_> {
    fn drop(&mut self) {
        for flood in &self.0 {
            flood.start_with(0);
        }
    }
}

/// The node, dropped without a wait for ever when a test fails.
struct Flooded(Option<RsMatterEngine>);

impl Drop for Flooded {
    fn drop(&mut self) {
        drop_within(self.0.take(), LIMIT);
    }
}

/// What the product asks of the node is done while more packets arrive than the node can
/// handle, on either socket and on both.
#[test]
fn the_product_is_answered_while_the_sockets_never_run_empty() {
    capture();
    let floods = Floods::default();
    let engine = Flooded(Some(RsMatterEngine::new().with_floods(floods.clone())));
    let node = start(
        engine.0.as_ref().expect("the engine"),
        Arc::new(MemoryStorage::new()),
    );
    let ask = || {
        block_on_within(node.commissioning_state(), LIMIT).expect("the node answers");
    };
    for flooded in [
        vec![&floods.matter],
        vec![&floods.mdns],
        vec![&floods.matter, &floods.mdns],
    ] {
        let flooding = Flooding::new(flooded);
        flooding.until_met(ask);
        for _ in 0..10 {
            ask();
        }
    }
    // The node is stopped while both floods are on their way into it.
    let flooding = Flooding::new([&floods.matter, &floods.mdns]);
    flooding.until_met(ask);
    match block_on_within(node.stop(), LIMIT) {
        Ok(()) | Err(Error::NotRunning) => {}
        Err(error) => panic!("the node does not stop: {error}"),
    }
}

/// A controller reads from a device and commands it while more packets arrive at the device
/// than it can handle.
#[cfg(feature = "controller")]
#[test]
fn a_controller_is_answered_while_the_sockets_never_run_empty() {
    use matter_rs_engine::contract::controller::DeviceUnderControl;
    use matter_rs_engine::{ConcreteAttributePath, NodeId, Value};

    use crate::controller_on_rsmatter::{
        Fixture, LIGHT, Light, ON_OFF, ON_OFF_ATTRIBUTE, accepting, started,
    };

    const NODE: NodeId = NodeId::new(0x7201);

    capture();
    let fixture = Fixture::new();
    let (_node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let floods = Floods::default();
    let light = Light::flooded(floods.clone());
    block_on_within(
        controller.commission(light.pairing_target(), NODE, accepting()),
        LIMIT,
    )
    .expect("the light is commissioned");

    let flooding = Flooding::new([&floods.matter, &floods.mdns]);
    let mut on = false;
    let mut command_and_read = || {
        on = !on;
        block_on_within(
            light
                .node()
                .set_attribute(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE, Value::Bool(on)),
            LIMIT,
        )
        .expect("the light takes the value");
        let path = ConcreteAttributePath::new(LIGHT, ON_OFF, ON_OFF_ATTRIBUTE);
        let reports = block_on_within(controller.read(NODE, vec![path.into()]), LIMIT)
            .expect("the light answers");
        let values: Vec<_> = reports.iter().map(|report| report.value()).collect();
        assert_eq!(values, [Some(&Value::Bool(on))]);
    };
    for _ in 0..3 {
        command_and_read();
    }
    flooding.until_met(command_and_read);
}
