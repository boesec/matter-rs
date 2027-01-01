//! The engine contract: how the product starts a node and drives it.
//!
//! [`Engine`] starts a node and hands back a [`Running`] handle. Through the handle the product
//! adds and removes endpoints, sets attribute values, emits events and pulls the [`Event`]s the
//! engine produces: commands and writes from Matter clients, commissioning changes, fabric
//! changes and the stop of the node. Commands and writes are answered with
//! [`Running::respond`].
//!
//! # What an engine implementation guarantees
//!
//! Every implementation of this contract, the fake engine included, keeps these rules; product
//! code may rely on them and the engine-agnostic test suite checks them:
//!
//! - **Reads never reach the product.** The engine answers attribute reads and subscription
//!   reports from the values the product set through [`EndpointDescription::initial_values`],
//!   [`Running::set_attribute`], [`Running::set_attributes`] and accepted writes. There is no
//!   read callback and no default the product did not provide.
//! - **Every change is a report, and only a change.** A changed value bumps the data version of
//!   its cluster and reaches every subscriber; [`Running::set_attributes`] does so once for the
//!   whole batch. A value the attribute has already is no change: it causes no report and leaves
//!   the data version alone, so an adapter may set what it hears as often as it hears it. The
//!   engine compares with the value it serves, whoever put it there: the product, the
//!   description or a client's write. Two values are the same when a client reads the same
//!   ([`Value::is_same_as`]); null is a value like any other. When a value changes and changes
//!   back in two calls, both are changes, and a subscriber ends with the value the node serves;
//!   within one batch only the value after it counts. The rule has no exception by attribute: a
//!   product that wants to tell of something that happened again emits an event.
//! - **Events are delivered in order.** [`Running::next_event`] yields events in the order the
//!   engine produced them. Two requests to the same endpoint are delivered in the order the engine
//!   received them. The queue has one consumer: the product runs one task that pulls events and
//!   answers them.
//! - **Every command and write is answered exactly once.** The product calls
//!   [`Running::respond`] with the [`Correlation`] of the event. An engine answers a client on
//!   the product's behalf with [`Status::Failure`] when the product takes longer than the engine's
//!   timeout (the fake engine has none and waits); a response that arrives after that, or twice,
//!   is [`Error::UnknownCorrelation`].
//! - **Paths the engine does not know are answered by the engine.** A command or write to an
//!   endpoint, cluster, attribute or command that is not described reaches the client as
//!   `UnsupportedEndpoint`, `UnsupportedCluster`, `UnsupportedAttribute` or
//!   `UnsupportedCommand` without an event; the product only sees what it described. A write to a
//!   global attribute is answered `UnsupportedWrite`.
//! - **An accepted write is stored.** When the product answers a [`Event::WriteRequested`] with
//!   [`Status::Success`], the engine stores the written value and reports it; any other
//!   status leaves the value unchanged. An engine may report an accepted write of the value the
//!   attribute has already.
//! - **Endpoints are not persisted.** After every [`Engine::start`] the node has only the
//!   endpoints the engine creates itself; the product adds its endpoints again. Fabrics and the
//!   rest of the engine's state are persisted through the [`Storage`] the node was started with.
//! - **A commissioned node is silent until its endpoints are there.** The controllers of a node
//!   that starts with fabrics know its endpoints, and one that is shown a shorter list may take
//!   the missing devices for removed. Such a node therefore reports nothing and answers no
//!   client, except with [`Status::Busy`], until the product has said with
//!   [`Running::endpoints_ready`] that it has added its endpoints. The engine has no time limit
//!   of its own for that: how long a node may stay silent, and what is missing then, only the
//!   product knows. A node that starts without a fabric is not held back.
//! - **Removing an endpoint removes its parts.** [`Running::remove_endpoint`] removes the
//!   endpoint and every endpoint whose `parent` chain leads to it.
//! - **No cluster semantics.** The engine implements no cluster logic of its own on the
//!   endpoints the product adds: it does not toggle an On/Off attribute on an `On` command, it
//!   delivers the command. The utility clusters of the root and aggregator endpoints are the
//!   engine's.
//! - **Capacity is reported, not hidden.** [`Engine::capabilities`] states the limits of the
//!   implementation; an operation that would exceed one fails with [`Error::CapacityExceeded`]
//!   and changes nothing.
//!
//! - **The Descriptor is the engine's.** The engine serves the Descriptor cluster of every
//!   endpoint from the description: device types, servers, parts and the semantic tags of
//!   [`EndpointDescription::tags`] as `TagList`, with the `TagList` feature set exactly when the
//!   endpoint has tags. Tags are refused on the root endpoint, which the product never
//!   describes.
//!
//! - **Groups are the engine's.** On an endpoint described with
//!   [`EndpointDescription::groups`] the engine serves the Groups cluster itself, with group
//!   names: controllers add the endpoint to groups, look them up and remove them without an
//!   event for the product. The group table and the group keys belong to a fabric; they are
//!   persisted with it and removed with it. Membership belongs to the endpoint id: it stays
//!   while the endpoint is absent and is there again when the product adds the endpoint after
//!   a restart. An engine whose [`Capabilities::groups`] is `None` refuses such an endpoint
//!   with [`Error::Unsupported`]; every engine refuses a description that lists the Groups
//!   cluster among its own.
//! - **A command for a group is one command for every member.** A command a controller
//!   sends to a group reaches the product as one [`Event::CommandInvoked`] for every endpoint
//!   of the group that accepts it, in the order of the endpoint ids. Nobody waits for the
//!   answer to a group command, so the engine does not either: the events of all members are
//!   queued at once, and a member whose answer is late holds up nothing. The product answers
//!   each of them like any other command; the engine takes the answer and drops it.
//! - **Advertising over Bluetooth follows the commissioning window and the network of the
//!   host.** A node whose engine was told to advertise over Bluetooth does so while a
//!   commissioning window is open and its host has no network, and only then: whoever
//!   opened the window, the product or an administrator over Matter, with the discriminator
//!   of that window. It stops when the window closes, by a call, by its timeout or because
//!   a commissioning completed, when the host gets a network, and when the node stops; a
//!   commissioner that is connected over Bluetooth when the host gets its network is
//!   served to the end of its connection. A host that loses its network while a window is
//!   open is advertised again. "Has a network" is said of the interface the node was told
//!   to use, or of any that can be the network of a host when it was told none. The text
//!   of the QR code names Bluetooth beside the network exactly while the node would be
//!   advertised there: on a node that was told to advertise and whose host has no
//!   network. A commissioner that reads Bluetooth in a code looks there first, and a node
//!   on a network is not there. The code a node gives therefore follows the network of
//!   its host; the manual code is the same on every node. Bluetooth is never needed: an adapter that is missing,
//!   switched off or lost while the window is open changes nothing about the window or
//!   about pairing over the network, [`Running::bluetooth_advertising`] says why nothing is
//!   advertised, and the engine looks again by itself until the adapter is back. A node
//!   that was not told to advertise says [`BluetoothAdvertising::Off`] and is in every
//!   respect the node it was before engines knew of Bluetooth.
//! - **The node sets up the Wi-Fi of its host.** A node whose engine was given the network
//!   service of its host ([`HostWifi`]) describes itself by what its host has. While the
//!   host has a network that no commissioner gave it, the node is a node on Ethernet, the
//!   same in every respect as a node of an engine that was given nothing, and
//!   [`Running::host_wifi`] says [`HostWifiSetup::NotNeeded`]. While the host has none, the
//!   node is a node on Wi-Fi without a network ([`HostWifiSetup::Offered`]): a commissioner
//!   asks it for the networks in range, names one with its password and tells the node to
//!   join, and the node has its host join on trial ([`HostWifiSetup::Trial`]). When the
//!   commissioning completes, the trial becomes the permanent connection of the host
//!   ([`HostWifiSetup::Joined`]), and the node stays a node on Wi-Fi for as long as it
//!   keeps that network. When the commissioning is abandoned and its fail-safe runs out,
//!   and when the node stops or starts with a trial left over, the trial is taken back and
//!   the host is as it was. A join that fails leaves the host as it was at once; the
//!   commissioner is told why in the terms of Matter, and [`HostWifiState::fault`] names
//!   it. How the node describes itself does not change while a fail-safe is armed. The
//!   node keeps one network; it is forgotten with the last fabric and by a factory reset,
//!   and the connection of the host stays, because taking it away would cut the host off.
//!   A network that is removed over Matter is removed from the host when the commissioning
//!   that removed it completes. A network that was added and never joined is not kept.
//!   The password is a secret from the moment it is decoded: it is in no log, no error and
//!   no debug output, and the name of a network is in no log at `info` or above. A
//!   connection of the host that the node did not make is never changed or removed. A node
//!   that was given nothing says [`HostWifiSetup::Off`].
//!
//! - **A node takes updates of its own software only when its engine was told so.** What
//!   such a node does is in the `self_update` module, which exists with the feature
//!   `self-update`; a node that was not told is in every respect the node it was before
//!   engines knew of updates.
//!
//! [`EndpointDescription::initial_values`]: crate::EndpointDescription::initial_values
//! [`EndpointDescription::groups`]: crate::EndpointDescription::groups
//! [`EndpointDescription::tags`]: crate::EndpointDescription::tags
//! [`Storage`]: crate::Storage

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::future::Future;
use core::pin::Pin;
use core::time::Duration;

use crate::bluetooth::BluetoothAdvertising;
#[cfg(feature = "controller")]
use crate::controller::ControllerEngine;
use crate::description::EndpointDescription;
#[cfg(doc)]
use crate::description::SemanticTag;
use crate::error::Error;
use crate::host_wifi::HostWifiState;
#[cfg(doc)]
use crate::host_wifi::{HostWifi, HostWifiSetup};
use crate::id::{AttributeId, ClusterId, CommandId, EndpointId, EventId, FabricIndex, VendorId};
use crate::identity::{Attestation, NetworkConfig, NodeIdentity, NodeRole};
use crate::secret::Secret;
use crate::status::Status;
use crate::storage::Storage;
use crate::value::Value;

/// A boxed, `Send` future: the shape every asynchronous method of the contract returns, so that
/// the traits can be used as `dyn Engine` and `dyn Running`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A Matter engine that can start a node.
///
/// The binary holds a `Box<dyn Engine>` chosen by feature. An engine starts one node at a time:
/// a second [`start`](Engine::start) while a node runs is [`Error::AlreadyRunning`]; after
/// [`Running::stop`] the engine may be started again.
pub trait Engine: Send + Sync {
    /// Starts a node with the given identity, network settings, attestation credentials and
    /// role, persisting the engine's state in `storage`.
    ///
    /// On success the node runs, has its root endpoint (and, for a bridge, its aggregator
    /// endpoint), and the product may add endpoints. A node without fabrics is reachable on the
    /// network at once; a node with fabrics is once the product has added its endpoints and
    /// said so with [`Running::endpoints_ready`], which every product calls. Whether a
    /// commissioning window is open depends on the persisted state: a node without fabrics
    /// opens a basic window, a node with fabrics does not. The product reads
    /// [`Running::commissioning_state`] instead of assuming either.
    ///
    /// # Errors
    ///
    /// [`Error::AlreadyRunning`] while a node runs, [`Error::InvalidIdentity`] for an identity
    /// or network configuration the engine cannot use, [`Error::Storage`] when the persisted
    /// state cannot be read, [`Error::Engine`] for an implementation-specific failure.
    fn start(
        &self,
        identity: NodeIdentity,
        network: NetworkConfig,
        attestation: Attestation,
        role: NodeRole,
        storage: Arc<dyn Storage>,
    ) -> BoxFuture<'_, Result<Box<dyn Running>, Error>>;

    /// The limits of this engine, so that a configuration can be validated before the node
    /// is started.
    fn capabilities(&self) -> Capabilities;

    /// The controller side of this engine, or `None` when the engine cannot act as a Matter
    /// controller.
    ///
    /// This is how an engine reports the capability: the default is `None`, so an engine that
    /// only serves a device node needs no change, and a product that wants the controller role
    /// finds out before it starts anything. The limits of the controller are
    /// [`ControllerEngine::controller_capabilities`].
    ///
    /// The method exists with the feature `controller` only.
    #[cfg(feature = "controller")]
    fn controller(&self) -> Option<&dyn ControllerEngine> {
        None
    }
}

/// A running node.
///
/// The handle is `Send + Sync`; the product shares it (usually as an `Arc<dyn Running>`)
/// between the task that pulls events and the tasks that set values. Every method is a request
/// to the engine and completes when the engine has applied it. After [`stop`](Running::stop),
/// every method fails with [`Error::NotRunning`].
pub trait Running: Send + Sync {
    /// Adds an endpoint with its device types, clusters and initial attribute values.
    ///
    /// # Errors
    ///
    /// [`Error::DuplicateEndpoint`] when the id is in use (including the root and aggregator
    /// endpoints), [`Error::UnknownEndpoint`] when `parent` names an endpoint that does not
    /// exist, [`Error::InvalidDescription`] when the description is inconsistent (no device
    /// type, the root endpoint id, a listed attribute without an initial value, a value for an
    /// attribute that is not listed, a global attribute in the attribute list, a cluster listed
    /// twice, more than [`SemanticTag::MAX_TAGS`] semantic tags, a tag label longer than
    /// [`SemanticTag::MAX_LABEL_LENGTH`] bytes), [`Error::CapacityExceeded`] when the engine
    /// has no room for another endpoint, [`Error::NotRunning`] after `stop`.
    fn add_endpoint(&self, description: EndpointDescription) -> BoxFuture<'_, Result<(), Error>>;

    /// Removes an endpoint and every endpoint composed under it.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownEndpoint`] when the endpoint was not added by the product,
    /// [`Error::NotRunning`] after `stop`.
    fn remove_endpoint(&self, endpoint: EndpointId) -> BoxFuture<'_, Result<(), Error>>;

    /// Says that the endpoints the node had before it was restarted are added again, as far as
    /// they will be: from now on the node reports to its subscribers and answers clients.
    ///
    /// A node that started with fabrics is silent until this call (see the rules in the
    /// [module documentation](crate::engine)). The product makes it once after every start,
    /// also when some of its endpoints could not be added. On a node that is not held back,
    /// and when it is made again, it changes nothing. Endpoints are added and removed after it
    /// as before it.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] after `stop`.
    fn endpoints_ready(&self) -> BoxFuture<'_, Result<(), Error>>;

    /// Sets the value of one attribute; subscribers are told when it changes.
    ///
    /// A value that is the [same](Value::is_same_as) as the one the node serves is accepted and
    /// not reported.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownEndpoint`] when the endpoint does not exist, [`Error::UnknownAttribute`]
    /// when the endpoint does not list the cluster or the attribute, [`Error::NotRunning`]
    /// after `stop`.
    fn set_attribute(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
        value: Value,
    ) -> BoxFuture<'_, Result<(), Error>>;

    /// Sets several attributes at once; subscribers get one report for the values of the batch
    /// that change, and none when no value does.
    ///
    /// The batch is applied completely or not at all.
    ///
    /// # Errors
    ///
    /// As [`set_attribute`](Running::set_attribute), for the first value that is rejected.
    fn set_attributes(&self, values: Vec<AttributeValue>) -> BoxFuture<'_, Result<(), Error>>;

    /// Emits an event of a cluster on an endpoint with `payload` as its fields.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownEndpoint`] when the endpoint does not exist, [`Error::UnknownEvent`]
    /// when the endpoint does not list the cluster or the event, [`Error::NotRunning`] after
    /// `stop`.
    fn emit_event(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        event: EventId,
        payload: Value,
    ) -> BoxFuture<'_, Result<(), Error>>;

    /// Marks a bridged endpoint reachable or unreachable.
    ///
    /// A convenience over the `Reachable` attribute and the `ReachableChanged` event of the
    /// Bridged Device Basic Information cluster (see [`bridged_device`]): it sets the attribute
    /// and emits the event in one request. The event is emitted on every call, the attribute is
    /// reported when it changes. The endpoint must list that cluster with that attribute.
    ///
    /// # Errors
    ///
    /// As [`set_attribute`](Running::set_attribute).
    fn set_reachable(
        &self,
        endpoint: EndpointId,
        reachable: bool,
    ) -> BoxFuture<'_, Result<(), Error>>;

    /// Answers a [`Event::CommandInvoked`] or [`Event::WriteRequested`].
    ///
    /// # Errors
    ///
    /// [`Error::UnknownCorrelation`] when nothing waits for this correlation (answered already,
    /// timed out, or never issued), [`Error::NotRunning`] after `stop`.
    fn respond(
        &self,
        correlation: Correlation,
        response: Response,
    ) -> BoxFuture<'_, Result<(), Error>>;

    /// The current commissioning state.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] after `stop`.
    fn commissioning_state(&self) -> BoxFuture<'_, Result<CommissioningState, Error>>;

    /// Opens a commissioning window for `timeout`.
    ///
    /// A basic window uses the node's own passcode and discriminator; an enhanced window uses
    /// a temporary passcode the engine generates, which [`pairing_info`](Running::pairing_info)
    /// reports while the window is open. What happens when a window is already open is the
    /// engine's choice (replace or [`Error::Engine`]); a product that needs a defined outcome
    /// closes the window first.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] when the engine cannot open an enhanced window locally
    /// ([`Capabilities::enhanced_window`]), [`Error::NotRunning`] after `stop`.
    fn open_commissioning_window(
        &self,
        window: Window,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<(), Error>>;

    /// Closes the commissioning window; succeeds when none is open.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] after `stop`.
    fn close_commissioning_window(&self) -> BoxFuture<'_, Result<(), Error>>;

    /// The fabrics the node is part of.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] after `stop`.
    fn fabrics(&self) -> BoxFuture<'_, Result<Vec<FabricInfo>, Error>>;

    /// Removes the node from a fabric. A [`Event::FabricRemoved`] follows.
    ///
    /// Whether a node that lost its last fabric opens a commissioning window by itself is the
    /// engine's choice; a product that needs one looks at
    /// [`commissioning_state`](Running::commissioning_state) afterwards.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownFabric`] when no fabric has this index, [`Error::NotRunning`] after
    /// `stop`.
    fn remove_fabric(&self, fabric: FabricIndex) -> BoxFuture<'_, Result<(), Error>>;

    /// The pairing information a commissioner needs: QR code text and manual pairing code.
    ///
    /// Both are secrets (they encode the passcode). Where they are shown is a deliberate
    /// `expose()` at that one place. The text of the QR code names Bluetooth only while the
    /// node would be advertised there, so it is asked for when it is shown, not kept.
    ///
    /// # Errors
    ///
    /// [`Error::PairingCodeUnknown`] when the node has only the verifier of its passcode,
    /// [`Error::NotRunning`] after `stop`.
    fn pairing_info(&self) -> BoxFuture<'_, Result<PairingInfo, Error>>;

    /// Removes every fabric and all persisted engine state; the node keeps running without
    /// fabrics. A [`Event::FabricRemoved`] follows for every fabric that was removed, then a
    /// [`Event::CommissioningChanged`]. Reopening a commissioning window is the product's
    /// decision.
    ///
    /// # Errors
    ///
    /// [`Error::Storage`] when the persisted state cannot be removed, [`Error::NotRunning`]
    /// after `stop`.
    fn factory_reset(&self) -> BoxFuture<'_, Result<(), Error>>;

    /// What the node does about announcing itself over Bluetooth.
    ///
    /// The default is [`BluetoothAdvertising::Off`]: an engine without Bluetooth needs no
    /// change, and neither does a product that never asks.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] after `stop`.
    fn bluetooth_advertising(&self) -> BoxFuture<'_, Result<BluetoothAdvertising, Error>> {
        Box::pin(async { Ok(BluetoothAdvertising::Off) })
    }

    /// Where the node stands with the Wi-Fi of its host.
    ///
    /// The default is [`HostWifiState::OFF`]: an engine that sets up no Wi-Fi needs no
    /// change, and neither does a product that never asks.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] after `stop`.
    fn host_wifi(&self) -> BoxFuture<'_, Result<HostWifiState, Error>> {
        Box::pin(async { Ok(HostWifiState::OFF) })
    }

    /// The side of the node that takes updates of its own software, or `None` when the
    /// engine was not told that the node does.
    ///
    /// The default is `None`: an engine that takes no updates needs no change, and neither
    /// does a product that never asks. What a node with it does, and that a node without
    /// it is the node it always was, is in the [`self_update`](crate::self_update) module.
    ///
    /// The method exists with the feature `self-update` only.
    #[cfg(feature = "self-update")]
    fn self_update(&self) -> Option<&dyn crate::self_update::SelfUpdate> {
        None
    }

    /// The limits of the engine; the same as [`Engine::capabilities`].
    fn capabilities(&self) -> Capabilities;

    /// Waits for the next event.
    ///
    /// The last event of a node is [`Event::Stopped`]; after it, and whenever the node is not
    /// running, the method fails with [`Error::NotRunning`] instead of waiting forever.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] once the stop event has been delivered.
    fn next_event(&self) -> BoxFuture<'_, Result<Event, Error>>;

    /// Stops the node: it leaves the network and answers nothing any more. A
    /// [`Event::Stopped`] with [`StopReason::Requested`] is the last event.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] when the node was stopped already.
    fn stop(&self) -> BoxFuture<'_, Result<(), Error>>;
}

/// One attribute value for [`Running::set_attributes`].
#[derive(Debug, Clone, PartialEq)]
pub struct AttributeValue {
    /// The endpoint.
    pub endpoint: EndpointId,
    /// The cluster on the endpoint.
    pub cluster: ClusterId,
    /// The attribute in the cluster.
    pub attribute: AttributeId,
    /// The new value.
    pub value: Value,
}

/// Identifies a pending command or write so that the product's response finds it.
///
/// The engine issues it with the event; the product passes it back to [`Running::respond`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Correlation(u64);

impl Correlation {
    /// Wraps a raw correlation; for engine implementations.
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// The raw correlation.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for Correlation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// The product's answer to a command or a write.
///
/// For a command, `payload` is the response command's fields, or `None` when the command has
/// no response other than the status. For a write, `payload` is ignored.
#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    /// The status reported to the client.
    pub status: Status,
    /// The response payload, for commands with a response.
    pub payload: Option<Value>,
}

impl Response {
    /// A successful response without payload.
    #[must_use]
    pub const fn success() -> Self {
        Self {
            status: Status::Success,
            payload: None,
        }
    }

    /// A successful response with a payload.
    #[must_use]
    pub const fn with_payload(payload: Value) -> Self {
        Self {
            status: Status::Success,
            payload: Some(payload),
        }
    }

    /// A response with a status and no payload.
    #[must_use]
    pub const fn status(status: Status) -> Self {
        Self {
            status,
            payload: None,
        }
    }
}

/// What the engine reports to the product.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Event {
    /// A client invoked a command on an endpoint the product added. Answer with
    /// [`Running::respond`].
    CommandInvoked {
        /// The correlation for the response.
        correlation: Correlation,
        /// The endpoint.
        endpoint: EndpointId,
        /// The cluster on the endpoint.
        cluster: ClusterId,
        /// The command.
        command: CommandId,
        /// The command fields; [`Value::Null`] when the command has none.
        payload: Value,
        /// The fabric the client belongs to, when the request came over a fabric-scoped session.
        fabric: Option<FabricIndex>,
    },
    /// A client wants to write an attribute the product listed. Answer with
    /// [`Running::respond`]; [`Status::Success`] makes the engine store the value.
    WriteRequested {
        /// The correlation for the response.
        correlation: Correlation,
        /// The endpoint.
        endpoint: EndpointId,
        /// The cluster on the endpoint.
        cluster: ClusterId,
        /// The attribute.
        attribute: AttributeId,
        /// The value the client wants to write.
        value: Value,
        /// The fabric the client belongs to, when the request came over a fabric-scoped session.
        fabric: Option<FabricIndex>,
    },
    /// The commissioning state changed: a window opened or closed, or the node gained or lost
    /// its first or last fabric.
    CommissioningChanged(CommissioningState),
    /// The node joined a fabric.
    FabricAdded(FabricInfo),
    /// The node left a fabric.
    FabricRemoved(FabricIndex),
    /// A node that provides updates announced itself to this node. It is kept nowhere: a
    /// product that wants to ask it does so with
    /// [`SelfUpdate::ask_provider`](crate::self_update::SelfUpdate::ask_provider).
    ///
    /// The event exists with the feature `self-update` only.
    #[cfg(feature = "self-update")]
    UpdateProviderAnnounced(crate::self_update::UpdateProvider),
    /// The default providers of the node's fabrics are other ones than before: an
    /// administrator wrote its fabric's, or a fabric with one was removed.
    /// [`SelfUpdate::providers`](crate::self_update::SelfUpdate::providers) lists them.
    ///
    /// The event exists with the feature `self-update` only.
    #[cfg(feature = "self-update")]
    UpdateProvidersChanged,
    /// The node stopped; no further event follows.
    Stopped(StopReason),
}

/// Why a node stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StopReason {
    /// The product called [`Running::stop`].
    Requested,
    /// The engine failed; the text is the engine's diagnosis.
    Failed(String),
}

/// The kind of commissioning window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Window {
    /// Basic commissioning: the node's own passcode and discriminator.
    Basic,
    /// Enhanced commissioning: a temporary passcode generated for this window.
    Enhanced,
}

/// Whether the node has fabrics and whether a commissioning window is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommissioningState {
    /// Whether the node is part of at least one fabric.
    pub commissioned: bool,
    /// The window that is open, if any.
    pub window: Option<Window>,
}

/// A fabric the node is part of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FabricInfo {
    /// The index of the fabric on this node.
    pub index: FabricIndex,
    /// The vendor id of the fabric's administrator.
    pub vendor_id: VendorId,
    /// The fabric id, unique to the administrator.
    pub fabric_id: u64,
    /// The node id of this node within the fabric.
    pub node_id: u64,
    /// The label the administrator gave the fabric.
    pub label: String,
}

/// What a commissioner needs to pair with the node.
///
/// `qr_text` and `manual_code` encode the passcode and are secrets; the `Debug` output of this
/// struct shows only the discriminator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingInfo {
    /// The text of the QR code (`MT:...`).
    pub qr_text: Secret<String>,
    /// The 11- or 21-digit manual pairing code.
    pub manual_code: Secret<String>,
    /// The discriminator the window uses.
    pub discriminator: u16,
}

/// The limits of an engine. `None` means no limit beyond memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// How many endpoints the product may add.
    pub max_endpoints: Option<usize>,
    /// How many fabrics the node can join.
    pub max_fabrics: Option<usize>,
    /// How many subscriptions the node can serve at once.
    pub max_subscriptions: Option<usize>,
    /// Whether [`Running::open_commissioning_window`] supports [`Window::Enhanced`].
    pub enhanced_window: bool,
    /// The limits of the engine's groups; `None` when the engine serves no groups and refuses
    /// an endpoint described with [`EndpointDescription::groups`].
    pub groups: Option<GroupLimits>,
}

/// The limits of an engine's groups. `None` means no limit beyond memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupLimits {
    /// How many groups one fabric may have on the node.
    pub groups_per_fabric: Option<usize>,
    /// How many endpoints of the node one group of a fabric may have as members.
    pub endpoints_per_group: Option<usize>,
}

impl GroupLimits {
    /// No limits.
    #[must_use]
    pub const fn unbounded() -> Self {
        Self {
            groups_per_fabric: None,
            endpoints_per_group: None,
        }
    }
}

impl Capabilities {
    /// No limits, enhanced window and groups supported.
    #[must_use]
    pub const fn unbounded() -> Self {
        Self {
            max_endpoints: None,
            max_fabrics: None,
            max_subscriptions: None,
            enhanced_window: true,
            groups: Some(GroupLimits::unbounded()),
        }
    }
}

/// The ids of the Bridged Device Basic Information cluster that
/// [`Running::set_reachable`] uses.
///
/// Together with the Descriptor ids of [`descriptor`] they are the only cluster ids the facade
/// knows; the convenience exists because every
/// bridged endpoint carries this cluster and the pair "set `Reachable`, emit
/// `ReachableChanged`" is the one cluster rule a bridge needs from every engine.
pub mod bridged_device {
    use crate::id::{AttributeId, ClusterId, EventId};

    /// The Bridged Device Basic Information cluster.
    pub const CLUSTER: ClusterId = ClusterId::new(0x0039);
    /// The `Reachable` attribute.
    pub const REACHABLE: AttributeId = AttributeId::new(0x0011);
    /// The `ReachableChanged` event; its payload is a struct with the field
    /// [`REACHABLE_NEW_VALUE_TAG`] holding the new `Reachable` value.
    pub const REACHABLE_CHANGED: EventId = EventId::new(0x0003);
    /// The tag of the `ReachableNewValue` field of `ReachableChanged`.
    pub const REACHABLE_NEW_VALUE_TAG: u64 = 0;
}

/// The ids of the Groups cluster, which an engine serves itself on the endpoints described
/// with [`EndpointDescription::groups`].
///
/// The engine serves the cluster with the `GroupNames` feature: `NameSupport` has its
/// `GroupNames` bit set and a group keeps the name a controller gave it. Ids from the Groups
/// cluster of the Matter 1.6 data model (`data_model/1.6/clusters/Groups.xml` in
/// <https://github.com/project-chip/connectedhomeip>).
pub mod groups {
    use crate::id::{AttributeId, ClusterId, CommandId};

    /// The Groups cluster.
    pub const CLUSTER: ClusterId = ClusterId::new(0x0004);
    /// The revision of the cluster definition the engine serves.
    pub const REVISION: u16 = 4;
    /// The `NameSupport` attribute.
    pub const NAME_SUPPORT: AttributeId = AttributeId::new(0x0000);
    /// The `GroupNames` bit of `NameSupport`.
    pub const NAME_SUPPORT_GROUP_NAMES: u8 = 0x80;
    /// The `GroupNames` feature: bit 0 of the cluster's `FeatureMap`.
    pub const FEATURE_GROUP_NAMES: u32 = 0x0001;
    /// The commands the cluster accepts: `AddGroup`, `ViewGroup`, `GetGroupMembership`,
    /// `RemoveGroup`, `RemoveAllGroups`, `AddGroupIfIdentifying`.
    pub const ACCEPTED_COMMANDS: [CommandId; 6] = [
        CommandId::new(0x00),
        CommandId::new(0x01),
        CommandId::new(0x02),
        CommandId::new(0x03),
        CommandId::new(0x04),
        CommandId::new(0x05),
    ];
    /// The responses the cluster generates: to `AddGroup`, `ViewGroup`, `GetGroupMembership`
    /// and `RemoveGroup`.
    pub const GENERATED_COMMANDS: [CommandId; 4] = [
        CommandId::new(0x00),
        CommandId::new(0x01),
        CommandId::new(0x02),
        CommandId::new(0x03),
    ];
}

/// The ids of the Descriptor cluster an engine needs to serve the semantic tags of
/// [`EndpointDescription::tags`].
///
/// The engine serves the Descriptor cluster of every endpoint itself; the product only
/// supplies the tags. With tags, `TagList` is listed and the `TagList` feature is set in the
/// Descriptor's `FeatureMap`. Ids from the Descriptor cluster and the `SemanticTagStruct` of
/// the Matter 1.6 data model (`data_model/1.6/clusters/Descriptor-Cluster.xml` and
/// `globals/Structs.xml` in <https://github.com/project-chip/connectedhomeip>).
pub mod descriptor {
    use crate::id::{AttributeId, ClusterId};

    /// The Descriptor cluster.
    pub const CLUSTER: ClusterId = ClusterId::new(0x001D);
    /// The `TagList` attribute: a list of `SemanticTagStruct`.
    pub const TAG_LIST: AttributeId = AttributeId::new(0x0004);
    /// The `TagList` feature: bit 0 of the Descriptor's `FeatureMap`.
    pub const FEATURE_TAG_LIST: u32 = 0x0001;
    /// Tag of the `MfgCode` field of `SemanticTagStruct`.
    pub const TAG_FIELD_MANUFACTURER_CODE: u64 = 0;
    /// Tag of the `NamespaceID` field of `SemanticTagStruct`.
    pub const TAG_FIELD_NAMESPACE: u64 = 1;
    /// Tag of the `Tag` field of `SemanticTagStruct`.
    pub const TAG_FIELD_TAG: u64 = 2;
    /// Tag of the `Label` field of `SemanticTagStruct`.
    pub const TAG_FIELD_LABEL: u64 = 3;
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::string::String;

    use super::{Capabilities, Correlation, PairingInfo, Response};
    use crate::secret::{REDACTED, Secret};
    use crate::status::Status;
    use crate::value::Value;

    #[test]
    fn response_constructors() {
        assert_eq!(
            Response::success(),
            Response {
                status: Status::Success,
                payload: None
            }
        );
        assert_eq!(
            Response::with_payload(Value::U8(1)),
            Response {
                status: Status::Success,
                payload: Some(Value::U8(1))
            }
        );
        assert_eq!(
            Response::status(Status::Busy),
            Response {
                status: Status::Busy,
                payload: None
            }
        );
    }

    #[test]
    fn correlation_round_trips_and_displays() {
        let correlation = Correlation::new(7);
        assert_eq!(correlation.raw(), 7);
        assert_eq!(format!("{correlation}"), "#7");
    }

    #[test]
    fn capabilities_unbounded_has_no_limits() {
        let capabilities = Capabilities::unbounded();
        assert_eq!(capabilities.max_endpoints, None);
        assert_eq!(capabilities.max_fabrics, None);
        assert_eq!(capabilities.max_subscriptions, None);
        assert!(capabilities.enhanced_window);
    }

    #[test]
    fn pairing_info_debug_redacts_codes() {
        let info = PairingInfo {
            qr_text: Secret::new(String::from("MT:SECRETQR")),
            manual_code: Secret::new(String::from("34970112332")),
            discriminator: 3840,
        };
        let output = format!("{info:?}");
        assert!(output.contains(REDACTED));
        assert!(output.contains("3840"));
        assert!(!output.contains("SECRETQR"));
        assert!(!output.contains("34970112332"));
    }
}
