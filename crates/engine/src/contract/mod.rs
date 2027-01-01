//! The engine-agnostic test suite: what every implementation of the engine contract must pass.
//!
//! The suite is written against the facade only ([`Engine`], [`Running`], [`Event`], the
//! descriptions and the storage contract) and knows no engine. The fake engine runs it, the
//! rs-matter engine runs it, and an engine written later runs it as well: an implementation is
//! accepted when every case is green. Each case pins one of the rules listed in the
//! [`engine`](crate::engine) module documentation and says which in its own documentation.
//!
//! The suite covers what can be shown in process, without a Matter client: the node lifecycle,
//! the endpoint rules, attribute and event paths, commissioning windows, factory reset, the
//! storage namespace and the handling of secrets. Where a rule is about what the engine serves
//! itself (the Descriptor's semantic tags, the Groups cluster), the case looks at it through
//! [`EngineUnderTest::read_attribute`], an in-process view each implementation provides; whether
//! a value is reported shows in [`EngineUnderTest::data_version`].
//! Everything else a client sees (reads over the wire, subscription reports, the status of a
//! command or a write) belongs to the client-driven scenarios of the interop harness and is not
//! here.
//!
//! # Running the suite against an engine
//!
//! 1. Implement [`EngineUnderTest`]: [`EngineUnderTest::engine`] returns a fresh engine; the
//!    other methods have defaults (the development identity with passcode `20202021` and
//!    discriminator `3840`, an ephemeral port on every interface, test attestation, a fresh
//!    in-memory storage, aggregator endpoint 1, a ten-second timeout for events) that an
//!    implementation overrides where it must, for example to name the network interface.
//!    [`EngineUnderTest::read_attribute`] and [`EngineUnderTest::data_version`] have no useful
//!    default: the cases that look at served values and at what is reported fail until the
//!    implementation provides them.
//! 2. Expand [`contract_tests!`](crate::contract_tests) with an expression that builds the implementation. The macro
//!    expands to one `#[test]` per case, named like the case, so that a failing run names the
//!    rule that was broken.
//!
//! ```ignore
//! use matter_rs_engine::contract::EngineUnderTest;
//! use matter_rs_engine::Engine;
//!
//! struct MyEngineUnderTest;
//!
//! impl EngineUnderTest for MyEngineUnderTest {
//!     fn engine(&self) -> Box<dyn Engine> {
//!         Box::new(my_engine::MyEngine::new())
//!     }
//! }
//!
//! matter_rs_engine::contract_tests!(MyEngineUnderTest);
//! ```
//!
//! Every case is also a `pub fn` taking `&dyn EngineUnderTest`, and [`CASES`] lists them all
//! with their names, so that a harness can run them one by one (for example under
//! `catch_unwind`, to show that a broken engine fails).
//!
//! The controller side of the facade has a suite of its own in [`controller`], with the same
//! shape: a trait for the implementation under test, a table of cases and a macro.
//!
//! Every case starts its own node and stops it at the end; an engine that limits itself to one
//! node at a time is fine because the cases of one process may run in parallel only when each
//! case has its own engine, which [`EngineUnderTest::engine`] guarantees.

mod bluetooth_cases;
mod cases;
pub mod controller;
mod controller_cases;
pub mod host_wifi;
mod host_wifi_cases;
mod self_update_cases;
mod update_cases;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll};
use core::time::Duration;
use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};
use std::task::{Wake, Waker};
use std::thread::{self, Thread};
use std::time::Instant;

pub use bluetooth_cases::{
    bluetooth_adapter_that_is_lost_is_named_and_comes_back,
    bluetooth_advertising_follows_the_network_of_the_host,
    bluetooth_advertising_follows_the_window, bluetooth_advertising_is_off_unless_asked_for,
};
pub use cases::{
    a_verifier_in_place_of_the_passcode, basic_window_open_close_are_events,
    capacity_matches_capabilities, commissioning_state_readable, duplicate_endpoint_rejected,
    endpoint_can_be_re_added, endpoints_ready_at_any_time, engine_keys_are_namespaced,
    errors_never_contain_the_passcode, factory_reset_reopens_window_and_clears_engine_keys,
    global_attribute_in_list_rejected, groups_are_served_where_asked_or_refused,
    groups_cluster_in_list_rejected, manage_write_of_unlisted_attribute_rejected,
    missing_initial_value_rejected, pairing_info_redacted_and_stable,
    remove_cascades_to_composed_parts, respond_unknown_correlation_rejected,
    second_start_is_already_running, set_attribute_on_unknown_path_rejected,
    set_attributes_is_atomic, set_reachable_on_bridged_endpoint, start_stop_restart,
    stop_ends_event_stream, tags_are_served_on_the_descriptor, unchanged_value_is_not_reported,
    unchanged_values_of_a_batch_are_not_reported, unknown_parent_rejected,
};
pub use host_wifi_cases::{
    a_host_with_a_network_is_offered_no_wifi, a_host_without_a_network_is_given_a_wifi,
    a_wifi_that_cannot_be_joined_leaves_the_host_as_it_was, host_wifi_is_off_unless_asked_for,
};
pub use self_update_cases::{
    self_update_fetches_and_applies_an_offered_image, self_update_is_off_unless_asked_for,
    self_update_providers_belong_to_their_fabric, self_update_refuses_what_was_not_offered,
};

use crate::engine::{Engine, Event, Running};
use crate::error::Error;
use crate::id::{AttributeId, ClusterId, EndpointId, ProductId, VendorId};
use crate::identity::{Attestation, NetworkConfig, NodeIdentity, NodeRole, PasscodeVerifier};
use crate::secret::Secret;
use crate::storage::{MemoryStorage, Storage, StorageError};
use crate::value::Value;
use core::fmt;

/// The passcode of the suite's default identity: the development passcode every Matter SDK
/// uses in its examples.
pub const DEFAULT_PASSCODE: u32 = 20_202_021;

/// The verifier of [`DEFAULT_PASSCODE`] for the salt `SPAKE2P Key Salt` and 1000 iterations: the
/// published test verifier of the Matter SDK (`CHIP_DEVICE_CONFIG_USE_TEST_SPAKE2P_VERIFIER`).
#[must_use]
pub fn default_passcode_verifier() -> PasscodeVerifier {
    PasscodeVerifier {
        verifier: Secret::new(alloc::vec![
            0xb9, 0x61, 0x70, 0xaa, 0xe8, 0x03, 0x34, 0x68, 0x84, 0x72, 0x4f, 0xe9, 0xa3, 0xb2,
            0x87, 0xc3, 0x03, 0x30, 0xc2, 0xa6, 0x60, 0x37, 0x5d, 0x17, 0xbb, 0x20, 0x5a, 0x8c,
            0xf1, 0xae, 0xcb, 0x35, 0x04, 0x57, 0xf8, 0xab, 0x79, 0xee, 0x25, 0x3a, 0xb6, 0xa8,
            0xe4, 0x6b, 0xb0, 0x9e, 0x54, 0x3a, 0xe4, 0x22, 0x73, 0x6d, 0xe5, 0x01, 0xe3, 0xdb,
            0x37, 0xd4, 0x41, 0xfe, 0x34, 0x49, 0x20, 0xd0, 0x95, 0x48, 0xe4, 0xc1, 0x82, 0x40,
            0x63, 0x0c, 0x4f, 0xf4, 0x91, 0x3c, 0x53, 0x51, 0x38, 0x39, 0xb7, 0xc0, 0x7f, 0xcc,
            0x06, 0x27, 0xa1, 0xb8, 0x57, 0x3a, 0x14, 0x9f, 0xcd, 0x1f, 0xa4, 0x66, 0xcf,
        ]),
        salt: b"SPAKE2P Key Salt".to_vec(),
        iterations: 1000,
    }
}

/// The discriminator of the suite's default identity.
pub const DEFAULT_DISCRIMINATOR: u16 = 3840;

/// An engine implementation as the suite sees it.
///
/// [`engine`](EngineUnderTest::engine) is the only required method; it must return a fresh
/// engine every time, so that cases can run in parallel and a restart case can start the same
/// engine twice. The other methods supply what [`Engine::start`] needs and have defaults that
/// suit an engine without network requirements.
pub trait EngineUnderTest: Sync {
    /// A fresh engine that has never started a node.
    fn engine(&self) -> Box<dyn Engine>;

    /// The identity every case starts its node with. The default is the development identity;
    /// an override keeps the passcode and the discriminator, which some cases assert on.
    fn identity(&self) -> NodeIdentity {
        NodeIdentity {
            vendor_id: VendorId::new(0xFFF1),
            product_id: ProductId::new(0x8001),
            vendor_name: String::from("matter-rs"),
            product_name: String::from("Contract test node"),
            node_label: String::from("Contract test node"),
            serial_number: None,
            product: Default::default(),
            software_version: 1,
            software_version_string: String::from("0.0.0"),
            unique_id: String::from("contract-test"),
            setup: Secret::new(DEFAULT_PASSCODE).into(),
            discriminator: DEFAULT_DISCRIMINATOR,
        }
    }

    /// The network configuration: by default an ephemeral port on every interface, both
    /// families, so that many nodes can run at once.
    fn network(&self) -> NetworkConfig {
        NetworkConfig {
            port: 0,
            ..NetworkConfig::default()
        }
    }

    /// The attestation credentials; the test credentials by default.
    fn attestation(&self) -> Attestation {
        Attestation::Test
    }

    /// A fresh storage for one case; an in-memory storage by default.
    fn storage(&self) -> Arc<dyn Storage> {
        Arc::new(MemoryStorage::new())
    }

    /// The aggregator endpoint the bridge role uses; endpoint 1 by default.
    fn aggregator(&self) -> EndpointId {
        EndpointId::new(1)
    }

    /// How long a case waits for an event or for a request to complete before it fails.
    fn timeout(&self) -> Duration {
        Duration::from_secs(10)
    }

    /// The value the node of the engine [`engine`](EngineUnderTest::engine) returned last
    /// reports for an attribute, or `None` when it reports none (no such endpoint, cluster or
    /// attribute).
    ///
    /// This is the in-process view of what a client would read, used by the cases about what
    /// the engine serves itself: the Descriptor's `TagList` and `FeatureMap`. An implementation
    /// answers from the state its reads are answered from. The default panics, so that an
    /// implementation that does not provide the view fails those cases instead of passing them
    /// unchecked.
    ///
    /// # Panics
    ///
    /// The default always panics.
    fn read_attribute(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
    ) -> Option<Value> {
        panic!(
            "this engine under test offers no in-process read of endpoint {endpoint}, cluster              {cluster}, attribute {attribute}; implement EngineUnderTest::read_attribute"
        )
    }

    /// The data version of a cluster of the node of the engine
    /// [`engine`](EngineUnderTest::engine) returned last, or `None` when the endpoint or the
    /// cluster does not exist.
    ///
    /// This is the in-process view of whether subscribers are told of a value: a report and a
    /// new data version go together. The cases compare two versions of the same cluster and
    /// expect nothing of the number itself. The default panics, as that of
    /// [`read_attribute`](EngineUnderTest::read_attribute) does.
    ///
    /// # Panics
    ///
    /// The default always panics.
    fn data_version(&self, endpoint: EndpointId, cluster: ClusterId) -> Option<u32> {
        panic!(
            "this engine under test offers no in-process view of the data version of endpoint \
             {endpoint}, cluster {cluster}; implement EngineUnderTest::data_version"
        )
    }

    /// A fresh engine that advertises over Bluetooth on a simulated radio, for the cases
    /// about that; `None`, the default, for an engine that has no Bluetooth. Those cases
    /// then only check that the engine says so.
    fn advertising(&self) -> Option<AdvertisingFixture> {
        None
    }

    /// A fresh engine that sets up the Wi-Fi of a simulated host and advertises over
    /// Bluetooth on a simulated radio, with a commissioner in radio range, for the cases
    /// about that; `None`, the default, for an engine that cannot. Those cases then only
    /// check that the engine says so.
    fn host_wifi(&self) -> Option<HostWifiFixture> {
        None
    }

    /// A fresh engine whose node takes updates of its own software, with a provider of
    /// updates, for the cases about that; `None`, the default, for an engine that takes
    /// none. Those cases then only check that the engine says so.
    fn self_update(&self) -> Option<SelfUpdateFixture> {
        None
    }
}

/// An engine that was told that its node takes updates of its own software, with a provider
/// of updates as the suite sees it.
pub struct SelfUpdateFixture {
    /// A fresh engine whose node takes updates. The cases start it with the identity, the
    /// network and the attestation of the [`EngineUnderTest`], and once more with the next
    /// software version.
    pub engine: Box<dyn Engine>,
    /// A node that provides updates and is no administrator of the node yet.
    pub provider: Box<dyn ProviderUnderTest>,
    /// How long a case waits for a conversation between the node and the provider, and
    /// for what the provider does, before it fails.
    pub patience: Duration,
}

/// A node that provides updates to the node under test, as the suite sees it.
pub trait ProviderUnderTest {
    /// Commissions `node`, which is running and commissionable, into the fabric of the
    /// provider, and returns the provider as the node names it from then on. Called once,
    /// before anything else.
    fn join(&self, node: &dyn Running) -> crate::self_update::UpdateProvider;

    /// Writes itself as the default provider of its fabric on the node.
    fn become_default(&self);

    /// Has `image`, a whole image file for the node, from now on, in place of what it had,
    /// and announces itself to the node.
    fn offer(&self, image: Vec<u8>);

    /// Takes its offer back: it has nothing for the node any more, and the image it
    /// offered is not to be applied.
    fn withdraw(&self);

    /// Waits up to `patience` until the provider knows that the node runs the version it
    /// offered, and returns that version.
    fn saw_applied(&self, patience: Duration) -> Option<u32>;

    /// The state of its update the node shows to the provider right now, read as an
    /// administrator reads it; `None` when the node shows none.
    fn node_state(&self) -> Option<crate::update::RequestorState>;
}

/// An engine that was told to set up the Wi-Fi of its host, with that host, the radio it
/// advertises on and a commissioner, as the suite sees them.
pub struct HostWifiFixture {
    /// A fresh engine whose node sets up the Wi-Fi of `host` and advertises over Bluetooth.
    pub engine: Box<dyn Engine>,
    /// The host: a fresh one with a Wi-Fi interface, no network in range and no
    /// connection. Whether it has a network is what the engine goes by; the cable is
    /// [`AirUnderTest::set_host_network`] of `air`.
    pub host: Box<dyn host_wifi::SimulatedHost>,
    /// What a commissioner in radio range of the engine sees, and the cable of the host.
    pub air: Box<dyn AirUnderTest>,
    /// A commissioner in radio range that reaches the network of the host only once the
    /// host joined the Wi-Fi.
    pub commissioner: Box<dyn WifiCommissionerUnderTest>,
}

/// A commissioner that finds a node over Bluetooth and hands it a Wi-Fi, as the suite sees
/// it.
pub trait WifiCommissionerUnderTest {
    /// Commissions `node`, which is advertised over Bluetooth: finds it there, hands it the
    /// network `ssid` with `password`, has it join, and completes the commissioning on
    /// that network. A commissioning that fails is abandoned as a commissioner abandons
    /// it, and the reason is returned.
    ///
    /// # Errors
    ///
    /// Why the node was not commissioned.
    fn commission(&self, node: &dyn Running, ssid: &[u8], password: &[u8]) -> Result<(), String>;
}

/// An engine that was told to advertise over Bluetooth, with the radio it advertises on as
/// the suite sees it.
pub struct AdvertisingFixture {
    /// A fresh engine whose node advertises over Bluetooth while its commissioning window
    /// is open and its host has no network. The host of the fixture has none until
    /// [`AirUnderTest::set_host_network`] gives it one.
    pub engine: Box<dyn Engine>,
    /// What a commissioner in radio range of that engine sees, and the switch of its
    /// adapter.
    pub air: Box<dyn AirUnderTest>,
}

/// The radio an engine under test advertises on, as the suite sees it: a simulated one, so
/// that no case needs Bluetooth hardware.
pub trait AirUnderTest {
    /// The discriminator a commissioner in radio range sees the node advertise right now,
    /// or `None` when the node advertises nothing.
    fn advertised(&self) -> Option<u16>;

    /// Takes the adapter away: from now on the engine finds none
    /// ([`BluetoothFault::NoAdapter`](crate::BluetoothFault::NoAdapter)), and what it
    /// advertised is off the air.
    fn unplug(&self);

    /// Gives the adapter back.
    fn plug(&self);

    /// Gives the host of the engine a network that no commissioner gave it, as a cable
    /// does, or takes it away.
    fn set_host_network(&self, connected: bool);

    /// Whether `qr_text`, the text of a QR code of this engine, names Bluetooth as a way to
    /// find the node.
    fn names_bluetooth(&self, qr_text: &str) -> bool;
}

/// One case of the suite: a function that panics when the engine breaks the rule it pins.
pub type Case = fn(&dyn EngineUnderTest);

/// Every case of the suite with its name, in the order the [`contract_tests!`](crate::contract_tests) macro
/// expands them.
pub const CASES: &[(&str, Case)] = &[
    ("start_stop_restart", start_stop_restart),
    (
        "second_start_is_already_running",
        second_start_is_already_running,
    ),
    ("duplicate_endpoint_rejected", duplicate_endpoint_rejected),
    ("unknown_parent_rejected", unknown_parent_rejected),
    (
        "missing_initial_value_rejected",
        missing_initial_value_rejected,
    ),
    (
        "global_attribute_in_list_rejected",
        global_attribute_in_list_rejected,
    ),
    (
        "manage_write_of_unlisted_attribute_rejected",
        manage_write_of_unlisted_attribute_rejected,
    ),
    ("endpoint_can_be_re_added", endpoint_can_be_re_added),
    ("endpoints_ready_at_any_time", endpoints_ready_at_any_time),
    (
        "remove_cascades_to_composed_parts",
        remove_cascades_to_composed_parts,
    ),
    (
        "set_attribute_on_unknown_path_rejected",
        set_attribute_on_unknown_path_rejected,
    ),
    ("set_attributes_is_atomic", set_attributes_is_atomic),
    (
        "unchanged_value_is_not_reported",
        unchanged_value_is_not_reported,
    ),
    (
        "unchanged_values_of_a_batch_are_not_reported",
        unchanged_values_of_a_batch_are_not_reported,
    ),
    (
        "capacity_matches_capabilities",
        capacity_matches_capabilities,
    ),
    ("commissioning_state_readable", commissioning_state_readable),
    (
        "basic_window_open_close_are_events",
        basic_window_open_close_are_events,
    ),
    (
        "pairing_info_redacted_and_stable",
        pairing_info_redacted_and_stable,
    ),
    (
        "a_verifier_in_place_of_the_passcode",
        a_verifier_in_place_of_the_passcode,
    ),
    (
        "factory_reset_reopens_window_and_clears_engine_keys",
        factory_reset_reopens_window_and_clears_engine_keys,
    ),
    ("engine_keys_are_namespaced", engine_keys_are_namespaced),
    ("stop_ends_event_stream", stop_ends_event_stream),
    (
        "respond_unknown_correlation_rejected",
        respond_unknown_correlation_rejected,
    ),
    (
        "set_reachable_on_bridged_endpoint",
        set_reachable_on_bridged_endpoint,
    ),
    (
        "errors_never_contain_the_passcode",
        errors_never_contain_the_passcode,
    ),
    (
        "tags_are_served_on_the_descriptor",
        tags_are_served_on_the_descriptor,
    ),
    (
        "groups_are_served_where_asked_or_refused",
        groups_are_served_where_asked_or_refused,
    ),
    (
        "groups_cluster_in_list_rejected",
        groups_cluster_in_list_rejected,
    ),
    (
        "bluetooth_advertising_is_off_unless_asked_for",
        bluetooth_advertising_is_off_unless_asked_for,
    ),
    (
        "bluetooth_advertising_follows_the_window",
        bluetooth_advertising_follows_the_window,
    ),
    (
        "bluetooth_adapter_that_is_lost_is_named_and_comes_back",
        bluetooth_adapter_that_is_lost_is_named_and_comes_back,
    ),
    (
        "bluetooth_advertising_follows_the_network_of_the_host",
        bluetooth_advertising_follows_the_network_of_the_host,
    ),
    (
        "host_wifi_is_off_unless_asked_for",
        host_wifi_is_off_unless_asked_for,
    ),
    (
        "a_host_with_a_network_is_offered_no_wifi",
        a_host_with_a_network_is_offered_no_wifi,
    ),
    (
        "a_host_without_a_network_is_given_a_wifi",
        a_host_without_a_network_is_given_a_wifi,
    ),
    (
        "a_wifi_that_cannot_be_joined_leaves_the_host_as_it_was",
        a_wifi_that_cannot_be_joined_leaves_the_host_as_it_was,
    ),
    (
        "self_update_is_off_unless_asked_for",
        self_update_is_off_unless_asked_for,
    ),
    (
        "self_update_providers_belong_to_their_fabric",
        self_update_providers_belong_to_their_fabric,
    ),
    (
        "self_update_fetches_and_applies_an_offered_image",
        self_update_fetches_and_applies_an_offered_image,
    ),
    (
        "self_update_refuses_what_was_not_offered",
        self_update_refuses_what_was_not_offered,
    ),
];

/// Expands to one `#[test]` function per case of the engine contract suite.
///
/// The argument is an expression that builds the [`EngineUnderTest`]; it is evaluated once per
/// test. The tests are named like the cases, so a failure names the contract rule that was
/// broken. Expand the macro inside a test module of the crate that implements the engine:
///
/// ```ignore
/// matter_rs_engine::contract_tests!(MyEngineUnderTest::new());
/// ```
#[macro_export]
macro_rules! contract_tests {
    ($eut:expr) => {
        $crate::contract_tests! {
            @cases $eut;
            start_stop_restart,
            second_start_is_already_running,
            duplicate_endpoint_rejected,
            unknown_parent_rejected,
            missing_initial_value_rejected,
            global_attribute_in_list_rejected,
            manage_write_of_unlisted_attribute_rejected,
            endpoint_can_be_re_added,
            endpoints_ready_at_any_time,
            remove_cascades_to_composed_parts,
            set_attribute_on_unknown_path_rejected,
            set_attributes_is_atomic,
            unchanged_value_is_not_reported,
            unchanged_values_of_a_batch_are_not_reported,
            capacity_matches_capabilities,
            commissioning_state_readable,
            basic_window_open_close_are_events,
            pairing_info_redacted_and_stable,
            a_verifier_in_place_of_the_passcode,
            factory_reset_reopens_window_and_clears_engine_keys,
            engine_keys_are_namespaced,
            stop_ends_event_stream,
            respond_unknown_correlation_rejected,
            set_reachable_on_bridged_endpoint,
            errors_never_contain_the_passcode,
            tags_are_served_on_the_descriptor,
            groups_are_served_where_asked_or_refused,
            groups_cluster_in_list_rejected,
            bluetooth_advertising_is_off_unless_asked_for,
            bluetooth_advertising_follows_the_window,
            bluetooth_adapter_that_is_lost_is_named_and_comes_back,
            bluetooth_advertising_follows_the_network_of_the_host,
            host_wifi_is_off_unless_asked_for,
            a_host_with_a_network_is_offered_no_wifi,
            a_host_without_a_network_is_given_a_wifi,
            a_wifi_that_cannot_be_joined_leaves_the_host_as_it_was,
            self_update_is_off_unless_asked_for,
            self_update_providers_belong_to_their_fabric,
            self_update_fetches_and_applies_an_offered_image,
            self_update_refuses_what_was_not_offered,
        }
    };
    (@cases $eut:expr; $($case:ident),* $(,)?) => {
        $(
            #[test]
            fn $case() {
                $crate::contract::run_case_within(
                    stringify!($case),
                    $crate::contract::CASE_LIMIT,
                    ::std::string::String::new,
                    || {
                        let under_test = $eut;
                        let under_test: &dyn $crate::contract::EngineUnderTest = &under_test;
                        $crate::contract::$case(under_test);
                    },
                );
            }
        )*
    };
}

/// How long a case of the engine suite may take as a whole before it fails.
pub const CASE_LIMIT: Duration = Duration::from_secs(300);

/// Runs one case on a thread of its own and fails when it has not ended within `limit`.
///
/// The waits of a case are bounded one by one, but an engine can also block where a case
/// does not wait with a timeout: when a node is dropped, or a thread is joined. Such a case
/// would never end; here it fails instead, with what `diagnostics` says about the engine at
/// that moment, and its thread is left behind for the end of the test process. A case that
/// fails by itself prints the diagnostics too.
///
/// # Panics
///
/// When the case panics (with its panic), and when it does not end within `limit`.
pub fn run_case_within(
    name: &str,
    limit: Duration,
    diagnostics: impl FnOnce() -> String,
    case: impl FnOnce() + Send + 'static,
) {
    let (done, ended) = std::sync::mpsc::channel();
    let thread = thread::Builder::new()
        .name(String::from(name))
        .spawn(move || {
            // Sent on every way out of the case, a panic included.
            struct Ended(std::sync::mpsc::Sender<()>);
            impl Drop for Ended {
                fn drop(&mut self) {
                    let _ = self.0.send(());
                }
            }
            let _ended = Ended(done);
            case();
        })
        .expect("a thread for the case");
    match ended.recv_timeout(limit) {
        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            if let Err(panic) = thread.join() {
                let diagnostics = diagnostics();
                if !diagnostics.is_empty() {
                    std::eprintln!("the case {name} failed\n{diagnostics}");
                }
                std::panic::resume_unwind(panic);
            }
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            let diagnostics = diagnostics();
            panic!(
                "the case {name} did not end within {limit:?}; it blocks the engine or is blocked by it\n{diagnostics}"
            );
        }
    }
}

/// Runs a future to completion on the current thread, failing when `timeout` passes first.
///
/// # Panics
///
/// When the future is not ready within `timeout`.
pub fn block_on_within<F: Future>(future: F, timeout: Duration) -> F::Output {
    wait_within(future, timeout)
        .unwrap_or_else(|| panic!("the engine did not answer within {timeout:?}"))
}

/// Runs a future to completion on the current thread for a fixture that cleans up, in a `Drop`
/// for example: like [`block_on_within`], but while a test is already failing it gives `None`
/// instead of failing once more. A second panic during the first one ends the whole test
/// process, and the results of the other tests with it.
///
/// After a `None` the engine may still be at work: whoever cleans up leaves it behind for the
/// end of the test process instead of waiting for it.
///
/// # Panics
///
/// When the future is not ready within `timeout` and the thread is not panicking.
pub fn clean_up_within<F: Future>(future: F, timeout: Duration) -> Option<F::Output> {
    let output = wait_within(future, timeout);
    if output.is_none() {
        let message = std::format!("the engine did not answer within {timeout:?}");
        assert!(thread::panicking(), "{message}");
        std::eprintln!("while cleaning up after the failure: {message}");
    }
    output
}

/// Drops `value` for a fixture that cleans up. While a test is already failing it is dropped on
/// a thread of its own and left behind when that takes longer than `timeout`: the drop of an
/// engine waits for its node, and an engine that no longer answers would keep a failed test from
/// ending. Otherwise this is a plain drop.
pub fn drop_within<T: Send + 'static>(value: T, timeout: Duration) {
    if !thread::panicking() {
        return drop(value);
    }
    let (done, dropped) = std::sync::mpsc::channel();
    let started = thread::Builder::new().spawn(move || {
        drop(value);
        let _ = done.send(());
    });
    // A drop that panics has ended too; the failure of the test is the one to report.
    if started.is_err()
        || dropped.recv_timeout(timeout) == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    {
        std::eprintln!("while cleaning up after the failure: left behind after {timeout:?}");
    }
}

/// Runs a future on the current thread until it is ready; `None` when `timeout` passes first.
fn wait_within<F: Future>(future: F, timeout: Duration) -> Option<F::Output> {
    struct ThreadWaker(Thread);

    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    let deadline = Instant::now() + timeout;
    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut context = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return Some(output);
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        thread::park_timeout(deadline - now);
    }
}

/// A storage that records every key the engine touches, so that the suite can check the
/// engine's namespace and what a factory reset removes.
///
/// It wraps the storage the [`EngineUnderTest`] provides and forwards every call.
pub struct RecordingStorage {
    inner: Arc<dyn Storage>,
    touched: Mutex<BTreeSet<String>>,
    present: Mutex<BTreeSet<String>>,
}

impl RecordingStorage {
    /// Wraps `inner`.
    #[must_use]
    pub fn new(inner: Arc<dyn Storage>) -> Self {
        Self {
            inner,
            touched: Mutex::new(BTreeSet::new()),
            present: Mutex::new(BTreeSet::new()),
        }
    }

    /// Every key that was loaded, stored or removed through this storage, in order.
    #[must_use]
    pub fn touched(&self) -> Vec<String> {
        self.touched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// Every key that was stored through this storage and not removed since, in order.
    #[must_use]
    pub fn present(&self) -> Vec<String> {
        self.present
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    fn touch(&self, key: &str) {
        self.touched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(String::from(key));
    }
}

impl fmt::Debug for RecordingStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordingStorage")
            .field("touched", &self.touched())
            .field("present", &self.present())
            .finish_non_exhaustive()
    }
}

impl Storage for RecordingStorage {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.touch(key);
        self.inner.load(key)
    }

    fn store(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
        self.touch(key);
        self.inner.store(key, value)?;
        self.present
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(String::from(key));
        Ok(())
    }

    fn remove(&self, key: &str) -> Result<(), StorageError> {
        self.touch(key);
        self.inner.remove(key)?;
        self.present
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
        Ok(())
    }
}

/// Starts a node on `engine` with the parameters of `eut` and the given storage.
///
/// # Panics
///
/// When the engine refuses to start or does not answer within the timeout.
pub fn start_on(
    eut: &dyn EngineUnderTest,
    engine: &dyn Engine,
    storage: Arc<dyn Storage>,
) -> Arc<dyn Running> {
    let node = block_on_within(
        engine.start(
            eut.identity(),
            eut.network(),
            eut.attestation(),
            NodeRole::Bridge {
                aggregator: eut.aggregator(),
            },
            storage,
        ),
        eut.timeout(),
    )
    .expect("the node starts");
    Arc::from(node)
}

/// The next event of `node`, within the timeout of `eut`.
///
/// # Panics
///
/// When no event arrives in time or the stream has ended.
pub fn next_event(eut: &dyn EngineUnderTest, node: &dyn Running) -> Event {
    block_on_within(node.next_event(), eut.timeout()).expect("an event")
}

/// Stops `node` and checks that [`Event::Stopped`] with [`StopReason::Requested`] is the next
/// event.
///
/// # Panics
///
/// When the stop fails or the stop event does not follow.
///
/// [`StopReason::Requested`]: crate::StopReason::Requested
pub fn stop(eut: &dyn EngineUnderTest, node: &dyn Running) {
    block_on_within(node.stop(), eut.timeout()).expect("the node stops");
    assert_eq!(
        next_event(eut, node),
        Event::Stopped(crate::engine::StopReason::Requested),
        "the stop event is the last event"
    );
}

/// Runs a request to completion within the timeout of `eut`.
///
/// # Panics
///
/// When the engine does not answer in time.
pub fn run<T>(eut: &dyn EngineUnderTest, future: impl Future<Output = T>) -> T {
    block_on_within(future, eut.timeout())
}

/// Checks that `error` is an engine refusal that fits `predicate`, with a readable message
/// when it does not.
#[track_caller]
pub(crate) fn assert_error(
    result: &Result<(), Error>,
    what: &str,
    predicate: impl Fn(&Error) -> bool,
) {
    match result {
        Err(error) if predicate(error) => {}
        Err(error) => panic!("{what}: unexpected error {error:?}"),
        Ok(()) => panic!("{what}: the engine accepted it"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CASES, EngineUnderTest, RecordingStorage, block_on_within, clean_up_within, drop_within,
        run_case_within,
    };
    use crate::secret::Secret;
    use crate::storage::{MemoryStorage, Storage};
    use alloc::string::String;
    use alloc::sync::Arc;
    use core::time::Duration;
    use std::thread;

    #[test]
    fn case_table_is_unique_and_named() {
        let mut names: Vec<&str> = CASES.iter().map(|(name, _)| *name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), CASES.len(), "every case is listed once");
        assert_eq!(CASES.len(), 40);
    }

    #[test]
    fn case_table_matches_the_macro() {
        // The macro lists the cases a second time; this keeps both lists the same.
        let source = include_str!("mod.rs");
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
        let table: Vec<&str> = CASES.iter().map(|(name, _)| *name).collect();
        assert_eq!(listed, table);
    }

    #[test]
    fn recording_storage_tracks_keys() {
        let inner: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let storage = RecordingStorage::new(inner);
        storage.store("engine/a", b"1").unwrap();
        storage.store("product/b", b"2").unwrap();
        assert_eq!(storage.load("engine/a").unwrap(), Some(b"1".to_vec()));
        storage.remove("engine/a").unwrap();
        assert_eq!(storage.load("engine/a").unwrap(), None);
        assert_eq!(storage.present(), vec!["product/b"]);
        assert_eq!(storage.touched(), vec!["engine/a", "product/b"]);
    }

    #[test]
    fn a_case_that_ends_passes_and_its_panic_is_the_tests() {
        run_case_within("ends", Duration::from_secs(30), String::new, || {});
        let panic = std::panic::catch_unwind(|| {
            run_case_within("panics", Duration::from_secs(30), String::new, || {
                panic!("the reason of the case");
            });
        })
        .expect_err("the panic of the case");
        assert_eq!(
            panic.downcast_ref::<&str>().copied(),
            Some("the reason of the case")
        );
    }

    #[test]
    fn a_case_that_never_ends_fails_with_the_diagnostics() {
        let panic = std::panic::catch_unwind(|| {
            run_case_within(
                "blocked",
                Duration::from_millis(50),
                || String::from("what the engine logged"),
                || loop {
                    thread::park();
                },
            );
        })
        .expect_err("the case is given up");
        let message = panic.downcast_ref::<String>().expect("a message");
        assert!(
            message.contains("the case blocked did not end within 50ms"),
            "{message}"
        );
        assert!(message.contains("what the engine logged"), "{message}");
    }

    #[test]
    fn block_on_within_returns_ready_output() {
        assert_eq!(block_on_within(async { 7 }, Duration::from_secs(1)), 7);
    }

    #[test]
    #[should_panic(expected = "did not answer")]
    fn block_on_within_fails_on_timeout() {
        block_on_within(core::future::pending::<()>(), Duration::from_millis(50));
    }

    /// A fixture that waits for an engine that never answers when it is dropped.
    struct Fixture;

    impl Drop for Fixture {
        fn drop(&mut self) {
            /// What the fixture owns; its drop never ends.
            struct Engine;
            impl Drop for Engine {
                fn drop(&mut self) {
                    loop {
                        thread::park();
                    }
                }
            }
            let answer = clean_up_within(core::future::pending::<()>(), Duration::from_millis(50));
            assert_eq!(answer, None);
            drop_within(Engine, Duration::from_millis(50));
        }
    }

    #[test]
    fn cleaning_up_after_a_failure_keeps_the_failure() {
        // A second panic here would not fail this test but end the test process.
        let panic = std::panic::catch_unwind(|| {
            let _fixture = Fixture;
            panic!("the reason of the test");
        })
        .expect_err("the test fails");
        assert_eq!(
            panic.downcast_ref::<&str>().copied(),
            Some("the reason of the test")
        );
    }

    #[test]
    #[should_panic(expected = "did not answer")]
    fn an_engine_that_does_not_end_fails_a_test_that_passed() {
        let _fixture = Fixture;
    }

    #[test]
    fn cleaning_up_gives_the_answer() {
        assert_eq!(
            clean_up_within(async { 7 }, Duration::from_secs(1)),
            Some(7)
        );
        let value = Arc::new(());
        drop_within(Arc::clone(&value), Duration::from_secs(1));
        assert_eq!(Arc::strong_count(&value), 1);
    }

    #[test]
    fn defaults_are_the_development_identity() {
        struct Nothing;
        impl EngineUnderTest for Nothing {
            fn engine(&self) -> alloc::boxed::Box<dyn crate::Engine> {
                unreachable!("not started here")
            }
        }
        let identity = Nothing.identity();
        assert_eq!(identity.setup, Secret::new(20_202_021).into());
        assert_eq!(identity.discriminator, 3840);
        assert_eq!(Nothing.network().port, 0);
        assert_eq!(Nothing.aggregator(), crate::EndpointId::new(1));
        assert!(matches!(Nothing.attestation(), crate::Attestation::Test));
    }
}
