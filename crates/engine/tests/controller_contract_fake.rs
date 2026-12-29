//! The controller contract suite against the fake controller engine, plus proofs about the
//! suite itself: it is written against the facade only, it holds for every form of pairing
//! target and for devices with and without attestation findings, and broken engines fail it.

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use matter_rs_engine::contract::controller::{
    BluetoothLight, BluetoothUnderTest, CONTROLLER_CASES, ControllerFixture, ControllerUnderTest,
    DeviceUnderControl, LightNetwork, NodeUnderController, OtherAdmin, USER_PATIENCE,
    UpdatableLight, UpdateBehaviour, UpdatesUnderTest,
};
use matter_rs_engine::testing::{
    FakeControllerEngine, FakeDevice, FakeDeviceConfig, FakeReach, FakeUpdateBehaviour, light,
};
use matter_rs_engine::{
    AttestationFinding, AttestationFindingKind, AttestationPolicy, AttestationTrust,
    AttributeOutcome, AttributePath, AttributeReport, AttributeWrite, BluetoothFault,
    BluetoothState, BoxFuture, CommandPath, Commissionable, CommissionableFilter, CommissionedNode,
    CommissioningOptions, ConcreteAttributePath, ControllerCapabilities, ControllerEngine,
    ControllerEvent, ControllerFabricInfo, ControllerIdentity, ControllerRunning, DeviceFirmware,
    EndpointId, Error, FabricIndex, GroupCommand, GroupId, GroupKey, InvokeResult,
    MIN_WINDOW_TIMEOUT, NetworkCredentials, NetworkKind, NodeFabric, NodeId, OpenedWindow,
    PairingTarget, PeerStatus, SearchOver, Storage, SubscribeRequest, SubscriptionId, UpdateEnd,
    UpdateRequest, Value, VendorId, WriteResult,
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
    /// Lists only its own fabric of a device, as a fabric-filtered read would.
    HidesOtherFabrics,
    /// Hands out the codes of its first window for every later one.
    ReusesTheWindowCodes,
    /// Gives a device that needs a network one nobody offered.
    InventsTheNetwork,
    /// Reports a missing radio as a commissioning that failed.
    HidesTheMissingRadio,
    /// Puts the credentials into the error for a network the device could not join.
    LeaksTheNetwork,
    /// Says that a device it did not find over Bluetooth failed to answer.
    BlursTheSearch,
    /// Says that a command for a group it has no key for was sent.
    SendsWithoutTheKey,
    /// Says that a device runs the new version when the transfer of the image broke off.
    CallsABrokenTransferDone,
    /// Says that an update was cancelled when the device applies the image already.
    CancelsTooLate,
}

/// The fake controller engine as the suite sees it. The limits are small so that the capacity
/// case has something to run into.
struct FakeUnderTest {
    pairing: Pairing,
    findings: &'static [AttestationFindingKind],
    fault: Fault,
    timeout: Duration,
    /// Whether the fixture's network carries messages for groups.
    group_network: bool,
}

impl FakeUnderTest {
    const fn new() -> Self {
        Self {
            pairing: Pairing::ManualCode,
            findings: TEST_DEVICE_FINDINGS,
            fault: Fault::None,
            // Nothing in the fake takes real time; a case that waits this long is stuck.
            timeout: Duration::from_secs(10),
            group_network: true,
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
        fake.set_group_network(self.group_network);
        Box::new(FakeFixture {
            engine: FaultyEngine {
                inner: fake.clone(),
                fault: self.fault,
            },
            fake,
            pairing: self.pairing,
            findings: self.findings,
            next_discriminator: Cell::new(0xF00),
            devices: Rc::new(RefCell::new(Vec::new())),
            group_network: self.group_network,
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

    fn lose_controller_fabric(&self) {
        self.0.remove_controller_fabric();
    }
}

struct FakeFixture {
    fake: FakeControllerEngine,
    engine: FaultyEngine,
    pairing: Pairing,
    findings: &'static [AttestationFindingKind],
    next_discriminator: Cell<u16>,
    /// Every device of this world, for the other administrator to find one by its code.
    devices: Rc<RefCell<Vec<FakeDevice>>>,
    group_network: bool,
}

impl FakeFixture {
    fn add_light(&self) -> FakeLight {
        self.add_light_reached(FakeReach::Network)
    }

    fn add_light_reached(&self, reach: FakeReach) -> FakeLight {
        let discriminator = self.next_discriminator.get();
        self.next_discriminator.set(discriminator + 1);
        self.add(FakeDeviceConfig::light(discriminator).reached(reach))
    }

    fn add(&self, mut config: FakeDeviceConfig) -> FakeLight {
        config.findings = self
            .findings
            .iter()
            .map(|kind| AttestationFinding {
                kind: *kind,
                detail: format!("simulated {kind}"),
            })
            .collect();
        let device = self.fake.add_device(config);
        self.devices.borrow_mut().push(device.clone());
        FakeLight {
            device,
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

    fn carries_group_messages(&self) -> bool {
        self.group_network
    }

    fn other_admin(&self) -> Box<dyn OtherAdmin> {
        Box::new(FakeOtherAdmin {
            devices: Rc::clone(&self.devices),
            joined: RefCell::new(None),
        })
    }

    fn pass_time(&self, duration: Duration) {
        self.fake.advance(duration);
    }

    fn bluetooth(&self) -> Option<Box<dyn BluetoothUnderTest + '_>> {
        for kind in [NetworkKind::Wifi, NetworkKind::Thread] {
            self.fake.accept_network(world_network(kind));
        }
        Some(Box::new(FakeBluetooth(self)))
    }

    fn updates(&self) -> Option<Box<dyn UpdatesUnderTest + '_>> {
        Some(Box::new(FakeUpdates(self)))
    }
}

struct FakeUpdates<'a>(&'a FakeFixture);

const UPDATE_POSSIBLE: ConcreteAttributePath = ConcreteAttributePath::new(
    matter_rs_engine::ROOT_ENDPOINT,
    light::OTA_REQUESTOR,
    light::UPDATE_POSSIBLE,
);
const UPDATE_STATE: ConcreteAttributePath = ConcreteAttributePath::new(
    matter_rs_engine::ROOT_ENDPOINT,
    light::OTA_REQUESTOR,
    light::UPDATE_STATE,
);

impl UpdatesUnderTest for FakeUpdates<'_> {
    fn light(&self, behaviour: UpdateBehaviour) -> Box<dyn UpdatableLight> {
        let discriminator = self.0.next_discriminator.get();
        self.0.next_discriminator.set(discriminator + 1);
        let light = self.0.add(FakeDeviceConfig::updatable(discriminator));
        let device = &light.device;
        // What a device does takes it a moment, so that a case can act in between.
        device.set_update_delay(Duration::from_millis(500));
        let set = |path, value| {
            device
                .set_attribute(path, value)
                .expect("an updatable light has a requestor");
        };
        device.set_update_behaviour(match behaviour {
            UpdateBehaviour::Takes => FakeUpdateBehaviour::Takes,
            UpdateBehaviour::Ignores => FakeUpdateBehaviour::Ignores,
            UpdateBehaviour::Refuses => FakeUpdateBehaviour::Refuses(PeerStatus {
                code: 0x01,
                cluster_code: None,
            }),
            UpdateBehaviour::NotPossible => {
                set(UPDATE_POSSIBLE, Value::Bool(false));
                FakeUpdateBehaviour::Takes
            }
            UpdateBehaviour::Busy => {
                // Downloading from another provider.
                set(UPDATE_STATE, Value::U8(4));
                FakeUpdateBehaviour::Takes
            }
            UpdateBehaviour::AsksUser => FakeUpdateBehaviour::AsksUser(USER_PATIENCE * 3 / 2),
            UpdateBehaviour::Breaks => FakeUpdateBehaviour::Breaks { after: 2048 },
            UpdateBehaviour::Stalls => FakeUpdateBehaviour::Stalls { after: 1024 },
            UpdateBehaviour::KeepsVersion => FakeUpdateBehaviour::KeepsVersion,
            UpdateBehaviour::Vanishes => FakeUpdateBehaviour::Vanishes,
        });
        Box::new(light)
    }
}

impl UpdatableLight for FakeLight {
    fn device(&self) -> &dyn DeviceUnderControl {
        self
    }

    fn firmware(&self) -> DeviceFirmware {
        self.device
            .firmware()
            .expect("an updatable light has a software version")
    }

    fn asks_for_update(&self) -> Option<u32> {
        self.device.asks_for_update()
    }
}

/// The networks of the fake's world.
fn world_network(kind: NetworkKind) -> NetworkCredentials {
    match kind {
        NetworkKind::Thread => NetworkCredentials::thread(vec![0x0E, 0x08, 0x54, 0x68, 0x72]),
        _ => NetworkCredentials::wifi("contract-net", "contract-password"),
    }
}

struct FakeBluetooth<'a>(&'a FakeFixture);

impl BluetoothUnderTest for FakeBluetooth<'_> {
    fn light(&self, network: LightNetwork) -> Box<dyn BluetoothLight> {
        Box::new(self.0.add_light_reached(FakeReach::Bluetooth {
            network: network.kind(),
        }))
    }

    fn slow_light(&self, network: LightNetwork) -> Box<dyn BluetoothLight> {
        let light = self.0.add_light_reached(FakeReach::Bluetooth {
            network: network.kind(),
        });
        light.device.set_step_delay(Duration::from_secs(1));
        Box::new(light)
    }

    fn network(&self, kind: NetworkKind) -> NetworkCredentials {
        world_network(kind)
    }

    fn refused_network(&self, kind: NetworkKind) -> NetworkCredentials {
        match kind {
            NetworkKind::Thread => NetworkCredentials::thread(vec![0x0E, 0x08, 0x4F, 0x74, 0x68]),
            // The network of the world with another password.
            _ => NetworkCredentials::wifi("contract-net", "another-password"),
        }
    }

    fn unplug(&self) {
        self.0
            .fake
            .set_bluetooth(BluetoothState::Unavailable(BluetoothFault::NoAdapter));
    }

    fn plug(&self) {
        self.0.fake.set_bluetooth(BluetoothState::Ready);
    }

    fn is_idle(&self) -> bool {
        self.0.fake.bluetooth_is_idle()
    }
}

impl BluetoothLight for FakeLight {
    fn pairing_target(&self) -> PairingTarget {
        // A device in radio range has no address to be found at.
        PairingTarget::Code(self.device.manual_code())
    }

    fn attestation_findings(&self) -> Vec<AttestationFindingKind> {
        self.findings.to_vec()
    }

    fn endpoint(&self) -> EndpointId {
        light::ENDPOINT
    }

    fn holds_fabric_material(&self) -> bool {
        !self.device.fabric_indices().is_empty()
    }
}

/// Another administrator, played on the devices themselves: the fake world has one
/// controller, so what a second one would do to a device is done to the device.
struct FakeOtherAdmin {
    devices: Rc<RefCell<Vec<FakeDevice>>>,
    /// The device it joined and the index its fabric has there.
    joined: RefCell<Option<(FakeDevice, FabricIndex)>>,
}

impl FakeOtherAdmin {
    const VENDOR: VendorId = VendorId::new(0xFFF2);
    const FABRIC: u64 = 0x0B;
    const NODE: NodeId = NodeId::new(0x21);
}

impl OtherAdmin for FakeOtherAdmin {
    fn vendor_id(&self) -> VendorId {
        Self::VENDOR
    }

    fn fabric_id(&self) -> u64 {
        Self::FABRIC
    }

    fn join(&self, target: PairingTarget) -> Result<(), String> {
        let device = self
            .devices
            .borrow()
            .iter()
            .find(|device| device.answers_to(&target))
            .cloned()
            .ok_or("no commissionable device answers to the pairing target")?;
        let index = device.add_fabric(Self::VENDOR, Self::FABRIC, Self::NODE, "other");
        *self.joined.borrow_mut() = Some((device, index));
        Ok(())
    }

    fn open_window(&self) -> PairingTarget {
        let joined = self.joined.borrow();
        let (device, _) = joined.as_ref().expect("the administrator joined a device");
        PairingTarget::Code(device.open_enhanced_window(MIN_WINDOW_TIMEOUT).manual_code)
    }

    fn set_fabric_label(&self, label: &str) -> bool {
        let joined = self.joined.borrow();
        let Some((device, index)) = joined.as_ref() else {
            return false;
        };
        device.rename_fabric(*index, label)
    }

    fn set_on_off(&self, endpoint: EndpointId, on: bool) -> bool {
        let joined = self.joined.borrow();
        let Some((device, index)) = joined.as_ref() else {
            return false;
        };
        device.is_online()
            && device.fabric_indices().contains(index)
            && device
                .set_attribute(
                    ConcreteAttributePath::new(endpoint, light::ON_OFF, light::ON_OFF_ATTRIBUTE),
                    Value::Bool(on),
                )
                .is_ok()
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

    fn join_group(
        &self,
        _eut: &dyn ControllerUnderTest,
        _controller: &dyn ControllerRunning,
        _node: NodeId,
        group: GroupId,
        key: &GroupKey,
    ) {
        // The fake's lights have no clusters for it: the device is told directly, and is a
        // member of this one group afterwards, as over the wire.
        for other in self.device.groups() {
            self.device.leave_group(light::ENDPOINT, other);
        }
        self.device.join_group(light::ENDPOINT, group, key.clone());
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

/// The suite holds on a fixture whose network carries no message for a group: the engine
/// says "no usable network" where it would send, and the suite takes that there and nowhere
/// else.
#[test]
fn suite_passes_on_a_network_without_groups() {
    let under_test = FakeUnderTest {
        group_network: false,
        ..FakeUnderTest::new()
    };
    assert_eq!(failing_cases(&under_test), Vec::<&str>::new());
}

/// The suite must stay engine-agnostic: its source names nothing of the fake engines.
#[test]
fn controller_contract_uses_only_the_facade() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/contract");
    for file in ["controller.rs", "controller_cases.rs", "update_cases.rs"] {
        let source = std::fs::read_to_string(directory.join(file)).expect("readable source");
        // The cases about updates build their image files with the helpers for it, which
        // are no engine.
        let source = source.replace("testing::update::", "");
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
    let expectations: [(Fault, &[&str], &[&str]); 13] = [
        (
            Fault::CallsABrokenTransferDone,
            &["broken_transfer_is_named_and_the_next_update_goes_on"],
            &["update_reports_steps_in_order_and_the_new_version"],
        ),
        (
            Fault::CancelsTooLate,
            &["update_is_cancelled_until_the_device_applies_it"],
            &["update_is_offered_to_its_node_only"],
        ),
        (
            Fault::SendsWithoutTheKey,
            &[
                "group_command_needs_the_key_of_the_group",
                "group_keys_go_with_the_fabric",
            ],
            &["group_command_reaches_the_members_and_nobody_else"],
        ),
        (
            Fault::InventsTheNetwork,
            &["missing_network_credentials_are_refused_before_the_fabric"],
            &[
                "bluetooth_commissioning_gives_the_device_its_network",
                "refused_network_is_named_and_rolled_back",
            ],
        ),
        (
            Fault::HidesTheMissingRadio,
            &["bluetooth_that_is_not_available_is_named_and_the_network_goes_on"],
            &["bluetooth_device_that_is_not_there_is_not_found"],
        ),
        (
            Fault::LeaksTheNetwork,
            &["refused_network_is_named_and_rolled_back"],
            &["missing_network_credentials_are_refused_before_the_fabric"],
        ),
        (
            Fault::BlursTheSearch,
            &["bluetooth_device_that_is_not_there_is_not_found"],
            &["bluetooth_that_is_not_available_is_named_and_the_network_goes_on"],
        ),
        (
            Fault::HidesOtherFabrics,
            &[
                "another_administrator_joins_through_the_window_and_is_removed",
                "device_of_another_administrator_is_joined_through_its_window",
            ],
            &["window_opens_with_fresh_codes_and_closes"],
        ),
        (
            Fault::ReusesTheWindowCodes,
            &["window_opens_with_fresh_codes_and_closes"],
            &["another_administrator_joins_through_the_window_and_is_removed"],
        ),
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
    /// The first window it opened, whose codes [`Fault::ReusesTheWindowCodes`] repeats.
    first_window: Mutex<Option<OpenedWindow>>,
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
                first_window: Mutex::new(None),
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

    fn discover_over(
        &self,
        filter: CommissionableFilter,
        window: Duration,
        search: SearchOver,
    ) -> BoxFuture<'_, Result<Vec<Commissionable>, Error>> {
        self.inner.discover_over(filter, window, search)
    }

    fn bluetooth(&self) -> BoxFuture<'_, Result<BluetoothState, Error>> {
        self.inner.bluetooth()
    }

    fn commission_with(
        &self,
        target: PairingTarget,
        node: NodeId,
        policy: AttestationPolicy,
        mut options: CommissioningOptions,
    ) -> BoxFuture<'_, Result<CommissionedNode, Error>> {
        if self.fault == Fault::InventsTheNetwork {
            for kind in [NetworkKind::Wifi, NetworkKind::Thread] {
                if options.network(kind).is_none() {
                    options = options.with_network(world_network(kind));
                }
            }
        }
        let offered = options.networks.clone();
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
            let outcome = self
                .inner
                .commission_with(target, node, policy, options)
                .await;
            match (outcome, self.fault) {
                (Err(Error::InvalidPairingCode), _) if leaked.is_some() => Err(Error::Engine(
                    format!("{} is no pairing code", leaked.unwrap_or_default()),
                )),
                (Err(Error::BluetoothUnavailable(fault)), Fault::HidesTheMissingRadio) => {
                    Err(Error::CommissioningFailed {
                        node,
                        step: matter_rs_engine::CommissioningStep::Discovering,
                        reason: fault.to_string(),
                    })
                }
                (Err(Error::DeviceNotFound(node)), Fault::BlursTheSearch) => {
                    Err(Error::CommissioningFailed {
                        node,
                        step: matter_rs_engine::CommissioningStep::Discovering,
                        reason: String::from("the device did not answer"),
                    })
                }
                (Err(Error::NetworkRefused { node, kind, .. }), Fault::LeaksTheNetwork) => {
                    let shown = offered
                        .iter()
                        .filter(|network| network.kind() == kind)
                        .map(|network| match network {
                            NetworkCredentials::Wifi { password, .. } => password.expose().clone(),
                            NetworkCredentials::Thread { dataset } => {
                                format!("{:?}", dataset.expose())
                            }
                            _ => String::new(),
                        })
                        .collect::<String>();
                    Err(Error::NetworkRefused {
                        node,
                        kind,
                        reason: format!("{shown} was not accepted"),
                    })
                }
                (other, _) => other,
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

    fn open_commissioning_window(
        &self,
        node: NodeId,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<OpenedWindow, Error>> {
        Box::pin(async move {
            let opened = self.inner.open_commissioning_window(node, timeout).await?;
            if self.fault != Fault::ReusesTheWindowCodes {
                return Ok(opened);
            }
            let mut first = self
                .first_window
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let first = first.get_or_insert_with(|| opened.clone());
            Ok(OpenedWindow {
                manual_code: first.manual_code.clone(),
                qr_text: first.qr_text.clone(),
                ..opened
            })
        })
    }

    fn close_commissioning_window(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.close_commissioning_window(node)
    }

    fn fabrics(&self, node: NodeId) -> BoxFuture<'_, Result<Vec<NodeFabric>, Error>> {
        Box::pin(async move {
            let mut fabrics = self.inner.fabrics(node).await?;
            if self.fault == Fault::HidesOtherFabrics {
                fabrics.retain(|fabric| fabric.ours);
            }
            Ok(fabrics)
        })
    }

    fn remove_fabric(&self, node: NodeId, fabric: FabricIndex) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.remove_fabric(node, fabric)
    }

    fn update_fabric_label(&self, node: NodeId, label: String) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.update_fabric_label(node, label)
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

    fn set_group_key(&self, group: GroupId, key: GroupKey) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.set_group_key(group, key)
    }

    fn invoke_group(
        &self,
        group: GroupId,
        command: GroupCommand,
        fields: Value,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            match self.inner.invoke_group(group, command, fields).await {
                Err(Error::UnknownGroup(_)) if self.fault == Fault::SendsWithoutTheKey => Ok(()),
                other => other,
            }
        })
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

    fn update(
        &self,
        node: NodeId,
        request: UpdateRequest,
    ) -> BoxFuture<'_, Result<UpdateEnd, Error>> {
        Box::pin(async move {
            let version = request.version;
            match self.inner.update(node, request).await {
                Ok(UpdateEnd::TransferBroken { .. })
                    if self.fault == Fault::CallsABrokenTransferDone =>
                {
                    Ok(UpdateEnd::Updated { version })
                }
                other => other,
            }
        })
    }

    fn cancel_update(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            match self.inner.cancel_update(node).await {
                Err(Error::UpdateNotCancellable(_)) if self.fault == Fault::CancelsTooLate => {
                    Ok(())
                }
                other => other,
            }
        })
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
