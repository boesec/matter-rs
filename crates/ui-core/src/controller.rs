//! The controller page: what the management API says about the controller and its nodes, and
//! what the page makes of it.
//!
//! The answers are read more tolerantly than the others of the API ([`crate::api`]): the
//! controller is young and its answers carry what devices reported. A member that is missing
//! or is not what this version expects reads as absent, an entry of a list that is no object
//! is left out, and neither spoils the rest of the answer. What is absent is shown as
//! unknown, never as a default.
//!
//! - [`Board`] keeps the state of the controller and follows a commissioning.
//! - [`Presence`] says whether the service has a controller, and so whether the page exists.
//! - [`Window`] holds the code of a commissioning window while it may be shown, and
//!   [`Administrators`] the administrators of a device.
//! - [`Bluetooth`] and [`Lending`] are the Bluetooth of the service and the radio another
//!   machine lends it, [`Thread`], [`Networks`] and [`Desk`] its Thread networks and its Thread
//!   radio.
//! - [`Firmware`] is what is known of the firmware of a node, and the update the user is asked
//!   about before it is installed.
//! - [`OwnUpdates`] is the same for the service itself, which the status page shows.
//! - [`Outside`] is the form of the settings that say how a node is shown to the outside.
//! - [`words`] puts states, steps, findings, values and failures into words.

use std::collections::BTreeMap;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

mod bluetooth;
mod board;
mod ecosystems;
mod exposure;
mod service_update;
mod sharing;
mod thread;
mod update;
pub mod words;

pub use bluetooth::{
    Bluetooth, DEFAULT_LENDING_MINUTES, JoinNetwork, LENDING_MINUTES, Lending, LendingCommand,
    Lent, OpenedRadio, Over, PageAddress,
};
pub use board::{Board, Presence};
pub use ecosystems::{
    ABOUT as ECOSYSTEMS_ABOUT, Ecosystem, Ecosystems, LIST_NEEDS_TOKEN, NO_ECOSYSTEM, Paired,
    refusal as ecosystem_refusal,
};
pub use exposure::{
    Bridged, Choice, ExposedPart, Exposure, MAX_TOPIC_BYTES, NewNode, NotExposed, Outcome, Outside,
    Question, Switch,
};
pub use service_update::{
    ALLOW_MINUTES, DEFAULT_ALLOW_MINUTES, OwnAction, OwnAnswer, OwnQuestion, OwnState, OwnUpdates,
    Provider, ServiceOffer, ServiceUpdate, ServiceUpdateEnd, fabric_name,
};
pub use sharing::{
    Admin, Administrators, Admins, DEFAULT_WINDOW_MINUTES, OpenedWindow, WINDOW_MINUTES, Window,
};
pub use thread::{
    BorderRouter, BorderRouters, CHANNELS, DEFAULT_NETWORK_NAME, Desk, Heard, Neighbour, Networks,
    Plan, RadioChange, RadioNetwork, RadioOn, Removing, Step, Survey, Thread, ThreadNetwork,
    ThreadNetworks, ThreadRadio, check_new_name,
};
pub use update::{
    EndedUpdate, Firmware, FoundUpdate, NewerVersion, NodeUpdate, NodeUpdates, Offer,
    RunningUpdate, Version,
};

/// A part of an answer, read from its JSON as far as it is what is expected.
///
/// Written out instead of derived: every member may be missing or be something else without
/// spoiling its neighbours, and derived readers of that kind made the bundle a good deal
/// larger.
trait Read: Sized {
    /// The part, with what cannot be read left absent. `None` when `json` is not of the kind
    /// at all.
    fn read(json: &Value) -> Option<Self>;
}

impl Read for u64 {
    fn read(json: &Value) -> Option<Self> {
        json.as_u64()
    }
}

impl Read for i64 {
    fn read(json: &Value) -> Option<Self> {
        json.as_i64()
    }
}

impl Read for bool {
    fn read(json: &Value) -> Option<Self> {
        json.as_bool()
    }
}

impl Read for String {
    fn read(json: &Value) -> Option<Self> {
        json.as_str().map(str::to_owned)
    }
}

/// The entries that can be read; `None` for what is no list.
impl<T: Read> Read for Vec<T> {
    fn read(json: &Value) -> Option<Self> {
        Some(json.as_array()?.iter().filter_map(T::read).collect())
    }
}

/// The entries that can be read.
impl Read for BTreeMap<String, u64> {
    fn read(json: &Value) -> Option<Self> {
        let entries = json.as_object()?.iter();
        Some(
            entries
                .filter_map(|(key, value)| Some((key.clone(), value.as_u64()?)))
                .collect(),
        )
    }
}

/// The member `key` of an object, if it is there and can be read.
fn member<T: Read>(json: &Value, key: &str) -> Option<T> {
    T::read(json.get(key)?)
}

/// The list `key` of an object; empty when there is none.
fn list<T: Read>(json: &Value, key: &str) -> Vec<T> {
    member(json, key).unwrap_or_default()
}

/// Reads an object as a [`Read`] type wherever `serde` is asked for it: an answer that is no
/// object is not one of the API's.
macro_rules! answers {
    ($($answer:ty),+) => {$(
        impl<'de> Deserialize<'de> for $answer {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                Self::read(&Value::deserialize(deserializer)?)
                    .ok_or_else(|| D::Error::custom("not an object"))
            }
        }
    )+};
}

answers!(
    ServiceUpdate,
    OwnAnswer,
    Ecosystems,
    Controller,
    Nodes,
    NodeSummary,
    NodeDetail,
    Discovery,
    Commissioning,
    Removal,
    OpenedWindow,
    Admins,
    Exposure,
    OpenedRadio,
    ThreadNetworks,
    ThreadNetwork,
    BorderRouters,
    Survey,
    RadioChange,
    NodeUpdate,
    NodeUpdates
);

/// `GET /controller`: the controller's state and capacity.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Controller {
    /// `running`, `failed`, `stopping`, `stopped` or a state a later service adds.
    pub state: Option<String>,
    /// Why it is not running.
    pub reason: Option<String>,
    /// Its fabric; absent when it could not be started.
    pub fabric: Option<Fabric>,
    /// The most nodes it holds.
    pub max_nodes: Option<u64>,
    /// How many nodes it holds; absent while it is not running.
    pub nodes: Option<Counts>,
    /// The commissioning that runs, or the last one that ended.
    pub commissioning: Option<Commissioning>,
    /// Its Bluetooth; absent from a service that does not say.
    pub bluetooth: Option<Bluetooth>,
    /// Its Thread networks; absent from a build without them.
    pub thread: Option<Thread>,
    /// Which optional parts it has; absent from an older service, which does not say.
    pub setup: Option<Setup>,
    /// The attestation policy and the trust roots.
    pub attestation: Attestation,
    /// What went wrong with its stored state.
    pub storage: StorageState,
    /// The removals that ended since the start, the latest last.
    pub removals: Vec<Removal>,
}

impl Read for Controller {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            state: member(json, "state"),
            reason: member(json, "reason"),
            fabric: member(json, "fabric"),
            max_nodes: member(json, "max_nodes"),
            nodes: member(json, "nodes"),
            commissioning: member(json, "commissioning"),
            bluetooth: member(json, "bluetooth"),
            thread: member(json, "thread"),
            setup: member(json, "setup"),
            attestation: member(json, "attestation").unwrap_or_default(),
            storage: member(json, "storage").unwrap_or_default(),
            removals: list(json, "removals"),
        })
    }
}

impl Controller {
    /// Whether requests to the controller make sense: not when it says that it does not run.
    /// A state this version does not know is given the benefit of the doubt.
    #[must_use]
    pub fn is_operable(&self) -> bool {
        !matches!(
            self.state.as_deref(),
            Some("failed" | "stopping" | "stopped")
        )
    }
}

/// `setup` in the state of the controller: for each optional part `not-built`,
/// `not-configured`, `present` or a word a later service adds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Setup {
    /// Bluetooth radios other machines lend.
    pub lent_radios: Option<String>,
    /// Thread networks.
    pub thread: Option<String>,
    /// The Thread radio of the machine.
    pub thread_radio: Option<String>,
}

impl Read for Setup {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            lent_radios: member(json, "lent_radios"),
            thread: member(json, "thread"),
            thread_radio: member(json, "thread_radio"),
        })
    }
}

/// The controller's fabric.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fabric {
    /// The fabric id, as hexadecimal digits.
    pub fabric_id: Option<String>,
}

impl Read for Fabric {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            fabric_id: member(json, "fabric_id"),
        })
    }
}

/// How many nodes there are.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    /// All of them.
    pub count: Option<u64>,
    /// The number by state.
    pub by_state: BTreeMap<String, u64>,
}

impl Read for Counts {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            count: member(json, "count"),
            by_state: member(json, "by_state").unwrap_or_default(),
        })
    }
}

/// The attestation policy and the trust roots.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attestation {
    /// The findings a commissioning accepts.
    pub accept: Option<Vec<String>>,
    /// The trust roots in use.
    pub trust: Option<Trust>,
}

impl Read for Attestation {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            accept: member(json, "accept"),
            trust: member(json, "trust"),
        })
    }
}

/// The trust roots.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Trust {
    /// How many root certificates the controller trusts.
    pub roots: Option<u64>,
    /// The ledgers they are fetched from.
    pub ledgers: Option<Vec<String>>,
    /// When the ledgers were last fetched, in seconds since the Unix epoch.
    pub last_refresh: Option<u64>,
    /// The last failure to fetch them, until a fetch succeeds.
    pub last_error: Option<TimedMessage>,
}

impl Read for Trust {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            roots: member(json, "roots"),
            ledgers: member(json, "ledgers"),
            last_refresh: member(json, "last_refresh"),
            last_error: member(json, "last_error"),
        })
    }
}

/// What went wrong with the controller's stored state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StorageState {
    /// The last failure to write it.
    pub last_error: Option<TimedMessage>,
    /// The records of single nodes that could not be read at the start.
    pub unreadable_records: Vec<UnreadableRecord>,
}

impl Read for StorageState {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            last_error: member(json, "last_error"),
            unreadable_records: list(json, "unreadable_records"),
        })
    }
}

/// A message with its time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimedMessage {
    /// Seconds since the Unix epoch.
    pub time: Option<u64>,
    /// The message.
    pub message: Option<String>,
}

impl Read for TimedMessage {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            time: member(json, "time"),
            message: member(json, "message"),
        })
    }
}

/// A stored record of a node that could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnreadableRecord {
    /// The node.
    pub node: Option<u64>,
    /// Which record.
    pub record: Option<String>,
    /// What is wrong with it.
    pub problem: Option<String>,
}

impl Read for UnreadableRecord {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            node: member(json, "node"),
            record: member(json, "record"),
            problem: member(json, "problem"),
        })
    }
}

/// `GET /controller/nodes`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Nodes {
    /// The nodes; absent from an answer that does not list any.
    pub nodes: Option<Vec<NodeSummary>>,
}

impl Read for Nodes {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            nodes: member(json, "nodes"),
        })
    }
}

/// A node as the list shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeSummary {
    /// The node id on the controller's fabric.
    pub node: Option<u64>,
    /// The controller's own name for it.
    pub label: Option<String>,
    /// `subscribing`, `subscribed`, `unreachable`, ... or a state a later service adds.
    pub state: Option<String>,
    /// `current` or `last-known`.
    pub freshness: Option<String>,
    /// How many endpoints the device has.
    pub endpoints: Option<u64>,
    /// How many attribute values the controller holds.
    pub attributes: Option<u64>,
}

impl Read for NodeSummary {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            node: member(json, "node"),
            label: member(json, "label"),
            state: member(json, "state"),
            freshness: member(json, "freshness"),
            endpoints: member(json, "endpoints"),
            attributes: member(json, "attributes"),
        })
    }
}

/// `GET /controller/nodes/{node}`: a node with its structure and values.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NodeDetail {
    /// The node id on the controller's fabric.
    pub node: Option<u64>,
    /// The controller's own name for it.
    pub label: Option<String>,
    /// As in the list.
    pub state: Option<String>,
    /// As in the list.
    pub freshness: Option<String>,
    /// The endpoints of the device.
    pub endpoints: Option<Vec<Endpoint>>,
    /// Values of clusters the structure does not name yet.
    pub unplaced: Vec<Unplaced>,
}

impl Read for NodeDetail {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            node: member(json, "node"),
            label: member(json, "label"),
            state: member(json, "state"),
            freshness: member(json, "freshness"),
            endpoints: member(json, "endpoints"),
            unplaced: list(json, "unplaced"),
        })
    }
}

/// An endpoint of a node.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Endpoint {
    /// Its id.
    pub endpoint: Option<u64>,
    /// Its device types.
    pub device_types: Vec<DeviceType>,
    /// The endpoints that are its parts.
    pub parts: Vec<u64>,
    /// Its clusters.
    pub clusters: Vec<Cluster>,
}

impl Read for Endpoint {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            endpoint: member(json, "endpoint"),
            device_types: list(json, "device_types"),
            parts: list(json, "parts"),
            clusters: list(json, "clusters"),
        })
    }
}

/// A device type of an endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceType {
    /// Its id.
    pub id: Option<u64>,
    /// Its revision.
    pub revision: Option<u64>,
}

impl Read for DeviceType {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            id: member(json, "id"),
            revision: member(json, "revision"),
        })
    }
}

/// A cluster of an endpoint.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Cluster {
    /// Its id.
    pub cluster: Option<u64>,
    /// Its revision.
    pub revision: Option<u64>,
    /// Its feature map.
    pub feature_map: Option<u64>,
    /// Its attributes.
    pub attributes: Vec<Attribute>,
}

impl Read for Cluster {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            cluster: member(json, "cluster"),
            revision: member(json, "revision"),
            feature_map: member(json, "feature_map"),
            attributes: list(json, "attributes"),
        })
    }
}

/// Values of a cluster the structure of the node does not name yet.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Unplaced {
    /// The endpoint.
    pub endpoint: Option<u64>,
    /// The cluster.
    pub cluster: Option<u64>,
    /// The attributes.
    pub attributes: Vec<Attribute>,
}

impl Read for Unplaced {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            endpoint: member(json, "endpoint"),
            cluster: member(json, "cluster"),
            attributes: list(json, "attributes"),
        })
    }
}

/// An attribute with its last value.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Attribute {
    /// Its id.
    pub attribute: Option<u64>,
    /// The last value as the API gives it; absent when the device has not reported one, which
    /// is not the same as `null`.
    pub value: Option<Value>,
}

impl Read for Attribute {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            attribute: member(json, "attribute"),
            value: json.get("value").cloned(),
        })
    }
}

/// `POST /controller/discover`: what announced itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Discovery {
    /// How long the controller listened, in seconds.
    pub window_s: Option<u64>,
    /// Where it looked: `network`, `bluetooth` or `both`.
    pub over: Option<String>,
    /// What was to be searched and was not.
    pub missed: Missed,
    /// The devices; absent from an answer that does not list any.
    pub devices: Option<Vec<Commissionable>>,
}

/// `not_searched` in the answer to a search.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Missed {
    /// An older service does not say.
    #[default]
    NotSaid,
    /// Everything was searched that was to be.
    Nothing,
    /// Bluetooth was not searched.
    Bluetooth {
        /// The stable name of the reason.
        reason: Option<String>,
        /// What to do about it, for people.
        message: Option<String>,
    },
}

impl Missed {
    fn read(answer: &Value) -> Self {
        match answer.get("not_searched") {
            None => Self::NotSaid,
            Some(missed) if missed.get("over") == Some(&Value::from("bluetooth")) => {
                Self::Bluetooth {
                    reason: member(missed, "reason"),
                    message: member(missed, "message"),
                }
            }
            Some(_) => Self::Nothing,
        }
    }
}

impl Read for Discovery {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            window_s: member(json, "window_s"),
            over: member(json, "over"),
            missed: Missed::read(json),
            devices: member(json, "devices"),
        })
    }
}

/// A device that announces itself as commissionable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Commissionable {
    /// The name of its announcement.
    pub instance_name: Option<String>,
    /// Its addresses.
    pub addresses: Vec<String>,
    /// Its discriminator.
    pub discriminator: Option<u64>,
    /// Its vendor id.
    pub vendor_id: Option<u64>,
    /// Its product id.
    pub product_id: Option<u64>,
    /// Its device type.
    pub device_type: Option<u64>,
    /// The name it gives itself.
    pub device_name: Option<String>,
    /// How it answered: `network` or `bluetooth`.
    pub medium: Option<String>,
}

impl Read for Commissionable {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            instance_name: member(json, "instance_name"),
            addresses: list(json, "addresses"),
            discriminator: member(json, "discriminator"),
            vendor_id: member(json, "vendor_id"),
            product_id: member(json, "product_id"),
            device_type: member(json, "device_type"),
            device_name: member(json, "device_name"),
            medium: member(json, "medium"),
        })
    }
}

/// A commissioning: the one that runs, or one that ended. It never carries the pairing code.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Commissioning {
    /// Its id, unique while the service runs.
    pub id: Option<u64>,
    /// `running`, `succeeded`, `failed`, `cancelled` or a state a later service adds.
    pub state: Option<String>,
    /// The node id the device gets.
    pub node: Option<u64>,
    /// The label the node gets.
    pub label: Option<String>,
    /// The steps taken so far, in order.
    pub steps: Vec<String>,
    /// What the attestation check found.
    pub findings: Vec<Finding>,
    /// Why it ended without a node.
    pub error: Option<CommissioningError>,
}

impl Read for Commissioning {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            id: member(json, "id"),
            state: member(json, "state"),
            node: member(json, "node"),
            label: member(json, "label"),
            steps: list(json, "steps"),
            findings: list(json, "findings"),
            error: member(json, "error"),
        })
    }
}

impl Commissioning {
    /// Whether it still runs.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.state.as_deref() == Some("running")
    }
}

/// Something the attestation check found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Finding {
    /// Its name, such as `unknown-root`.
    pub kind: Option<String>,
    /// What it is about, for people.
    pub detail: Option<String>,
    /// Whether the configuration accepts it.
    pub accepted: Option<bool>,
}

impl Read for Finding {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            kind: member(json, "kind"),
            detail: member(json, "detail"),
            accepted: member(json, "accepted"),
        })
    }
}

/// Why a commissioning ended without a node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommissioningError {
    /// The stable code.
    pub code: Option<String>,
    /// The message for people.
    pub message: Option<String>,
    /// The step it failed at.
    pub step: Option<String>,
    /// Why it was cancelled.
    pub reason: Option<String>,
    /// The kind of network the device asked for or was given: `wifi` or `thread`.
    pub kind: Option<String>,
}

impl Read for CommissioningError {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            code: member(json, "code"),
            message: member(json, "message"),
            step: member(json, "step"),
            reason: member(json, "reason"),
            kind: member(json, "kind"),
        })
    }
}

/// The removal of a node: `DELETE /controller/nodes/{node}`, and those that ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Removal {
    /// The node.
    pub node: Option<u64>,
    /// Whether it is gone from the controller; false while the device is being told.
    pub removed: Option<bool>,
    /// `removed` or `may-remain`: what became of the controller's fabric on the device.
    pub fabric: Option<String>,
    /// Why the device could not be told.
    pub reason: Option<String>,
    /// When it ended, in seconds since the Unix epoch.
    pub time: Option<u64>,
}

impl Read for Removal {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            node: member(json, "node"),
            removed: member(json, "removed"),
            fabric: member(json, "fabric"),
            reason: member(json, "reason"),
            time: member(json, "time"),
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Commissioning, Controller, Discovery, NodeDetail, Nodes, Removal};
    use crate::api::{Response, parse};

    fn read<T: serde::de::DeserializeOwned>(body: &serde_json::Value) -> T {
        parse(&Response {
            status: 200,
            body: body.to_string(),
        })
        .expect("an answer of the API")
    }

    #[test]
    fn a_whole_state_is_read() {
        let state: Controller = read(&json!({
            "mode": "controller", "state": "running", "reason": null, "later": {"a": 1},
            "fabric": {"fabric_id": "00000000000000AB", "compressed_fabric_id": "01",
                       "node_id": 1, "vendor_id": 65521, "label": "matter-rs"},
            "max_nodes": 128, "report_interval_s": 60,
            "nodes": {"count": 3, "subscribed": 2, "by_state": {"subscribed": 2, "unreachable": 1}},
            "commissioning": {"id": 4, "state": "failed", "node": 7, "label": null,
                "step": "discovering", "steps": ["discovering"], "findings": [],
                "started": 1, "ended": 2,
                "error": {"code": "commissioning_failed", "message": "m", "step": "discovering"}},
            "attestation": {"accept": ["unknown-root"],
                "trust": {"roots": 12, "ledgers": ["mainnet"], "last_refresh": 1_765_800_000,
                          "last_error": {"time": 5, "message": "no route"}}},
            "storage": {"last_error": null,
                "unreadable_records": [{"node": 2, "record": "values", "problem": "corrupt"}]},
            "removals": [{"node": 5, "removed": true, "state": "removed", "fabric": "may-remain",
                          "reason": "timeout", "time": 9}],
        }));
        assert!(state.is_operable());
        assert_eq!(state.max_nodes, Some(128));
        assert_eq!(state.nodes.unwrap().by_state["unreachable"], 1);
        let trust = state.attestation.trust.unwrap();
        assert_eq!(
            (trust.roots, trust.last_refresh),
            (Some(12), Some(1_765_800_000))
        );
        assert_eq!(state.storage.unreadable_records[0].node, Some(2));
        assert_eq!(state.removals[0].fabric.as_deref(), Some("may-remain"));
        let commissioning = state.commissioning.unwrap();
        assert!(!commissioning.is_running());
        assert_eq!(
            commissioning.error.unwrap().step.as_deref(),
            Some("discovering")
        );
    }

    #[test]
    fn what_is_missing_or_odd_is_absent_and_spoils_nothing_else() {
        assert_eq!(read::<Controller>(&json!({})), Controller::default());
        let state: Controller = read(&json!({
            "state": 5, "max_nodes": "many", "nodes": null, "fabric": [], "attestation": null,
            "storage": "fine", "removals": {"node": 1},
            "commissioning": {"id": 3, "state": "running", "steps": ["discovering", 7],
                              "findings": [null, {"kind": "new-kind"}], "error": false},
        }));
        assert_eq!(state.state, None);
        assert!(state.is_operable(), "an unknown state is no failure");
        assert_eq!((state.max_nodes, state.nodes), (None, None));
        let commissioning = state.commissioning.unwrap();
        assert!(commissioning.is_running());
        assert_eq!(commissioning.steps, ["discovering"]);
        assert_eq!(commissioning.findings.len(), 1);
        assert_eq!(commissioning.findings[0].accepted, None);
        assert_eq!(commissioning.error, None);

        // An answer without a list is not an answer with an empty one.
        assert_eq!(read::<Nodes>(&json!({})).nodes, None);
        assert_eq!(read::<Nodes>(&json!({"nodes": []})).nodes, Some(Vec::new()));
        let nodes = read::<Nodes>(&json!({"nodes": [
            {"node": u64::MAX, "state": "hibernating", "endpoints": 2}, 7]}));
        let nodes = nodes.nodes.unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].node, Some(u64::MAX));
        assert_eq!((nodes[0].endpoints, nodes[0].attributes), (Some(2), None));
        assert_eq!(read::<Discovery>(&json!({"window_s": 5})).devices, None);
        assert_eq!(read::<Removal>(&json!({"node": 2})).removed, None);
        assert_eq!(read::<Commissioning>(&json!({"id": -1})).id, None);
    }

    #[test]
    fn a_node_keeps_its_values_as_they_came() {
        let node: NodeDetail = read(&json!({
            "node": 2, "label": "Hall", "state": "subscribed", "freshness": "current",
            "attributes": 3, "subscription": 1,
            "endpoints": [{"endpoint": 1, "device_types": [{"id": 256, "revision": 3}],
                "parts": [], "client_clusters": [], "clusters": [{"cluster": 6, "revision": 6,
                    "feature_map": 1, "attributes": [
                        {"attribute": 0, "value": true, "data_version": 1},
                        {"attribute": 1, "value": null},
                        {"attribute": 2}]}]}],
            "unplaced": [{"endpoint": 3, "cluster": 8, "attributes": [{"attribute": 0, "value": 7}]}],
        }));
        let endpoints = node.endpoints.unwrap();
        assert_eq!(endpoints[0].device_types[0].id, Some(256));
        let values: Vec<_> = endpoints[0].clusters[0]
            .attributes
            .iter()
            .map(|attribute| attribute.value.clone())
            .collect();
        // `null` is a value a device reported; an attribute without one was not reported.
        assert_eq!(values, [Some(json!(true)), Some(json!(null)), None]);
        assert_eq!(node.unplaced[0].cluster, Some(8));
    }
}
