//! The controller contract suite against the fake controller engine, plus proofs about the
//! suite itself: it is written against the facade only, it holds for every form of pairing
//! target and for devices with and without attestation findings, and broken engines fail it.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use matter_rs_engine::contract::controller::{
    CONTROLLER_CASES, ControllerFixture, ControllerUnderTest, DeviceUnderControl,
    NodeUnderController,
};
use matter_rs_engine::testing::{FakeControllerEngine, FakeDevice, FakeDeviceConfig, light};
use matter_rs_engine::{
    AttestationFinding, AttestationFindingKind, AttestationPolicy, AttestationTrust,
    AttributeOutcome, AttributePath, AttributeReport, AttributeWrite, BoxFuture, CommandPath,
    Commissionable, CommissionableFilter, CommissionedNode, ConcreteAttributePath,
    ControllerCapabilities, ControllerEngine, ControllerEvent, ControllerFabricInfo,
    ControllerIdentity, ControllerRunning, EndpointId, Error, InvokeResult, NodeId, PairingTarget,
    Storage, SubscribeRequest, SubscriptionId, Value, WriteResult,
};

/// The findings the fake's lights have by default: what a device with the test certificates of
/// the Matter SDKs shows a controller that trusts no test root.
const TEST_DEVICE_FINDINGS: &[AttestationFindingKind] = &[
    AttestationFindingKind::UnknownRoot,
    AttestationFindingKind::TestDeclarationSigner,
];

const ON_OFF: ConcreteAttributePath =
    ConcreteAttributePath::new(light::ENDPOINT, light::ON_OFF, light::ON_OFF_ATTRIBUTE);

/// How the fake's devices hand out their pairing target; the suite must hold for every form.
#[derive(Clone, Copy)]
enum Pairing {
    ManualCode,
    QrText,
    Address,
}

/// A rule the engine under test breaks, to show that the suite notices.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// A correct engine.
    None,
    /// Commissions whatever the attestation finds, ignoring the policy.
    IgnoresThePolicy,
    /// Never reports a lost subscription.
    SwallowsLosses,
    /// Leaves the statuses out of a read instead of reporting them per path.
    HidesStatuses,
    /// Puts the pairing code into the error for a malformed code.
    LeaksTheCode,
}

/// The fake controller engine as the suite sees it. The limits are small so that the capacity
/// case has something to run into.
struct FakeUnderTest {
    pairing: Pairing,
    findings: &'static [AttestationFindingKind],
    fault: Fault,
    timeout: Duration,
}

impl FakeUnderTest {
    const fn new() -> Self {
        Self {
            pairing: Pairing::ManualCode,
            findings: TEST_DEVICE_FINDINGS,
            fault: Fault::None,
            // Nothing in the fake takes real time; a case that waits this long is stuck.
            timeout: Duration::from_secs(10),
        }
    }
}

impl ControllerUnderTest for FakeUnderTest {
    fn fixture(&self) -> Box<dyn ControllerFixture> {
        let fake = FakeControllerEngine::with_capabilities(ControllerCapabilities {
            max_nodes: None,
            max_subscriptions: Some(3),
            max_paths_per_request: Some(8),
        });
        Box::new(FakeFixture {
            engine: FaultyEngine {
                inner: fake.clone(),
                fault: self.fault,
            },
            fake,
            pairing: self.pairing,
            findings: self.findings,
            next_discriminator: Cell::new(0xF00),
        })
    }

    fn timeout(&self) -> Duration {
        self.timeout
    }
}

/// The stand-in for the node the fake's controller lives on.
struct FakeNode(FakeControllerEngine);

impl NodeUnderController for FakeNode {
    fn stop(&self) {
        self.0.stop_node().expect("the node was running");
    }
}

struct FakeFixture {
    fake: FakeControllerEngine,
    engine: FaultyEngine,
    pairing: Pairing,
    findings: &'static [AttestationFindingKind],
    next_discriminator: Cell<u16>,
}

impl FakeFixture {
    fn add_light(&self) -> FakeLight {
        let discriminator = self.next_discriminator.get();
        self.next_discriminator.set(discriminator + 1);
        let mut config = FakeDeviceConfig::light(discriminator);
        config.findings = self
            .findings
            .iter()
            .map(|kind| AttestationFinding {
                kind: *kind,
                detail: format!("simulated {kind}"),
            })
            .collect();
        FakeLight {
            device: self.fake.add_device(config),
            pairing: self.pairing,
            findings: self.findings,
        }
    }
}

impl ControllerFixture for FakeFixture {
    fn engine(&self) -> &dyn ControllerEngine {
        &self.engine
    }

    fn start_node(&self, storage: Arc<dyn Storage>) -> Box<dyn NodeUnderController> {
        self.fake
            .start_node(storage)
            .expect("the suite stops a node before it starts the next");
        Box::new(FakeNode(self.fake.clone()))
    }

    fn light(&self) -> Box<dyn DeviceUnderControl> {
        Box::new(self.add_light())
    }

    fn slow_light(&self) -> Box<dyn DeviceUnderControl> {
        let light = self.add_light();
        light.device.set_step_delay(Duration::from_secs(1));
        Box::new(light)
    }

    fn pass_time(&self, duration: Duration) {
        self.fake.advance(duration);
    }
}

struct FakeLight {
    device: FakeDevice,
    pairing: Pairing,
    findings: &'static [AttestationFindingKind],
}

impl DeviceUnderControl for FakeLight {
    fn pairing_target(&self) -> PairingTarget {
        match self.pairing {
            Pairing::ManualCode => PairingTarget::Code(self.device.manual_code()),
            Pairing::QrText => PairingTarget::Code(self.device.qr_text()),
            Pairing::Address => PairingTarget::Address {
                address: self.device.address(),
                passcode: self.device.passcode(),
            },
        }
    }

    fn discriminator(&self) -> u16 {
        self.device.discriminator()
    }

    fn attestation_findings(&self) -> Vec<AttestationFindingKind> {
        self.findings.to_vec()
    }

    fn endpoint(&self) -> EndpointId {
        light::ENDPOINT
    }

    fn on_off(&self) -> bool {
        self.device.read(ON_OFF) == Some(Value::Bool(true))
    }

    fn set_on_off(&self, on: bool) {
        self.device
            .set_attribute(ON_OFF, Value::Bool(on))
            .expect("the light has OnOff");
    }

    fn disconnect(&self) {
        self.device.go_offline();
    }

    fn reconnect(&self) {
        self.device.go_online();
    }

    fn restart(&self) {
        self.device.restart();
    }
}

matter_rs_engine::controller_contract_tests!(FakeUnderTest::new());

/// Runs every case against `under_test` and returns the names of those that failed.
fn failing_cases(under_test: &FakeUnderTest) -> Vec<&'static str> {
    CONTROLLER_CASES
        .iter()
        .filter(|(_, case)| catch_unwind(AssertUnwindSafe(|| case(under_test))).is_err())
        .map(|(name, _)| *name)
        .collect()
}

/// The suite holds whichever form of pairing target the devices hand out.
#[test]
fn suite_passes_with_qr_texts_and_addresses() {
    for pairing in [Pairing::QrText, Pairing::Address] {
        let under_test = FakeUnderTest {
            pairing,
            ..FakeUnderTest::new()
        };
        assert_eq!(failing_cases(&under_test), Vec::<&str>::new());
    }
}

/// The suite holds for devices that attest cleanly, where the default policy lets them in.
#[test]
fn suite_passes_with_devices_without_findings() {
    let under_test = FakeUnderTest {
        findings: &[],
        ..FakeUnderTest::new()
    };
    assert_eq!(failing_cases(&under_test), Vec::<&str>::new());
}

/// The suite must stay engine-agnostic: its source names nothing of the fake engines.
#[test]
fn controller_contract_uses_only_the_facade() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/contract");
    for file in ["controller.rs", "controller_cases.rs"] {
        let source = std::fs::read_to_string(directory.join(file)).expect("readable source");
        for forbidden in ["FakeController", "FakeDevice", "testing::", "mod testing"] {
            assert!(
                !source.contains(forbidden),
                "{file} names {forbidden}, which belongs to the fake engine"
            );
        }
    }
}

/// The suite is not vacuous: an engine that breaks one rule fails the cases that pin that
/// rule, and the cases about other rules still pass.
#[test]
fn broken_engines_fail_the_suite() {
    let expectations: [(Fault, &[&str], &[&str]); 4] = [
        (
            Fault::IgnoresThePolicy,
            &["attestation_findings_are_rejected_by_default_and_named"],
            &[
                "accepted_findings_are_reported",
                "commissioning_reports_steps_in_order",
            ],
        ),
        (
            Fault::SwallowsLosses,
            &["vanished_device_loses_the_subscription_once"],
            &[
                "subscription_primes_then_follows_changes",
                "unsubscribe_ends_reports_without_a_loss",
            ],
        ),
        (
            Fault::HidesStatuses,
            &["read_reports_values_and_statuses_per_path"],
            &[
                "wildcard_read_reports_only_what_exists",
                "write_reports_a_status_per_path",
            ],
        ),
        (
            Fault::LeaksTheCode,
            &["invalid_pairing_code_is_refused_without_leaking_it"],
            &["commissioning_failure_names_the_step_and_hides_the_code"],
        ),
    ];
    for (fault, broken, unrelated) in expectations {
        let under_test = FakeUnderTest {
            fault,
            // A swallowed event is waited for until the timeout.
            timeout: Duration::from_millis(300),
            ..FakeUnderTest::new()
        };
        let failed = failing_cases(&under_test);
        for case in broken {
            assert!(
                failed.contains(case),
                "the broken rule went unnoticed by {case}; failed: {failed:?}"
            );
        }
        for case in unrelated {
            assert!(
                !failed.contains(case),
                "{case} pins another rule and must pass; failed: {failed:?}"
            );
        }
    }
}

/// The fake engine with one fault built in.
struct FaultyEngine {
    inner: FakeControllerEngine,
    fault: Fault,
}

struct FaultyRunning {
    inner: Box<dyn ControllerRunning>,
    fault: Fault,
}

impl ControllerEngine for FaultyEngine {
    fn start_controller(
        &self,
        identity: ControllerIdentity,
        trust: AttestationTrust,
    ) -> BoxFuture<'_, Result<Box<dyn ControllerRunning>, Error>> {
        Box::pin(async move {
            let inner = self.inner.start_controller(identity, trust).await?;
            let running: Box<dyn ControllerRunning> = Box::new(FaultyRunning {
                inner,
                fault: self.fault,
            });
            Ok(running)
        })
    }

    fn controller_capabilities(&self) -> ControllerCapabilities {
        self.inner.controller_capabilities()
    }
}

impl ControllerRunning for FaultyRunning {
    fn fabric(&self) -> BoxFuture<'_, Result<ControllerFabricInfo, Error>> {
        self.inner.fabric()
    }

    fn discover(
        &self,
        filter: CommissionableFilter,
        window: Duration,
    ) -> BoxFuture<'_, Result<Vec<Commissionable>, Error>> {
        self.inner.discover(filter, window)
    }

    fn commission(
        &self,
        target: PairingTarget,
        node: NodeId,
        policy: AttestationPolicy,
    ) -> BoxFuture<'_, Result<CommissionedNode, Error>> {
        let policy = if self.fault == Fault::IgnoresThePolicy {
            AttestationPolicy::accepting(AttestationFindingKind::ALL)
        } else {
            policy
        };
        let leaked = match (&target, self.fault) {
            (PairingTarget::Code(code), Fault::LeaksTheCode) => Some(code.expose().clone()),
            _ => None,
        };
        Box::pin(async move {
            match self.inner.commission(target, node, policy).await {
                Err(Error::InvalidPairingCode) if leaked.is_some() => Err(Error::Engine(format!(
                    "{} is no pairing code",
                    leaked.unwrap_or_default()
                ))),
                other => other,
            }
        })
    }

    fn cancel_commissioning(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.cancel_commissioning(node)
    }

    fn decommission(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.decommission(node)
    }

    fn forget(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.forget(node)
    }

    fn read(
        &self,
        node: NodeId,
        attributes: Vec<AttributePath>,
    ) -> BoxFuture<'_, Result<Vec<AttributeReport>, Error>> {
        Box::pin(async move {
            let mut reports = self.inner.read(node, attributes).await?;
            if self.fault == Fault::HidesStatuses {
                reports.retain(|report| matches!(report.outcome, AttributeOutcome::Value { .. }));
            }
            Ok(reports)
        })
    }

    fn write(
        &self,
        node: NodeId,
        writes: Vec<AttributeWrite>,
        timed: Option<Duration>,
    ) -> BoxFuture<'_, Result<Vec<WriteResult>, Error>> {
        self.inner.write(node, writes, timed)
    }

    fn invoke(
        &self,
        node: NodeId,
        command: CommandPath,
        fields: Value,
        timed: Option<Duration>,
    ) -> BoxFuture<'_, Result<InvokeResult, Error>> {
        self.inner.invoke(node, command, fields, timed)
    }

    fn subscribe(
        &self,
        node: NodeId,
        request: SubscribeRequest,
    ) -> BoxFuture<'_, Result<SubscriptionId, Error>> {
        self.inner.subscribe(node, request)
    }

    fn unsubscribe(&self, subscription: SubscriptionId) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.unsubscribe(subscription)
    }

    fn capabilities(&self) -> ControllerCapabilities {
        self.inner.capabilities()
    }

    fn next_event(&self) -> BoxFuture<'_, Result<ControllerEvent, Error>> {
        Box::pin(async move {
            loop {
                let event = self.inner.next_event().await?;
                let swallowed = self.fault == Fault::SwallowsLosses
                    && matches!(event, ControllerEvent::SubscriptionLost { .. });
                if !swallowed {
                    return Ok(event);
                }
            }
        })
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.stop()
    }
}
