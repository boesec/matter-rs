//! Giving a device its network while it is commissioned over Bluetooth.
//!
//! A device that is found over Bluetooth is usually on no network yet. What it needs is read
//! from it before anything is installed on it, and the network is handed over once the
//! fabric's credentials are on it (Matter Core Specification, "Commissioning Flows" and
//! "Network Commissioning Cluster"; the order is the one of the reference commissioner,
//! <https://github.com/project-chip/connectedhomeip/blob/master/src/controller/AutoCommissioner.cpp>):
//!
//! 1. **What the device joins** is said by the feature map of the Network Commissioning
//!    cluster on each of its network interfaces: Wi-Fi, Thread or Ethernet
//!    ([`choose_network`]). A device with a cable needs nothing; one that needs a network
//!    nobody offered is refused there and then, before its fail-safe is armed.
//! 2. **How long that may take** is said by `ConnectMaxTimeSeconds` of the interface and by
//!    the limits of the device's fail-safe in `BasicCommissioningInfo`. The fail-safe is
//!    armed for the commissioning and the joining together from the start, and armed anew
//!    right before the device is told to join ([`FailSafePlan`]).
//! 3. **The network** is added with `AddOrUpdateWiFiNetwork` or `AddOrUpdateThreadNetwork`,
//!    and the device is told to join it with `ConnectNetwork`.
//! 4. **Whether it joined** a device that keeps its Bluetooth link says in the answer to
//!    `ConnectNetwork`. A device with one radio for both drops the link to join and answers
//!    nothing: it has joined if it is found on the network under its new identity.
//!
//! No name of a network, no password and no dataset is logged or put into an error.

use embassy_time::{Duration, Timer};

use matter_rs_engine::{
    AttributeId, AttributePath, AttributeReport, ClusterId, CommandId, CommandPath,
    CommissioningOptions, EndpointId, Error, InvokeResult, NetworkCredentials, NetworkKind, NodeId,
    Value,
};
use rs_matter::crypto::Crypto;
use rs_matter::error::Error as RsError;
use rs_matter::utils::futures::{Either3, select3};

use super::attestation;
use super::commission::FAIL_SAFE_SECS;
use super::interact::Link;
use super::signal::Signal;

const ROOT_ENDPOINT: EndpointId = EndpointId::new(0);
const GENERAL_COMMISSIONING: ClusterId = ClusterId::new(0x0030);
const BASIC_COMMISSIONING_INFO: AttributeId = AttributeId::new(0x0001);
const NETWORK_COMMISSIONING: ClusterId = ClusterId::new(0x0031);
const CONNECT_MAX_TIME: AttributeId = AttributeId::new(0x0003);
const FEATURE_MAP: AttributeId = AttributeId::new(0xFFFC);
const ADD_OR_UPDATE_WIFI: CommandId = CommandId::new(0x02);
const ADD_OR_UPDATE_THREAD: CommandId = CommandId::new(0x03);
const CONNECT_NETWORK: CommandId = CommandId::new(0x06);

/// The feature bits of the Network Commissioning cluster.
const FEATURE_WIFI: u32 = 1 << 0;
const FEATURE_THREAD: u32 = 1 << 1;
const FEATURE_ETHERNET: u32 = 1 << 2;

/// The type of the extended PAN id in a Thread operational dataset, and its length
/// (Thread Specification, "`MeshCoP` TLVs").
const DATASET_EXTENDED_PAN_ID: u8 = 2;
const EXTENDED_PAN_ID_LEN: usize = 8;

/// How long a device is given to join when it does not say how long it needs: the longest
/// the devices of the reference SDK ask for.
const DEFAULT_CONNECT_SECS: u16 = 30;

/// How long finding the device on the network and completing the commissioning there may
/// take once the device has joined: the device announces itself within seconds, and one
/// lookup that misses it lasts five.
const COMPLETION_SECS: u16 = 30;

/// How long the device keeps the fail-safe armed in all when it does not say
/// (the specification's default for `MaxCumulativeFailsafeSeconds`).
const DEFAULT_MAX_CUMULATIVE_SECS: u16 = 900;

/// How long one look for the device on the network takes when the device is not there yet:
/// rs-matter's timeout of a lookup.
const LOOKUP_SECS: u16 = 5;

/// A network interface of a device, as its Network Commissioning cluster describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Interface {
    pub(crate) endpoint: EndpointId,
    pub(crate) features: u32,
    /// `ConnectMaxTimeSeconds`, where the device says.
    pub(crate) connect_secs: Option<u16>,
}

impl Interface {
    const fn joins(&self, kind: NetworkKind) -> bool {
        let feature = match kind {
            NetworkKind::Wifi => FEATURE_WIFI,
            NetworkKind::Thread => FEATURE_THREAD,
            // A kind this controller cannot hand over.
            _ => 0,
        };
        self.features & feature != 0
    }
}

/// What a device said about its networks and its fail-safe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DeviceNetworks {
    pub(crate) interfaces: Vec<Interface>,
    /// `FailSafeExpiryLengthSeconds`: how long the device suggests to arm the fail-safe.
    pub(crate) fail_safe_secs: Option<u16>,
    /// `MaxCumulativeFailsafeSeconds`: how long the device keeps it armed in all.
    pub(crate) max_cumulative_secs: Option<u16>,
}

/// The paths [`DeviceNetworks::from_reports`] wants read.
pub(crate) fn paths() -> [AttributePath; 3] {
    [
        AttributePath {
            endpoint: None,
            cluster: Some(NETWORK_COMMISSIONING),
            attribute: Some(FEATURE_MAP),
        },
        AttributePath {
            endpoint: None,
            cluster: Some(NETWORK_COMMISSIONING),
            attribute: Some(CONNECT_MAX_TIME),
        },
        AttributePath {
            endpoint: Some(ROOT_ENDPOINT),
            cluster: Some(GENERAL_COMMISSIONING),
            attribute: Some(BASIC_COMMISSIONING_INFO),
        },
    ]
}

fn unsigned(value: &Value) -> Option<u32> {
    match value {
        Value::U8(value) => Some(u32::from(*value)),
        Value::U16(value) => Some(u32::from(*value)),
        Value::U32(value) => Some(*value),
        Value::U64(value) => u32::try_from(*value).ok(),
        _ => None,
    }
}

fn seconds(value: &Value) -> Option<u16> {
    unsigned(value).map(|value| u16::try_from(value).unwrap_or(u16::MAX))
}

fn field(fields: &Value, tag: u64) -> Option<&Value> {
    match fields {
        Value::Struct(fields) => fields
            .iter()
            .find(|(known, _)| *known == tag)
            .map(|(_, value)| value),
        _ => None,
    }
}

impl DeviceNetworks {
    /// Reads what the device reported for [`paths`]. Everything a device leaves out or
    /// reports in a form that is not understood is taken as not said.
    pub(crate) fn from_reports(reports: &[AttributeReport]) -> Self {
        let mut networks = Self::default();
        for report in reports {
            let Some(value) = report.value() else {
                continue;
            };
            let path = report.path;
            if path.cluster == NETWORK_COMMISSIONING && path.attribute == FEATURE_MAP {
                if let Some(features) = unsigned(value) {
                    networks.interface(path.endpoint).features = features;
                }
            } else if path.cluster == NETWORK_COMMISSIONING && path.attribute == CONNECT_MAX_TIME {
                networks.interface(path.endpoint).connect_secs = seconds(value);
            } else if path.cluster == GENERAL_COMMISSIONING
                && path.attribute == BASIC_COMMISSIONING_INFO
            {
                networks.fail_safe_secs = field(value, 0).and_then(seconds);
                networks.max_cumulative_secs = field(value, 1).and_then(seconds);
            }
        }
        networks
            .interfaces
            .sort_by_key(|interface| interface.endpoint.raw());
        networks
    }

    fn interface(&mut self, endpoint: EndpointId) -> &mut Interface {
        let known = self
            .interfaces
            .iter()
            .position(|interface| interface.endpoint == endpoint);
        let index = known.unwrap_or_else(|| {
            self.interfaces.push(Interface {
                endpoint,
                features: 0,
                connect_secs: None,
            });
            self.interfaces.len() - 1
        });
        &mut self.interfaces[index]
    }
}

/// The network a device is given, and on which of its interfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Chosen<'a> {
    pub(crate) interface: Interface,
    pub(crate) credentials: &'a NetworkCredentials,
}

/// Which of the `offered` networks the device with these `interfaces` is given.
///
/// - The first interface, in the order of the endpoints, for which a network of its kind is
///   on offer gets that network; an interface that does both Wi-Fi and Thread gets Wi-Fi
///   when both are on offer.
/// - Otherwise a device with an Ethernet interface, or with no network interface it says
///   anything about, gets none: it is on the network by its cable, or by means of its own.
///
/// # Errors
///
/// The kind of network the device joins when it needs one and none of that kind is on
/// offer: the kind of its first interface, Wi-Fi before Thread.
pub(crate) fn choose_network<'a>(
    interfaces: &[Interface],
    offered: &'a CommissioningOptions,
) -> Result<Option<Chosen<'a>>, NetworkKind> {
    for interface in interfaces {
        for kind in [NetworkKind::Wifi, NetworkKind::Thread] {
            if interface.joins(kind)
                && let Some(credentials) = offered.network(kind)
            {
                return Ok(Some(Chosen {
                    interface: *interface,
                    credentials,
                }));
            }
        }
    }
    if interfaces
        .iter()
        .any(|interface| interface.features & FEATURE_ETHERNET != 0)
    {
        return Ok(None);
    }
    for interface in interfaces {
        for kind in [NetworkKind::Wifi, NetworkKind::Thread] {
            if interface.joins(kind) {
                return Err(kind);
            }
        }
    }
    Ok(None)
}

/// The extended PAN id of a Thread operational dataset: the id a device knows the network
/// by. `None` when the dataset is no sequence of TLVs or has none.
pub(crate) fn extended_pan_id(dataset: &[u8]) -> Option<[u8; EXTENDED_PAN_ID_LEN]> {
    let mut rest = dataset;
    loop {
        let (&kind, after) = rest.split_first()?;
        let (&short, after) = after.split_first()?;
        // A length of 255 says that the length follows in two bytes.
        let (len, after) = if short == u8::MAX {
            let (len, after) = after.split_first_chunk::<2>()?;
            (usize::from(u16::from_be_bytes(*len)), after)
        } else {
            (usize::from(short), after)
        };
        let value = after.get(..len)?;
        if kind == DATASET_EXTENDED_PAN_ID {
            return value.try_into().ok();
        }
        rest = &after[len..];
    }
}

/// For how long the fail-safe of a device is armed that is given a network, and how often it
/// is looked for on the network afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FailSafePlan {
    /// The seconds the fail-safe is armed for, from the start and again right before the
    /// device is told to join.
    pub(crate) secs: u16,
    /// How long the answer to `ConnectNetwork` is waited for.
    pub(crate) connect_secs: u16,
    /// How many times the device is looked for under its new identity.
    pub(crate) lookups: u8,
}

impl FailSafePlan {
    /// The plan for a device that says this about itself and joins over `interface`.
    ///
    /// The fail-safe covers the commissioning (what the device suggests, and no less than
    /// this controller takes on the network), the joining (what the interface asks for)
    /// and the completion on the network, within what the device allows in all. It is armed
    /// for all of it at once: a device that does not let it be armed anew then still has
    /// the time.
    pub(crate) fn new(device: &DeviceNetworks, interface: &Interface) -> Self {
        let commissioning = device.fail_safe_secs.unwrap_or(0).max(FAIL_SAFE_SECS);
        let connect_secs = interface
            .connect_secs
            .filter(|secs| *secs > 0)
            .unwrap_or(DEFAULT_CONNECT_SECS);
        let joining = connect_secs.saturating_add(COMPLETION_SECS);
        let limit = device
            .max_cumulative_secs
            .filter(|secs| *secs > 0)
            .unwrap_or(DEFAULT_MAX_CUMULATIVE_SECS);
        // A device that answers nothing when it is told to join is looked for until the
        // time it asked for is over, and a few times more.
        let lookups = (joining / LOOKUP_SECS).saturating_add(3);
        Self {
            secs: commissioning.saturating_add(joining).min(limit),
            connect_secs,
            lookups: u8::try_from(lookups).unwrap_or(u8::MAX),
        }
    }
}

/// What a device answered with a status of the Network Commissioning cluster
/// (`NetworkCommissioningStatusEnum`), in words.
fn status_name(status: u32) -> &'static str {
    match status {
        0 => "success",
        1 => "out of range",
        2 => "bounds exceeded",
        3 => "network id not found",
        4 => "duplicate network id",
        5 => "network not found",
        6 => "regulatory error",
        7 => "authentication failure",
        8 => "unsupported security",
        9 => "other connection failure",
        10 => "no IPv6 address",
        11 => "IP bind failed",
        _ => "unknown error",
    }
}

/// Whether the device took what it was asked: `Ok` for a success, the reason otherwise. The
/// text a device may add is left out; it is the device's to choose.
pub(crate) fn accepted(answer: &InvokeResult) -> Result<(), String> {
    match answer {
        InvokeResult::Response { fields, .. } => match field(fields, 0).and_then(unsigned) {
            Some(0) => Ok(()),
            Some(status) => Err(format!("the device answered: {}", status_name(status))),
            None => Err(String::from("the device answered without a status")),
        },
        InvokeResult::Status(status) if status.is_success() => Ok(()),
        InvokeResult::Status(status) => Err(format!("the device answered with status {status}")),
    }
}

/// The command that adds `credentials` to a device, its fields, and the id the device knows
/// the network by afterwards.
///
/// # Errors
///
/// [`Error::InvalidRequest`] for a Thread dataset without an extended PAN id.
pub(crate) fn add_network(
    credentials: &NetworkCredentials,
) -> Result<(CommandId, Value, Vec<u8>), Error> {
    match credentials {
        NetworkCredentials::Wifi { ssid, password } => {
            let ssid = ssid.expose().as_bytes().to_vec();
            let fields = Value::Struct(vec![
                (0, Value::Octets(ssid.clone())),
                (1, Value::Octets(password.expose().as_bytes().to_vec())),
                // The breadcrumb, which this controller does not use.
                (2, Value::U64(0)),
            ]);
            Ok((ADD_OR_UPDATE_WIFI, fields, ssid))
        }
        NetworkCredentials::Thread { dataset } => {
            let id = extended_pan_id(dataset.expose()).ok_or_else(|| Error::InvalidRequest {
                reason: String::from("the Thread dataset has no extended PAN id"),
            })?;
            let fields = Value::Struct(vec![
                (0, Value::Octets(dataset.expose().clone())),
                (1, Value::U64(0)),
            ]);
            Ok((ADD_OR_UPDATE_THREAD, fields, id.to_vec()))
        }
        _ => Err(Error::InvalidRequest {
            reason: String::from("this kind of network cannot be handed to a device"),
        }),
    }
}

/// How a device ended up after it was told to join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Joined {
    /// The device said that it joined.
    Confirmed,
    /// The device said nothing: its Bluetooth link is gone, or it took too long. It has
    /// joined if it is found on the network.
    Unconfirmed,
}

/// What handing over a network needs.
pub(crate) struct Handover<'a> {
    pub(crate) node: NodeId,
    pub(crate) session: u32,
    pub(crate) chosen: Chosen<'a>,
    pub(crate) plan: FailSafePlan,
    /// Raised when the Bluetooth link is gone.
    pub(crate) lost: &'a Signal,
}

impl Handover<'_> {
    fn refused(&self, reason: String) -> Error {
        Error::NetworkRefused {
            node: self.node,
            kind: self.chosen.credentials.kind(),
            reason,
        }
    }

    /// Adds the network to the device. `failed` makes the error of a device that did not
    /// answer.
    pub(crate) async fn configure<C: Crypto>(
        &self,
        link: Link<'_, C>,
        failed: impl Fn(&RsError) -> Error,
    ) -> Result<Vec<u8>, Error> {
        let (command, fields, id) = add_network(self.chosen.credentials)?;
        let path = CommandPath::new(
            self.chosen.interface.endpoint,
            NETWORK_COMMISSIONING,
            command,
        );
        let answer = link
            .invoke_on_session(self.session, path, &fields)
            .await
            .map_err(|error| failed(&error))?;
        accepted(&answer).map_err(|reason| self.refused(reason))?;
        Ok(id)
    }

    /// Tells the device to join the network `id` and waits for what it says, for as long as
    /// the device asked for.
    pub(crate) async fn join<C: Crypto>(
        &self,
        link: Link<'_, C>,
        id: Vec<u8>,
    ) -> Result<Joined, Error> {
        let node = self.node;
        // The joining gets the whole time again, counted from now. A device that refuses is
        // left with what it has, which was armed to be enough.
        if let Err(error) =
            attestation::arm_fail_safe(link.matter, link.crypto, self.session, self.plan.secs).await
        {
            log::debug!(
                "node {node}: the fail-safe was not armed anew before joining: {:?}",
                error.code()
            );
        }
        let path = CommandPath::new(
            self.chosen.interface.endpoint,
            NETWORK_COMMISSIONING,
            CONNECT_NETWORK,
        );
        let fields = Value::Struct(vec![(0, Value::Octets(id)), (1, Value::U64(0))]);
        let connect = link.invoke_on_session(self.session, path, &fields);
        let patience = Timer::after(Duration::from_secs(u64::from(self.plan.connect_secs)));
        match select3(connect, self.lost.wait(), patience).await {
            Either3::First(Ok(answer)) => {
                accepted(&answer).map_err(|reason| self.refused(reason))?;
                Ok(Joined::Confirmed)
            }
            Either3::First(Err(error)) => {
                log::debug!(
                    "node {node}: no answer to the request to join: {:?}",
                    error.code()
                );
                Ok(Joined::Unconfirmed)
            }
            Either3::Second(()) => {
                log::debug!("node {node}: the device dropped Bluetooth to join its network");
                Ok(Joined::Unconfirmed)
            }
            Either3::Third(()) => {
                log::debug!("node {node}: the device did not say in time whether it joined");
                Ok(Joined::Unconfirmed)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use matter_rs_engine::{
        AttributeOutcome, AttributeReport, CommandId, CommissioningOptions, ConcreteAttributePath,
        EndpointId, Error, InvokeResult, NetworkCredentials, NetworkKind, PeerStatus, Value,
    };

    use super::{
        BASIC_COMMISSIONING_INFO, CONNECT_MAX_TIME, DeviceNetworks, FEATURE_ETHERNET, FEATURE_MAP,
        FEATURE_THREAD, FEATURE_WIFI, FailSafePlan, GENERAL_COMMISSIONING, Interface,
        NETWORK_COMMISSIONING, accepted, add_network, choose_network, extended_pan_id,
    };

    fn interface(endpoint: u16, features: u32) -> Interface {
        Interface {
            endpoint: EndpointId::new(endpoint),
            features,
            connect_secs: None,
        }
    }

    fn both() -> CommissioningOptions {
        CommissioningOptions::new()
            .with_network(NetworkCredentials::thread(dataset()))
            .with_network(NetworkCredentials::wifi("ssid", "password"))
    }

    /// A dataset of three TLVs: channel, extended PAN id, network name.
    fn dataset() -> Vec<u8> {
        let mut dataset = vec![0x00, 0x03, 0x00, 0x00, 0x0f];
        dataset.extend([0x02, 0x08, 1, 2, 3, 4, 5, 6, 7, 8]);
        dataset.extend([0x03, 0x04, b't', b'e', b's', b't']);
        dataset
    }

    #[test]
    fn a_device_is_given_the_network_of_the_kind_it_joins() {
        let offered = both();
        let wifi = [interface(0, FEATURE_WIFI)];
        let chosen = choose_network(&wifi, &offered)
            .expect("offered")
            .expect("needed");
        assert_eq!(chosen.credentials.kind(), NetworkKind::Wifi);
        assert_eq!(chosen.interface.endpoint, EndpointId::new(0));

        let thread = [interface(0, FEATURE_THREAD)];
        let chosen = choose_network(&thread, &offered)
            .expect("offered")
            .expect("needed");
        assert_eq!(chosen.credentials.kind(), NetworkKind::Thread);

        // A second interface on another endpoint is the one that gets the network when the
        // first has none on offer.
        let two = [interface(0, FEATURE_THREAD), interface(3, FEATURE_WIFI)];
        let only_wifi =
            CommissioningOptions::new().with_network(NetworkCredentials::wifi("ssid", ""));
        let chosen = choose_network(&two, &only_wifi)
            .expect("offered")
            .expect("needed");
        assert_eq!(chosen.interface.endpoint, EndpointId::new(3));
    }

    #[test]
    fn a_device_with_a_cable_or_without_interfaces_is_given_nothing() {
        let nothing = CommissioningOptions::new();
        assert_eq!(choose_network(&[], &nothing), Ok(None));
        assert_eq!(
            choose_network(&[interface(0, FEATURE_ETHERNET)], &both()),
            Ok(None)
        );
        // A cable beside a radio: the radio is used when its network is on offer, and not
        // missed when it is not.
        let cabled = [interface(0, FEATURE_ETHERNET), interface(1, FEATURE_WIFI)];
        assert_eq!(choose_network(&cabled, &nothing), Ok(None));
        assert!(matches!(choose_network(&cabled, &both()), Ok(Some(_))));
        // An interface that names no kind this controller knows.
        assert_eq!(choose_network(&[interface(0, 0)], &nothing), Ok(None));
    }

    #[test]
    fn a_network_that_was_not_offered_is_missed_by_its_kind() {
        let nothing = CommissioningOptions::new();
        assert_eq!(
            choose_network(&[interface(0, FEATURE_WIFI)], &nothing),
            Err(NetworkKind::Wifi)
        );
        let only_wifi =
            CommissioningOptions::new().with_network(NetworkCredentials::wifi("ssid", ""));
        assert_eq!(
            choose_network(&[interface(0, FEATURE_THREAD)], &only_wifi),
            Err(NetworkKind::Thread)
        );
    }

    #[test]
    fn what_a_device_reports_is_read_tolerantly() {
        let report = |endpoint, cluster, attribute, value| AttributeReport {
            path: ConcreteAttributePath::new(EndpointId::new(endpoint), cluster, attribute),
            outcome: AttributeOutcome::Value {
                value,
                data_version: 0,
            },
        };
        let reports = [
            report(
                2,
                NETWORK_COMMISSIONING,
                FEATURE_MAP,
                Value::U32(FEATURE_THREAD),
            ),
            report(0, NETWORK_COMMISSIONING, FEATURE_MAP, Value::U8(1)),
            report(0, NETWORK_COMMISSIONING, CONNECT_MAX_TIME, Value::U8(20)),
            report(
                0,
                GENERAL_COMMISSIONING,
                BASIC_COMMISSIONING_INFO,
                Value::Struct(vec![(0, Value::U16(60)), (1, Value::U16(900))]),
            ),
            // A status in place of a value, and a value of the wrong kind.
            AttributeReport {
                path: ConcreteAttributePath::new(
                    EndpointId::new(2),
                    NETWORK_COMMISSIONING,
                    CONNECT_MAX_TIME,
                ),
                outcome: AttributeOutcome::Status(PeerStatus::new(0x86)),
            },
            report(
                4,
                NETWORK_COMMISSIONING,
                FEATURE_MAP,
                Value::Utf8(String::from("x")),
            ),
        ];
        let device = DeviceNetworks::from_reports(&reports);
        assert_eq!(
            device.interfaces,
            [
                Interface {
                    endpoint: EndpointId::new(0),
                    features: FEATURE_WIFI,
                    connect_secs: Some(20),
                },
                interface(2, FEATURE_THREAD),
            ]
        );
        assert_eq!(device.fail_safe_secs, Some(60));
        assert_eq!(device.max_cumulative_secs, Some(900));
        assert_eq!(DeviceNetworks::from_reports(&[]), DeviceNetworks::default());
    }

    #[test]
    fn the_fail_safe_covers_the_joining_within_the_limits_of_the_device() {
        let mut device = DeviceNetworks::default();
        let mut wifi = interface(0, FEATURE_WIFI);

        // A device that says nothing: a minute, half a minute to join, half a minute to
        // complete.
        let plan = FailSafePlan::new(&device, &wifi);
        assert_eq!((plan.secs, plan.connect_secs, plan.lookups), (120, 30, 15));

        // What the device asks for is taken: three minutes of fail-safe, 90 s to join.
        device.fail_safe_secs = Some(180);
        wifi.connect_secs = Some(90);
        let plan = FailSafePlan::new(&device, &wifi);
        assert_eq!((plan.secs, plan.connect_secs, plan.lookups), (300, 90, 27));

        // Never more than the device allows in all, and never less than this controller
        // takes anyway.
        device.max_cumulative_secs = Some(200);
        assert_eq!(FailSafePlan::new(&device, &wifi).secs, 200);
        device.fail_safe_secs = Some(5);
        device.max_cumulative_secs = None;
        assert_eq!(FailSafePlan::new(&device, &wifi).secs, 60 + 90 + 30);

        // Numbers at the edge of what a device can say do not overflow.
        device.fail_safe_secs = Some(u16::MAX);
        wifi.connect_secs = Some(u16::MAX);
        device.max_cumulative_secs = Some(u16::MAX);
        let plan = FailSafePlan::new(&device, &wifi);
        assert_eq!((plan.secs, plan.lookups), (u16::MAX, u8::MAX));
    }

    #[test]
    fn the_extended_pan_id_is_found_in_a_dataset() {
        assert_eq!(extended_pan_id(&dataset()), Some([1, 2, 3, 4, 5, 6, 7, 8]));
        // Behind a TLV with a long length.
        let mut long = vec![0x7f, 0xff, 0x01, 0x00];
        long.extend([0_u8; 256]);
        long.extend([0x02, 0x08, 8, 7, 6, 5, 4, 3, 2, 1]);
        assert_eq!(extended_pan_id(&long), Some([8, 7, 6, 5, 4, 3, 2, 1]));

        for broken in [
            &[][..],
            &[0x02],
            &[0x02, 0x08, 1, 2, 3],
            // An extended PAN id of the wrong length.
            &[0x02, 0x04, 1, 2, 3, 4],
            // No extended PAN id at all.
            &[0x00, 0x03, 0x00, 0x00, 0x0f],
            // A length that points behind the end.
            &[0x00, 0xff, 0xff, 0xff, 0x00],
        ] {
            assert_eq!(extended_pan_id(broken), None, "{broken:?}");
        }
    }

    #[test]
    fn networks_become_the_commands_of_their_kind() {
        let (command, fields, id) =
            add_network(&NetworkCredentials::wifi("ssid", "password")).expect("wifi");
        assert_eq!(command, CommandId::new(0x02));
        assert_eq!(id, b"ssid");
        assert_eq!(
            fields,
            Value::Struct(vec![
                (0, Value::Octets(b"ssid".to_vec())),
                (1, Value::Octets(b"password".to_vec())),
                (2, Value::U64(0)),
            ])
        );

        let (command, fields, id) =
            add_network(&NetworkCredentials::thread(dataset())).expect("thread");
        assert_eq!(command, CommandId::new(0x03));
        assert_eq!(id, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(
            fields,
            Value::Struct(vec![(0, Value::Octets(dataset())), (1, Value::U64(0))])
        );

        let error = add_network(&NetworkCredentials::thread(vec![0x00, 0x01, 0x0b]))
            .expect_err("no extended PAN id");
        assert!(matches!(error, Error::InvalidRequest { .. }));
    }

    #[test]
    fn the_answer_of_a_device_is_a_success_or_a_reason() {
        let response = |status| InvokeResult::Response {
            command: CommandId::new(0x05),
            fields: Value::Struct(vec![
                (0, Value::U8(status)),
                (1, Value::Utf8(String::from("text of the device"))),
            ]),
        };
        assert_eq!(accepted(&response(0)), Ok(()));
        assert_eq!(
            accepted(&response(7)),
            Err(String::from("the device answered: authentication failure"))
        );
        assert_eq!(
            accepted(&response(200)),
            Err(String::from("the device answered: unknown error"))
        );
        assert_eq!(accepted(&InvokeResult::Status(PeerStatus::SUCCESS)), Ok(()));
        assert!(accepted(&InvokeResult::Status(PeerStatus::new(0x81))).is_err());
        let empty = InvokeResult::Response {
            command: CommandId::new(0x05),
            fields: Value::Struct(Vec::new()),
        };
        assert_eq!(
            accepted(&empty),
            Err(String::from("the device answered without a status"))
        );
    }
}
