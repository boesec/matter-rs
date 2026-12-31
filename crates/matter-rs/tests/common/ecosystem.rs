//! An ecosystem for the tests: a Matter controller in this process that has nothing to do with
//! the bridge under test, and pairs with it over the network of this machine.

use std::sync::Arc;
use std::time::Duration;

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::{
    Attestation, AttestationFindingKind, AttestationPolicy, AttestationTrust, AttributeWrite,
    ConcreteAttributePath, ControllerEvent, ControllerIdentity, ControllerRunning, EndpointId,
    Engine as _, MemoryStorage, NetworkConfig, NodeId, NodeIdentity, NodeRole, PairingTarget,
    ProductId, Running, Secret, Status, SubscribeRequest, Value, VendorId,
};
use matter_rs_engine_rsmatter::RsMatterEngine;

/// The bridge, as the ecosystems number it.
pub const BRIDGE: NodeId = NodeId::new(0x4C);
/// How long one step may take.
pub const STEP: Duration = Duration::from_secs(120);

/// The network interface the tests of the engine use as well.
pub fn interface() -> Option<String> {
    std::env::var("MATTER_RS_TEST_INTERFACE")
        .ok()
        .filter(|name| !name.is_empty())
}

/// What tells one ecosystem from another.
#[derive(Debug, Clone, Copy)]
pub struct Named {
    pub vendor_id: u16,
    pub fabric_id: u64,
    pub label: &'static str,
    /// The discriminator of the ecosystem's own node, which nobody pairs with.
    pub discriminator: u16,
}

/// A Matter controller that has nothing to do with the service: an ecosystem.
pub struct Ecosystem {
    pub node: Box<dyn Running>,
    pub controller: Box<dyn ControllerRunning>,
    /// Stops the node when it is dropped.
    _engine: RsMatterEngine,
}

impl Ecosystem {
    pub fn start(named: Named) -> Self {
        let engine = RsMatterEngine::new();
        let node = block_on_within(
            engine.start(
                NodeIdentity {
                    vendor_id: VendorId::new(0xFFF1),
                    product_id: ProductId::new(0x8001),
                    vendor_name: "matter-rs".into(),
                    product_name: "Ecosystem".into(),
                    node_label: "Ecosystem".into(),
                    serial_number: None,
                    product: Default::default(),
                    software_version: 1,
                    software_version_string: "0.0.0".into(),
                    unique_id: format!("ecosystem-{:x}-{}", named.fabric_id, std::process::id()),
                    setup: Secret::new(73_914_827).into(),
                    discriminator: named.discriminator,
                },
                NetworkConfig {
                    interface: interface(),
                    port: 0,
                    ..NetworkConfig::default()
                },
                Attestation::Test,
                NodeRole::Bridge {
                    aggregator: EndpointId::new(1),
                },
                Arc::new(MemoryStorage::new()),
            ),
            STEP,
        )
        .expect("the ecosystem's node starts");
        let controller = block_on_within(
            engine.controller().expect("a controller").start_controller(
                ControllerIdentity {
                    fabric_id: named.fabric_id,
                    node_id: NodeId::new(0x0001_B66A),
                    vendor_id: VendorId::new(named.vendor_id),
                    fabric_label: named.label.into(),
                },
                AttestationTrust {
                    built_in_roots: false,
                    additional_roots: Vec::new(),
                },
            ),
            STEP,
        )
        .expect("the controller starts");
        Self {
            node,
            controller,
            _engine: engine,
        }
    }

    pub fn commission(&self, code: Secret<String>) {
        block_on_within(
            self.controller.commission(
                PairingTarget::Code(code),
                BRIDGE,
                AttestationPolicy::accepting([AttestationFindingKind::UnknownRoot]),
            ),
            STEP,
        )
        .expect("the service is commissioned");
    }

    pub fn read(&self, path: ConcreteAttributePath) -> Value {
        let reports = block_on_within(self.controller.read(BRIDGE, vec![path.into()]), STEP)
            .expect("the service answers");
        reports[0].value().expect("a value").clone()
    }

    pub fn write(&self, path: ConcreteAttributePath, value: Value) {
        let writes = vec![AttributeWrite::new(path, value)];
        let results = block_on_within(self.controller.write(BRIDGE, writes, None), STEP)
            .expect("the service answers");
        assert_eq!(results[0].status.status(), Some(Status::Success));
    }

    pub fn subscribe(&self, paths: &[ConcreteAttributePath]) {
        block_on_within(
            self.controller.subscribe(
                BRIDGE,
                SubscribeRequest {
                    attributes: paths.iter().map(|path| (*path).into()).collect(),
                    events: vec![],
                    min_interval: Duration::ZERO,
                    max_interval: Duration::from_secs(600),
                    event_min: None,
                    keep_subscriptions: false,
                },
            ),
            STEP,
        )
        .expect("the service accepts the subscription");
    }

    /// Everything that is reported up to and with the first report of `path`.
    pub fn reported_until(
        &self,
        path: ConcreteAttributePath,
    ) -> Vec<(ConcreteAttributePath, Value)> {
        let mut reported = Vec::new();
        while !reported.iter().any(|(of, _)| *of == path) {
            let event =
                block_on_within(self.controller.next_event(), STEP).expect("the controller runs");
            match event {
                ControllerEvent::Report { attributes, .. } => {
                    reported.extend(attributes.iter().map(|report| {
                        let value = report
                            .value()
                            .unwrap_or_else(|| panic!("a status instead of a value: {report:?}"));
                        (report.path, value.clone())
                    }));
                }
                ControllerEvent::SubscriptionLost { .. } => panic!("lost: {event:?}"),
                _ => {}
            }
        }
        reported
    }

    pub fn stop(self) {
        let _ = block_on_within(self.controller.stop(), STEP);
        let _ = block_on_within(self.node.stop(), STEP);
    }
}
