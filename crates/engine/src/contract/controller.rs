//! The engine-agnostic suite of the controller contract: what every implementation of
//! [`ControllerEngine`] must pass.
//!
//! The suite is written against the facade only and knows no engine. Each case pins one of the
//! rules listed in the [`controller`](crate::controller) module documentation and says which in
//! its own documentation.
//!
//! A controller is tested against devices, so the suite asks the implementation for more than
//! an engine: a [`ControllerFixture`] is one world for one case, an engine that has never
//! started a controller plus the means to put devices on its network. A fake engine simulates
//! the devices; an engine with a Matter stack starts real ones in the same process or next to
//! it.
//!
//! # The node
//!
//! A controller lives on the node its engine runs, and keeps its fabric in that node's
//! storage. The suite therefore asks the fixture to start that node
//! ([`ControllerFixture::start_node`]) with the storage of the case before it starts the
//! controller, and stops it after the controller: [`start_controller`] and [`stop_and_drain`]
//! do both, and a [`StartedController`] holds the two handles.
//!
//! # The light
//!
//! Every device the suite asks for is the same small on/off light, which every Matter stack can
//! provide. The cases rely on exactly this of it:
//!
//! - It is on the network, commissionable and on no fabric when the fixture returns it.
//! - An endpoint ([`DeviceUnderControl::endpoint`]) carries the On/Off cluster (`0x0006`) with
//!   the attribute `OnOff` (`0x0000`, a boolean, `false` at first) and the commands `Off`
//!   (`0x00`), `On` (`0x01`) and `Toggle` (`0x02`) with their standard meaning. `OnOff` cannot
//!   be written.
//! - The root endpoint carries Basic Information (`0x0028`) with a writable `NodeLabel`
//!   (`0x0005`, a string) and Administrator Commissioning (`0x003C`) whose command
//!   `OpenCommissioningWindow` (`0x00`) needs a timed interaction. Both are mandatory on every
//!   Matter node.
//! - The root endpoint also carries Operational Credentials (`0x003E`) with the list of
//!   fabrics, and Administrator Commissioning opens and revokes an enhanced window. Both are
//!   mandatory on every Matter node too.
//! - The device has no cluster `0xFFF1_FC00` (a manufacturer-specific id of the test vendor), no
//!   endpoint `0xFFF0`, and no attribute or command `0x3FFF` in On/Off.
//!
//! # Bluetooth
//!
//! The rule "Bluetooth is a second way to a device, and optional" needs a radio and devices
//! that are not on the network. A fixture whose engine has Bluetooth hands out both
//! ([`ControllerFixture::bluetooth`]): a [`BluetoothUnderTest`] puts lights in radio range
//! ([`BluetoothLight`], the same small light), knows the networks of its world and can take
//! the radio away. The radio is never a real one: nothing of the suite reaches the Bluetooth
//! of the machine it runs on. For an engine without Bluetooth the cases check what the rule
//! says about such an engine, and nothing else.
//!
//! # Updates
//!
//! The rule "a device is updated on request, one node and one version at a time" needs devices that take a firmware update.
//! A fixture whose engine gives updates hands them out ([`ControllerFixture::updates`]): an
//! [`UpdatableLight`] is the small light with an OTA Software Update Requestor and a
//! `SoftwareVersion`, and what it does with an update it is told about is chosen when it is
//! put on the network ([`UpdateBehaviour`]). The images are built by the cases themselves
//! (`TestImage` of the test helpers) for what the light says it runs. For an
//! engine without updates the cases check that it says so.
//!
//! # Time
//!
//! Some rules are about time passing: the liveness of a subscription, a commissioning that can
//! be cancelled. The cases never sleep themselves; where time has to pass they call
//! [`ControllerFixture::pass_time`] and look again. An engine on a real network lets the time
//! pass (the default sleeps); a fake engine with a clock of its own moves that clock, so the
//! suite takes no time there. Every wait is bounded by [`ControllerUnderTest::timeout`].
//!
//! # Running the suite against an engine
//!
//! Implement [`ControllerUnderTest`], [`ControllerFixture`] and [`DeviceUnderControl`], then
//! expand [`controller_contract_tests!`](crate::controller_contract_tests) with an expression
//! that builds the implementation. The macro expands to one `#[test]` per case, named like the
//! case. Every case is also a `pub fn`, and [`CONTROLLER_CASES`] lists them with their names.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};
use core::time::Duration;
use std::thread;
use std::time::Instant;

use super::block_on_within;
pub use super::controller_cases::{
    accepted_findings_are_reported, another_administrator_joins_through_the_window_and_is_removed,
    attestation_findings_are_rejected_by_default_and_named,
    bluetooth_cancel_in_every_step_leaves_nothing_behind,
    bluetooth_commissioning_gives_the_device_its_network,
    bluetooth_device_that_is_not_there_is_not_found,
    bluetooth_that_is_not_available_is_named_and_the_network_goes_on,
    cancelled_commissioning_leaves_the_device_commissionable,
    commissioning_failure_names_the_step_and_hides_the_code, commissioning_reports_steps_in_order,
    contradicting_identity_is_refused, controller_capacity_matches_capabilities,
    controller_keys_are_namespaced, controller_lives_and_ends_with_its_node,
    controller_start_stop_restart_keeps_the_fabric, controller_stop_ends_event_stream,
    decommission_removes_the_controller_from_the_device,
    device_of_another_administrator_is_joined_through_its_window,
    discovery_finds_commissionable_devices, fabric_label_is_set_and_a_conflict_is_refused,
    forget_drops_subscriptions_silently, group_command_needs_the_key_of_the_group,
    group_command_reaches_the_members_and_nobody_else, group_keys_go_with_the_fabric,
    invalid_pairing_code_is_refused_without_leaking_it,
    invoke_changes_the_device_and_reports_statuses, malformed_requests_are_refused,
    missing_network_credentials_are_refused_before_the_fabric,
    read_reports_values_and_statuses_per_path, refused_network_is_named_and_rolled_back,
    removed_controller_fabric_comes_back, restarted_device_is_announced,
    second_controller_start_is_already_running, subscription_primes_then_follows_changes,
    timed_invoke_is_honoured, unreachable_node_does_not_block_others,
    unsubscribe_ends_reports_without_a_loss, vanished_device_loses_the_subscription_once,
    wildcard_read_reports_only_what_exists, window_opens_with_fresh_codes_and_closes,
    write_reports_a_status_per_path,
};
pub use super::update_cases::{
    broken_transfer_is_named_and_the_next_update_goes_on,
    device_that_cannot_take_an_update_is_named, device_that_keeps_its_version_is_named,
    device_that_waits_prolongs_the_update, failing_image_source_is_named,
    image_that_does_not_fit_is_refused_before_anything_is_offered, refusing_device_is_named,
    silent_device_ends_as_no_answer, stopped_controller_interrupts_the_update,
    subscriptions_of_other_nodes_go_on_during_a_transfer,
    update_is_cancelled_until_the_device_applies_it, update_is_offered_to_its_node_only,
    update_reports_steps_in_order_and_the_new_version,
};
use crate::controller::{
    AttestationFindingKind, AttestationPolicy, AttestationTrust, AttributeWrite, CommandPath,
    CommissionedNode, ConcreteAttributePath, ControllerEngine, ControllerEvent, ControllerIdentity,
    ControllerRunning, GroupKey, InvokeResult, NetworkCredentials, NetworkKind, PairingTarget,
};
use crate::engine::StopReason;
use crate::error::Error;
use crate::id::{
    AttributeId, ClusterId, CommandId, EndpointId, GroupId, NodeId, ROOT_ENDPOINT, VendorId,
};
use crate::storage::{MemoryStorage, Storage};
use crate::update::DeviceFirmware;
use crate::value::Value;

/// How much time a case lets pass between two looks at something it waits for.
pub const TIME_STEP: Duration = Duration::from_millis(250);

/// A controller engine implementation as the suite sees it.
pub trait ControllerUnderTest: Sync {
    /// A fresh world for one case: an engine that has never started a controller, and no
    /// devices yet.
    fn fixture(&self) -> Box<dyn ControllerFixture>;

    /// How long a case waits for a request, an event or a condition before it fails. The
    /// default suits real devices: commissioning and a liveness timeout take seconds there.
    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }

    /// How long a case may take as a whole. A case that has not ended by then fails, also
    /// when the engine blocks it where it waits without a timeout (dropping a node, for
    /// example). By default five of the waits above.
    fn case_limit(&self) -> Duration {
        self.timeout() * 5
    }

    /// What the engine can say about itself when a case is given up at its limit, for the
    /// failure message; nothing by default.
    fn diagnostics(&self) -> String {
        String::new()
    }
}

/// One world for one case: the engine and the devices on its network.
pub trait ControllerFixture {
    /// The engine. Every call returns the same engine.
    fn engine(&self) -> &dyn ControllerEngine;

    /// The identity every case starts the controller with; by default fabric `1` of the test
    /// vendor with the controller as node `0x1B669`.
    fn identity(&self) -> ControllerIdentity {
        ControllerIdentity {
            fabric_id: 1,
            node_id: NodeId::new(0x0001_B669),
            vendor_id: VendorId::new(0xFFF1),
            fabric_label: String::from("contract"),
        }
    }

    /// What the controller trusts when it attests the fixture's devices; nothing by default.
    fn trust(&self) -> AttestationTrust {
        AttestationTrust::default()
    }

    /// A fresh storage; an in-memory storage by default.
    fn storage(&self) -> Arc<dyn Storage> {
        Arc::new(MemoryStorage::new())
    }

    /// Starts the node of the engine, the one the controller lives on, with `storage` as its
    /// storage. The node has no fabric but what the storage holds, and the fixture chooses
    /// everything else about it. The engine runs one node at a time; the suite stops a node
    /// before it starts the next.
    fn start_node(&self, storage: Arc<dyn Storage>) -> Box<dyn NodeUnderController>;

    /// Puts a new light (see the module documentation) on the network.
    fn light(&self) -> Box<dyn DeviceUnderControl>;

    /// A light whose commissioning takes long enough to be cancelled after its first step.
    /// The default is [`light`](ControllerFixture::light), which suits real devices; a fake
    /// that commissions at once returns a slowed one, whose commissioning goes on as
    /// [`pass_time`](ControllerFixture::pass_time) is called.
    fn slow_light(&self) -> Box<dyn DeviceUnderControl> {
        self.light()
    }

    /// A light as [`light`](ControllerFixture::light) whose endpoint can be made a member of
    /// groups ([`DeviceUnderControl::join_group`]) and that a command for a group reaches.
    /// The default is the light every case gets.
    fn group_light(&self) -> Box<dyn DeviceUnderControl> {
        self.light()
    }

    /// Whether a message for a group gets from the engine under test to the lights of this
    /// fixture. A fixture on a real network says `false` where it has none of its own to
    /// send multicasts on: the cases then show everything but the delivery, and take "no
    /// usable network" for "sent". The default is `true`.
    fn carries_group_messages(&self) -> bool {
        true
    }

    /// Another administrator on the fixture's network: a controller with a fabric of its own,
    /// which is not the engine under test's and whose vendor id and fabric id differ from
    /// those of [`identity`](ControllerFixture::identity). It administers no device yet.
    fn other_admin(&self) -> Box<dyn OtherAdmin>;

    /// Lets `duration` pass for the engine and the devices. The default sleeps.
    fn pass_time(&self, duration: Duration) {
        thread::sleep(duration);
    }

    /// The Bluetooth of this world, for an engine that has it: a radio that is no real one,
    /// and the lights in its range. `None`, the default, for an engine without Bluetooth.
    fn bluetooth(&self) -> Option<Box<dyn BluetoothUnderTest + '_>> {
        None
    }

    /// The devices of this world that take firmware updates, for an engine that gives them.
    /// `None`, the default, for an engine without updates.
    fn updates(&self) -> Option<Box<dyn UpdatesUnderTest + '_>> {
        None
    }
}

/// What an [`UpdatableLight`] does with an update it is told about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateBehaviour {
    /// It asks for the update, fetches the image, applies it and comes back with the new
    /// version.
    Takes,
    /// It takes the announcement and never asks, unless the case makes it
    /// ([`UpdatableLight::asks_for_update`]); it fetches nothing.
    Ignores,
    /// It refuses the announcement.
    Refuses,
    /// Its requestor says that no update is possible now (`UpdatePossible` is false).
    NotPossible,
    /// Its requestor says that it is at work on an update of its own.
    Busy,
    /// It asks, then waits for its user longer than [`USER_PATIENCE`] and less than twice
    /// that, saying so when it is asked for its state, and then goes on as
    /// [`Takes`](UpdateBehaviour::Takes).
    AsksUser,
    /// It begins to fetch the image and ends the transfer itself before the end.
    Breaks,
    /// It begins to fetch the image and stops without a word before the end, and goes on
    /// saying that it downloads.
    Stalls,
    /// It fetches the image, is told to apply it and comes back with the version it had.
    KeepsVersion,
    /// It is told to apply the image and is gone from the network.
    Vanishes,
}

/// How long the cases wait for a light that asks its user
/// ([`UpdateBehaviour::AsksUser`]) before they ask it what it does.
pub const USER_PATIENCE: Duration = Duration::from_secs(2);

/// The devices of a world that take firmware updates.
pub trait UpdatesUnderTest {
    /// Puts a new light on the network that takes updates: the light of the module
    /// documentation, commissionable, with an OTA Software Update Requestor cluster
    /// (`0x002A`) and with `VendorID`, `ProductID` and `SoftwareVersion` in its Basic
    /// Information. Its software version is at least 1 and far below `u32::MAX`.
    fn light(&self, behaviour: UpdateBehaviour) -> Box<dyn UpdatableLight>;
}

/// A light that takes firmware updates.
pub trait UpdatableLight {
    /// The light as every other device of the suite.
    fn device(&self) -> &dyn DeviceUnderControl;

    /// What the device itself says it is and runs at this moment.
    fn firmware(&self) -> DeviceFirmware;

    /// The device asks the controller's node for an update by itself, as devices do from
    /// time to time, and does not fetch what it is offered: the software version it is
    /// offered, `None` for "not available". The device is commissioned.
    fn asks_for_update(&self) -> Option<u32>;
}

/// What a light that is commissioned over Bluetooth is on the network with afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LightNetwork {
    /// It joins a Wi-Fi network with credentials.
    Wifi,
    /// It joins a Thread network with credentials.
    Thread,
    /// It has a cable and needs no credentials.
    Cable,
}

impl LightNetwork {
    /// The kind of network the light needs credentials for, if any.
    #[must_use]
    pub const fn kind(self) -> Option<NetworkKind> {
        match self {
            Self::Wifi => Some(NetworkKind::Wifi),
            Self::Thread => Some(NetworkKind::Thread),
            Self::Cable => None,
        }
    }
}

/// The Bluetooth of a fixture: the radio of the engine under test and what is in its range.
pub trait BluetoothUnderTest {
    /// Puts a new light (see the module documentation) in radio range: commissionable, on
    /// no fabric and, unless it has a cable, on no network.
    fn light(&self, network: LightNetwork) -> Box<dyn BluetoothLight>;

    /// A light whose commissioning takes long enough to be cancelled in each of its steps.
    /// The default is [`light`](BluetoothUnderTest::light), which suits real devices; a fake
    /// that commissions at once returns a slowed one, whose commissioning goes on as
    /// [`pass_time`](ControllerFixture::pass_time) is called.
    fn slow_light(&self, network: LightNetwork) -> Box<dyn BluetoothLight> {
        self.light(network)
    }

    /// The credentials of this world's network of `kind`: a light that is given them joins
    /// the network the engine is on.
    fn network(&self, kind: NetworkKind) -> NetworkCredentials;

    /// Credentials of a network of `kind` that a light of this world cannot join: it takes
    /// them and fails to connect.
    fn refused_network(&self, kind: NetworkKind) -> NetworkCredentials;

    /// Takes the radio's adapter away, as pulling a USB adapter does.
    fn unplug(&self);

    /// Gives the adapter back.
    fn plug(&self);

    /// Whether the radio is idle: it does not scan and is connected to nothing.
    fn is_idle(&self) -> bool;
}

/// A light in radio range: the suite's hand on the device itself.
pub trait BluetoothLight {
    /// How a controller finds and authenticates the device.
    fn pairing_target(&self) -> PairingTarget;

    /// As [`DeviceUnderControl::attestation_findings`].
    fn attestation_findings(&self) -> Vec<AttestationFindingKind>;

    /// The endpoint that carries the On/Off cluster.
    fn endpoint(&self) -> EndpointId;

    /// Whether the device holds anything of a fabric: a root certificate or an operational
    /// certificate, whether its commissioning was completed or not.
    fn holds_fabric_material(&self) -> bool;
}

/// The node a controller lives on, as the suite sees it: something to stop.
pub trait NodeUnderController {
    /// Stops the node and returns once it has stopped. A controller that still runs on it
    /// stops with it.
    fn stop(&self);

    /// Has an administrator of another fabric of the node remove the controller's fabric
    /// from the node, as that administrator may, and returns once the node has done it.
    fn lose_controller_fabric(&self);
}

/// A controller the suite started, with the node it lives on.
///
/// It dereferences to the controller, so a case calls the controller's methods on it.
pub struct StartedController {
    controller: Box<dyn ControllerRunning>,
    node: Box<dyn NodeUnderController>,
}

impl StartedController {
    /// The node the controller lives on.
    #[must_use]
    pub fn node(&self) -> &dyn NodeUnderController {
        &*self.node
    }
}

impl core::ops::Deref for StartedController {
    type Target = dyn ControllerRunning;

    fn deref(&self) -> &Self::Target {
        &*self.controller
    }
}

/// A device of a fixture: the suite's hand on the device itself, beside the controller.
pub trait DeviceUnderControl {
    /// How a controller finds and authenticates the device.
    fn pairing_target(&self) -> PairingTarget;

    /// The device's 12-bit discriminator.
    fn discriminator(&self) -> u16;

    /// The kinds of findings an attestation check has on this device under the fixture's
    /// [`trust`](ControllerFixture::trust), each once; empty for a device that attests
    /// cleanly. A device with test certificates names them here, and the suite checks that
    /// the engine finds exactly these.
    fn attestation_findings(&self) -> Vec<AttestationFindingKind>;

    /// The endpoint that carries the On/Off cluster.
    fn endpoint(&self) -> EndpointId;

    /// The `OnOff` value the device holds.
    fn on_off(&self) -> bool;

    /// Changes `OnOff` on the device itself, as a press of its button would.
    fn set_on_off(&self, on: bool);

    /// Makes the light's endpoint a member of `group` and gives the device `key` for it, as
    /// the administrator of the fabric does. `controller` commissioned the device as `node`.
    /// A device that is a member of a group already gets the new one in place of it.
    ///
    /// The default does it over the wire, as a product does
    /// ([`join_group_over_the_wire`]); a device without the clusters for it overrides this.
    fn join_group(
        &self,
        eut: &dyn ControllerUnderTest,
        controller: &dyn ControllerRunning,
        node: NodeId,
        group: GroupId,
        key: &GroupKey,
    ) {
        join_group_over_the_wire(eut.timeout(), controller, node, self.endpoint(), group, key);
    }

    /// Takes the device off the network without telling anyone; it keeps its state.
    fn disconnect(&self);

    /// Puts the device back on the network after [`disconnect`](Self::disconnect).
    fn reconnect(&self);

    /// Restarts the device; it comes back on the network and announces itself.
    fn restart(&self);
}

/// Another administrator of a fixture: the suite's hand on a second controller with its own
/// fabric, with which it shares a device with the controller under test. It administers one
/// device at most, the one it joined.
pub trait OtherAdmin {
    /// The vendor id it names as the administrator of its fabric.
    fn vendor_id(&self) -> VendorId;

    /// The fabric id of its fabric.
    fn fabric_id(&self) -> u64;

    /// Commissions the device `target` names into its fabric and returns once the device is
    /// on it.
    ///
    /// # Errors
    ///
    /// What went wrong, when the device was not commissioned.
    fn join(&self, target: PairingTarget) -> Result<(), String>;

    /// Opens an enhanced commissioning window on the device it joined and returns how a
    /// controller finds and authenticates the device through it.
    fn open_window(&self) -> PairingTarget;

    /// Names its own fabric on the device it joined `label`. `false` when the device did not
    /// take the label.
    fn set_fabric_label(&self, label: &str) -> bool;

    /// Switches the light on `endpoint` of the device it joined on or off over its own
    /// fabric. `false` when the device does not serve it, for example because its fabric was
    /// taken off the device.
    fn set_on_off(&self, endpoint: EndpointId, on: bool) -> bool;
}

/// One case of the suite: a function that panics when the engine breaks the rule it pins.
pub type ControllerCase = fn(&dyn ControllerUnderTest);

/// Every case of the suite with its name, in the order the
/// [`controller_contract_tests!`](crate::controller_contract_tests) macro expands them.
pub const CONTROLLER_CASES: &[(&str, ControllerCase)] = &[
    (
        "controller_lives_and_ends_with_its_node",
        controller_lives_and_ends_with_its_node,
    ),
    (
        "controller_start_stop_restart_keeps_the_fabric",
        controller_start_stop_restart_keeps_the_fabric,
    ),
    (
        "second_controller_start_is_already_running",
        second_controller_start_is_already_running,
    ),
    (
        "contradicting_identity_is_refused",
        contradicting_identity_is_refused,
    ),
    (
        "controller_keys_are_namespaced",
        controller_keys_are_namespaced,
    ),
    (
        "controller_stop_ends_event_stream",
        controller_stop_ends_event_stream,
    ),
    (
        "discovery_finds_commissionable_devices",
        discovery_finds_commissionable_devices,
    ),
    (
        "commissioning_reports_steps_in_order",
        commissioning_reports_steps_in_order,
    ),
    (
        "attestation_findings_are_rejected_by_default_and_named",
        attestation_findings_are_rejected_by_default_and_named,
    ),
    (
        "accepted_findings_are_reported",
        accepted_findings_are_reported,
    ),
    (
        "invalid_pairing_code_is_refused_without_leaking_it",
        invalid_pairing_code_is_refused_without_leaking_it,
    ),
    (
        "commissioning_failure_names_the_step_and_hides_the_code",
        commissioning_failure_names_the_step_and_hides_the_code,
    ),
    (
        "cancelled_commissioning_leaves_the_device_commissionable",
        cancelled_commissioning_leaves_the_device_commissionable,
    ),
    (
        "read_reports_values_and_statuses_per_path",
        read_reports_values_and_statuses_per_path,
    ),
    (
        "wildcard_read_reports_only_what_exists",
        wildcard_read_reports_only_what_exists,
    ),
    (
        "write_reports_a_status_per_path",
        write_reports_a_status_per_path,
    ),
    (
        "invoke_changes_the_device_and_reports_statuses",
        invoke_changes_the_device_and_reports_statuses,
    ),
    ("timed_invoke_is_honoured", timed_invoke_is_honoured),
    (
        "malformed_requests_are_refused",
        malformed_requests_are_refused,
    ),
    (
        "subscription_primes_then_follows_changes",
        subscription_primes_then_follows_changes,
    ),
    (
        "unsubscribe_ends_reports_without_a_loss",
        unsubscribe_ends_reports_without_a_loss,
    ),
    (
        "vanished_device_loses_the_subscription_once",
        vanished_device_loses_the_subscription_once,
    ),
    (
        "restarted_device_is_announced",
        restarted_device_is_announced,
    ),
    (
        "unreachable_node_does_not_block_others",
        unreachable_node_does_not_block_others,
    ),
    (
        "decommission_removes_the_controller_from_the_device",
        decommission_removes_the_controller_from_the_device,
    ),
    (
        "forget_drops_subscriptions_silently",
        forget_drops_subscriptions_silently,
    ),
    (
        "controller_capacity_matches_capabilities",
        controller_capacity_matches_capabilities,
    ),
    (
        "window_opens_with_fresh_codes_and_closes",
        window_opens_with_fresh_codes_and_closes,
    ),
    (
        "another_administrator_joins_through_the_window_and_is_removed",
        another_administrator_joins_through_the_window_and_is_removed,
    ),
    (
        "device_of_another_administrator_is_joined_through_its_window",
        device_of_another_administrator_is_joined_through_its_window,
    ),
    (
        "removed_controller_fabric_comes_back",
        removed_controller_fabric_comes_back,
    ),
    (
        "fabric_label_is_set_and_a_conflict_is_refused",
        fabric_label_is_set_and_a_conflict_is_refused,
    ),
    (
        "group_command_needs_the_key_of_the_group",
        group_command_needs_the_key_of_the_group,
    ),
    (
        "group_command_reaches_the_members_and_nobody_else",
        group_command_reaches_the_members_and_nobody_else,
    ),
    (
        "group_keys_go_with_the_fabric",
        group_keys_go_with_the_fabric,
    ),
    (
        "bluetooth_commissioning_gives_the_device_its_network",
        bluetooth_commissioning_gives_the_device_its_network,
    ),
    (
        "bluetooth_that_is_not_available_is_named_and_the_network_goes_on",
        bluetooth_that_is_not_available_is_named_and_the_network_goes_on,
    ),
    (
        "bluetooth_device_that_is_not_there_is_not_found",
        bluetooth_device_that_is_not_there_is_not_found,
    ),
    (
        "missing_network_credentials_are_refused_before_the_fabric",
        missing_network_credentials_are_refused_before_the_fabric,
    ),
    (
        "refused_network_is_named_and_rolled_back",
        refused_network_is_named_and_rolled_back,
    ),
    (
        "bluetooth_cancel_in_every_step_leaves_nothing_behind",
        bluetooth_cancel_in_every_step_leaves_nothing_behind,
    ),
    (
        "update_reports_steps_in_order_and_the_new_version",
        update_reports_steps_in_order_and_the_new_version,
    ),
    (
        "image_that_does_not_fit_is_refused_before_anything_is_offered",
        image_that_does_not_fit_is_refused_before_anything_is_offered,
    ),
    (
        "update_is_offered_to_its_node_only",
        update_is_offered_to_its_node_only,
    ),
    (
        "device_that_cannot_take_an_update_is_named",
        device_that_cannot_take_an_update_is_named,
    ),
    ("refusing_device_is_named", refusing_device_is_named),
    (
        "silent_device_ends_as_no_answer",
        silent_device_ends_as_no_answer,
    ),
    (
        "broken_transfer_is_named_and_the_next_update_goes_on",
        broken_transfer_is_named_and_the_next_update_goes_on,
    ),
    (
        "failing_image_source_is_named",
        failing_image_source_is_named,
    ),
    (
        "device_that_keeps_its_version_is_named",
        device_that_keeps_its_version_is_named,
    ),
    (
        "device_that_waits_prolongs_the_update",
        device_that_waits_prolongs_the_update,
    ),
    (
        "update_is_cancelled_until_the_device_applies_it",
        update_is_cancelled_until_the_device_applies_it,
    ),
    (
        "stopped_controller_interrupts_the_update",
        stopped_controller_interrupts_the_update,
    ),
    (
        "subscriptions_of_other_nodes_go_on_during_a_transfer",
        subscriptions_of_other_nodes_go_on_during_a_transfer,
    ),
];

/// Expands to one `#[test]` function per case of the controller contract suite.
///
/// The argument is an expression that builds the [`ControllerUnderTest`]; it is evaluated once
/// per test. The tests are named like the cases, so a failure names the rule that was broken.
///
/// ```ignore
/// matter_rs_engine::controller_contract_tests!(MyControllerUnderTest::new());
/// ```
#[macro_export]
macro_rules! controller_contract_tests {
    ($eut:expr) => {
        $crate::controller_contract_tests! {
            @cases $eut;
            controller_lives_and_ends_with_its_node,
            controller_start_stop_restart_keeps_the_fabric,
            second_controller_start_is_already_running,
            contradicting_identity_is_refused,
            controller_keys_are_namespaced,
            controller_stop_ends_event_stream,
            discovery_finds_commissionable_devices,
            commissioning_reports_steps_in_order,
            attestation_findings_are_rejected_by_default_and_named,
            accepted_findings_are_reported,
            invalid_pairing_code_is_refused_without_leaking_it,
            commissioning_failure_names_the_step_and_hides_the_code,
            cancelled_commissioning_leaves_the_device_commissionable,
            read_reports_values_and_statuses_per_path,
            wildcard_read_reports_only_what_exists,
            write_reports_a_status_per_path,
            invoke_changes_the_device_and_reports_statuses,
            timed_invoke_is_honoured,
            malformed_requests_are_refused,
            subscription_primes_then_follows_changes,
            unsubscribe_ends_reports_without_a_loss,
            vanished_device_loses_the_subscription_once,
            restarted_device_is_announced,
            unreachable_node_does_not_block_others,
            decommission_removes_the_controller_from_the_device,
            forget_drops_subscriptions_silently,
            controller_capacity_matches_capabilities,
            window_opens_with_fresh_codes_and_closes,
            another_administrator_joins_through_the_window_and_is_removed,
            device_of_another_administrator_is_joined_through_its_window,
            removed_controller_fabric_comes_back,
            fabric_label_is_set_and_a_conflict_is_refused,
            group_command_needs_the_key_of_the_group,
            group_command_reaches_the_members_and_nobody_else,
            group_keys_go_with_the_fabric,
            bluetooth_commissioning_gives_the_device_its_network,
            bluetooth_that_is_not_available_is_named_and_the_network_goes_on,
            bluetooth_device_that_is_not_there_is_not_found,
            missing_network_credentials_are_refused_before_the_fabric,
            refused_network_is_named_and_rolled_back,
            bluetooth_cancel_in_every_step_leaves_nothing_behind,
            update_reports_steps_in_order_and_the_new_version,
            image_that_does_not_fit_is_refused_before_anything_is_offered,
            update_is_offered_to_its_node_only,
            device_that_cannot_take_an_update_is_named,
            refusing_device_is_named,
            silent_device_ends_as_no_answer,
            broken_transfer_is_named_and_the_next_update_goes_on,
            failing_image_source_is_named,
            device_that_keeps_its_version_is_named,
            device_that_waits_prolongs_the_update,
            update_is_cancelled_until_the_device_applies_it,
            stopped_controller_interrupts_the_update,
            subscriptions_of_other_nodes_go_on_during_a_transfer,
        }
    };
    (@cases $eut:expr; $($case:ident),* $(,)?) => {
        $(
            #[test]
            fn $case() {
                let limit = $crate::contract::controller::ControllerUnderTest::case_limit(&$eut);
                $crate::contract::run_case_within(
                    stringify!($case),
                    limit,
                    || $crate::contract::controller::ControllerUnderTest::diagnostics(&$eut),
                    || {
                        let under_test = $eut;
                        let under_test: &dyn $crate::contract::controller::ControllerUnderTest =
                            &under_test;
                        $crate::contract::controller::$case(under_test);
                    },
                );
            }
        )*
    };
}

/// Runs a request to completion within the timeout of `eut`, without letting time pass for
/// the fixture.
///
/// # Panics
///
/// When the engine does not answer in time.
pub fn run<T>(eut: &dyn ControllerUnderTest, future: impl Future<Output = T>) -> T {
    block_on_within(future, eut.timeout())
}

/// Runs a request to completion, letting time pass for the fixture in steps of [`TIME_STEP`]
/// while it is pending: for requests whose answer depends on time passing.
///
/// # Panics
///
/// When the request is not complete within the timeout of `eut`.
pub fn run_passing_time<T>(
    eut: &dyn ControllerUnderTest,
    fixture: &dyn ControllerFixture,
    future: impl Future<Output = T>,
) -> T {
    let timeout = eut.timeout();
    let deadline = Instant::now() + timeout;
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        assert!(
            Instant::now() < deadline,
            "the engine did not answer within {timeout:?}"
        );
        fixture.pass_time(TIME_STEP);
    }
}

/// Starts the node of `fixture` with the given storage and the controller on it, with the
/// fixture's parameters.
///
/// # Panics
///
/// When the engine refuses to start or does not answer within the timeout.
pub fn start_controller(
    eut: &dyn ControllerUnderTest,
    fixture: &dyn ControllerFixture,
    storage: Arc<dyn Storage>,
) -> StartedController {
    let node = fixture.start_node(storage);
    let controller = run(
        eut,
        fixture
            .engine()
            .start_controller(fixture.identity(), fixture.trust()),
    )
    .expect("the controller starts");
    StartedController { controller, node }
}

/// The policy that accepts exactly what an attestation check finds on `device`.
#[must_use]
pub fn accepting_policy(device: &dyn DeviceUnderControl) -> AttestationPolicy {
    AttestationPolicy::accepting(device.attestation_findings())
}

/// Commissions `device` as `node` with the policy that accepts its findings.
///
/// # Panics
///
/// When the commissioning fails or does not finish within the timeout.
pub fn commission(
    eut: &dyn ControllerUnderTest,
    fixture: &dyn ControllerFixture,
    controller: &dyn ControllerRunning,
    device: &dyn DeviceUnderControl,
    node: NodeId,
) -> CommissionedNode {
    run_passing_time(
        eut,
        fixture,
        controller.commission(device.pairing_target(), node, accepting_policy(device)),
    )
    .expect("the device is commissioned")
}

/// Pulls events, letting time pass while there is none, until one fits `wanted`. Returns the
/// events that came before it and the event itself.
///
/// # Panics
///
/// When no fitting event arrives within the timeout of `eut`, or the event stream ends.
pub fn wait_for_event(
    eut: &dyn ControllerUnderTest,
    fixture: &dyn ControllerFixture,
    controller: &dyn ControllerRunning,
    wanted: impl Fn(&ControllerEvent) -> bool,
) -> (Vec<ControllerEvent>, ControllerEvent) {
    let mut before = Vec::new();
    loop {
        let event = run_passing_time(eut, fixture, controller.next_event())
            .unwrap_or_else(|error| panic!("the event stream ended ({error}) after {before:?}"));
        if wanted(&event) {
            return (before, event);
        }
        before.push(event);
    }
}

/// Lets time pass for the fixture in steps of [`TIME_STEP`] until `reached` says yes.
///
/// # Panics
///
/// When it does not within the timeout of `eut`; the message names `what` was waited for.
pub fn wait_until(
    eut: &dyn ControllerUnderTest,
    fixture: &dyn ControllerFixture,
    what: &str,
    reached: impl Fn() -> bool,
) {
    let timeout = eut.timeout();
    let deadline = Instant::now() + timeout;
    while !reached() {
        assert!(Instant::now() < deadline, "{what}: not within {timeout:?}");
        fixture.pass_time(TIME_STEP);
    }
}

/// [`block_on_within`] with the timeout first, for requests that are long to write.
fn within<T>(timeout: Duration, future: impl Future<Output = T>) -> T {
    block_on_within(future, timeout)
}

/// Makes `endpoint` of `node` a member of `group` with `key`, with the requests a product
/// sends for it: the key set and the key map to the Group Key Management cluster, `AddGroup`
/// to the Groups cluster of the endpoint, and an access control entry that lets the group
/// operate the node. The key map and the group entries of the access control list are
/// replaced: the endpoint's node knows this one group afterwards.
///
/// # Panics
///
/// When the device refuses one of the requests or does not answer within `timeout`.
pub fn join_group_over_the_wire(
    timeout: Duration,
    controller: &dyn ControllerRunning,
    node: NodeId,
    endpoint: EndpointId,
    group: GroupId,
    key: &GroupKey,
) {
    const GROUP_KEY_MANAGEMENT: ClusterId = ClusterId::new(0x003F);
    const GROUP_KEY_MAP: AttributeId = AttributeId::new(0x0000);
    const KEY_SET_WRITE: CommandId = CommandId::new(0x00);
    const GROUPS: ClusterId = ClusterId::new(0x0004);
    const ADD_GROUP: CommandId = CommandId::new(0x00);
    const ACCESS_CONTROL: ClusterId = ClusterId::new(0x001F);
    const ACL: AttributeId = AttributeId::new(0x0000);
    /// The fabric index of a fabric-scoped entry, which a device fills in itself.
    const FABRIC_INDEX: u64 = 254;
    const PRIVILEGE_OPERATE: u8 = 3;
    const AUTH_MODE_GROUP: u8 = 3;

    let key_set = Value::Struct(vec![(
        0,
        Value::Struct(vec![
            (0, Value::U16(key.key_set)),
            // Trust first.
            (1, Value::U8(0)),
            (2, Value::Octets(key.epoch_key.expose().to_vec())),
            (3, Value::U64(key.epoch_start)),
            (4, Value::Null),
            (5, Value::Null),
            (6, Value::Null),
            (7, Value::Null),
        ]),
    )]);
    let written = within(
        timeout,
        controller.invoke(
            node,
            CommandPath::new(ROOT_ENDPOINT, GROUP_KEY_MANAGEMENT, KEY_SET_WRITE),
            key_set,
            None,
        ),
    )
    .expect("the device is reached");
    assert!(written.is_success(), "KeySetWrite: {written:?}");

    let write = |cluster: ClusterId, attribute: AttributeId, value: Value, what: &str| {
        let path = ConcreteAttributePath::new(ROOT_ENDPOINT, cluster, attribute);
        let results = within(
            timeout,
            controller.write(node, vec![AttributeWrite::new(path, value)], None),
        )
        .expect("the device is reached");
        assert!(
            results.iter().all(|result| result.status.is_success()),
            "{what}: {results:?}"
        );
    };
    write(
        GROUP_KEY_MANAGEMENT,
        GROUP_KEY_MAP,
        Value::List(vec![Value::Struct(vec![
            (1, Value::U16(group.raw())),
            (2, Value::U16(key.key_set)),
        ])]),
        "the group key map",
    );

    let added = within(
        timeout,
        controller.invoke(
            node,
            CommandPath::new(endpoint, GROUPS, ADD_GROUP),
            Value::Struct(vec![
                (0, Value::U16(group.raw())),
                (1, Value::Utf8(String::new())),
            ]),
            None,
        ),
    )
    .expect("the device is reached");
    match &added {
        InvokeResult::Response { fields, .. } => {
            let status = match fields {
                Value::Struct(fields) => fields
                    .iter()
                    .find(|(tag, _)| *tag == 0)
                    .map(|(_, value)| value.clone()),
                _ => None,
            };
            assert_eq!(status, Some(Value::U8(0)), "AddGroup: {added:?}");
        }
        InvokeResult::Status(_) => panic!("AddGroup was answered without a response: {added:?}"),
    }

    // The entries the controller's fabric has on the device, without those for groups, and
    // one for this group.
    let acl = ConcreteAttributePath::new(ROOT_ENDPOINT, ACCESS_CONTROL, ACL);
    let reports =
        within(timeout, controller.read(node, vec![acl.into()])).expect("the device is reached");
    let mut entries: Vec<Value> = match reports.first().and_then(|report| report.value()) {
        Some(Value::List(entries)) => entries.clone(),
        other => panic!("the access control list was answered with {other:?}"),
    };
    let field = |entry: &Value, tag: u64| match entry {
        Value::Struct(fields) => fields
            .iter()
            .find(|(candidate, _)| *candidate == tag)
            .map(|(_, value)| value.clone()),
        _ => None,
    };
    entries.retain(|entry| field(entry, 2) != Some(Value::U8(AUTH_MODE_GROUP)));
    for entry in &mut entries {
        if let Value::Struct(fields) = entry {
            fields.retain(|(tag, _)| *tag != FABRIC_INDEX);
        }
    }
    entries.push(Value::Struct(vec![
        (1, Value::U8(PRIVILEGE_OPERATE)),
        (2, Value::U8(AUTH_MODE_GROUP)),
        (3, Value::List(vec![Value::U64(u64::from(group.raw()))])),
        (4, Value::Null),
    ]));
    write(
        ACCESS_CONTROL,
        ACL,
        Value::List(entries),
        "the access control list",
    );
}

/// Stops the controller and then its node, and returns every event that was still queued,
/// without the stop event; checks that [`ControllerEvent::Stopped`] with
/// [`StopReason::Requested`] is the last event and that the stream ends after it.
///
/// # Panics
///
/// When the stop fails, the stop event is missing or an event follows it.
pub fn stop_and_drain(
    eut: &dyn ControllerUnderTest,
    controller: &StartedController,
) -> Vec<ControllerEvent> {
    run(eut, controller.stop()).expect("the controller stops");
    let events = drain_stopped(eut, &**controller);
    controller.node.stop();
    events
}

/// Pulls the events of a controller that was stopped up to the stop event, which must be
/// [`ControllerEvent::Stopped`] with [`StopReason::Requested`] and the last one, and returns
/// those before it.
///
/// # Panics
///
/// When the stop event is missing or an event follows it.
pub fn drain_stopped(
    eut: &dyn ControllerUnderTest,
    controller: &dyn ControllerRunning,
) -> Vec<ControllerEvent> {
    let mut events = Vec::new();
    loop {
        match run(eut, controller.next_event()) {
            Ok(ControllerEvent::Stopped(reason)) => {
                assert_eq!(reason, StopReason::Requested, "the stop was requested");
                break;
            }
            Ok(event) => events.push(event),
            Err(error) => panic!("the event stream ended without a stop event: {error}"),
        }
    }
    assert_eq!(
        run(eut, controller.next_event()),
        Err(Error::NotRunning),
        "the stop event is the last event"
    );
    events
}

#[cfg(test)]
mod tests {
    use super::CONTROLLER_CASES;

    #[test]
    fn case_table_is_unique_and_named() {
        let mut names: Vec<&str> = CONTROLLER_CASES.iter().map(|(name, _)| *name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(
            names.len(),
            CONTROLLER_CASES.len(),
            "every case is listed once"
        );
        assert_eq!(CONTROLLER_CASES.len(), 54);
    }

    #[test]
    fn case_table_matches_the_macro() {
        // The macro lists the cases a second time; this keeps both lists the same.
        let source = include_str!("controller.rs");
        let macro_body = source
            .split("@cases $eut;")
            .nth(1)
            .expect("the macro's case list")
            .split('}')
            .next()
            .expect("the end of the case list");
        let listed: Vec<&str> = macro_body
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .collect();
        let table: Vec<&str> = CONTROLLER_CASES.iter().map(|(name, _)| *name).collect();
        assert_eq!(listed, table);
    }
}
