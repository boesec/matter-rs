//! Loading a configuration file: parse, check against the schema, deserialize, apply the rules
//! the schema cannot express, resolve secrets and defaults.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use matter_rs_engine::{Attestation, ProductDetails, SetupCredentials};
use serde_json::Value;
use toml::Spanned;
use toml::de::{DeTable, DeValue};

use crate::adapters::{AdapterConfig, AdapterKind, adapter_kinds};
use crate::capacity::{EndpointCapacity, alexa_size_warning, endpoints_needed};
use crate::diagnostic::{Collector, Report};
use crate::environment::Environment;
use crate::error::Error;
use crate::model::{BridgeSection, ConfigFile, LogSection, Mode, NetworkSection};
use crate::paths::default_state_dir;
use crate::schema::config_schema;
use crate::validate::{KeyPath, Validator};

mod adapters;
#[cfg(feature = "bluetooth")]
mod bluetooth;
#[cfg(feature = "role-controller")]
mod controller;
#[cfg(feature = "role-bridge")]
mod devices;
#[cfg(feature = "role-bridge")]
mod include;
mod management;
mod node;
mod self_update;
#[cfg(feature = "thread-radio")]
mod thread;

#[cfg(feature = "bluetooth")]
pub use bluetooth::{BluetoothConfig, BluetoothProxyConfig};
#[cfg(feature = "role-controller")]
pub use controller::{
    AttestationConfig, ControllerConfig, DclConfig, MAX_DCL_REFRESH, MIN_DCL_REFRESH, UpdatesConfig,
};
#[cfg(feature = "bluetooth")]
pub use controller::{MAX_WIFI_PASSWORD_LEN, MAX_WIFI_SSID_LEN, WifiConfig};
pub use management::ManagementConfig;
pub use self_update::SelfUpdateConfig;
use node::ResolvedNode;
#[cfg(feature = "thread-radio")]
pub use thread::thread_radio_from_text;

/// A configuration file to load: its text and what is known about where it came from.
#[derive(Debug, Clone, Copy)]
pub struct ConfigSource<'a> {
    /// The file name used in diagnostics, usually the path as the user gave it.
    pub name: &'a str,
    /// The content of the file.
    pub text: &'a str,
    /// The directory of the file. Relative paths in the file (state directory, secret files, the
    /// devices file) are relative to it; without it they stay as written.
    pub directory: Option<&'a Path>,
    /// The Unix permission bits of the file, if known. A plain secret in a file that others may
    /// read is reported as a warning.
    pub mode: Option<u32>,
}

/// A loaded, valid configuration with secrets and defaults resolved.
///
/// Its [`Debug`](core::fmt::Debug) output contains no secret.
#[derive(Debug, Clone)]
pub struct Config {
    /// What the service runs as: the bridge alone, or the bridge with the controller. Never
    /// [`Mode::Controller`] in a build without the Cargo feature `role-controller`.
    pub mode: Mode,
    /// Identity and commissioning data of the node.
    pub node: NodeConfig,
    /// Network settings.
    pub network: NetworkSection,
    /// The state directory.
    pub state: StateConfig,
    /// Logging.
    pub log: LogSection,
    /// The bridge role, if the section is present.
    pub bridge: Option<BridgeSection>,
    /// Adapter instances by id.
    pub adapters: BTreeMap<String, AdapterConfig>,
    /// The management API, if the section is present. A build without the Cargo feature
    /// `mgmt-api` refuses the section, so this is `None` there.
    pub management: Option<ManagementConfig>,
    /// The controller role, if the `[controller]` section is present. A build without the
    /// Cargo feature `role-controller` refuses the section and has no such field.
    #[cfg(feature = "role-controller")]
    pub controller: Option<ControllerConfig>,
    /// Bluetooth, if the `[bluetooth]` section is present. A build without the Cargo feature
    /// `ble` refuses the section and has no such field.
    #[cfg(feature = "bluetooth")]
    pub bluetooth: Option<BluetoothConfig>,
    /// Whether Thread networks are used: the `[thread]` section is present and not switched
    /// off. A build without the Cargo feature `thread` refuses the section and has no such
    /// field.
    #[cfg(feature = "thread")]
    pub thread: bool,
    /// The Thread radio of this machine, if the `[thread.radio]` table is present and
    /// neither it nor Thread is switched off. A build without the Cargo feature
    /// `thread-radio` refuses the table and has no such field.
    #[cfg(feature = "thread-radio")]
    pub thread_radio: Option<matter_rs_thread_radio::RadioSettings>,
    /// Updates of matter-rs itself; everything off without the `[self_update]` section. A
    /// build without the Cargo feature `self-update` refuses `enabled = true`.
    pub self_update: SelfUpdateConfig,
    /// Bridged devices by id, each with the mapping of its adapter's kind: those of the file
    /// and those of its devices file.
    #[cfg(feature = "role-bridge")]
    pub devices: BTreeMap<String, DeviceConfig>,
    /// The devices file the configuration names with `devices_file`, with a relative path
    /// resolved against the directory of the configuration file. Its devices are in `devices`.
    pub devices_file: Option<PathBuf>,
}

/// A bridged device, with its mapping typed by the kind of its adapter.
#[cfg(feature = "role-bridge")]
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceConfig {
    /// The id of the adapter instance that feeds the device.
    pub adapter: String,
    /// The label controllers show.
    pub name: String,
    /// The parts; one for a single device.
    pub parts: Vec<PartConfig>,
    /// How controllers see a device with several parts.
    pub layout: matter_rs_bridge::Layout,
    /// Where the adapter finds the device.
    pub mapping: DeviceMapping,
}

/// One part of a device.
#[cfg(feature = "role-bridge")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartConfig {
    /// The device kind.
    pub kind: matter_rs_bridge::DeviceKind,
    /// The label of the part, for composed devices.
    pub label: Option<String>,
    /// The name of the part as a device of its own, in the split layout.
    pub name: Option<String>,
}

/// The `mapping` of a device, one variant per adapter kind that feeds devices.
#[cfg(feature = "role-bridge")]
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum DeviceMapping {
    /// A device on an MQTT adapter. The mapping is shared: the definitions the adapter and its
    /// supervisor get ([`Config::mqtt_devices`]) point to this allocation, so that a running
    /// service holds every mapping once.
    #[cfg(feature = "adapter-mqtt")]
    Mqtt(std::sync::Arc<matter_rs_adapter_mqtt::Mapping>),
}

#[cfg(all(feature = "role-bridge", feature = "adapter-mqtt"))]
impl Config {
    /// The devices of the MQTT adapter instance `adapter`, as the adapter takes them.
    #[must_use]
    pub fn mqtt_devices(&self, adapter: &str) -> Vec<matter_rs_adapter_mqtt::DeviceDefinition> {
        self.devices
            .iter()
            .filter(|(_, device)| device.adapter == adapter)
            .filter_map(|(id, device)| {
                let DeviceMapping::Mqtt(mapping) = &device.mapping;
                Some(matter_rs_adapter_mqtt::DeviceDefinition {
                    layout: device.layout,
                    key: matter_rs_bridge::DeviceKey::new(id.as_str()).ok()?,
                    name: device.name.clone(),
                    parts: device
                        .parts
                        .iter()
                        .map(|part| matter_rs_adapter_mqtt::PartDefinition {
                            kind: part.kind,
                            label: part.label.clone(),
                            name: part.name.clone(),
                        })
                        .collect(),
                    mapping: std::sync::Arc::clone(mapping),
                })
            })
            .collect()
    }
}

/// Identity and commissioning data of the node, with its secrets and files resolved.
#[derive(Debug, Clone)]
pub struct NodeConfig {
    /// Vendor id.
    pub vendor_id: u16,
    /// Product id.
    pub product_id: u16,
    /// Vendor name.
    pub vendor_name: String,
    /// Product name.
    pub product_name: String,
    /// Node label.
    pub node_label: String,
    /// Serial number, if configured.
    pub serial_number: Option<String>,
    /// What else the product says about itself; every part is absent unless configured.
    pub product: ProductDetails,
    /// The setup passcode, or the verifier of a passcode this node does not know.
    pub setup: SetupCredentials,
    /// The credentials the node attests with: the test credentials, or those of the files
    /// `[node.attestation]` names.
    pub attestation: Attestation,
    /// Discriminator.
    pub discriminator: u16,
    /// The endpoints the configured devices need and the limit the node runs with:
    /// `max_endpoints` when it is set, otherwise derived from the need.
    pub endpoints: EndpointCapacity,
}

/// The effective state directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateConfig {
    /// The directory. It is not created by loading.
    pub dir: PathBuf,
    /// Whether it is the platform default rather than configured.
    pub is_default: bool,
}

/// The result of loading a valid file: the configuration, the warnings about it, and which
/// sections the file contains.
#[derive(Debug, Clone)]
pub struct Loaded {
    /// The configuration.
    pub config: Config,
    /// Warnings; contains no errors.
    pub report: Report,
    /// The sections present in the file, in file order of their names: `node`, `network`,
    /// `state`, `log`, `bridge`, `management`, `controller`, `bluetooth`, `adapters.<id>` per adapter instance and
    /// `devices.<id>` per device, the devices of the devices file included.
    pub sections: Vec<String>,
}

/// What the build contains, as far as the configuration cares.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Build {
    pub(crate) role_bridge: bool,
    pub(crate) adapter_kinds: &'static [AdapterKind],
    pub(crate) linux: bool,
    /// Whether the binary can write JSON log lines (feature `log-json`).
    pub(crate) log_json: bool,
    /// Whether the binary serves the management API (feature `mgmt-api`).
    pub(crate) mgmt_api: bool,
    /// Whether the binary has the controller role (feature `role-controller`).
    pub(crate) role_controller: bool,
    /// Whether the binary can use the Bluetooth radio of its machine (feature `ble`).
    pub(crate) ble: bool,
    /// Whether the binary can use a radio another machine lends it (feature `ble-proxy`).
    pub(crate) ble_proxy: bool,
    /// Whether the binary can set up the Wi-Fi of its machine (feature `host-wifi`). Read by
    /// the rules of the `[bluetooth]` section, which a build without Bluetooth does not have.
    #[cfg_attr(not(feature = "bluetooth"), allow(dead_code))]
    pub(crate) host_wifi: bool,
    /// Whether the binary keeps Thread networks (feature `thread`).
    pub(crate) thread: bool,
    /// Whether the binary drives a Thread radio of its machine (feature `thread-radio`).
    pub(crate) thread_radio: bool,
    /// Whether the binary takes updates of itself (feature `self-update`).
    pub(crate) self_update: bool,
}

impl Build {
    pub(crate) fn current() -> Self {
        Self {
            role_bridge: cfg!(feature = "role-bridge"),
            adapter_kinds: adapter_kinds(),
            linux: cfg!(target_os = "linux"),
            log_json: cfg!(feature = "log-json"),
            mgmt_api: cfg!(feature = "mgmt-api"),
            role_controller: cfg!(feature = "role-controller"),
            ble: cfg!(feature = "ble"),
            ble_proxy: cfg!(feature = "ble-proxy"),
            host_wifi: cfg!(feature = "host-wifi"),
            thread: cfg!(feature = "thread"),
            thread_radio: cfg!(feature = "thread-radio"),
            self_update: cfg!(feature = "self-update"),
        }
    }

    /// Whether the binary has Bluetooth at all, with whichever radio.
    pub(crate) fn bluetooth(&self) -> bool {
        self.ble || self.ble_proxy
    }
}

/// Loads a configuration from its text.
///
/// # Errors
///
/// [`Error::Invalid`] with every error and warning when the file is not valid.
pub fn load_source(
    source: &ConfigSource<'_>,
    environment: &dyn Environment,
) -> Result<Loaded, Error> {
    load_with_build(source, environment, &Build::current())
}

pub(crate) fn load_with_build(
    source: &ConfigSource<'_>,
    environment: &dyn Environment,
    build: &Build,
) -> Result<Loaded, Error> {
    let mut out = Collector::new(source.name, source.text);

    let (document, syntax_errors) = DeTable::parse_recoverable(source.text);
    if !syntax_errors.is_empty() {
        for error in syntax_errors {
            let span = error.span().unwrap_or(0..0);
            out.error(&span, error.message().trim_end().to_owned());
        }
        return Err(Error::Invalid(out.into_report()));
    }

    let schema = config_schema();
    // Shared by the devices of this file and of the devices file.
    #[cfg(feature = "role-bridge")]
    let mut mapping_schemas = crate::adapters::MappingSchemas::default();
    check_structure(
        &document,
        &schema,
        build,
        #[cfg(feature = "role-bridge")]
        &mut mapping_schemas,
        &mut out,
    );

    // The devices file, when the configuration names one: read and checked on its own, with its
    // own diagnostics, against the adapters and the device ids of this file.
    #[cfg(feature = "role-bridge")]
    let devices_file = if build.role_bridge {
        include::read_devices_file(&document, source, environment, &mut out)
    } else {
        None
    };
    #[cfg(feature = "role-bridge")]
    let mut included = devices_file.as_ref().map(|file| {
        include::Included::check(
            file,
            &document,
            source,
            &schema,
            &mut mapping_schemas,
            &mut out,
        )
    });
    #[cfg(feature = "role-bridge")]
    let included_endpoints: Vec<usize> = included
        .as_ref()
        .and_then(include::Included::devices)
        .map(|devices| devices.values().map(device_endpoints).collect())
        .unwrap_or_default();
    #[cfg(not(feature = "role-bridge"))]
    let included_endpoints: Vec<usize> = Vec::new();

    // Only a structurally valid document can be deserialized. The rules below still run on an
    // invalid one, as far as the values they need are readable, so that one run reports all
    // errors.
    let file: Option<ConfigFile> = if out.error_count() == 0 {
        match toml::from_str(source.text) {
            Ok(file) => Some(file),
            Err(error) => {
                // The schema check passed, so this is a mismatch between schema and types;
                // still report it with its location rather than failing without one.
                let span = error.span().unwrap_or(0..0);
                out.error(&span, error.message().trim_end().to_owned());
                None
            }
        }
    } else {
        None
    };

    let resolved = check_rules(
        file.as_ref(),
        &document,
        source,
        environment,
        build,
        &included_endpoints,
        &mut out,
    );
    // The devices of the devices file, typed like those of this file; empty without one.
    #[cfg(feature = "role-bridge")]
    let included_devices = match (&mut included, file.as_ref()) {
        (None, _) => Some(BTreeMap::new()),
        (Some(included), Some(file)) => included.resolve(&file.adapters),
        (Some(_), None) => None,
    };
    #[cfg(feature = "role-bridge")]
    let mut all_sections = sections(&document);
    #[cfg(not(feature = "role-bridge"))]
    let all_sections = sections(&document);
    // The section has one key, which the structure check has read; what is left to say is
    // that it does nothing in bridge mode.
    #[cfg(feature = "thread")]
    let thread = file
        .as_ref()
        .and_then(|file| file.thread.as_ref())
        .is_some_and(|section| section.enabled);
    #[cfg(feature = "thread")]
    if thread && str_at(&document, &["mode"]) != Some("controller") {
        out.warning(
            &span_at(&document, &["thread"]),
            "the `[thread]` section has no effect in bridge mode: Thread networks are used by \
             the controller (`mode = \"controller\"`)",
        );
    }
    let self_update =
        self_update::resolve_self_update(file.as_ref(), &document, build, &mut out);
    #[allow(unused_mut)]
    let mut report = out.into_report();
    #[cfg(feature = "role-bridge")]
    if let Some(included) = included {
        all_sections.extend(included.ids().iter().map(|id| format!("devices.{id}")));
        all_sections.sort();
        report.append(included.out.into_report());
    }
    #[cfg(feature = "role-bridge")]
    let devices_file = devices_file.map(|file| file.path);
    #[cfg(not(feature = "role-bridge"))]
    let devices_file = None;
    match (file, resolved) {
        (
            Some(file),
            Resolved {
                node: Some(node),
                state: Some(state),
                adapters: Some(adapters),
                management: Some(management),
                #[cfg(feature = "role-controller")]
                    controller: Some(controller),
                #[cfg(feature = "bluetooth")]
                    bluetooth: Some(bluetooth),
                #[cfg(feature = "thread-radio")]
                    thread_radio: Some(thread_radio),
                endpoints: Some(endpoints),
                #[cfg(feature = "role-bridge")]
                    devices: Some(mut devices),
            },
        ) if !report.has_errors() => {
            #[cfg(feature = "role-bridge")]
            devices.extend(included_devices.unwrap_or_default());
            let mut config = build_config(
                file,
                node,
                endpoints,
                state,
                adapters,
                management,
                #[cfg(feature = "role-bridge")]
                devices,
            );
            #[cfg(feature = "role-controller")]
            {
                config.controller = controller;
            }
            #[cfg(feature = "bluetooth")]
            {
                config.bluetooth = bluetooth;
            }
            #[cfg(feature = "thread")]
            {
                config.thread = thread;
                #[cfg(feature = "thread-radio")]
                {
                    config.thread_radio = thread_radio;
                }
            }
            config.self_update = self_update;
            config.devices_file = devices_file;
            Ok(Loaded {
                config,
                report,
                sections: all_sections,
            })
        }
        _ => Err(Error::Invalid(report)),
    }
}

/// The schema check of the whole document, with the top-level keys that need more than the
/// schema handled here.
fn check_structure(
    document: &Spanned<DeTable<'_>>,
    schema: &Value,
    build: &Build,
    #[cfg(feature = "role-bridge")] mapping_schemas: &mut crate::adapters::MappingSchemas,
    out: &mut Collector<'_>,
) {
    let validator = Validator::new(schema);
    let root = validator.resolve(schema);
    let Some(root_object) = root.as_object() else {
        return;
    };
    validator.validate_table(
        root_object,
        document.get_ref(),
        &document.span(),
        &KeyPath::default(),
        // A section the build has no part for is refused as a whole, below.
        &[
            Some("bridge"),
            Some("adapters"),
            Some("devices"),
            (!build.mgmt_api).then_some("management"),
            (!build.role_controller).then_some("controller"),
            (!build.bluetooth()).then_some("bluetooth"),
            (!build.thread).then_some("thread"),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>(),
        out,
    );

    for (key, value) in document.get_ref() {
        match key.get_ref().as_ref() {
            "devices" if !build.role_bridge => out.error(
                &key.span(),
                "the `[devices]` section needs the Cargo feature `role-bridge`, which is not \
                 compiled into this build",
            ),
            #[cfg(feature = "role-bridge")]
            "devices" => {
                devices::check_devices(&validator, schema, document, value, mapping_schemas, out);
            }
            #[cfg(not(feature = "role-bridge"))]
            "devices" => out.error(
                &key.span(),
                "the `[devices]` section needs the Cargo feature `role-bridge`, which is not \
                 compiled into this build",
            ),
            "devices_file" if !build.role_bridge => out.error(
                &key.span(),
                "`devices_file` needs the Cargo feature `role-bridge`, which is not compiled \
                 into this build",
            ),
            "bridge" if !build.role_bridge => out.error(
                &key.span(),
                "the `[bridge]` section needs the Cargo feature `role-bridge`, which is not \
                 compiled into this build",
            ),
            "bridge" => {
                if let Some(property) = validator.property(schema, "bridge") {
                    validator.validate(property, value, &KeyPath::default().child("bridge"), out);
                }
            }
            "adapters" => check_adapters(&validator, schema, value, build, out),
            "management" if !build.mgmt_api => out.error(
                &key.span(),
                "the `[management]` section: this build has no management API (Cargo feature \
                 `mgmt-api`)",
            ),
            "controller" if !build.role_controller => out.error(
                &key.span(),
                "the `[controller]` section needs the Cargo feature `role-controller`, which is \
                 not compiled into this build",
            ),
            "bluetooth" if !build.bluetooth() => out.error(
                &key.span(),
                "the `[bluetooth]` section needs the Cargo feature `ble` or `ble-proxy`, neither \
                 of which is compiled into this build",
            ),
            "thread" if !build.thread => out.error(
                &key.span(),
                "the `[thread]` section needs the Cargo feature `thread`, which is not compiled \
                 into this build",
            ),
            // The table of the radio is known to every build with Thread networks; only one
            // with the radio has a part for it.
            "thread"
                if !build.thread_radio && value_at(document, &["thread", "radio"]).is_some() =>
            {
                out.error(
                    &span_at(document, &["thread", "radio"]),
                    "`[thread.radio]` needs the Cargo feature `thread-radio`, which is not \
                     compiled into this build",
                );
            }
            _ => {}
        }
    }
}

/// Checks every `[adapters.<id>]` table: a valid id, a known and compiled-in kind, and the keys
/// of that kind.
fn check_adapters(
    validator: &Validator<'_>,
    schema: &Value,
    value: &Spanned<DeValue<'_>>,
    build: &Build,
    out: &mut Collector<'_>,
) {
    let path = KeyPath::default().child("adapters");
    let DeValue::Table(instances) = value.get_ref() else {
        out.error(
            &value.span(),
            "`adapters` must be a table of adapter instances, `[adapters.<id>]`",
        );
        return;
    };
    let instance_schema = validator
        .property(schema, "adapters")
        .and_then(|adapters| validator.resolve(adapters).get("additionalProperties"));

    for (id, instance) in instances {
        let instance_path = path.child(id.get_ref());
        if !is_valid_id(id.get_ref()) {
            out.error(
                &id.span(),
                format!(
                    "adapter id `{}` is not valid; use lower-case letters, digits, `-` and `_`, \
                     starting with a letter or digit",
                    id.get_ref()
                ),
            );
        }
        let DeValue::Table(table) = instance.get_ref() else {
            out.error(
                &instance.span(),
                format!("{} must be a table", instance_path.value_name()),
            );
            continue;
        };
        let Some((_, kind_value)) = table.iter().find(|(key, _)| key.get_ref() == "kind") else {
            out.error(
                &instance.span(),
                format!(
                    "missing required key `kind`{}; it selects the adapter",
                    instance_path.table_suffix()
                ),
            );
            continue;
        };
        let DeValue::String(kind) = kind_value.get_ref() else {
            out.error(
                &kind_value.span(),
                format!(
                    "{} must be a string",
                    instance_path.child("kind").value_name()
                ),
            );
            continue;
        };
        let Some(known) = build
            .adapter_kinds
            .iter()
            .find(|known| known.kind == kind.as_ref())
        else {
            let known: Vec<&str> = build.adapter_kinds.iter().map(|known| known.kind).collect();
            let hint = if known.is_empty() {
                String::from("this version knows no adapter kinds")
            } else {
                format!("known kinds are `{}`", known.join("`, `"))
            };
            out.error(
                &kind_value.span(),
                format!(
                    "unknown adapter kind `{kind}`{}; {hint}",
                    instance_path.table_suffix()
                ),
            );
            continue;
        };
        if !known.compiled_in {
            out.error(
                &kind_value.span(),
                format!(
                    "adapter kind `{kind}` is not compiled into this build; it needs the Cargo \
                     feature `{}`",
                    known.feature
                ),
            );
            continue;
        }
        if let Some(instance_schema) = instance_schema {
            validator.validate(instance_schema, instance, &instance_path, out);
        }
    }
}

fn is_valid_id(id: &str) -> bool {
    id.chars()
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// What the rules resolved: what the node is beyond its plain keys, the state directory, the
/// adapters with their secrets and the typed devices, each `None` when it failed or could not be
/// read.
struct Resolved {
    node: Option<ResolvedNode>,
    state: Option<StateConfig>,
    adapters: Option<BTreeMap<String, AdapterConfig>>,
    /// The management API; the inner `None` when the file has no `[management]` section.
    management: Option<Option<ManagementConfig>>,
    /// The controller role; the inner `None` when the file has no `[controller]` section.
    #[cfg(feature = "role-controller")]
    controller: Option<Option<ControllerConfig>>,
    /// Bluetooth; the inner `None` when the file has no `[bluetooth]` section.
    #[cfg(feature = "bluetooth")]
    bluetooth: Option<Option<BluetoothConfig>>,
    /// The Thread radio; the inner `None` when the file names none or switches it off.
    #[cfg(feature = "thread-radio")]
    thread_radio: Option<Option<matter_rs_thread_radio::RadioSettings>>,
    /// The endpoint capacity; `None` when the devices need more endpoints than the limit.
    endpoints: Option<EndpointCapacity>,
    #[cfg(feature = "role-bridge")]
    devices: Option<BTreeMap<String, DeviceConfig>>,
}

/// The rules the schema cannot express, secret resolution and defaults.
///
/// The rules read their values from the document, so that they also run when the structure check
/// failed; a value that is missing or of the wrong type is left to the structure check. `file` is
/// the deserialized file when the structure is valid.
fn check_rules(
    file: Option<&ConfigFile>,
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    environment: &dyn Environment,
    build: &Build,
    included_endpoints: &[usize],
    out: &mut Collector<'_>,
) -> Resolved {
    let span_of = |path: &[&str]| span_at(document, path);

    let ipv4 = bool_at(document, &["network", "ipv4"], true);
    let ipv6 = bool_at(document, &["network", "ipv6"], true);
    if ipv4 == Some(false) && ipv6 == Some(false) {
        out.error(
            &span_of(&["network", "ipv6"]),
            "`network.ipv4` and `network.ipv6` are both false; at least one must be enabled",
        );
    }

    // A build with the controller checks the key against its schema.
    #[cfg(not(feature = "role-controller"))]
    if str_at(document, &["mode"]).is_some_and(|mode| mode != "bridge" && mode != "controller") {
        out.error(
            &span_of(&["mode"]),
            "`mode` must be \"bridge\" or \"controller\"",
        );
    }
    if str_at(document, &["mode"]) == Some("controller") {
        if !build.role_controller {
            out.error(
                &span_of(&["mode"]),
                "`mode = \"controller\"` needs the Cargo feature `role-controller`, which is not \
                 compiled into this build",
            );
        } else if cfg!(feature = "role-controller")
            && (value_at(document, &["bridge"]).is_none()
                || bool_at(document, &["bridge", "enabled"], true) == Some(false))
        {
            out.error(
                &span_of(&["mode"]),
                "`mode = \"controller\"` runs the controller on the bridge's node and needs the \
                 bridge role: add a `[bridge]` section (or set `bridge.enabled = true`)",
            );
        }
    }

    // A build without Bluetooth does not know the key and refuses it by its name in the
    // structure check; this is the same refusal for a build that knows it.
    if cfg!(feature = "bluetooth")
        && !build.bluetooth()
        && value_at(document, &["controller", "wifi"]).is_some()
    {
        out.error(
            &span_of(&["controller", "wifi"]),
            crate::validate::WIFI_NEEDS_BLE,
        );
    }
    if build.bluetooth()
        && value_at(document, &["controller", "wifi"]).is_some()
        && (value_at(document, &["bluetooth"]).is_none()
            || bool_at(document, &["bluetooth", "enabled"], true) == Some(false))
    {
        out.warning(
            &span_of(&["controller", "wifi"]),
            "`[controller.wifi]` is the network of devices that are commissioned over \
             Bluetooth, and Bluetooth is not switched on: add a `[bluetooth]` section",
        );
    }

    if !build.log_json && str_at(document, &["log", "format"]) == Some("json") {
        out.error(
            &span_of(&["log", "format"]),
            "`log.format = \"json\"`: this build has no JSON logging (feature `log-json`)",
        );
    }

    if bool_at(document, &["log", "journald"], false) == Some(true) && !build.linux {
        out.warning(
            &span_of(&["log", "journald"]),
            "`log.journald` only works on Linux and is ignored on this platform",
        );
    }

    if let Some(level @ ("debug" | "trace")) = str_at(document, &["log", "engine_level"]) {
        out.warning(
            &span_of(&["log", "engine_level"]),
            format!(
                "`log.engine_level = \"{level}\"` may log secrets (keys of the fabrics such as \
                 the Identity Protection Key and group keys, the PAKE verifier and the salt of \
                 a commissioning window, network credentials); use it for a short diagnosis \
                 only, then remove it and delete the log lines"
            ),
        );
    }

    // The placeholder of a redacted configuration is never a secret: a file that holds it was
    // copied from the management API's output without the secret being filled in.
    for (span, key) in crate::redact::placeholder_positions(document.get_ref()) {
        out.error(
            &span,
            format!(
                "`{key}` is the placeholder `\"{}\"` that stands for a secret in the output of \
                 the management API; write the secret itself",
                crate::redact::REDACTED_PLACEHOLDER
            ),
        );
    }

    Resolved {
        node: node::resolve_node(file, document, source, environment, out),
        state: resolve_state_dir(document, source, environment, out),
        adapters: file
            .and_then(|file| adapters::resolve_adapters(file, document, source, environment, out)),
        management: if build.mgmt_api {
            management::resolve_management(file, document, source, environment, out)
        } else {
            Some(None)
        },
        #[cfg(feature = "role-controller")]
        controller: if build.role_controller {
            controller::resolve_controller(file, document, source, environment, out)
        } else {
            Some(None)
        },
        #[cfg(feature = "bluetooth")]
        bluetooth: if build.bluetooth() {
            bluetooth::resolve_bluetooth(file, document, build, out)
        } else {
            Some(None)
        },
        #[cfg(feature = "thread-radio")]
        thread_radio: if build.thread {
            thread::resolve_thread_radio(file, document, build, out)
        } else {
            Some(None)
        },
        endpoints: file
            .and_then(|file| check_endpoint_capacity(file, included_endpoints, document, out)),
        #[cfg(feature = "role-bridge")]
        devices: file.and_then(|file| {
            devices::resolve_devices(&file.devices, &file.adapters, document, out)
        }),
    }
}

/// How many endpoints a device of the file takes.
#[cfg(feature = "role-bridge")]
fn device_endpoints(device: &crate::model::DeviceSection) -> usize {
    // A device with `kind` has no parts and is a single device.
    devices::layout(device.layout).endpoint_count(device.parts.len())
}

/// Without the bridge role the `[devices]` section is refused as a whole; the count only keeps
/// the capacity defined.
#[cfg(not(feature = "role-bridge"))]
fn device_endpoints(_device: &crate::model::DeviceSection) -> usize {
    1
}

/// The endpoint capacity of the configuration: what the devices of the file and of its devices
/// file (`included_endpoints`, the endpoints of each of its devices) need against
/// `node.max_endpoints`, or against the limit derived from the need, which in controller mode
/// has room for bridged-on parts. A configuration that needs more than the limit is an error
/// that names both. One whose devices take more endpoints than Amazon Alexa was seen to
/// commission gets a warning.
fn check_endpoint_capacity(
    file: &ConfigFile,
    included_endpoints: &[usize],
    document: &Spanned<DeTable<'_>>,
    out: &mut Collector<'_>,
) -> Option<EndpointCapacity> {
    let needed = endpoints_needed(
        file.devices
            .values()
            .map(device_endpoints)
            .chain(included_endpoints.iter().copied()),
    );
    let max_endpoints = file
        .node
        .max_endpoints
        .map(|limit| usize::try_from(limit).unwrap_or(usize::MAX));
    let devices_span = || {
        if value_at(document, &["devices"]).is_some() {
            span_at(document, &["devices"])
        } else {
            // Every device comes from the devices file.
            span_at(document, &["devices_file"])
        }
    };
    // Without the controller role the mode is refused.
    #[cfg(feature = "role-controller")]
    let capacity = if file.mode == Mode::Controller {
        EndpointCapacity::for_controller(needed, max_endpoints)
    } else {
        EndpointCapacity::new(needed, max_endpoints)
    };
    #[cfg(not(feature = "role-controller"))]
    let capacity = EndpointCapacity::new(needed, max_endpoints);
    match capacity {
        Ok(capacity) => {
            if let Some(warning) = alexa_size_warning(needed) {
                out.warning(&devices_span(), warning);
            }
            Some(capacity)
        }
        Err(error) => {
            let span = if error.configured {
                span_at(document, &["node", "max_endpoints"])
            } else {
                devices_span()
            };
            out.error(&span, error.to_string());
            None
        }
    }
}

/// The configured state directory, relative to the configuration file, or the platform default.
fn resolve_state_dir(
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    environment: &dyn Environment,
    out: &mut Collector<'_>,
) -> Option<StateConfig> {
    match value_at(document, &["state", "dir"]).map(Spanned::get_ref) {
        Some(DeValue::String(dir)) => {
            let dir = PathBuf::from(dir.as_ref());
            Some(StateConfig {
                dir: match source.directory {
                    Some(directory) if dir.is_relative() => directory.join(dir),
                    _ => dir,
                },
                is_default: false,
            })
        }
        Some(_) => None,
        None => {
            let dir = default_state_dir(environment);
            if dir.is_none() {
                out.error(
                    &(0..0),
                    "the default state directory cannot be determined because the environment \
                     variables it is derived from are not set; set `[state] dir`",
                );
            }
            dir.map(|dir| StateConfig {
                dir,
                is_default: true,
            })
        }
    }
}

/// The configuration from a valid file and the values the rules resolved.
fn build_config(
    file: ConfigFile,
    resolved: ResolvedNode,
    endpoints: EndpointCapacity,
    state: StateConfig,
    adapters: BTreeMap<String, AdapterConfig>,
    management: Option<ManagementConfig>,
    #[cfg(feature = "role-bridge")] devices: BTreeMap<String, DeviceConfig>,
) -> Config {
    let node = file.node;
    Config {
        #[cfg(feature = "role-controller")]
        mode: file.mode,
        // The rules refused every other mode.
        #[cfg(not(feature = "role-controller"))]
        mode: Mode::Bridge,
        node: NodeConfig {
            vendor_id: node.vendor_id,
            product_id: node.product_id,
            vendor_name: node.vendor_name,
            product_name: node.product_name,
            node_label: node.node_label,
            serial_number: node.serial_number,
            product: resolved.product,
            setup: resolved.setup,
            attestation: resolved.attestation,
            discriminator: node.discriminator,
            endpoints,
        },
        network: file.network,
        state,
        log: file.log,
        bridge: file.bridge,
        adapters,
        management,
        // Set by the caller, like the devices file.
        #[cfg(feature = "role-controller")]
        controller: None,
        #[cfg(feature = "bluetooth")]
        bluetooth: None,
        #[cfg(feature = "thread")]
        thread: false,
        #[cfg(feature = "thread-radio")]
        thread_radio: None,
        self_update: SelfUpdateConfig::default(),
        #[cfg(feature = "role-bridge")]
        devices,
        // Set by the caller, which read the file.
        devices_file: None,
    }
}

/// The value at `path`, if every table on the way and the value exist.
fn value_at<'d, 'i>(
    document: &'d Spanned<DeTable<'i>>,
    path: &[&str],
) -> Option<&'d Spanned<DeValue<'i>>> {
    let (last, tables) = path.split_last()?;
    let mut table = document.get_ref();
    for key in tables {
        let (_, value) = table.iter().find(|(name, _)| name.get_ref() == key)?;
        let DeValue::Table(inner) = value.get_ref() else {
            return None;
        };
        table = inner;
    }
    table
        .iter()
        .find(|(name, _)| name.get_ref() == last)
        .map(|(_, value)| value)
}

/// The boolean at `path`: `default` when absent, `None` when it is not a boolean.
fn bool_at(document: &Spanned<DeTable<'_>>, path: &[&str], default: bool) -> Option<bool> {
    match value_at(document, path).map(Spanned::get_ref) {
        None => Some(default),
        Some(DeValue::Boolean(value)) => Some(*value),
        Some(_) => None,
    }
}

/// The string at `path`, `None` when it is absent or not a string.
fn str_at<'d>(document: &'d Spanned<DeTable<'_>>, path: &[&str]) -> Option<&'d str> {
    match value_at(document, path).map(Spanned::get_ref) {
        Some(DeValue::String(value)) => Some(value.as_ref()),
        _ => None,
    }
}

/// The span of the value at `path`, or of the nearest table above it that exists.
fn span_at(document: &Spanned<DeTable<'_>>, path: &[&str]) -> Range<usize> {
    let mut span = document.span();
    let mut table = document.get_ref();
    for key in path {
        let Some((_, value)) = table.iter().find(|(name, _)| name.get_ref() == key) else {
            break;
        };
        span = value.span();
        match value.get_ref() {
            DeValue::Table(inner) => table = inner,
            _ => break,
        }
    }
    span
}

/// The sections present in the document.
fn sections(document: &Spanned<DeTable<'_>>) -> Vec<String> {
    let mut sections = Vec::new();
    for (key, value) in document.get_ref() {
        let key: &str = key.get_ref();
        match (key, value.get_ref()) {
            ("adapters" | "devices", DeValue::Table(instances)) => {
                sections.extend(
                    instances
                        .iter()
                        .map(|(id, _)| format!("{key}.{}", id.get_ref())),
                );
            }
            // A key of the file, not a section.
            ("devices_file", _) => {}
            _ => sections.push(key.to_owned()),
        }
    }
    sections
}

#[cfg(test)]
mod node_tests;
#[cfg(test)]
mod tests;

/// The devices file a configuration names with `devices_file`, with a relative path resolved
/// against the directory of the configuration file. The configuration is not loaded or checked
/// for this: the answer is there for a file that is otherwise not valid, too. The management
/// API finds the devices file with it.
///
/// `None` when the text is not TOML, when it names no devices file, or in a build without the
/// bridge role, which reads none.
#[cfg(feature = "mgmt-api")]
#[must_use]
pub fn devices_file_path(source: &ConfigSource<'_>) -> Option<PathBuf> {
    #[cfg(feature = "role-bridge")]
    {
        let (document, errors) = DeTable::parse_recoverable(source.text);
        if !errors.is_empty() {
            return None;
        }
        include::devices_file_path(&document, source)
    }
    #[cfg(not(feature = "role-bridge"))]
    {
        let _ = source;
        None
    }
}
