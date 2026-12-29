//! The controller contract: how the product commissions devices and talks to them.
//!
//! An engine that can act as a Matter controller implements [`ControllerEngine`] next to
//! [`Engine`](crate::Engine). The controller is no node of its own: it lives on the node the
//! engine runs ([`Engine::start`](crate::Engine::start)), as one more fabric of that node, the
//! fabric the controller administers. The node keeps everything it does for the product (its
//! endpoints, its commissioning window, the fabrics other controllers put it on) and uses the
//! same network port and the same storage for the controller.
//! [`ControllerEngine::start_controller`] starts the controller on the running node and hands
//! back a [`ControllerRunning`] handle. Through the handle the product discovers and
//! commissions devices, reads and writes their attributes, invokes their commands, subscribes
//! to their reports and pulls the [`ControllerEvent`]s the engine produces. An engine that is no
//! controller says so: its [`Engine::controller`](crate::Engine::controller) is `None`.
//!
//! The whole contract is behind the feature `controller` of this crate, which is off by
//! default and which the controller role turns on: a product that is built without the role
//! contains nothing of the contract, not even the controller variants of [`Error`].
//!
//! Everything is phrased in the product's terms with dynamic [`Value`]s. The engine carries no
//! cluster knowledge here either: a path names raw ids, a result is a value or a status.
//!
//! # What a controller engine guarantees
//!
//! Every implementation, the fake controller included, keeps these rules; the engine-agnostic
//! controller suite checks them:
//!
//! - **The controller lives and ends with its node.** Without a running node
//!   [`ControllerEngine::start_controller`] fails with [`Error::NotRunning`]. When the node
//!   stops, the controller stops with it: its last event is [`ControllerEvent::Stopped`] with
//!   the reason the node stopped for. Stopping the controller leaves the node running.
//! - **One fabric per storage.** The storage is the node's
//!   ([`Storage`](crate::Storage), given to [`Engine::start`](crate::Engine::start)). The
//!   first start on a node with an empty storage creates the controller's fabric from the
//!   [`ControllerIdentity`]; every later start on a node with the same storage finds the same
//!   fabric again ([`ControllerRunning::fabric`] reports the same root key). A stored fabric
//!   is never replaced silently: an identity that contradicts it is
//!   [`Error::InvalidIdentity`]. The engine keeps its state under keys that start with
//!   `engine/`.
//! - **The controller's fabric is not the node's commissioning.** The node does not count the
//!   controller's fabric among the fabrics it reports to the product
//!   ([`Running::fabrics`](crate::Running::fabrics),
//!   [`Event::FabricAdded`](crate::Event::FabricAdded)): a node whose only fabric is the
//!   controller's is not commissioned
//!   ([`CommissioningState`](crate::CommissioningState)).
//! - **Node ids are the product's.** The product chooses the node id a device gets when it is
//!   commissioned and names the device by it afterwards. The engine does not allocate ids and
//!   keeps no list of nodes; a node it cannot reach is [`Error::NodeUnreachable`].
//! - **Commissioning is all or nothing.** [`ControllerRunning::commission`] resolves `Ok` only
//!   after the device confirmed the end of commissioning on an operational session. When it
//!   fails, is refused by the attestation policy or is cancelled, the device is left
//!   commissionable and can be commissioned again at once. Its progress is reported as
//!   [`ControllerEvent::CommissioningStep`] events in ascending order of
//!   [`CommissioningStep`], each step at most once.
//! - **Attestation is decided by the policy, and named.** What the attestation check found is
//!   reported as [`ControllerEvent::AttestationFindings`] before the decision takes effect. A
//!   finding whose kind the [`AttestationPolicy`] does not accept ends the commissioning with
//!   [`Error::AttestationRejected`], which lists the kinds that were not accepted. The default
//!   policy accepts nothing.
//! - **Results are per path.** A read, write or invoke that reached the device succeeds as a
//!   whole and reports a value or a [`PeerStatus`] for every path. A concrete path that does not
//!   exist is a status entry; a wildcard path yields only what exists. The call itself fails
//!   only when the device was not reached or refused the whole interaction.
//! - **A subscription is established once and lost once.** [`ControllerRunning::subscribe`]
//!   makes one attempt and never retries. The primed values arrive as
//!   [`ControllerEvent::Report`]s, then [`ControllerEvent::SubscriptionEstablished`]; both are
//!   queued before `subscribe` resolves. The engine watches the liveness of the subscription
//!   and reports its end as exactly one [`ControllerEvent::SubscriptionLost`], after which the
//!   id is unknown. [`ControllerRunning::unsubscribe`] ends it without that event.
//!   Resubscribing is the product's decision.
//! - **The controller's fabric comes back.** The node shares its fabric table with the
//!   controller, so an administrator of another fabric of the node can remove the
//!   controller's fabric from it. The engine notices that by itself: it ends every
//!   subscription ([`ControllerEvent::SubscriptionLost`] for each established one), reports
//!   [`ControllerEvent::FabricLost`] and installs the same fabric again, after which it
//!   reports [`ControllerEvent::FabricRestored`]. While the fabric is missing, every request
//!   that needs it fails with [`Error::FabricMissing`] and changes nothing. An attempt that
//!   fails, for example because the fabric table is full, is reported once per reason as
//!   [`ControllerEvent::FabricRestoreFailed`] and repeated with a growing delay and whenever
//!   the table gets room; a fabric that is removed again right after it came back is
//!   installed again with a growing delay as well. Only a stop of the controller ends that.
//! - **Events are delivered in order** to one consumer; the last event of a controller is
//!   [`ControllerEvent::Stopped`], after which every method fails with [`Error::NotRunning`].
//! - **One node never blocks another.** While a device is unreachable or being commissioned,
//!   requests to other devices are served.
//! - **Secrets stay secret.** Pairing codes, passcodes, Wi-Fi passwords and Thread datasets
//!   enter as [`Secret`] and appear in no error, event or `Debug` output.
//! - **Bluetooth is a second way to a device, and optional.** A commissioning says where the
//!   device is looked for ([`SearchOver`]): on the network, over Bluetooth, or both. A device
//!   found over Bluetooth is not on the network yet; it is given the network the
//!   [`CommissioningOptions`] offer for its kind ([`NetworkCredentials`]) and joins it before
//!   it is looked for under its new identity. A device that needs a network nobody offered is
//!   refused with [`Error::NetworkCredentialsMissing`] before anything of the fabric is
//!   installed on it; a device that does not take or cannot join the network it is given is
//!   [`Error::NetworkRefused`]. A device with a cable needs no network and gets none. An
//!   engine without Bluetooth, or whose radio is gone, says so
//!   ([`ControllerRunning::bluetooth`]): a commissioning over Bluetooth alone fails with
//!   [`Error::BluetoothUnavailable`] before it reports a step, one over both goes on over
//!   the network. A device nobody found where Bluetooth was looked at is
//!   [`Error::DeviceNotFound`]. One commissioning uses the radio at a time; a further one
//!   waits for its turn. A commissioning that ends, however it ends, leaves no scan and no
//!   connection behind.
//! - **Capacity is reported, not hidden.** [`ControllerEngine::controller_capabilities`] states
//!   the limits; an operation beyond one fails with [`Error::CapacityExceeded`] and changes
//!   nothing.
//! - **A window the controller opens has a code of its own.**
//!   [`ControllerRunning::open_commissioning_window`] opens an enhanced commissioning window on
//!   a node of the controller's fabric. The engine draws a fresh passcode and discriminator for
//!   every window, computes what the device needs to check them, and hands the pairing codes
//!   back once, as [`Secret`]s; it keeps nothing of them. A device that has a window open
//!   already is [`Error::WindowAlreadyOpen`] and keeps the window it has.
//!   [`ControllerRunning::close_commissioning_window`] closes the window early.
//! - **Other administrators are seen, and only they are removed.**
//!   [`ControllerRunning::fabrics`] reads every fabric a node is on, those of other
//!   administrators included, and says which one is the controller's.
//!   [`ControllerRunning::remove_fabric`] takes another administrator's fabric off the node;
//!   the controller's own is refused with [`Error::OwnFabric`], because leaving a node is
//!   [`ControllerRunning::decommission`].
//! - **A command for a group is sent, not answered.** [`ControllerRunning::invoke_group`]
//!   sends one command to every member of a group of the controller's fabric, in one message
//!   that goes out by IPv6 multicast on the interface the node uses. Nobody answers a
//!   message for a group, so `Ok` says that the message was given to the node's network side
//!   and nothing else: not that a device received it, and not that a device carried the
//!   command out. A
//!   product that needs to know reads or subscribes to the devices. A node without a network
//!   that reaches a group is [`Error::NetworkUnavailable`].
//! - **The key of a group is given once, and never shown.** The controller can send to a
//!   group only with the group's key, which [`ControllerRunning::set_group_key`] gives it.
//!   The key is kept with the controller's fabric in the node's storage: it survives a
//!   restart, and it goes with the fabric when that is lost. A group without a key is
//!   [`Error::UnknownGroup`]. The key travels as a [`Secret`]; no engine logs it or hands it
//!   back. Giving the key to the devices of the group, and making their endpoints members,
//!   is the product's part, done with [`ControllerRunning::invoke`] and
//!   [`ControllerRunning::write`] on the devices' Group Key Management, Groups and Access
//!   Control clusters.
//! - **A device is updated on request, one node and one version at a time.**
//!   [`ControllerRunning::update`] offers one image to one node of the controller's fabric,
//!   after it has checked the image against what the device reports about itself, and
//!   follows the device until it runs the new version or the update has ended in another
//!   way; every end has a name ([`UpdateEnd`]). Nobody else is offered anything, and the
//!   access the device needs on the controller's node ends with the update. The image is
//!   read in pieces from an [`ImageSource`] and never held in memory. The rules of an
//!   update, and which check is whose, are in the [`update`](crate::update) module. An
//!   engine that gives no updates answers [`Error::Unsupported`].
//! - **The controller names only its own fabric.**
//!   [`ControllerRunning::update_fabric_label`] sets the label the node keeps for the
//!   controller's fabric, which other administrators see; a node that refuses it keeps the
//!   label it had.

use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::net::SocketAddr;
use core::time::Duration;

pub use crate::bluetooth::BluetoothFault;
use crate::engine::{BoxFuture, StopReason, Window};
use crate::error::Error;
use crate::id::{
    AttributeId, ClusterId, CommandId, DeviceTypeId, EndpointId, EventId, FabricIndex, GroupId,
    NodeId, ProductId, SubscriptionId, VendorId,
};
use crate::secret::Secret;
use crate::status::Status;
pub use crate::update::{
    DeviceFirmware, DigestAlgorithm, ImageDigest, ImageFault, ImageHeader, ImageReadError,
    ImageSource, RequestorState, UpdateEnd, UpdateRequest, UpdateStep, UpdateTiming,
};
use crate::value::Value;

/// A Matter engine that can start a controller on the node it runs.
///
/// A product reaches it through [`Engine::controller`](crate::Engine::controller) of the engine
/// its build selected, after it started the node with [`Engine::start`](crate::Engine::start).
/// The controller is a further fabric of that node, not a node of its own: it uses the node's
/// network port and keeps its fabric and keys in the node's storage. An engine starts one
/// controller at a time.
pub trait ControllerEngine: Send + Sync {
    /// Starts the controller on the running node with the given identity, trusting `trust`
    /// when it attests devices. Its fabric and keys are kept in the node's storage.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] when the engine runs no node, [`Error::AlreadyRunning`] while a
    /// controller runs, [`Error::InvalidIdentity`] for an identity the engine cannot use or
    /// that contradicts the fabric already stored, [`Error::CapacityExceeded`] when the node
    /// has no room for one more fabric, [`Error::Storage`] when the persisted state cannot be
    /// read or written, [`Error::Engine`] for an implementation-specific failure.
    fn start_controller(
        &self,
        identity: ControllerIdentity,
        trust: AttestationTrust,
    ) -> BoxFuture<'_, Result<Box<dyn ControllerRunning>, Error>>;

    /// The limits of this engine as a controller.
    fn controller_capabilities(&self) -> ControllerCapabilities;
}

/// A running controller.
///
/// The handle is `Send + Sync`; the product shares it between the task that pulls events and
/// the tasks that issue requests. After [`stop`](ControllerRunning::stop) every method fails
/// with [`Error::NotRunning`].
pub trait ControllerRunning: Send + Sync {
    /// The controller's fabric and its own place in it.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] after `stop`.
    fn fabric(&self) -> BoxFuture<'_, Result<ControllerFabricInfo, Error>>;

    /// Looks for commissionable devices on the network for `window` and returns those that
    /// fit `filter`: [`discover_over`](ControllerRunning::discover_over) the network.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] after `stop`.
    fn discover(
        &self,
        filter: CommissionableFilter,
        window: Duration,
    ) -> BoxFuture<'_, Result<Vec<Commissionable>, Error>> {
        self.discover_over(filter, window, SearchOver::Network)
    }

    /// Looks for commissionable devices for `window` where `search` says and returns those
    /// that fit `filter`. Each device says how it was seen ([`Commissionable::medium`]); a
    /// device seen both ways is listed for each. Looking over both goes on over the network
    /// when Bluetooth is not available.
    ///
    /// # Errors
    ///
    /// [`Error::BluetoothUnavailable`] when only Bluetooth was asked for and the engine has
    /// none or its radio is gone, [`Error::NotRunning`] after `stop`.
    fn discover_over(
        &self,
        filter: CommissionableFilter,
        window: Duration,
        search: SearchOver,
    ) -> BoxFuture<'_, Result<Vec<Commissionable>, Error>>;

    /// Whether the controller can use Bluetooth right now, and why not when it cannot. The
    /// engine asks its radio; nothing is cached, so a radio that was plugged in later is
    /// seen.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] after `stop`.
    fn bluetooth(&self) -> BoxFuture<'_, Result<BluetoothState, Error>>;

    /// Commissions the device `target` names into the controller's fabric as `node`.
    ///
    /// Progress arrives as [`ControllerEvent::CommissioningStep`] events and what the
    /// attestation check found as [`ControllerEvent::AttestationFindings`]; `policy` decides
    /// whether findings end the commissioning. On any failure the device is left
    /// commissionable.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`] when `node` is no operational node id,
    /// [`Error::InvalidPairingCode`] for a code that is no Matter pairing code,
    /// [`Error::CommissioningInProgress`] when a commissioning for `node` runs already,
    /// [`Error::AttestationRejected`] when the policy does not accept a finding,
    /// [`Error::CommissioningCancelled`] after
    /// [`cancel_commissioning`](ControllerRunning::cancel_commissioning),
    /// [`Error::CommissioningFailed`] naming the step for every other failure (device not
    /// found, wrong passcode, the device refused a step, the session was lost),
    /// [`Error::CapacityExceeded`], [`Error::NotRunning`] after `stop`.
    fn commission(
        &self,
        target: PairingTarget,
        node: NodeId,
        policy: AttestationPolicy,
    ) -> BoxFuture<'_, Result<CommissionedNode, Error>> {
        self.commission_with(target, node, policy, CommissioningOptions::default())
    }

    /// Commissions the device `target` names as [`commission`](ControllerRunning::commission)
    /// does, looking for it where `options` say and giving it the network they offer when it
    /// was found over Bluetooth and needs one.
    ///
    /// # Errors
    ///
    /// Those of [`commission`](ControllerRunning::commission), and:
    /// [`Error::InvalidRequest`] for a device at an address that is to be looked for over
    /// Bluetooth only, and for network credentials no device could take (an empty network
    /// name or dataset, a name or password of a length Wi-Fi does not have),
    /// [`Error::BluetoothUnavailable`] when only Bluetooth was asked for and the engine has
    /// none or its radio is gone, [`Error::DeviceNotFound`] when Bluetooth was looked at and
    /// no device with the discriminator of the pairing code was seen,
    /// [`Error::NetworkCredentialsMissing`] for a device that needs a network of a kind the
    /// options do not offer, [`Error::NetworkRefused`] for a device that did not take the
    /// network or did not join it.
    fn commission_with(
        &self,
        target: PairingTarget,
        node: NodeId,
        policy: AttestationPolicy,
        options: CommissioningOptions,
    ) -> BoxFuture<'_, Result<CommissionedNode, Error>>;

    /// Cancels the commissioning of `node` that is in progress; its
    /// [`commission`](ControllerRunning::commission) resolves with
    /// [`Error::CommissioningCancelled`] and the device is left commissionable.
    ///
    /// # Errors
    ///
    /// [`Error::NoCommissioning`] when none is in progress for `node`, [`Error::NotRunning`]
    /// after `stop`.
    fn cancel_commissioning(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>>;

    /// Removes the controller's fabric from the device, then forgets the node as
    /// [`forget`](ControllerRunning::forget) does.
    ///
    /// # Errors
    ///
    /// [`Error::NodeUnreachable`] when the device cannot be told (nothing is forgotten then),
    /// [`Error::InteractionRefused`] when it refuses, [`Error::NotRunning`] after `stop`.
    fn decommission(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>>;

    /// Drops what the engine holds for `node` (sessions and subscriptions, without a
    /// [`ControllerEvent::SubscriptionLost`]) without telling the device. Succeeds for a node
    /// the engine holds nothing for.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] after `stop`.
    fn forget(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>>;

    /// Opens an enhanced commissioning window on `node` for `timeout`, so that another
    /// administrator can commission the device into its fabric as well. The pairing codes of
    /// the window are drawn for this window and returned once; the engine does not keep them.
    /// The device closes the window by itself after `timeout` or when it was commissioned.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`] for a `timeout` outside [`MIN_WINDOW_TIMEOUT`] to
    /// [`MAX_WINDOW_TIMEOUT`] (nothing is sent then), [`Error::WindowAlreadyOpen`] when the
    /// device has a window open, [`Error::NodeUnreachable`], [`Error::InteractionRefused`]
    /// when the device refuses for another reason, [`Error::NotRunning`] after `stop`.
    fn open_commissioning_window(
        &self,
        node: NodeId,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<OpenedWindow, Error>>;

    /// Closes the commissioning window that is open on `node`, whoever opened it.
    ///
    /// # Errors
    ///
    /// [`Error::NoWindowOpen`] when the device has none open, [`Error::NodeUnreachable`],
    /// [`Error::InteractionRefused`], [`Error::NotRunning`] after `stop`.
    fn close_commissioning_window(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>>;

    /// Reads the fabrics `node` is on from the device: the controller's own and those of every
    /// other administrator. Nothing is cached; every call asks the device.
    ///
    /// What a device leaves out of an entry is `None` there. An entry without a fabric index
    /// names nothing that could be acted on and is left out.
    ///
    /// # Errors
    ///
    /// [`Error::NodeUnreachable`], [`Error::InteractionRefused`] when the device does not
    /// serve the list, an engine error when what it serves cannot be read or does not show
    /// which fabric is the controller's (a list without it would let the controller's own
    /// fabric pass as another administrator), [`Error::NotRunning`] after `stop`.
    fn fabrics(&self, node: NodeId) -> BoxFuture<'_, Result<Vec<NodeFabric>, Error>>;

    /// Takes the fabric with the index `fabric` off `node`: the administrator of that fabric
    /// loses the device. The controller's own fabric is never removed this way.
    ///
    /// The index is the device's and may name another fabric than it did when the caller read
    /// the list; a caller that acts for a person reads [`fabrics`](ControllerRunning::fabrics)
    /// right before and compares what the person confirmed.
    ///
    /// # Errors
    ///
    /// [`Error::OwnFabric`] when the index is the controller's own fabric on the device,
    /// [`Error::UnknownFabric`] when the device has no fabric with the index,
    /// [`Error::NodeUnreachable`], [`Error::InteractionRefused`], [`Error::NotRunning`] after
    /// `stop`.
    fn remove_fabric(&self, node: NodeId, fabric: FabricIndex) -> BoxFuture<'_, Result<(), Error>>;

    /// Names the controller's own fabric on `node` (`UpdateFabricLabel` of the Operational
    /// Credentials cluster): the name other administrators of the device see for it. A node
    /// that was just commissioned has no label for the controller's fabric until this is
    /// called.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`] for a `label` of more than [`MAX_FABRIC_LABEL_LEN`] bytes
    /// (nothing is sent then), [`Error::FabricLabelConflict`] when another fabric of the node
    /// has the label, [`Error::FabricLabelRefused`] for any other status of the node's answer,
    /// [`Error::NodeUnreachable`], [`Error::InteractionRefused`], [`Error::NotRunning`] after
    /// `stop`. The node keeps the label it had on every error.
    fn update_fabric_label(&self, node: NodeId, label: String) -> BoxFuture<'_, Result<(), Error>>;

    /// Reads attributes of `node`. Every concrete path yields one report, a value with its
    /// data version or a status; a wildcard path yields a report for every attribute that
    /// exists and nothing else. The order of the reports is the device's.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`] for an empty path list, [`Error::NodeUnreachable`],
    /// [`Error::InteractionRefused`], [`Error::CapacityExceeded`] beyond
    /// [`ControllerCapabilities::max_paths_per_request`], [`Error::NotRunning`] after `stop`.
    fn read(
        &self,
        node: NodeId,
        attributes: Vec<AttributePath>,
    ) -> BoxFuture<'_, Result<Vec<AttributeReport>, Error>>;

    /// Writes attributes of `node`; with `timed`, as a timed interaction with that timeout.
    /// Every write yields one result with the status the device gave it.
    ///
    /// # Errors
    ///
    /// As [`read`](ControllerRunning::read).
    fn write(
        &self,
        node: NodeId,
        writes: Vec<AttributeWrite>,
        timed: Option<Duration>,
    ) -> BoxFuture<'_, Result<Vec<WriteResult>, Error>>;

    /// Invokes a command on `node` with `fields` as its fields ([`Value::Null`] when it has
    /// none); with `timed`, as a timed interaction with that timeout.
    ///
    /// # Errors
    ///
    /// [`Error::NodeUnreachable`], [`Error::InteractionRefused`], [`Error::NotRunning`] after
    /// `stop`. A status the device gives the command is not an error but
    /// [`InvokeResult::Status`].
    fn invoke(
        &self,
        node: NodeId,
        command: CommandPath,
        fields: Value,
        timed: Option<Duration>,
    ) -> BoxFuture<'_, Result<InvokeResult, Error>>;

    /// Gives the controller the key of `group`, so that it can send to the group. The key is
    /// kept with the controller's fabric in the node's storage and replaces the one the
    /// group had; giving the same key again changes nothing. The devices of the group are
    /// not told: they get the key from the product.
    ///
    /// The default is an engine that sends to no group.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] by an engine that sends to no group,
    /// [`Error::InvalidRequest`] for group 0 or key set 0 (which is the fabric's own key),
    /// [`Error::CapacityExceeded`] when the fabric has no room for one more group or key set,
    /// or cannot be stored with it (then nothing changed), [`Error::FabricMissing`] while the
    /// controller's fabric is missing on its node, [`Error::NotRunning`] after `stop`.
    fn set_group_key(&self, group: GroupId, key: GroupKey) -> BoxFuture<'_, Result<(), Error>> {
        let _ = (group, key);
        Box::pin(async {
            Err(Error::Unsupported {
                operation: "commands for groups",
            })
        })
    }

    /// Sends `command` with `fields` as its fields ([`Value::Null`] when it has none) to
    /// every member of `group`: one message by IPv6 multicast, on the interface the node
    /// uses. It resolves when the message was given to the node's network side; what goes
    /// wrong after that is logged, not reported. No device answers a command for a group, so
    /// `Ok` never says that a device received it or carried it out.
    ///
    /// The default is an engine that sends to no group.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] by an engine that sends to no group, [`Error::UnknownGroup`]
    /// when the controller has no key for the group
    /// ([`set_group_key`](ControllerRunning::set_group_key)), [`Error::NetworkUnavailable`]
    /// when the node has no network that reaches a group, [`Error::FabricMissing`] while the
    /// controller's fabric is missing on its node, [`Error::NotRunning`] after `stop`.
    fn invoke_group(
        &self,
        group: GroupId,
        command: GroupCommand,
        fields: Value,
    ) -> BoxFuture<'_, Result<(), Error>> {
        let _ = (group, command, fields);
        Box::pin(async {
            Err(Error::Unsupported {
                operation: "commands for groups",
            })
        })
    }

    /// Updates the firmware of `node` to the version and with the image of `request`, and
    /// resolves when the update has ended, with how it ended.
    ///
    /// The engine reads what the device runs, checks the image against it (see the
    /// [`update`](crate::update) module for every check), tells the device that this node
    /// has an update for it, offers the image to that device alone, serves its download and
    /// waits for the device to come back with the new version. The steps are reported as
    /// [`ControllerEvent::UpdateStep`] and the transfer as
    /// [`ControllerEvent::UpdateProgress`], all queued before the call resolves. An update
    /// takes as long as the device takes: minutes, with a device that asks its user, more.
    ///
    /// The default is an engine that gives no updates.
    ///
    /// # Errors
    ///
    /// Only what keeps an update from beginning is an error; everything after that is an
    /// [`UpdateEnd`]. [`Error::Unsupported`] by an engine that gives no updates,
    /// [`Error::UpdateInProgress`] while another update is in progress,
    /// [`Error::FabricMissing`] while the controller's fabric is missing on its node,
    /// [`Error::NotRunning`] after `stop`.
    fn update(
        &self,
        node: NodeId,
        request: UpdateRequest,
    ) -> BoxFuture<'_, Result<UpdateEnd, Error>> {
        let _ = (node, request);
        Box::pin(async {
            Err(Error::Unsupported {
                operation: "firmware updates",
            })
        })
    }

    /// Cancels the update of `node`: it ends as [`UpdateEnd::Cancelled`], the device is
    /// offered nothing any more and a transfer in progress is broken off. Resolves as soon
    /// as the update was told; [`update`](ControllerRunning::update) resolves when it has
    /// ended.
    ///
    /// The default is an engine that gives no updates.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] by an engine that gives no updates, [`Error::NoUpdate`] when
    /// no update of that node is in progress, [`Error::UpdateNotCancellable`] once the
    /// device was told to apply the image ([`UpdateStep::Applying`]), [`Error::NotRunning`]
    /// after `stop`.
    fn cancel_update(&self, node: NodeId) -> BoxFuture<'_, Result<(), Error>> {
        let _ = node;
        Box::pin(async {
            Err(Error::Unsupported {
                operation: "firmware updates",
            })
        })
    }

    /// Subscribes to attributes and events of `node`: one attempt, no retry.
    ///
    /// The primed values and events arrive as [`ControllerEvent::Report`]s followed by
    /// [`ControllerEvent::SubscriptionEstablished`], all queued before the call resolves; a
    /// consumer that meets a report of a subscription it does not know yet finds the node in
    /// the event.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`] without any path or with `min_interval` above
    /// `max_interval`, [`Error::NodeUnreachable`], [`Error::InteractionRefused`],
    /// [`Error::CapacityExceeded`] beyond [`ControllerCapabilities::max_subscriptions`] or
    /// [`ControllerCapabilities::max_paths_per_request`], [`Error::NotRunning`] after `stop`.
    fn subscribe(
        &self,
        node: NodeId,
        request: SubscribeRequest,
    ) -> BoxFuture<'_, Result<SubscriptionId, Error>>;

    /// Ends a subscription. No [`ControllerEvent::SubscriptionLost`] follows.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownSubscription`] when the id names no live subscription (never issued,
    /// ended already, or lost), [`Error::NotRunning`] after `stop`.
    fn unsubscribe(&self, subscription: SubscriptionId) -> BoxFuture<'_, Result<(), Error>>;

    /// The limits of the engine; the same as
    /// [`ControllerEngine::controller_capabilities`].
    fn capabilities(&self) -> ControllerCapabilities;

    /// Waits for the next event.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] once [`ControllerEvent::Stopped`] has been delivered.
    fn next_event(&self) -> BoxFuture<'_, Result<ControllerEvent, Error>>;

    /// Stops the controller: subscriptions end without an event, commissionings in progress
    /// are cancelled, and [`ControllerEvent::Stopped`] with [`StopReason::Requested`] is the
    /// last event. The fabric stays in the storage, and the node keeps running.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] when the controller was stopped already.
    fn stop(&self) -> BoxFuture<'_, Result<(), Error>>;
}

/// The longest label a fabric can have, in bytes of UTF-8.
pub const MAX_FABRIC_LABEL_LEN: usize = 32;

/// Who the controller is: the fabric it administers and its own node in it.
///
/// Used when the fabric is created. On later starts the stored fabric counts, and an identity
/// with another fabric id or node id is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerIdentity {
    /// The fabric id of the controller's fabric.
    pub fabric_id: u64,
    /// The controller's own operational node id.
    pub node_id: NodeId,
    /// The vendor id the controller names as administrator of the fabric.
    pub vendor_id: VendorId,
    /// The label the node keeps for the controller's fabric, at most
    /// [`MAX_FABRIC_LABEL_LEN`] bytes. It is taken from the identity of every start. Devices
    /// get a label through [`ControllerRunning::update_fabric_label`] only.
    pub fabric_label: String,
}

/// What the controller trusts when it attests a device.
///
/// The roots are Product Attestation Authority certificates. Reading them from files is the
/// product's part; the engine gets the certificates.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AttestationTrust {
    /// Whether the production roots the engine ships are trusted.
    pub built_in_roots: bool,
    /// Further trusted root certificates, each as DER-encoded X.509.
    pub additional_roots: Vec<Vec<u8>>,
}

/// The limits of an engine as a controller. `None` means no limit beyond memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControllerCapabilities {
    /// How many nodes the controller can hold sessions with at once.
    pub max_nodes: Option<usize>,
    /// How many subscriptions the controller can hold at once.
    pub max_subscriptions: Option<usize>,
    /// How many paths one read, write or subscribe request may name.
    pub max_paths_per_request: Option<usize>,
}

impl ControllerCapabilities {
    /// No limits.
    #[must_use]
    pub const fn unbounded() -> Self {
        Self {
            max_nodes: None,
            max_subscriptions: None,
            max_paths_per_request: None,
        }
    }
}

/// The controller's fabric.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerFabricInfo {
    /// The fabric id.
    pub fabric_id: u64,
    /// The compressed fabric id, which names the fabric in operational discovery.
    pub compressed_fabric_id: u64,
    /// The public key of the fabric's root certificate (uncompressed P-256 point). It is what
    /// tells two fabrics with the same fabric id apart.
    pub root_public_key: Vec<u8>,
    /// The controller's own node id.
    pub node_id: NodeId,
    /// The administrator vendor id.
    pub vendor_id: VendorId,
    /// The fabric label.
    pub label: String,
}

/// Which commissionable devices [`ControllerRunning::discover`] returns. An empty filter fits
/// every device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CommissionableFilter {
    /// Only devices with this discriminator.
    pub discriminator: Option<Discriminator>,
    /// Only devices of this vendor.
    pub vendor_id: Option<VendorId>,
    /// Only devices with this product id.
    pub product_id: Option<ProductId>,
}

impl CommissionableFilter {
    /// Whether `device` fits the filter. A device that does not announce a vendor or product
    /// id fits no filter that names one.
    #[must_use]
    pub fn fits(&self, device: &Commissionable) -> bool {
        self.discriminator
            .is_none_or(|wanted| wanted.fits(device.discriminator))
            && self
                .vendor_id
                .is_none_or(|wanted| device.vendor_id == Some(wanted))
            && self
                .product_id
                .is_none_or(|wanted| device.product_id == Some(wanted))
    }
}

/// A commissioning discriminator as a pairing code carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Discriminator {
    /// The full 12-bit discriminator (QR code).
    Long(u16),
    /// The upper 4 bits of the discriminator (manual pairing code).
    Short(u8),
}

impl Discriminator {
    /// Whether a device with the 12-bit discriminator `long` fits.
    #[must_use]
    pub const fn fits(self, long: u16) -> bool {
        match self {
            Self::Long(wanted) => wanted == long,
            Self::Short(wanted) => (long >> 8) == wanted as u16,
        }
    }
}

/// A commissionable device found on the network. Everything a device may leave out of its
/// announcement is optional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commissionable {
    /// The instance name of the announcement.
    pub instance_name: String,
    /// Where the device answers.
    pub addresses: Vec<SocketAddr>,
    /// The 12-bit discriminator.
    pub discriminator: u16,
    /// The vendor id, when announced.
    pub vendor_id: Option<VendorId>,
    /// The product id, when announced.
    pub product_id: Option<ProductId>,
    /// The primary device type, when announced.
    pub device_type: Option<DeviceTypeId>,
    /// The device name, when announced.
    pub device_name: Option<String>,
    /// The kind of commissioning window the device has open. An advertisement over Bluetooth
    /// does not say which; a device seen there is listed with [`Window::Basic`], the window
    /// of a device that is not on a network yet.
    pub window: Window,
    /// How the device was seen. A device seen over Bluetooth has no addresses, and its
    /// instance name is the name the radio knows it by.
    pub medium: Medium,
}

/// Where the controller looks for a commissionable device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SearchOver {
    /// On the IP network, over DNS-SD: a device that is on the network already.
    #[default]
    Network,
    /// Over Bluetooth LE: a device that is not on a network yet.
    Bluetooth,
    /// Both at once; the device is commissioned where it is found first.
    Both,
}

impl SearchOver {
    /// Whether the network is looked at.
    #[must_use]
    pub const fn network(self) -> bool {
        matches!(self, Self::Network | Self::Both)
    }

    /// Whether Bluetooth is looked at.
    #[must_use]
    pub const fn bluetooth(self) -> bool {
        matches!(self, Self::Bluetooth | Self::Both)
    }

    /// A short, stable name for logs and messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Bluetooth => "bluetooth",
            Self::Both => "both",
        }
    }
}

impl fmt::Display for SearchOver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// How a commissionable device was seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Medium {
    /// On the IP network, by its DNS-SD announcement.
    Network,
    /// Over Bluetooth LE, by its advertisement.
    Bluetooth,
}

impl Medium {
    /// A short, stable name for logs and messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Bluetooth => "bluetooth",
        }
    }
}

impl fmt::Display for Medium {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The kind of network a device joins with credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum NetworkKind {
    /// Wi-Fi.
    Wifi,
    /// Thread.
    Thread,
}

impl NetworkKind {
    /// A short, stable name for logs and messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Wifi => "wifi",
            Self::Thread => "thread",
        }
    }
}

impl fmt::Display for NetworkKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The longest name a Wi-Fi network has, in bytes.
pub const MAX_WIFI_SSID_LEN: usize = 32;

/// The longest password of a Wi-Fi network, in bytes: a key of 64 hexadecimal digits.
pub const MAX_WIFI_PASSWORD_LEN: usize = 64;

/// The longest Thread operational dataset, in bytes.
pub const MAX_THREAD_DATASET_LEN: usize = 254;

/// A network a device is given while it is commissioned over Bluetooth.
///
/// The password and the dataset are secrets, and the name of a Wi-Fi network says where
/// somebody lives: the `Debug` output shows none of them, and the engine logs none of them.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NetworkCredentials {
    /// A Wi-Fi network.
    Wifi {
        /// The name of the network, 1 to [`MAX_WIFI_SSID_LEN`] bytes.
        ssid: Secret<String>,
        /// The password, at most [`MAX_WIFI_PASSWORD_LEN`] bytes; empty for an open network.
        password: Secret<String>,
    },
    /// A Thread network.
    Thread {
        /// The active operational dataset as the TLVs a border router hands out, 1 to
        /// [`MAX_THREAD_DATASET_LEN`] bytes. It contains the network key.
        dataset: Secret<Vec<u8>>,
    },
}

impl NetworkCredentials {
    /// A Wi-Fi network by its name and password.
    #[must_use]
    pub fn wifi(ssid: impl Into<String>, password: impl Into<String>) -> Self {
        Self::Wifi {
            ssid: Secret::new(ssid.into()),
            password: Secret::new(password.into()),
        }
    }

    /// A Thread network by its active operational dataset.
    #[must_use]
    pub fn thread(dataset: impl Into<Vec<u8>>) -> Self {
        Self::Thread {
            dataset: Secret::new(dataset.into()),
        }
    }

    /// The kind of network the credentials are for.
    #[must_use]
    pub const fn kind(&self) -> NetworkKind {
        match self {
            Self::Wifi { .. } => NetworkKind::Wifi,
            Self::Thread { .. } => NetworkKind::Thread,
        }
    }

    /// Whether a device could take the credentials at all.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`] naming what is wrong, never the value: an empty or too long
    /// network name, a too long password, an empty or too long dataset.
    pub fn check(&self) -> Result<(), Error> {
        let invalid = |reason: &str| Error::InvalidRequest {
            reason: String::from(reason),
        };
        match self {
            Self::Wifi { ssid, password } => {
                let ssid = ssid.expose().len();
                if ssid == 0 || ssid > MAX_WIFI_SSID_LEN {
                    return Err(invalid("the name of a Wi-Fi network has 1 to 32 bytes"));
                }
                if password.expose().len() > MAX_WIFI_PASSWORD_LEN {
                    return Err(invalid(
                        "the password of a Wi-Fi network has at most 64 bytes",
                    ));
                }
            }
            Self::Thread { dataset } => {
                let dataset = dataset.expose().len();
                if dataset == 0 || dataset > MAX_THREAD_DATASET_LEN {
                    return Err(invalid("a Thread dataset has 1 to 254 bytes"));
                }
            }
        }
        Ok(())
    }
}

impl fmt::Debug for NetworkCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Not derived: the derived output would show how the fields are called and nothing
        // else, and this says the same in one word that cannot grow a field by accident.
        match self {
            Self::Wifi { .. } => f.write_str("Wifi([REDACTED])"),
            Self::Thread { .. } => f.write_str("Thread([REDACTED])"),
        }
    }
}

/// How a device is commissioned beyond its pairing target: where it is looked for and which
/// networks it may be given. The default looks on the network and offers none, which is a
/// commissioning as [`ControllerRunning::commission`] does it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct CommissioningOptions {
    /// Where the device is looked for.
    pub search: SearchOver,
    /// The networks on offer. A device found over Bluetooth is given the first one of the
    /// kind it joins; a device that is on the network already, or has a cable, gets none.
    pub networks: Vec<NetworkCredentials>,
}

impl CommissioningOptions {
    /// Looks on the network and offers no network.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Looks for the device where `search` says.
    #[must_use]
    pub fn over(mut self, search: SearchOver) -> Self {
        self.search = search;
        self
    }

    /// Offers `network` to a device that needs one of its kind.
    #[must_use]
    pub fn with_network(mut self, network: NetworkCredentials) -> Self {
        self.networks.push(network);
        self
    }

    /// The first network of `kind` on offer.
    #[must_use]
    pub fn network(&self, kind: NetworkKind) -> Option<&NetworkCredentials> {
        self.networks.iter().find(|network| network.kind() == kind)
    }

    /// Whether the options ask for something a device could take.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`], see [`NetworkCredentials::check`].
    pub fn check(&self) -> Result<(), Error> {
        self.networks.iter().try_for_each(NetworkCredentials::check)
    }
}

/// Whether the controller can use Bluetooth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BluetoothState {
    /// A radio is there and answers.
    Ready,
    /// Bluetooth cannot be used, and why.
    Unavailable(BluetoothFault),
}

/// How the controller finds and authenticates the device it commissions.
///
/// Both forms carry the passcode and are secrets: the `Debug` output shows neither the code nor
/// the passcode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingTarget {
    /// A pairing code: the 11- or 21-digit manual code or the text of a QR code (`MT:...`).
    /// The engine finds the device by the discriminator in it.
    Code(Secret<String>),
    /// A device at a known address with its passcode.
    Address {
        /// Where the device answers.
        address: SocketAddr,
        /// The passcode of the device's commissioning window.
        passcode: Secret<u32>,
    },
}

/// A step of commissioning a device, in the order the steps are taken.
///
/// The order follows the commissioning flow of the Matter Core Specification
/// ("Commissioning Flows"); the comparison of two steps is that order. A device that is on
/// the IP network already takes none of the steps that name Bluetooth or a network to join,
/// and a device with a cable that is commissioned over Bluetooth none of the latter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum CommissioningStep {
    /// Looking for the device, on the network, over Bluetooth or both.
    Discovering,
    /// Connecting to the device over Bluetooth. Only for a device found there.
    ConnectingBluetooth,
    /// Establishing the passcode-authenticated session.
    EstablishingPase,
    /// Waiting for a device that is busy with another controller, to ask it again. Only for a
    /// device that said so.
    WaitingForDevice,
    /// Reading what the device says about itself and its commissioning state.
    ReadingDeviceInfo,
    /// Arming the fail-safe timer that undoes a commissioning that does not finish.
    ArmingFailSafe,
    /// Requesting the device's attestation certificates and its signed attestation.
    RequestingAttestation,
    /// Verifying the attestation against the trusted roots and the policy.
    VerifyingAttestation,
    /// Requesting the device's operational certificate signing request.
    RequestingCsr,
    /// Installing the fabric's root certificate and the device's operational certificate.
    InstallingCredentials,
    /// Giving the device the network it is to join. Only for a device found over Bluetooth
    /// that needs one.
    ConfiguringNetwork,
    /// Telling the device to join that network. Only after
    /// [`ConfiguringNetwork`](Self::ConfiguringNetwork).
    JoiningNetwork,
    /// Finding the device under its new operational identity.
    FindingOperational,
    /// Establishing the certificate-authenticated session.
    EstablishingCase,
    /// Telling the device that commissioning is complete.
    Completing,
}

impl CommissioningStep {
    /// Every step in order.
    pub const ALL: [CommissioningStep; 15] = [
        Self::Discovering,
        Self::ConnectingBluetooth,
        Self::EstablishingPase,
        Self::WaitingForDevice,
        Self::ReadingDeviceInfo,
        Self::ArmingFailSafe,
        Self::RequestingAttestation,
        Self::VerifyingAttestation,
        Self::RequestingCsr,
        Self::InstallingCredentials,
        Self::ConfiguringNetwork,
        Self::JoiningNetwork,
        Self::FindingOperational,
        Self::EstablishingCase,
        Self::Completing,
    ];

    /// Whether only a device found over Bluetooth takes the step.
    #[must_use]
    pub const fn is_bluetooth_only(self) -> bool {
        matches!(
            self,
            Self::ConnectingBluetooth | Self::ConfiguringNetwork | Self::JoiningNetwork
        )
    }

    /// Whether the step gives a device its network: taken only by a device found over
    /// Bluetooth that joins a network with credentials.
    #[must_use]
    pub const fn is_network_setup(self) -> bool {
        matches!(self, Self::ConfiguringNetwork | Self::JoiningNetwork)
    }

    /// A short, stable name for logs and messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Discovering => "discovering",
            Self::ConnectingBluetooth => "connecting-bluetooth",
            Self::EstablishingPase => "establishing-pase",
            Self::WaitingForDevice => "waiting-for-busy-device",
            Self::ReadingDeviceInfo => "reading-device-info",
            Self::ArmingFailSafe => "arming-fail-safe",
            Self::RequestingAttestation => "requesting-attestation",
            Self::VerifyingAttestation => "verifying-attestation",
            Self::RequestingCsr => "requesting-csr",
            Self::InstallingCredentials => "installing-credentials",
            Self::ConfiguringNetwork => "configuring-network",
            Self::JoiningNetwork => "joining-network",
            Self::FindingOperational => "finding-operational",
            Self::EstablishingCase => "establishing-case",
            Self::Completing => "completing",
        }
    }
}

impl fmt::Display for CommissioningStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What a device attestation check can find wrong.
///
/// A device without findings presented a certificate chain up to a trusted root, signed the
/// attestation with it and carries a certification declaration that matches it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum AttestationFindingKind {
    /// The certificate chain ends at a root that is not trusted.
    UnknownRoot,
    /// A certificate of the chain is not valid at the time of commissioning.
    CertificateExpired,
    /// The certificate chain does not verify: a signature or a constraint of it is wrong.
    InvalidCertificateChain,
    /// The vendor or product ids of the certificates contradict each other.
    CertificateIdMismatch,
    /// The attestation was not signed by the device's certificate.
    InvalidAttestationSignature,
    /// The attestation does not answer the controller's nonce.
    NonceMismatch,
    /// An element of the attestation cannot be parsed.
    MalformedAttestation,
    /// The certification declaration is signed by the test key of the Matter SDKs.
    TestDeclarationSigner,
    /// The certification declaration is signed by a key that is not known.
    UnknownDeclarationSigner,
    /// The signature of the certification declaration does not verify.
    InvalidDeclarationSignature,
    /// The certification declaration does not cover the device's vendor or product id.
    DeclarationIdMismatch,
}

impl AttestationFindingKind {
    /// Every kind this version of the facade knows.
    pub const ALL: [AttestationFindingKind; 11] = [
        Self::UnknownRoot,
        Self::CertificateExpired,
        Self::InvalidCertificateChain,
        Self::CertificateIdMismatch,
        Self::InvalidAttestationSignature,
        Self::NonceMismatch,
        Self::MalformedAttestation,
        Self::TestDeclarationSigner,
        Self::UnknownDeclarationSigner,
        Self::InvalidDeclarationSignature,
        Self::DeclarationIdMismatch,
    ];

    /// A short, stable name for logs, messages and configuration files.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::UnknownRoot => "unknown-root",
            Self::CertificateExpired => "certificate-expired",
            Self::InvalidCertificateChain => "invalid-certificate-chain",
            Self::CertificateIdMismatch => "certificate-id-mismatch",
            Self::InvalidAttestationSignature => "invalid-attestation-signature",
            Self::NonceMismatch => "nonce-mismatch",
            Self::MalformedAttestation => "malformed-attestation",
            Self::TestDeclarationSigner => "test-declaration-signer",
            Self::UnknownDeclarationSigner => "unknown-declaration-signer",
            Self::InvalidDeclarationSignature => "invalid-declaration-signature",
            Self::DeclarationIdMismatch => "declaration-id-mismatch",
        }
    }

    /// The kind with this [`name`](Self::name), if any.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

impl fmt::Display for AttestationFindingKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One thing the attestation check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttestationFinding {
    /// What kind of finding it is; the policy decides by it.
    pub kind: AttestationFindingKind,
    /// The engine's explanation for the operator, for example the subject of the unknown root.
    pub detail: String,
}

/// Which attestation findings a commissioning goes on with.
///
/// A set of accepted [`AttestationFindingKind`]s. The default accepts none, so a device with
/// any finding is refused; accepting a kind is how a development device with test certificates
/// is let in.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AttestationPolicy {
    accepted: BTreeSet<AttestationFindingKind>,
}

impl AttestationPolicy {
    /// The policy that accepts no finding.
    #[must_use]
    pub const fn strict() -> Self {
        Self {
            accepted: BTreeSet::new(),
        }
    }

    /// The policy that accepts exactly `kinds`.
    #[must_use]
    pub fn accepting(kinds: impl IntoIterator<Item = AttestationFindingKind>) -> Self {
        Self {
            accepted: kinds.into_iter().collect(),
        }
    }

    /// Whether findings of `kind` are accepted.
    #[must_use]
    pub fn accepts(&self, kind: AttestationFindingKind) -> bool {
        self.accepted.contains(&kind)
    }

    /// The accepted kinds in their order.
    pub fn accepted(&self) -> impl Iterator<Item = AttestationFindingKind> + '_ {
        self.accepted.iter().copied()
    }

    /// The kinds among `findings` that the policy does not accept, each once, in their order.
    /// Empty when the commissioning may go on.
    #[must_use]
    pub fn rejected(&self, findings: &[AttestationFinding]) -> Vec<AttestationFindingKind> {
        let rejected: BTreeSet<AttestationFindingKind> = findings
            .iter()
            .map(|finding| finding.kind)
            .filter(|kind| !self.accepts(*kind))
            .collect();
        rejected.into_iter().collect()
    }
}

/// A device that was commissioned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommissionedNode {
    /// The node id the device got.
    pub node: NodeId,
    /// The vendor id the device reported, when it did.
    pub vendor_id: Option<VendorId>,
    /// The product id the device reported, when it did.
    pub product_id: Option<ProductId>,
    /// The attestation findings the policy accepted; empty for a clean attestation.
    pub findings: Vec<AttestationFinding>,
}

/// The shortest time a commissioning window may be opened for: the minimum the Matter
/// specification gives the `CommissioningTimeout` of `OpenCommissioningWindow`.
pub const MIN_WINDOW_TIMEOUT: Duration = Duration::from_secs(180);

/// The longest time a commissioning window may be opened for: what the specification lets a
/// device limit the cumulative fail-safe to at least.
pub const MAX_WINDOW_TIMEOUT: Duration = Duration::from_secs(900);

/// A commissioning window the controller opened on a node, with what another administrator
/// joins through it.
///
/// Both codes carry the passcode of the window and are secrets: the `Debug` output shows
/// neither. They exist in this value only; the engine keeps no copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedWindow {
    /// The 11-digit manual pairing code of the window.
    pub manual_code: Secret<String>,
    /// The text of the window's QR code (`MT:...`).
    pub qr_text: Secret<String>,
    /// The 12-bit discriminator the device announces the window with. It is in both codes
    /// and no secret: the device broadcasts it while the window is open.
    pub discriminator: u16,
    /// How long the device keeps the window open.
    pub timeout: Duration,
}

/// A fabric a node is on, as the node reports it: one administrator of the device.
///
/// Everything but the index is what the device said and is `None` when it did not say it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeFabric {
    /// The index of the fabric on the device. It names the fabric in
    /// [`ControllerRunning::remove_fabric`] and means nothing on another device.
    pub index: FabricIndex,
    /// The vendor id of the fabric's administrator.
    pub vendor_id: Option<VendorId>,
    /// The fabric id.
    pub fabric_id: Option<u64>,
    /// The node id the device has on the fabric.
    pub node_id: Option<NodeId>,
    /// The label the administrator gave the fabric.
    pub label: Option<String>,
    /// The public key of the fabric's root certificate.
    pub root_public_key: Option<Vec<u8>>,
    /// Whether this is the controller's own fabric.
    pub ours: bool,
}

/// A status a device gave, as it came over the wire.
///
/// Devices may answer with codes this facade has no name for, and with cluster-specific codes;
/// both are kept instead of being mapped onto something else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PeerStatus {
    /// The Interaction Model status code.
    pub code: u8,
    /// The cluster-specific status code, when the device gave one.
    pub cluster_code: Option<u8>,
}

impl PeerStatus {
    /// Success without a cluster-specific code.
    pub const SUCCESS: PeerStatus = PeerStatus::new(0);

    /// A status with this Interaction Model code and no cluster-specific code.
    #[must_use]
    pub const fn new(code: u8) -> Self {
        Self {
            code,
            cluster_code: None,
        }
    }

    /// The named status for the code; `None` for a code the facade has no name for.
    #[must_use]
    pub fn status(self) -> Option<Status> {
        Status::from_code(self.code)
    }

    /// Whether the code is success.
    #[must_use]
    pub const fn is_success(self) -> bool {
        self.code == 0
    }
}

impl From<Status> for PeerStatus {
    fn from(status: Status) -> Self {
        Self::new(status.code())
    }
}

impl PartialEq<Status> for PeerStatus {
    fn eq(&self, other: &Status) -> bool {
        self.code == other.code()
    }
}

impl fmt::Display for PeerStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status() {
            Some(status) => write!(f, "{status}")?,
            None => write!(f, "0x{:02X}", self.code)?,
        }
        if let Some(cluster_code) = self.cluster_code {
            write!(f, " (cluster status 0x{cluster_code:02X})")?;
        }
        Ok(())
    }
}

/// A path to attributes; `None` in a place is a wildcard for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AttributePath {
    /// The endpoint, or every endpoint.
    pub endpoint: Option<EndpointId>,
    /// The cluster, or every cluster.
    pub cluster: Option<ClusterId>,
    /// The attribute, or every attribute.
    pub attribute: Option<AttributeId>,
}

impl AttributePath {
    /// Every attribute of the node.
    pub const ALL: AttributePath = AttributePath {
        endpoint: None,
        cluster: None,
        attribute: None,
    };

    /// The path to one attribute.
    #[must_use]
    pub const fn new(endpoint: EndpointId, cluster: ClusterId, attribute: AttributeId) -> Self {
        Self {
            endpoint: Some(endpoint),
            cluster: Some(cluster),
            attribute: Some(attribute),
        }
    }

    /// Every attribute of one cluster on one endpoint.
    #[must_use]
    pub const fn cluster(endpoint: EndpointId, cluster: ClusterId) -> Self {
        Self {
            endpoint: Some(endpoint),
            cluster: Some(cluster),
            attribute: None,
        }
    }

    /// The one attribute the path names, or `None` when it has a wildcard.
    #[must_use]
    pub const fn concrete(&self) -> Option<ConcreteAttributePath> {
        match (self.endpoint, self.cluster, self.attribute) {
            (Some(endpoint), Some(cluster), Some(attribute)) => Some(ConcreteAttributePath {
                endpoint,
                cluster,
                attribute,
            }),
            _ => None,
        }
    }

    /// Whether the path covers `path`.
    #[must_use]
    pub fn covers(&self, path: &ConcreteAttributePath) -> bool {
        self.endpoint.is_none_or(|e| e == path.endpoint)
            && self.cluster.is_none_or(|c| c == path.cluster)
            && self.attribute.is_none_or(|a| a == path.attribute)
    }
}

/// The path to one attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConcreteAttributePath {
    /// The endpoint.
    pub endpoint: EndpointId,
    /// The cluster on the endpoint.
    pub cluster: ClusterId,
    /// The attribute in the cluster.
    pub attribute: AttributeId,
}

impl ConcreteAttributePath {
    /// The path to one attribute.
    #[must_use]
    pub const fn new(endpoint: EndpointId, cluster: ClusterId, attribute: AttributeId) -> Self {
        Self {
            endpoint,
            cluster,
            attribute,
        }
    }
}

impl From<ConcreteAttributePath> for AttributePath {
    fn from(path: ConcreteAttributePath) -> Self {
        Self::new(path.endpoint, path.cluster, path.attribute)
    }
}

/// A path to events; `None` in a place is a wildcard for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EventPath {
    /// The endpoint, or every endpoint.
    pub endpoint: Option<EndpointId>,
    /// The cluster, or every cluster.
    pub cluster: Option<ClusterId>,
    /// The event, or every event.
    pub event: Option<EventId>,
}

impl EventPath {
    /// Every event of the node.
    pub const ALL: EventPath = EventPath {
        endpoint: None,
        cluster: None,
        event: None,
    };

    /// The path to one event.
    #[must_use]
    pub const fn new(endpoint: EndpointId, cluster: ClusterId, event: EventId) -> Self {
        Self {
            endpoint: Some(endpoint),
            cluster: Some(cluster),
            event: Some(event),
        }
    }

    /// Whether the path covers `path`.
    #[must_use]
    pub fn covers(&self, path: &ConcreteEventPath) -> bool {
        self.endpoint.is_none_or(|e| e == path.endpoint)
            && self.cluster.is_none_or(|c| c == path.cluster)
            && self.event.is_none_or(|e| e == path.event)
    }
}

/// The path to one event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConcreteEventPath {
    /// The endpoint.
    pub endpoint: EndpointId,
    /// The cluster on the endpoint.
    pub cluster: ClusterId,
    /// The event in the cluster.
    pub event: EventId,
}

/// The path to one command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommandPath {
    /// The endpoint.
    pub endpoint: EndpointId,
    /// The cluster on the endpoint.
    pub cluster: ClusterId,
    /// The command in the cluster.
    pub command: CommandId,
}

impl CommandPath {
    /// The path to one command.
    #[must_use]
    pub const fn new(endpoint: EndpointId, cluster: ClusterId, command: CommandId) -> Self {
        Self {
            endpoint,
            cluster,
            command,
        }
    }
}

/// A command for a group: the cluster and the command. A group names the endpoints, so the
/// command names none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GroupCommand {
    /// The cluster.
    pub cluster: ClusterId,
    /// The command in the cluster.
    pub command: CommandId,
}

impl GroupCommand {
    /// A command for a group.
    #[must_use]
    pub const fn new(cluster: ClusterId, command: CommandId) -> Self {
        Self { cluster, command }
    }
}

/// The length of the key of a group, in bytes.
pub const GROUP_KEY_LEN: usize = 16;

/// The key of a group: one epoch key of a group key set, as the Group Key Management cluster
/// of the group's devices has it. The messages for the group are encrypted with a key derived
/// from it, so the controller and the devices must hold the same one.
///
/// The key is a [`Secret`]: the `Debug` output of this type does not show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupKey {
    /// The id of the group key set the key belongs to; never 0, which is the fabric's own
    /// key set. Groups that name the same key set share its key: the last key given for a
    /// key set is the key of all of them.
    pub key_set: u16,
    /// The epoch key.
    pub epoch_key: Secret<[u8; GROUP_KEY_LEN]>,
    /// When the key becomes valid, in microseconds since the Matter epoch, as the devices
    /// were told. A controller has one key per key set, so it sends with this key whatever
    /// the time is.
    pub epoch_start: u64,
}

/// What a device reported for one attribute.
#[derive(Debug, Clone, PartialEq)]
pub struct AttributeReport {
    /// The attribute.
    pub path: ConcreteAttributePath,
    /// The value, or why there is none.
    pub outcome: AttributeOutcome,
}

impl AttributeReport {
    /// The reported value, or `None` when the device gave a status instead.
    #[must_use]
    pub const fn value(&self) -> Option<&Value> {
        match &self.outcome {
            AttributeOutcome::Value { value, .. } => Some(value),
            AttributeOutcome::Status(_) => None,
        }
    }
}

/// A reported attribute value or the status that stands in its place. A status is never
/// turned into a value.
#[derive(Debug, Clone, PartialEq)]
pub enum AttributeOutcome {
    /// The device reported the value.
    Value {
        /// The value.
        value: Value,
        /// The data version of the attribute's cluster instance at the time of the report.
        data_version: u32,
    },
    /// The device reported a status for the path.
    Status(PeerStatus),
}

/// One attribute to write.
#[derive(Debug, Clone, PartialEq)]
pub struct AttributeWrite {
    /// The attribute.
    pub path: ConcreteAttributePath,
    /// The value to write.
    pub value: Value,
    /// When set, the device writes only if the cluster instance still has this data version.
    pub data_version: Option<u32>,
}

impl AttributeWrite {
    /// An unconditional write of `value` to `path`.
    #[must_use]
    pub const fn new(path: ConcreteAttributePath, value: Value) -> Self {
        Self {
            path,
            value,
            data_version: None,
        }
    }
}

/// What a device answered to one write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteResult {
    /// The attribute.
    pub path: ConcreteAttributePath,
    /// The status of the write.
    pub status: PeerStatus,
}

/// What a device answered to a command.
#[derive(Debug, Clone, PartialEq)]
pub enum InvokeResult {
    /// The device answered with a status and no response command.
    Status(PeerStatus),
    /// The device answered with a response command.
    Response {
        /// The response command.
        command: CommandId,
        /// Its fields.
        fields: Value,
    },
}

impl InvokeResult {
    /// Whether the command succeeded: a success status or a response command.
    #[must_use]
    pub const fn is_success(&self) -> bool {
        match self {
            Self::Status(status) => status.is_success(),
            Self::Response { .. } => true,
        }
    }
}

/// What to subscribe to and how often the device reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscribeRequest {
    /// The attributes to follow.
    pub attributes: Vec<AttributePath>,
    /// The events to follow.
    pub events: Vec<EventPath>,
    /// The shortest time between two reports.
    pub min_interval: Duration,
    /// The longest time without a report the controller asks for; the device may settle on
    /// another value, which [`ControllerEvent::SubscriptionEstablished`] reports.
    pub max_interval: Duration,
    /// Only events with at least this event number are reported, so that a consumer that
    /// subscribes again does not get the events it has seen.
    pub event_min: Option<u64>,
    /// Whether the device keeps the controller's other subscriptions; without it the device
    /// drops them when this one is established.
    pub keep_subscriptions: bool,
}

/// What a device reported for one event path.
#[derive(Debug, Clone, PartialEq)]
pub struct EventReport {
    /// The event.
    pub path: ConcreteEventPath,
    /// The event record, or why there is none.
    pub outcome: EventOutcome,
}

/// A reported event or the status that stands in its place.
#[derive(Debug, Clone, PartialEq)]
pub enum EventOutcome {
    /// The device reported the event.
    Event(EventRecord),
    /// The device reported a status for the path.
    Status(PeerStatus),
}

/// One occurrence of an event on a device.
#[derive(Debug, Clone, PartialEq)]
pub struct EventRecord {
    /// The event number: unique on the device and ascending.
    pub number: u64,
    /// The priority the device gave it.
    pub priority: EventPriority,
    /// When it happened, by the device's clock.
    pub timestamp: EventTimestamp,
    /// The event fields.
    pub payload: Value,
}

/// The priority of an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventPriority {
    /// For debugging.
    Debug,
    /// Informational.
    Info,
    /// Critical.
    Critical,
}

/// The time of an event, in the time base the device used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventTimestamp {
    /// Milliseconds since the Unix epoch.
    Epoch(u64),
    /// Milliseconds since the device started.
    System(u64),
}

/// Why a subscription ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SubscriptionLossCause {
    /// No report arrived within the agreed maximum interval plus the time a report may take.
    LivenessTimeout,
    /// The session with the device was lost.
    SessionLost,
    /// The device ended the subscription with this status.
    Peer(PeerStatus),
}

/// What the controller engine reports to the product.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ControllerEvent {
    /// The commissioning of `node` reached a step.
    CommissioningStep {
        /// The node id the device is being commissioned as.
        node: NodeId,
        /// The step that begins.
        step: CommissioningStep,
    },
    /// What the attestation check of `node` found. Informational: the policy given to
    /// [`ControllerRunning::commission`] decides. Not sent for a clean attestation.
    AttestationFindings {
        /// The node id the device is being commissioned as.
        node: NodeId,
        /// The findings, accepted or not.
        findings: Vec<AttestationFinding>,
    },
    /// A report of a subscription: the primed values at its start, changes afterwards.
    Report {
        /// The subscription.
        subscription: SubscriptionId,
        /// The node the subscription is on.
        node: NodeId,
        /// The reported attributes.
        attributes: Vec<AttributeReport>,
        /// The reported events.
        events: Vec<EventReport>,
    },
    /// A subscription is established; its primed reports came before this event.
    SubscriptionEstablished {
        /// The subscription.
        subscription: SubscriptionId,
        /// The node the subscription is on.
        node: NodeId,
        /// The longest time without a report the device agreed to.
        max_interval: Duration,
    },
    /// A subscription ended without the product ending it. The id is unknown from here on.
    SubscriptionLost {
        /// The subscription.
        subscription: SubscriptionId,
        /// The node the subscription was on.
        node: NodeId,
        /// Why it ended.
        cause: SubscriptionLossCause,
    },
    /// A node of the controller's fabric announced itself on the network, for example after
    /// it restarted. May repeat.
    NodeAnnounced {
        /// The node.
        node: NodeId,
    },
    /// The update of `node` reached a step ([`ControllerRunning::update`]). Each step at
    /// most once, in ascending order.
    UpdateStep {
        /// The node that is updated.
        node: NodeId,
        /// The step that begins.
        step: UpdateStep,
    },
    /// How much of the image `node` has been sent. Sent while the device fetches the image,
    /// when another hundredth of it is through, and once at its end.
    UpdateProgress {
        /// The node that is updated.
        node: NodeId,
        /// How many bytes of the file the device has been sent.
        sent: u64,
        /// The size of the file.
        size: u64,
    },
    /// `node` did not go on with its update in time and says that it is still at it: the
    /// engine waits once more ([`UpdateTiming::extensions`]).
    UpdateDelayed {
        /// The node that is updated.
        node: NodeId,
        /// The step the update is in.
        step: UpdateStep,
        /// What the device says about its update.
        state: RequestorState,
    },
    /// The controller's fabric is gone from the fabric table of its node: an administrator of
    /// another fabric of the node removed it. Every subscription has ended, each established
    /// one with a [`ControllerEvent::SubscriptionLost`] before this event, and a commissioning
    /// in progress fails with [`Error::FabricMissing`]. The engine installs the fabric again by
    /// itself; until [`ControllerEvent::FabricRestored`] no node is reached.
    FabricLost,
    /// Installing the controller's fabric again failed; the engine goes on trying. Sent once
    /// for every reason, not for every attempt.
    FabricRestoreFailed {
        /// Why: [`Error::CapacityExceeded`] while the node's fabric table is full.
        error: Error,
    },
    /// The controller's fabric is in the fabric table of its node again, the same fabric as
    /// before: its nodes are reached again. Subscribing again is the product's part, and so
    /// is giving the keys of its groups again ([`ControllerRunning::set_group_key`]).
    FabricRestored,
    /// The controller stopped; no further event follows.
    Stopped(StopReason),
}

/// Writes finding kinds as a comma-separated list of their names.
pub(crate) struct FindingKinds<'a>(pub(crate) &'a [AttestationFindingKind]);

impl fmt::Display for FindingKinds<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, kind) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            f.write_str(kind.name())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::string::{String, ToString};
    use alloc::vec;
    use alloc::vec::Vec;
    use core::net::{Ipv6Addr, SocketAddr};

    use super::{
        AttestationFinding, AttestationFindingKind, AttestationPolicy, AttributePath,
        Commissionable, CommissionableFilter, CommissioningStep, ConcreteAttributePath,
        ConcreteEventPath, ControllerCapabilities, Discriminator, EventPath, GROUP_KEY_LEN,
        GroupKey, InvokeResult, MAX_WINDOW_TIMEOUT, MIN_WINDOW_TIMEOUT, Medium, OpenedWindow,
        PairingTarget, PeerStatus,
    };
    use super::{
        BluetoothFault, BluetoothState, CommissioningOptions, MAX_THREAD_DATASET_LEN,
        MAX_WIFI_PASSWORD_LEN, MAX_WIFI_SSID_LEN, NetworkCredentials, NetworkKind, SearchOver,
    };
    use crate::engine::Window;
    use crate::id::{AttributeId, ClusterId, CommandId, EndpointId, EventId, ProductId, VendorId};
    use crate::secret::{REDACTED, Secret};
    use crate::status::Status;
    use crate::value::Value;

    fn finding(kind: AttestationFindingKind) -> AttestationFinding {
        AttestationFinding {
            kind,
            detail: String::from("detail"),
        }
    }

    #[test]
    fn pairing_target_debug_shows_neither_code_nor_passcode() {
        let code = PairingTarget::Code(Secret::new(String::from("34970112332")));
        let output = format!("{code:?} {code:#?}");
        assert!(output.contains(REDACTED));
        assert!(!output.contains("34970112332"), "{output}");

        let qr = PairingTarget::Code(Secret::new(String::from("MT:Y.K9042C00KA0648G00")));
        let output = format!("{qr:?}");
        assert!(!output.contains("Y.K9042C00KA0648G00"), "{output}");
        assert!(!output.contains("MT:"), "{output}");

        let address = PairingTarget::Address {
            address: SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 5540),
            passcode: Secret::new(20_202_021),
        };
        let output = format!("{address:?} {address:#?}");
        assert!(output.contains(REDACTED));
        assert!(
            output.contains("5540"),
            "the address is no secret: {output}"
        );
        assert!(!output.contains("20202021"), "{output}");
        assert!(!output.contains("20_202_021"), "{output}");
    }

    #[test]
    fn opened_window_debug_shows_neither_code() {
        let window = OpenedWindow {
            manual_code: Secret::new(String::from("34970112332")),
            qr_text: Secret::new(String::from("MT:Y.K9042C00KA0648G00")),
            discriminator: 3840,
            timeout: MAX_WINDOW_TIMEOUT,
        };
        let output = format!("{window:?} {window:#?}");
        assert!(output.contains(REDACTED));
        assert!(output.contains("900"), "the timeout is no secret: {output}");
        assert!(!output.contains("3497"), "{output}");
        assert!(!output.contains("MT:"), "{output}");
        assert!(!output.contains("K9042C"), "{output}");
        assert!(MIN_WINDOW_TIMEOUT < MAX_WINDOW_TIMEOUT);
    }

    #[test]
    fn default_policy_accepts_nothing() {
        let policy = AttestationPolicy::default();
        assert_eq!(policy, AttestationPolicy::strict());
        for kind in AttestationFindingKind::ALL {
            assert!(!policy.accepts(kind), "{kind} is accepted by default");
        }
        assert_eq!(policy.accepted().count(), 0);
    }

    #[test]
    fn policy_names_what_it_rejects_once_and_in_order() {
        let policy = AttestationPolicy::accepting([AttestationFindingKind::UnknownRoot]);
        assert!(policy.accepts(AttestationFindingKind::UnknownRoot));
        let findings = [
            finding(AttestationFindingKind::TestDeclarationSigner),
            finding(AttestationFindingKind::UnknownRoot),
            finding(AttestationFindingKind::CertificateExpired),
            finding(AttestationFindingKind::TestDeclarationSigner),
        ];
        assert_eq!(
            policy.rejected(&findings),
            vec![
                AttestationFindingKind::CertificateExpired,
                AttestationFindingKind::TestDeclarationSigner,
            ]
        );
        assert!(
            policy
                .rejected(&[finding(AttestationFindingKind::UnknownRoot)])
                .is_empty()
        );
        assert!(AttestationPolicy::strict().rejected(&[]).is_empty());
    }

    #[test]
    fn finding_kind_names_round_trip_and_are_unique() {
        let mut names: Vec<&str> = AttestationFindingKind::ALL
            .iter()
            .map(|kind| kind.name())
            .collect();
        for kind in AttestationFindingKind::ALL {
            assert_eq!(AttestationFindingKind::from_name(kind.name()), Some(kind));
            assert_eq!(kind.to_string(), kind.name());
        }
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), AttestationFindingKind::ALL.len());
        assert_eq!(AttestationFindingKind::from_name("no-such-kind"), None);
    }

    #[test]
    fn commissioning_steps_are_ordered_and_named() {
        for pair in CommissioningStep::ALL.windows(2) {
            assert!(pair[0] < pair[1], "{} before {}", pair[0], pair[1]);
            assert_ne!(pair[0].name(), pair[1].name());
        }
        assert_eq!(CommissioningStep::ALL[0], CommissioningStep::Discovering);
        assert_eq!(
            CommissioningStep::VerifyingAttestation.to_string(),
            "verifying-attestation"
        );
    }

    #[test]
    fn waiting_for_a_busy_device_comes_between_asking_it_and_reading_it() {
        use CommissioningStep::{EstablishingPase, ReadingDeviceInfo, WaitingForDevice};

        assert!(EstablishingPase < WaitingForDevice && WaitingForDevice < ReadingDeviceInfo);
        assert!(!WaitingForDevice.is_bluetooth_only() && !WaitingForDevice.is_network_setup());
        assert_eq!(WaitingForDevice.to_string(), "waiting-for-busy-device");
    }

    #[test]
    fn the_bluetooth_steps_sit_where_a_commissioning_takes_them() {
        use CommissioningStep::{
            ConfiguringNetwork, ConnectingBluetooth, Discovering, EstablishingPase,
            FindingOperational, InstallingCredentials, JoiningNetwork,
        };

        assert!(Discovering < ConnectingBluetooth && ConnectingBluetooth < EstablishingPase);
        assert!(InstallingCredentials < ConfiguringNetwork);
        assert!(ConfiguringNetwork < JoiningNetwork && JoiningNetwork < FindingOperational);
        let only: Vec<_> = CommissioningStep::ALL
            .into_iter()
            .filter(|step| step.is_bluetooth_only())
            .collect();
        assert_eq!(
            only,
            [ConnectingBluetooth, ConfiguringNetwork, JoiningNetwork]
        );
        assert!(!ConnectingBluetooth.is_network_setup());
        assert!(ConfiguringNetwork.is_network_setup() && JoiningNetwork.is_network_setup());
        assert_eq!(ConnectingBluetooth.to_string(), "connecting-bluetooth");
        assert_eq!(ConfiguringNetwork.to_string(), "configuring-network");
        assert_eq!(JoiningNetwork.to_string(), "joining-network");
    }

    #[test]
    fn network_credentials_never_show_what_they_hold() {
        let wifi = NetworkCredentials::wifi("home-network", "correct horse");
        let thread = NetworkCredentials::thread(vec![0x0e, 0x08, 0xde, 0xad, 0xbe, 0xef]);
        let options = CommissioningOptions::new()
            .over(SearchOver::Both)
            .with_network(wifi.clone())
            .with_network(thread.clone());

        let shown = format!("{wifi:?} {thread:?} {options:?}");
        for secret in [
            "home-network",
            "correct horse",
            "222",
            "0xde",
            "de, ad",
            "dead",
        ] {
            assert!(!shown.contains(secret), "{secret} in {shown}");
        }
        assert!(shown.contains("Wifi([REDACTED])") && shown.contains("Thread([REDACTED])"));
        assert_eq!(wifi.kind(), NetworkKind::Wifi);
        assert_eq!(thread.kind(), NetworkKind::Thread);
        assert_eq!(options.network(NetworkKind::Thread), Some(&thread));
        assert_eq!(CommissioningOptions::new().network(NetworkKind::Wifi), None);
        assert_eq!(CommissioningOptions::new().search, SearchOver::Network);
    }

    #[test]
    fn credentials_no_device_could_take_are_refused_without_naming_them() {
        let refused = [
            NetworkCredentials::wifi("", "hunter22"),
            NetworkCredentials::wifi("s".repeat(MAX_WIFI_SSID_LEN + 1), "hunter22"),
            NetworkCredentials::wifi("ssid-name", "p".repeat(MAX_WIFI_PASSWORD_LEN + 1)),
            NetworkCredentials::thread(Vec::new()),
            NetworkCredentials::thread(vec![0x5a; MAX_THREAD_DATASET_LEN + 1]),
        ];
        for network in refused {
            let error = CommissioningOptions::new()
                .with_network(network)
                .check()
                .unwrap_err();
            let message = error.to_string();
            assert!(matches!(error, crate::Error::InvalidRequest { .. }));
            for secret in ["hunter22", "ssid-name", "ppp", "sss", "90", "5a"] {
                assert!(!message.contains(secret), "{secret} in {message}");
            }
        }
        let accepted = [
            NetworkCredentials::wifi("s".repeat(MAX_WIFI_SSID_LEN), ""),
            NetworkCredentials::wifi("s", "p".repeat(MAX_WIFI_PASSWORD_LEN)),
            NetworkCredentials::thread(vec![0x5a; MAX_THREAD_DATASET_LEN]),
        ];
        for network in accepted {
            assert_eq!(network.check(), Ok(()));
        }
    }

    #[test]
    fn where_to_look_and_what_failed_have_stable_names() {
        assert!(SearchOver::Network.network() && !SearchOver::Network.bluetooth());
        assert!(!SearchOver::Bluetooth.network() && SearchOver::Bluetooth.bluetooth());
        assert!(SearchOver::Both.network() && SearchOver::Both.bluetooth());
        assert_eq!(SearchOver::default(), SearchOver::Network);
        assert_eq!(SearchOver::Both.to_string(), "both");
        assert_eq!(Medium::Bluetooth.to_string(), "bluetooth");
        assert_eq!(NetworkKind::Thread.to_string(), "thread");
        assert_eq!(BluetoothFault::NoAdapter.name(), "no-adapter");
        assert_eq!(BluetoothFault::NoRemoteRadio.name(), "no-remote-radio");
        assert_eq!(
            BluetoothFault::NoRemoteRadio.to_string(),
            "no machine that lends its Bluetooth radio is connected"
        );
        assert_eq!(
            BluetoothState::Unavailable(BluetoothFault::AccessDenied),
            BluetoothState::Unavailable(BluetoothFault::AccessDenied)
        );
        assert_ne!(
            BluetoothState::Ready,
            BluetoothState::Unavailable(BluetoothFault::NotSupported)
        );
    }

    #[test]
    fn peer_status_keeps_unknown_codes() {
        let unknown = PeerStatus::new(0x82);
        assert_eq!(unknown.status(), None);
        assert!(!unknown.is_success());
        assert_eq!(unknown.to_string(), "0x82");

        let named = PeerStatus::from(Status::UnsupportedAttribute);
        assert_eq!(named.status(), Some(Status::UnsupportedAttribute));
        assert_eq!(named, Status::UnsupportedAttribute);
        assert_eq!(named.to_string(), "UnsupportedAttribute (0x86)");

        let specific = PeerStatus {
            code: 0x01,
            cluster_code: Some(0x02),
        };
        assert_eq!(specific.to_string(), "Failure (0x01) (cluster status 0x02)");
        assert!(PeerStatus::SUCCESS.is_success());
    }

    #[test]
    fn attribute_paths_cover_by_wildcard() {
        let on_off =
            ConcreteAttributePath::new(EndpointId::new(1), ClusterId::new(6), AttributeId::new(0));
        assert!(AttributePath::ALL.covers(&on_off));
        assert!(AttributePath::cluster(EndpointId::new(1), ClusterId::new(6)).covers(&on_off));
        assert!(!AttributePath::cluster(EndpointId::new(2), ClusterId::new(6)).covers(&on_off));
        assert!(AttributePath::from(on_off).covers(&on_off));
        assert_eq!(AttributePath::from(on_off).concrete(), Some(on_off));
        assert_eq!(AttributePath::ALL.concrete(), None);
        let other = AttributePath::new(EndpointId::new(1), ClusterId::new(6), AttributeId::new(1));
        assert!(!other.covers(&on_off));
    }

    #[test]
    fn event_paths_cover_by_wildcard() {
        let event = ConcreteEventPath {
            endpoint: EndpointId::new(1),
            cluster: ClusterId::new(0x3B),
            event: EventId::new(1),
        };
        assert!(EventPath::ALL.covers(&event));
        assert!(
            EventPath::new(EndpointId::new(1), ClusterId::new(0x3B), EventId::new(1))
                .covers(&event)
        );
        assert!(
            !EventPath::new(EndpointId::new(1), ClusterId::new(0x3B), EventId::new(2))
                .covers(&event)
        );
    }

    #[test]
    fn discriminator_filters_fit_long_and_short() {
        assert!(Discriminator::Long(3840).fits(3840));
        assert!(!Discriminator::Long(3840).fits(3841));
        assert!(Discriminator::Short(15).fits(3840));
        assert!(Discriminator::Short(15).fits(0xFFF));
        assert!(!Discriminator::Short(14).fits(3840));

        let device = Commissionable {
            instance_name: String::from("A1B2"),
            addresses: vec![],
            discriminator: 3840,
            vendor_id: Some(VendorId::new(0xFFF1)),
            product_id: None,
            device_type: None,
            device_name: None,
            window: Window::Basic,
            medium: Medium::Network,
        };
        assert!(CommissionableFilter::default().fits(&device));
        let by_vendor = CommissionableFilter {
            vendor_id: Some(VendorId::new(0xFFF1)),
            ..CommissionableFilter::default()
        };
        assert!(by_vendor.fits(&device));
        let by_product = CommissionableFilter {
            product_id: Some(ProductId::new(0x8001)),
            ..CommissionableFilter::default()
        };
        assert!(
            !by_product.fits(&device),
            "a device without a product id fits no product filter"
        );
    }

    #[test]
    fn group_key_debug_does_not_show_the_key() {
        let key = GroupKey {
            key_set: 0x01A5,
            epoch_key: Secret::new([0xD7; GROUP_KEY_LEN]),
            epoch_start: 1,
        };
        let shown = format!("{key:?} {key:#?}");
        assert!(shown.contains(crate::REDACTED), "{shown}");
        for rendering in ["d7", "D7", "215"] {
            assert!(!shown.contains(rendering), "{shown}");
        }
    }

    #[test]
    fn invoke_result_success_is_a_success_status_or_a_response() {
        assert!(InvokeResult::Status(PeerStatus::SUCCESS).is_success());
        assert!(!InvokeResult::Status(Status::Busy.into()).is_success());
        assert!(
            InvokeResult::Response {
                command: CommandId::new(1),
                fields: Value::Null,
            }
            .is_success()
        );
    }

    #[test]
    fn controller_capabilities_unbounded_has_no_limits() {
        let capabilities = ControllerCapabilities::unbounded();
        assert_eq!(capabilities.max_nodes, None);
        assert_eq!(capabilities.max_subscriptions, None);
        assert_eq!(capabilities.max_paths_per_request, None);
    }
}
