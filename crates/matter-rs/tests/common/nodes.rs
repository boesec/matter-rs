//! Nodes in the state directory of a service, without a device: devices of the fake
//! controller engine are commissioned into a registry on that directory, which writes what it
//! knows about them as the service does. A service that is started there has the nodes with
//! their parts and last values; it just never reaches a device.

use std::path::Path;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use matter_rs_controller::{ExposureChange, Registry, RegistryConfig, Timer};
use matter_rs_engine::testing::{
    FakeAttribute, FakeCluster, FakeControllerEngine, FakeDeviceConfig, FakeEndpoint, block_on,
    light,
};
use matter_rs_engine::{
    AttestationPolicy, AttestationTrust, AttributeId, BoxFuture, ClusterId, ControllerEngine as _,
    ControllerIdentity, DirectoryStorage, EndpointId, EventId, MemoryStorage, NodeId,
    PairingTarget, Value, VendorId,
};

const DESCRIPTOR: ClusterId = ClusterId::new(0x001D);
const BRIDGED_DEVICE: ClusterId = ClusterId::new(0x0039);
/// The node id of the controller itself in the service.
const OWN: NodeId = NodeId::new(1);

/// The clock of the fake engine, which stands still here.
struct Still(FakeControllerEngine);

impl Timer for Still {
    fn now(&self) -> Duration {
        self.0.now()
    }

    fn sleep_until(&self, _moment: Duration) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

fn descriptor(device_type: u32) -> FakeCluster {
    FakeCluster {
        id: DESCRIPTOR,
        attributes: vec![FakeAttribute::read_only(
            AttributeId::new(0),
            Value::List(vec![Value::Struct(vec![
                (0, Value::U32(device_type)),
                (1, Value::U16(1)),
            ])]),
        )],
        commands: Vec::new(),
        events: Vec::new(),
    }
}

/// What the device calls the device on an endpoint.
fn name(label: &str) -> FakeCluster {
    FakeCluster {
        id: BRIDGED_DEVICE,
        attributes: vec![FakeAttribute::read_only(
            AttributeId::new(5),
            Value::Utf8(label.to_owned()),
        )],
        commands: Vec::new(),
        events: Vec::new(),
    }
}

/// A device with a light on endpoint 1, a switch on endpoint 2, a light on endpoint 3 and a
/// video player, which is no kind of the bridge, on endpoint 4. `labels` are what it calls
/// the endpoints 1 and 3.
fn device(discriminator: u16, labels: [&str; 2]) -> FakeDeviceConfig {
    let mut config = FakeDeviceConfig::light(discriminator);
    let light = config
        .endpoints
        .iter_mut()
        .find(|endpoint| endpoint.id == light::ENDPOINT)
        .expect("the light of the fake device");
    light.clusters.push(descriptor(0x0100));
    let mut second = light.clone();
    second.id = EndpointId::new(3);
    light.clusters.push(name(labels[0]));
    second.clusters.push(name(labels[1]));
    config.endpoints.push(FakeEndpoint {
        id: EndpointId::new(2),
        clusters: vec![
            descriptor(0x000F),
            FakeCluster {
                id: ClusterId::new(0x003B),
                attributes: vec![
                    FakeAttribute::read_only(AttributeId::new(0), Value::U8(2)),
                    FakeAttribute::read_only(AttributeId::new(1), Value::U8(0)),
                    // Momentary, nothing else.
                    FakeAttribute::read_only(AttributeId::new(0xFFFC), Value::U32(0b10)),
                ],
                commands: Vec::new(),
                events: vec![EventId::new(1)],
            },
        ],
    });
    config.endpoints.push(second);
    config.endpoints.push(FakeEndpoint {
        id: EndpointId::new(4),
        clusters: vec![descriptor(0x0028)],
    });
    config
}

/// Puts one node per entry of `nodes` into the state directory `state`, commissioned without
/// saying how it is shown to the outside: its label, and what the device calls its lights on
/// the endpoints 1 and 3. The node ids in the same order.
pub fn seed(state: &Path, nodes: &[(&str, [&str; 2])]) -> Vec<u64> {
    let storage = Arc::new(DirectoryStorage::open(state).expect("open the state directory"));
    let fake = FakeControllerEngine::new();
    // The state of the fake engine itself is no business of the service.
    fake.start_node(Arc::new(MemoryStorage::new()))
        .expect("the node starts");
    let controller = block_on(fake.start_controller(
        ControllerIdentity {
            fabric_id: 1,
            node_id: OWN,
            vendor_id: VendorId::new(0xFFF1),
            fabric_label: String::from("test"),
        },
        AttestationTrust::default(),
    ))
    .expect("the controller starts");
    let clock = Still(fake.clone());
    let mut registry = Registry::load(
        &*controller,
        &clock,
        || 0,
        storage,
        OWN,
        RegistryConfig::default(),
    )
    .expect("the registry loads");
    let mut ids = Vec::new();
    for (discriminator, (label, parts)) in (0x100..).zip(nodes) {
        let device = fake.add_device(device(discriminator, *parts));
        let node = registry.allocate_node_id().expect("an id is left");
        block_on(controller.commission(
            PairingTarget::Code(device.manual_code()),
            node,
            AttestationPolicy::strict(),
        ))
        .expect("the device is commissioned");
        registry
            .add_exposed(node, Some((*label).to_owned()), &ExposureChange::default())
            .expect("the node is added");
        ids.push(node.raw());
    }
    // Everything the devices report.
    let mut context = Context::from_waker(Waker::noop());
    while let Poll::Ready(event) = registry.poll_next(&mut context) {
        event.expect("the registry runs");
    }
    registry.flush().expect("the registry is written");
    ids
}
