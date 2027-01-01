//! Configuration of matter-rs (layer 5).
//!
//! The service is configured by one TOML file. This crate owns the config model, its validation
//! and its schema, and keeps configuration apart from runtime state. It assembles the sections of
//! the roles and adapters that the binary's features select, which is why the same `role-*` and
//! `adapter-*` features exist here and are forwarded to the crates they name.
//!
//! - [`ConfigFile`] and its section types define the file format. The JSON schema
//!   ([`config_schema`]) is generated from them and drives the validation. Its text form
//!   (`json_schema`) and the Markdown reference (`reference_markdown`) exist with the Cargo
//!   feature `schema`.
//! - [`load`] reads a file, checks it and returns a [`Config`] with secrets and defaults
//!   resolved, or a [`Report`] with every error and warning, each with file, line and column.
//!   The `[devices.<id>]` tables are checked against the mapping rules of their adapter's kind
//!   and come back typed (with the bridge role). A file may name a second one that holds
//!   device tables only (`devices_file`); it is read and checked as part of the configuration,
//!   and its diagnostics carry its own name.
//! - [`EndpointCapacity`] is how many endpoints the node is sized for: what the configured
//!   devices need plus a headroom (in controller mode with room for bridged-on parts), or
//!   `[node] max_endpoints`; a file that needs more than the
//!   limit does not load.
//! - [`ConfigDiff`] is what a reload of the file changes for a running service: the adapters
//!   and devices that were added, removed or changed, and the keys that need a restart
//!   ([`RESTART_ONLY_KEYS`]); [`check_reload_capacity`] holds a reload to the endpoint limit the
//!   node started with.
//! - [`SecretValue`] is the form of a secret in the file; loading turns it into the engine's
//!   [`Secret`](matter_rs_engine::Secret).
//! - [`redact_secrets`] shows a file without its secrets and [`restore_secrets`] puts the secrets
//!   of the current file back into an edited copy; the management API reads and writes the file
//!   through the two.
//! - [`new_starter_config`] produces the commented starter file with a fresh passcode and
//!   discriminator.
//!
//! The crate needs the standard library (files, environment variables).

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

mod adapters;
mod capacity;
mod diagnostic;
mod environment;
mod error;
mod load;
#[cfg(feature = "schema")]
mod markdown;
mod model;
mod passcode;
mod paths;
mod redact;
mod reload;
mod schema;
mod secret;
mod starter;
mod validate;

use std::path::Path;

pub use adapters::{AdapterConfig, AdapterKind, adapter_kinds};
pub use capacity::{
    ALEXA_DEVICE_ENDPOINTS, CONTROLLER_ENDPOINT_SUPPLEMENT, CapacityError,
    ENDPOINT_HEADROOM_PERCENT, EndpointCapacity, FIXED_ENDPOINTS, MAX_ENDPOINTS,
    MIN_ENDPOINT_HEADROOM, alexa_size_warning, derived_limit, endpoints_needed,
};
pub use diagnostic::{Diagnostic, Location, Report, Severity};
pub use environment::{Environment, Platform, SystemEnvironment};
pub use error::Error;
#[cfg(feature = "thread-radio")]
pub use load::thread_radio_from_text;
#[cfg(feature = "role-controller")]
pub use load::{
    AttestationConfig, ControllerConfig, DclConfig, MAX_DCL_REFRESH, MIN_DCL_REFRESH, UpdatesConfig,
};
#[cfg(feature = "bluetooth")]
pub use load::{
    BluetoothConfig, BluetoothProxyConfig, MAX_WIFI_PASSWORD_LEN, MAX_WIFI_SSID_LEN, WifiConfig,
};
pub use load::{
    Config, ConfigSource, Loaded, ManagementConfig, NodeConfig, SelfUpdateConfig, StateConfig,
    load_source,
};
#[cfg(feature = "role-bridge")]
pub use load::{DeviceConfig, DeviceMapping, PartConfig};
#[cfg(feature = "schema")]
pub use markdown::reference_markdown;
#[cfg(feature = "thread-radio")]
pub use matter_rs_thread_radio::RadioSettings;
#[cfg(feature = "role-controller")]
pub use model::{
    AttestationSection, ControllerSection, DEFAULT_DCL_REFRESH, DEFAULT_FABRIC_LABEL,
    DEFAULT_MAX_CACHE_SIZE, DEFAULT_MAX_IMAGE_SIZE, DEFAULT_MAX_NODES, DEFAULT_REPORT_INTERVAL,
    DclSection, MAX_FABRIC_LABEL_LEN, UpdatesSection,
};
#[cfg(feature = "bluetooth")]
pub use model::{BluetoothProxySection, BluetoothSection, HostWifiBackend, WifiSection};
pub use model::{
    BridgeSection, ConfigFile, DEFAULT_MANAGEMENT_LISTEN, DEFAULT_PORT, DEFAULT_PRODUCT_ID,
    DEFAULT_SELF_UPDATE_IMAGE_SIZE, DEFAULT_VENDOR_ID, DeviceLayout, DeviceSection, LogFormat,
    LogLevel, LogSection, ManagementSection, Mode, NetworkSection, NodeAttestationSection,
    NodeSection, PartSection, PasscodeVerifierSection, SelfUpdateSection, StateSection,
    UpdateConfirmation,
};
#[cfg(feature = "thread")]
pub use model::{
    DEFAULT_RADIO_BAUDRATE, DEFAULT_RADIO_INTERFACE, ThreadRadioSection, ThreadSection,
};
pub use passcode::{
    DISCRIMINATOR_MAX, PASSCODE_MAX, PasscodeError, TEST_PASSCODE, check_passcode,
    random_discriminator, random_passcode,
};
pub use paths::{
    CONFIG_ENV, ConfigPathSource, default_config_path, default_state_dir, resolve_config_path,
};
pub use redact::{REDACTED_PLACEHOLDER, RedactedConfig, redact_secrets, restore_secrets};
pub use reload::{
    Changes, ConfigDiff, RESTART_ONLY_KEYS, ReloadCapacityError, check_reload_capacity,
};
pub use schema::config_schema;
#[cfg(feature = "schema")]
pub use schema::json_schema;
pub use secret::{EnvSource, FileSource, SecretValue};
pub use starter::{new_starter_config, starter_config};

/// Reads and loads the configuration file at `path`.
///
/// Diagnostics name the file as `path` displays. Relative paths in the file are taken relative to
/// the file's directory. On Unix the file's permission bits are checked for plain secrets.
///
/// # Errors
///
/// [`Error::Read`] when the file cannot be read, [`Error::Invalid`] with every error and warning
/// when it is not valid.
pub fn load(path: &Path, environment: &dyn Environment) -> Result<Loaded, Error> {
    let text = std::fs::read_to_string(path).map_err(|source| Error::Read {
        path: path.to_owned(),
        source,
    })?;
    let name = path.display().to_string();
    let source = ConfigSource {
        name: &name,
        text: &text,
        directory: path.parent(),
        mode: environment::file_mode(path),
    };
    load_source(&source, environment)
}

// What only the management API needs: where the devices file is, and the schemas of the
// `mapping` tables next to the schema of the file.
#[cfg(feature = "mgmt-api")]
pub use adapters::mapping_schemas;
#[cfg(feature = "mgmt-api")]
pub use load::devices_file_path;
