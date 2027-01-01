//! MQTT adapter of matter-rs (layer 4).
//!
//! The first adapter and the universal route for external programs. Devices of other
//! [mqtt-smarthome](https://github.com/mqtt-smarthome/mqtt-smarthome) adapters (and of any
//! MQTT source with configurable topics) become bridged devices: their status items feed the
//! typed attributes of the bridge, device commands of Matter controllers leave as `set`
//! messages, and the bridge itself appears on the broker as an mqtt-smarthome 2.0 instance
//! (`<name>/connected`, `<name>/info`, `<name>/status/...`, the statistics of the service on
//! `<name>/maintenance/stats`, and on request one `set` item for the commissioning window). The public contract is
//! `doc/mqtt.md` in the repository.
//!
//! - [`Config`] is the `[adapters.<id>]` section of kind `mqtt`; [`Mapping`] the `mapping` of a
//!   `[devices.<id>]` table on such an adapter. Both carry serde and schemars derives, so the
//!   configuration crate composes them into its schema.
//! - [`MqttAdapter`] implements the adapter factory of the contract: it is built from its
//!   configuration alone and takes its devices, the node's identity and the node's
//!   commissioning state from the adapter context when it runs. A configured device reaches it
//!   as a contract `DeviceDefinition` whose settings are the device's [`Mapping`] (the
//!   conversion from [`DeviceDefinition`] does that); [`resolve_devices`] checks such a list
//!   before the node starts.
//! - [`mapping::resolve`] turns a device definition into topics and [`Transform`]s and reports
//!   every problem with its key path; the configuration loader runs it for its diagnostics.
//! - [`payload`] parses whatever a broker delivers without a panic; the `fuzz/` crate feeds it.
//! - [`echo`] says which status report of a device confirms a command, for devices whose
//!   commands wait for their confirmation (`confirm_commands`).
//! - [`events`] turns the action values of buttons and remotes into the Switch cluster events
//!   of a `generic-switch` part, through the `events` table of its mapping.
//! - [`commissioning`] reads the instance's `set` item `<name>/set/commissioning/window_open`,
//!   which opens and closes the node's commissioning window when the configuration switches it
//!   on (`commissioning_set`).
//! - [`service_update`] shows the updates of the service itself on `<name>/status/update` and
//!   to Home Assistant, and reads the version to install from `<name>/set/update`, which the
//!   configuration switches on (`self_update.mqtt_start`).
//! - [`availability`] reads the availability topics of sources that are no mqtt-smarthome
//!   instances (`mapping.source_availability`, `mapping.availability`) through a payload map.
//!
//! - With the feature `tls`, `mqtts://` connects over TLS (rustls with the `ring` provider),
//!   trusting the CA file `tls_ca` or the system's root certificates; without it the
//!   configuration checks refuse `mqtts://` and `tls_ca` ([`TLS_BUILT`]).
//!
//! - With the feature `role-controller`, the instance also shows the devices a controller
//!   commissioned: [`nodes`] says which topics a node has and reads its `set` messages,
//!   [`discovery`] builds its Home Assistant discovery message, and the adapter keeps both
//!   on the broker for as long as the node exists (`mirror_nodes`, `ha_discovery`).
//!
//! - With the feature `z2m-import`, [`z2m`] turns the device list of a `Zigbee2MQTT` instance
//!   into `[devices.<id>]` tables for a devices file that is edited by hand afterwards.
//!
//! The crate needs the standard library (network I/O on tokio). Everything that touches devices
//! exists with the `role-bridge` feature.

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

#[cfg(feature = "role-bridge")]
mod adapter;
#[cfg(feature = "role-bridge")]
pub mod attributes;
pub mod availability;
#[cfg(feature = "role-bridge")]
pub mod commissioning;
mod config;
#[cfg(feature = "role-controller")]
pub mod discovery;
#[cfg(feature = "role-bridge")]
pub mod echo;
mod error;
#[cfg(feature = "role-bridge")]
pub mod events;
#[cfg(all(feature = "role-controller", feature = "groups"))]
pub mod groups;
pub mod instance;
#[cfg(feature = "role-bridge")]
pub mod mapping;
#[cfg(feature = "role-controller")]
mod mirror;
#[cfg(feature = "role-controller")]
pub mod nodes;
pub mod payload;
#[cfg(feature = "role-bridge")]
pub mod service_update;
#[cfg(feature = "role-bridge")]
mod stats;
#[cfg(feature = "role-bridge")]
mod subscriptions;
#[cfg(all(feature = "tls", feature = "role-bridge"))]
mod tls;
pub mod transform;
#[cfg(feature = "role-bridge")]
mod update_text;
#[cfg(feature = "z2m-import")]
pub mod z2m;

#[cfg(feature = "role-bridge")]
pub use adapter::{KIND, MqttAdapter, QUERY_INTERVAL, resolve_devices};
pub use availability::Availability;
pub use config::{
    BrokerUrl, Config, ConfigIssue, DEFAULT_HA_PREFIX, DEFAULT_KEEP_ALIVE, DEFAULT_NAME,
    DEFAULT_PORT, DEFAULT_RECONNECT_INITIAL, DEFAULT_RECONNECT_MAX, DEFAULT_STATS_INTERVAL,
    DEFAULT_TLS_PORT, Reconnect, SecretText, TLS_BUILT, UrlProblem,
};
pub use error::Error;
#[cfg(feature = "role-bridge")]
pub use mapping::{
    AvailabilityMapping, DeviceDefinition, EventsMapping, ItemMapping, Mapping, MappingError,
    PartDefinition, PartMapping, QueryMapping,
};
pub use transform::{Choice, Rejected, Transform, ValueType};
