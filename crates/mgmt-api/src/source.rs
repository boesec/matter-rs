//! What the management API serves: the trait the service implements and the data it returns.

use core::fmt;
use std::path::Path;

use matter_rs_adapter_api::{AdapterId, Health, NodeState};
use matter_rs_config::{ConfigSource, Loaded, SystemEnvironment, load_source};
use matter_rs_engine::{BoxFuture, Secret};

/// The state of the service: its version, the node and the adapters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// The version of the service.
    pub version: String,
    /// The node's commissioning state; `None` while the node is not running.
    pub node: Option<NodeState>,
    /// The adapter instances with their health, in the order of the configuration.
    pub adapters: Vec<AdapterStatus>,
}

/// One adapter instance and its health.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterStatus {
    /// The instance: its kind and the name of its `[adapters.<name>]` table.
    pub id: AdapterId,
    /// Its health, as the adapter reports it and the supervisor observes it.
    pub health: Health,
}

/// A bridged device of the configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// The device key: the id of its `[devices.<id>]` table.
    pub key: String,
    /// The label controllers show.
    pub name: String,
    /// The parts, in order; one for a single device.
    pub parts: Vec<DevicePart>,
    /// The name of the adapter instance that feeds the device.
    pub adapter: String,
    /// Whether the device is reachable; `None` while its adapter has not added it to the node.
    pub reachable: Option<bool>,
}

/// One part of a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevicePart {
    /// The device kind, as the configuration spells it (`dimmable-light`).
    pub kind: String,
    /// The label of the part, for composed devices.
    pub label: Option<String>,
}

/// What identifies the node to a commissioner, without anything that lets one commission it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pairing {
    /// The discriminator.
    pub discriminator: u16,
    /// The vendor id.
    pub vendor_id: u16,
    /// The product id.
    pub product_id: u16,
    /// The node's commissioning state; `None` while the node is not running.
    pub state: Option<NodeState>,
}

/// The codes a commissioner pairs with. Both encode the setup passcode.
///
/// The [`Debug`](fmt::Debug) output shows neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingCode {
    /// The payload of the QR code (`MT:...`).
    pub qr_payload: Secret<String>,
    /// The manual pairing code.
    pub manual_code: Secret<String>,
}

/// Something the source cannot give right now, with the reason for the client. The reason
/// must not contain a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable(pub String);

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What the management API serves. The service implements it over its supervisor and its
/// configuration file; tests implement it with fixed data.
///
/// The asynchronous methods return plain boxed futures, so the trait names no runtime.
pub trait ManagementSource: Send + Sync + 'static {
    /// The state of the service.
    fn status(&self) -> BoxFuture<'_, Status>;

    /// The bridged devices.
    fn devices(&self) -> BoxFuture<'_, Vec<Device>>;

    /// What identifies the node to a commissioner.
    fn pairing(&self) -> BoxFuture<'_, Pairing>;

    /// The pairing codes. The API hands them out to clients that presented the token only.
    fn pairing_code(&self) -> BoxFuture<'_, Result<PairingCode, Unavailable>>;

    /// The configuration file of the service: the file the API shows and writes.
    fn config_path(&self) -> &Path;

    /// Loads a configuration from its text, as the service would at its next start. The
    /// default uses the real environment (variables, secret files) of the process.
    ///
    /// # Errors
    ///
    /// The errors of [`matter_rs_config::load_source`].
    fn load_config(&self, source: &ConfigSource<'_>) -> Result<Loaded, matter_rs_config::Error> {
        load_source(source, &SystemEnvironment)
    }
}
