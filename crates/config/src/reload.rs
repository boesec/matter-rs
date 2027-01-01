//! What a reload of the configuration changes: the difference between the configuration a node
//! runs with and a newly loaded one.
//!
//! A running service applies adapters and devices that were added, removed or changed, and a new
//! log level ([`ConfigDiff::log_level`]). Every other setting is fixed when the service starts:
//! the node's identity and commissioning data, its network, its state directory, the log format
//! and output, the mode, the role, the controller's settings and the management API. A reload reports
//! the keys of those that differ ([`ConfigDiff::restart_required`]) and leaves them as they are.
//! The endpoint limit is among them, so a reload has to fit into the limit the node started
//! with ([`check_reload_capacity`]).

use core::fmt;
use std::collections::BTreeMap;

use crate::LogLevel;
use crate::capacity::{EndpointCapacity, FIXED_ENDPOINTS};
use crate::load::Config;

/// The keys of the configuration file a running service cannot apply: a reload names those
/// whose value differs and keeps the value the service started with. `management.token` stands
/// for `management.token_file` as well, `node.passcode_verifier` for every key of that table,
/// `node.attestation` for every key of that table and the content of the files it names,
/// `bridge.enabled` for the presence of the section, `controller.attestation` for every key of
/// that table and its `dcl` table, `controller.wifi` for both keys of that table,
/// `controller.updates` for every key of that table, and
/// `bluetooth.enabled` for the presence of the section, `thread.enabled` for the presence
/// of that one, `thread.radio` for every key of that table, and `self_update` for every key
/// of that section.
pub const RESTART_ONLY_KEYS: &[&str] = &[
    "mode",
    "node.vendor_id",
    "node.product_id",
    "node.vendor_name",
    "node.product_name",
    "node.node_label",
    "node.serial_number",
    "node.hardware_version",
    "node.hardware_version_string",
    "node.manufacturing_date",
    "node.part_number",
    "node.product_url",
    "node.product_label",
    "node.passcode",
    "node.passcode_verifier",
    "node.attestation",
    "node.discriminator",
    "node.max_endpoints",
    "network.interface",
    "network.ipv4",
    "network.ipv6",
    "network.port",
    "state.dir",
    "log.engine_level",
    "log.format",
    "log.journald",
    "bridge.enabled",
    "management.enabled",
    "management.listen",
    "management.token",
    "controller.max_nodes",
    "controller.report_interval",
    "controller.fabric_label",
    "controller.attestation",
    "controller.wifi",
    "controller.updates",
    "bluetooth.enabled",
    "bluetooth.adapter",
    "bluetooth.advertise",
    "bluetooth.host_wifi",
    "bluetooth.proxy",
    "thread.enabled",
    "thread.radio",
    "self_update",
];

/// The ids of one kind of table (`[adapters.<id>]` or `[devices.<id>]`), sorted by what a
/// reload does with them. Every list is in the order of the ids.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    /// In the new configuration only.
    pub added: Vec<String>,
    /// In the running configuration only.
    pub removed: Vec<String>,
    /// In both, with a different content.
    pub changed: Vec<String>,
    /// In both, with the same content.
    pub unchanged: Vec<String>,
}

impl Changes {
    /// Whether nothing was added, removed or changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }

    fn between<T: PartialEq>(running: &BTreeMap<String, T>, new: &BTreeMap<String, T>) -> Self {
        let mut changes = Self::default();
        for (id, value) in new {
            match running.get(id) {
                None => changes.added.push(id.clone()),
                Some(current) if current == value => changes.unchanged.push(id.clone()),
                Some(_) => changes.changed.push(id.clone()),
            }
        }
        changes.removed = running
            .keys()
            .filter(|id| !new.contains_key(*id))
            .cloned()
            .collect();
        changes
    }
}

/// The difference between the configuration a node runs with and a newly loaded one.
///
/// It names tables and keys only, never a value, so it can be logged and shown as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigDiff {
    /// The adapter instances. An instance is changed when any key of its table differs.
    pub adapters: Changes,
    /// The devices, those of the devices file included. A device is changed when its adapter,
    /// its label, its parts or its mapping differ; a device that moves to another adapter is
    /// therefore a changed one.
    #[cfg(feature = "role-bridge")]
    pub devices: Changes,
    /// The keys of [`RESTART_ONLY_KEYS`] whose value differs, in that order. A running service
    /// keeps what it started with for them.
    pub restart_required: Vec<&'static str>,
    /// The new `log.level`, when it differs from the running one. A running service applies it
    /// at once.
    pub log_level: Option<LogLevel>,
}

impl ConfigDiff {
    /// Compares the configuration a node runs with (`running`) with a newly loaded one.
    #[must_use]
    pub fn between(running: &Config, new: &Config) -> Self {
        Self {
            adapters: Changes::between(&running.adapters, &new.adapters),
            #[cfg(feature = "role-bridge")]
            devices: Changes::between(&running.devices, &new.devices),
            restart_required: restart_required(running, new),
            log_level: (running.log.level != new.log.level).then_some(new.log.level),
        }
    }

    /// Whether the two configurations are the same as far as a running service cares: no
    /// adapter or device differs, the log level is the same and no key needs a restart.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        #[cfg(feature = "role-bridge")]
        if !self.devices.is_empty() {
            return false;
        }
        self.adapters.is_empty() && self.restart_required.is_empty() && self.log_level.is_none()
    }
}

/// The limit of a configuration when `node.max_endpoints` sets it.
fn configured_limit(capacity: &EndpointCapacity) -> Option<usize> {
    capacity.configured.then_some(capacity.limit)
}

/// The keys of [`RESTART_ONLY_KEYS`] whose value differs between the two configurations.
fn restart_required(running: &Config, new: &Config) -> Vec<&'static str> {
    let (a, b) = (&running.node, &new.node);
    let (net_a, net_b) = (&running.network, &new.network);
    let enabled = |config: &Config| config.bridge.as_ref().is_some_and(|bridge| bridge.enabled);
    // A section that is absent serves nothing, like one that is not enabled; its other keys
    // have a value to compare only when both files have the section.
    let (management_a, management_b) = (running.management.as_ref(), new.management.as_ref());
    let both = management_a.zip(management_b);
    // A section that is absent is the defaults.
    #[cfg(feature = "role-controller")]
    let (max_nodes, report_interval, fabric_label, attestation, updates) = {
        let a = running.controller.clone().unwrap_or_default();
        let b = new.controller.clone().unwrap_or_default();
        (
            a.max_nodes != b.max_nodes,
            a.report_interval != b.report_interval,
            a.fabric_label != b.fabric_label,
            a.attestation != b.attestation,
            a.updates != b.updates,
        )
    };
    // Without the controller role the section is refused, so there is nothing to compare.
    #[cfg(not(feature = "role-controller"))]
    let (max_nodes, report_interval, fabric_label, attestation, updates) =
        (false, false, false, false, false);
    // Without Bluetooth the section and the table are refused, so there is nothing to compare.
    #[cfg(feature = "bluetooth")]
    let bluetooth_host_wifi = {
        let enabled = |config: &Config| config.bluetooth.as_ref().is_some_and(|b| b.enabled);
        let backend = |config: &Config| config.bluetooth.as_ref().map(|b| b.host_wifi);
        // What a node that does not advertise would set up is not in use, and the change of
        // the advertising is named by itself.
        enabled(running) && enabled(new) && backend(running) != backend(new)
    };
    #[cfg(feature = "bluetooth")]
    let (wifi, bluetooth_enabled, bluetooth_adapter, bluetooth_advertise, bluetooth_proxy) = {
        let wifi = |config: &Config| config.controller.as_ref().and_then(|c| c.wifi.clone());
        let enabled = |config: &Config| config.bluetooth.as_ref().is_some_and(|b| b.enabled);
        let adapter = |config: &Config| config.bluetooth.as_ref().and_then(|b| b.adapter.clone());
        let proxy = |config: &Config| config.bluetooth.as_ref().and_then(|b| b.proxy.clone());
        let advertise = |config: &Config| config.bluetooth.as_ref().is_some_and(|b| b.advertise);
        (
            wifi(running) != wifi(new),
            enabled(running) != enabled(new),
            // The adapter of a radio that is off is not in use.
            enabled(running) && enabled(new) && adapter(running) != adapter(new),
            // Nor does a radio that is off advertise.
            enabled(running) && enabled(new) && advertise(running) != advertise(new),
            // Nor is what a radio that is off would accept.
            enabled(running) && enabled(new) && proxy(running) != proxy(new),
        )
    };
    #[cfg(not(feature = "bluetooth"))]
    let (wifi, bluetooth_enabled, bluetooth_adapter, bluetooth_advertise, bluetooth_proxy) =
        (false, false, false, false, false);
    #[cfg(not(feature = "bluetooth"))]
    let bluetooth_host_wifi = false;
    #[cfg(feature = "thread")]
    let thread_enabled = running.thread != new.thread;
    // Without the feature the section is refused, so there is nothing to compare.
    #[cfg(not(feature = "thread"))]
    let thread_enabled = false;
    #[cfg(feature = "thread-radio")]
    let thread_radio = running.thread_radio != new.thread_radio;
    // Without the feature the table is refused, so there is nothing to compare.
    #[cfg(not(feature = "thread-radio"))]
    let thread_radio = false;
    let differs: [(&'static str, bool); 44] = [
        ("mode", running.mode != new.mode),
        ("node.vendor_id", a.vendor_id != b.vendor_id),
        ("node.product_id", a.product_id != b.product_id),
        ("node.vendor_name", a.vendor_name != b.vendor_name),
        ("node.product_name", a.product_name != b.product_name),
        ("node.node_label", a.node_label != b.node_label),
        ("node.serial_number", a.serial_number != b.serial_number),
        (
            "node.hardware_version",
            a.product.hardware_version != b.product.hardware_version,
        ),
        (
            "node.hardware_version_string",
            a.product.hardware_version_string != b.product.hardware_version_string,
        ),
        (
            "node.manufacturing_date",
            a.product.manufacturing_date != b.product.manufacturing_date,
        ),
        (
            "node.part_number",
            a.product.part_number != b.product.part_number,
        ),
        (
            "node.product_url",
            a.product.product_url != b.product.product_url,
        ),
        (
            "node.product_label",
            a.product.product_label != b.product.product_label,
        ),
        ("node.passcode", a.setup.passcode() != b.setup.passcode()),
        (
            "node.passcode_verifier",
            a.setup.verifier() != b.setup.verifier(),
        ),
        ("node.attestation", a.attestation != b.attestation),
        ("node.discriminator", a.discriminator != b.discriminator),
        (
            "node.max_endpoints",
            configured_limit(&a.endpoints) != configured_limit(&b.endpoints),
        ),
        ("network.interface", net_a.interface != net_b.interface),
        ("network.ipv4", net_a.ipv4 != net_b.ipv4),
        ("network.ipv6", net_a.ipv6 != net_b.ipv6),
        ("network.port", net_a.port != net_b.port),
        ("state.dir", running.state.dir != new.state.dir),
        (
            "log.engine_level",
            running.log.engine_level != new.log.engine_level,
        ),
        ("log.format", running.log.format != new.log.format),
        ("log.journald", running.log.journald != new.log.journald),
        ("bridge.enabled", enabled(running) != enabled(new)),
        (
            "management.enabled",
            management_a.is_some_and(|management| management.enabled)
                != management_b.is_some_and(|management| management.enabled),
        ),
        (
            "management.listen",
            both.is_some_and(|(a, b)| a.listen != b.listen),
        ),
        (
            "management.token",
            both.is_some_and(|(a, b)| a.token != b.token),
        ),
        ("controller.max_nodes", max_nodes),
        ("controller.report_interval", report_interval),
        ("controller.fabric_label", fabric_label),
        ("controller.attestation", attestation),
        ("controller.wifi", wifi),
        ("controller.updates", updates),
        ("bluetooth.enabled", bluetooth_enabled),
        ("bluetooth.adapter", bluetooth_adapter),
        ("bluetooth.advertise", bluetooth_advertise),
        ("bluetooth.host_wifi", bluetooth_host_wifi),
        ("bluetooth.proxy", bluetooth_proxy),
        ("thread.enabled", thread_enabled),
        ("thread.radio", thread_radio),
        ("self_update", running.self_update != new.self_update),
    ];
    debug_assert!(
        differs
            .iter()
            .map(|(key, _)| key)
            .eq(RESTART_ONLY_KEYS.iter()),
        "the comparison covers the restart-only keys in their order"
    );
    differs
        .into_iter()
        .filter_map(|(key, differs)| differs.then_some(key))
        .collect()
}

/// A reloaded configuration that needs more endpoints than the running node has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReloadCapacityError {
    /// The endpoints the new configuration needs.
    pub needed: usize,
    /// The limit the node runs with.
    pub limit: usize,
}

impl fmt::Display for ReloadCapacityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { needed, limit } = *self;
        let devices = needed.saturating_sub(FIXED_ENDPOINTS);
        write!(
            f,
            "the new configuration needs {needed} endpoints (endpoint 0, the aggregator and \
             {devices} for the devices and their parts), but the node runs with a limit of \
             {limit}, which is fixed when the service starts; restart the service to size the \
             node for the new configuration"
        )
    }
}

impl core::error::Error for ReloadCapacityError {}

/// Checks that a reloaded configuration fits into the node that runs: the engine was sized for
/// `running.limit` endpoints when the service started, and that cannot change while it runs.
///
/// # Errors
///
/// [`ReloadCapacityError`] when the new configuration needs more endpoints than that limit.
pub fn check_reload_capacity(
    running: &EndpointCapacity,
    new: &EndpointCapacity,
) -> Result<(), ReloadCapacityError> {
    if new.needed > running.limit {
        return Err(ReloadCapacityError {
            needed: new.needed,
            limit: running.limit,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Changes, ConfigDiff, RESTART_ONLY_KEYS, ReloadCapacityError, check_reload_capacity,
    };
    use crate::LogLevel;
    use crate::adapters::adapter_kinds;
    use crate::capacity::EndpointCapacity;
    use crate::environment::fake::FakeEnvironment;
    use crate::error::Error;
    use crate::load::{Build, Config, ConfigSource, load_with_build};

    /// A credential file, by a path that is absolute on this platform.
    const CREDENTIAL: &str = if cfg!(windows) {
        "C:/keys/credential"
    } else {
        "/keys/credential"
    };

    const NODE: &str = "[node]\npasscode = 13572468\ndiscriminator = 3840\n";

    fn config(text: &str) -> Config {
        let source = ConfigSource {
            name: "config.toml",
            text,
            directory: None,
            mode: None,
        };
        let build = Build {
            role_bridge: true,
            adapter_kinds: adapter_kinds(),
            linux: true,
            log_json: true,
            mgmt_api: true,
            role_controller: cfg!(feature = "role-controller"),
            ble: cfg!(feature = "bluetooth"),
            ble_proxy: cfg!(feature = "bluetooth"),
            host_wifi: cfg!(feature = "bluetooth"),
            thread: cfg!(feature = "thread"),
            thread_radio: cfg!(feature = "thread-radio"),
            self_update: true,
        };
        let environment = FakeEnvironment::default()
            .with_var("HOME", "/home/someone")
            .with_credential(CREDENTIAL, &[1], 0o600);
        match load_with_build(&source, &environment, &build) {
            Ok(loaded) => loaded.config,
            Err(Error::Invalid(report)) => panic!("unexpected errors:\n{report}"),
            Err(error) => panic!("unexpected error: {error}"),
        }
    }

    fn diff(running: &str, new: &str) -> ConfigDiff {
        ConfigDiff::between(&config(running), &config(new))
    }

    /// An instance of the adapter kind that exists in this crate's unit tests.
    fn adapter(id: &str, topic: &str) -> String {
        format!("[adapters.{id}]\nkind = \"test\"\ntopic = \"{topic}\"\n")
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn the_same_file_differs_in_nothing() {
        let text = format!("{NODE}[bridge]\n{}", adapter("home", "a"));
        let diff = diff(&text, &text);
        assert!(diff.is_empty(), "{diff:?}");
        assert_eq!(diff.adapters.unchanged, ids(&["home"]));
        assert!(diff.restart_required.is_empty());
        // Comments, order and spacing are not content.
        let reordered = format!("# a comment\n{}\n[bridge]\n\n{NODE}", adapter("home", "a"));
        assert!(ConfigDiff::between(&config(&text), &config(&reordered)).is_empty());
    }

    #[test]
    fn adapters_are_sorted_into_added_removed_changed_and_unchanged() {
        let running = format!(
            "{NODE}{}{}{}",
            adapter("gone", "a"),
            adapter("kept", "b"),
            adapter("tuned", "c")
        );
        let new = format!(
            "{NODE}{}{}{}",
            adapter("kept", "b"),
            adapter("new", "d"),
            adapter("tuned", "other")
        );
        let diff = diff(&running, &new);
        assert_eq!(
            diff.adapters,
            Changes {
                added: ids(&["new"]),
                removed: ids(&["gone"]),
                changed: ids(&["tuned"]),
                unchanged: ids(&["kept"]),
            }
        );
        assert!(!diff.is_empty());
        assert!(diff.restart_required.is_empty());
    }

    #[cfg(all(feature = "adapter-mqtt", feature = "role-bridge"))]
    mod devices {
        use super::{Changes, NODE, diff, ids};

        const HOME: &str = "[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:1883\"\n";
        const SECOND: &str =
            "[adapters.second]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:1884\"\n";

        fn device(id: &str, adapter: &str, rest: &str) -> String {
            format!(
                "[devices.{id}]\nkind = \"on-off-light\"\nadapter = \"{adapter}\"\n\
                 mapping = {{ source = \"lights/{id}\" }}\n{rest}"
            )
        }

        #[test]
        fn devices_are_sorted_into_added_removed_changed_and_unchanged() {
            let running = format!(
                "{NODE}[bridge]\n{HOME}{}{}{}",
                device("gone", "home", ""),
                device("kept", "home", ""),
                device("renamed", "home", "")
            );
            let new = format!(
                "{NODE}[bridge]\n{HOME}{}{}{}",
                device("kept", "home", ""),
                device("new", "home", ""),
                device("renamed", "home", "name = \"Hall\"\n")
            );
            let diff = diff(&running, &new);
            assert_eq!(
                diff.devices,
                Changes {
                    added: ids(&["new"]),
                    removed: ids(&["gone"]),
                    changed: ids(&["renamed"]),
                    unchanged: ids(&["kept"]),
                }
            );
            assert!(diff.adapters.is_empty());
            assert_eq!(diff.adapters.unchanged, ids(&["home"]));
            assert!(!diff.is_empty());
        }

        #[test]
        fn a_changed_kind_mapping_or_adapter_is_a_changed_device() {
            let running = format!(
                "{NODE}[bridge]\n{HOME}{SECOND}{}{}{}{}",
                device("kind", "home", ""),
                device("mapping", "home", ""),
                device("moved", "home", ""),
                device("same", "second", "")
            );
            let new = format!(
                "{NODE}[bridge]\n{HOME}{SECOND}{}{}{}{}",
                device("kind", "home", "").replace("on-off-light", "on-off-plug-in-unit"),
                device("mapping", "home", "").replace("lights/mapping", "lights/elsewhere"),
                device("moved", "second", ""),
                device("same", "second", "")
            );
            let diff = diff(&running, &new);
            assert_eq!(diff.devices.changed, ids(&["kind", "mapping", "moved"]));
            assert_eq!(diff.devices.unchanged, ids(&["same"]));
            assert!(diff.adapters.is_empty());
        }

        /// A changed adapter leaves its devices unchanged in the difference: what happens to
        /// them follows from the adapter.
        #[test]
        fn a_changed_adapter_does_not_make_its_devices_changed() {
            let running = format!("{NODE}[bridge]\n{HOME}{}", device("lamp", "home", ""));
            let new = running.replace("1883", "1885");
            let diff = diff(&running, &new);
            assert_eq!(diff.adapters.changed, ids(&["home"]));
            assert!(diff.devices.is_empty());
        }
    }

    #[cfg(feature = "bluetooth")]
    #[test]
    fn switching_bluetooth_is_reported_and_its_idle_adapter_is_not() {
        let controller = format!("mode = \"controller\"\n{NODE}[bridge]\n");
        let on = format!("{controller}[bluetooth]\nadapter = \"hci0\"\n");
        let off = format!("{controller}[bluetooth]\nenabled = false\nadapter = \"hci1\"\n");
        assert_eq!(diff(&on, &off).restart_required, ["bluetooth.enabled"]);
        assert_eq!(
            diff(&controller, &on).restart_required,
            ["bluetooth.enabled"]
        );
        assert!(diff(&controller, &off).restart_required.is_empty());
        // Advertising the node itself, with the radio on.
        let advertising = format!("{on}advertise = true\n");
        assert_eq!(
            diff(&on, &advertising).restart_required,
            ["bluetooth.advertise"]
        );
        assert_eq!(
            diff(&advertising, &on).restart_required,
            ["bluetooth.advertise"]
        );
        assert!(
            diff(&off, &format!("{off}advertise = true\n"))
                .restart_required
                .is_empty()
        );
        // What sets up the Wi-Fi of the machine, of a node that advertises.
        let setting_up = format!("{advertising}host_wifi = \"auto\"\n");
        let by_name = format!("{advertising}host_wifi = \"network-manager\"\n");
        for (running, new) in [
            (&advertising, &setting_up),
            (&setting_up, &advertising),
            (&setting_up, &by_name),
        ] {
            assert_eq!(diff(running, new).restart_required, ["bluetooth.host_wifi"]);
        }
        // Without advertising it sets up nothing, so nothing of it changed.
        assert!(
            diff(&on, &format!("{on}host_wifi = \"auto\"\n"))
                .restart_required
                .is_empty()
        );
        assert_eq!(
            diff(&on, &setting_up).restart_required,
            ["bluetooth.advertise", "bluetooth.host_wifi"]
        );
        // Lent radios: accepting them, and the address they are given, with the radio on.
        let management = "[management]\nenabled = true\n";
        let lent = |rest: &str| format!("{on}[bluetooth.proxy]\n{rest}{management}");
        assert_eq!(
            diff(&format!("{on}{management}"), &lent("")).restart_required,
            ["bluetooth.proxy"]
        );
        assert_eq!(
            diff(&lent(""), &lent("url = \"wss://matter.example\"\n")).restart_required,
            ["bluetooth.proxy"]
        );
        assert!(
            diff(&format!("{on}{management}"), &lent("enabled = false\n"))
                .restart_required
                .is_empty()
        );
        assert!(
            diff(
                &format!("{off}{management}"),
                &format!("{off}[bluetooth.proxy]\n{management}")
            )
            .restart_required
            .is_empty()
        );
        // The password alone is a change of the default network.
        let network = |password: &str| {
            format!("{on}[controller.wifi]\nssid = \"home\"\npassword = \"{password}\"\n")
        };
        assert_eq!(
            diff(&network("one-password"), &network("another-password")).restart_required,
            ["controller.wifi"]
        );
    }

    #[test]
    fn every_restart_only_key_is_reported_by_its_name() {
        // The mode and the controller's section exist in a build with that role only.
        let mode = if cfg!(feature = "role-controller") {
            "mode = \"controller\"\n"
        } else {
            ""
        };
        let running = format!(
            "{mode}{NODE}[network]\nipv4 = true\nipv6 = false\n[bridge]\n\
             [management]\nenabled = true\nlisten = \"127.0.0.1:8080\"\n\
             token = \"a-token-of-sixteen-chars\"\n"
        );
        // The verifier takes the place of the passcode, so both keys differ.
        let verifier = format!("{}E{}==", "A".repeat(43), "A".repeat(86));
        let new = format!(
            "[node]\ndiscriminator = 3841\nvendor_id = 65522\n\
                   product_id = 32770\nvendor_name = \"v\"\nproduct_name = \"p\"\n\
                   node_label = \"l\"\nserial_number = \"s\"\nmax_endpoints = 100\n\
                   hardware_version = 1\nhardware_version_string = \"1\"\n\
                   manufacturing_date = \"20261224\"\npart_number = \"1\"\n\
                   product_url = \"https://example.org\"\nproduct_label = \"l\"\n\
                   [node.passcode_verifier]\nverifier = \"{verifier}\"\n\
                   salt = \"AAAAAAAAAAAAAAAAAAAAAA==\"\niterations = 1000\n\
                   [node.attestation]\n\
                   certification_declaration = \"{CREDENTIAL}\"\n\
                   pai = \"{CREDENTIAL}\"\ndac = \"{CREDENTIAL}\"\n\
                   dac_key = \"{CREDENTIAL}\"\n\
                   [network]\ninterface = \"eth0\"\nipv4 = false\nipv6 = true\nport = 5541\n\
                   [state]\ndir = \"/var/lib/elsewhere\"\n\
                   [log]\nlevel = \"debug\"\nengine_level = \"warn\"\nformat = \"json\"\n\
                   journald = true\n\
                   [bridge]\nenabled = false\n\
                   [management]\nenabled = false\nlisten = \"127.0.0.1:8081\"\n\
                   token = \"another-token-of-some-length\"\n"
        );
        let new = if cfg!(feature = "role-controller") {
            format!(
                "{new}[controller]\nmax_nodes = 5\nreport_interval = 60\n\
                 fabric_label = \"other\"\n\
                 [controller.attestation]\naccept = [\"unknown-root\"]\n\
                 [controller.updates]\ncheck = false\n"
            )
        } else {
            new
        };
        // Bluetooth and the default network exist in a build with Bluetooth only. The adapter
        // is compared between two radios that are on, so the running file has one too.
        let (running, new) = if cfg!(feature = "bluetooth") {
            (
                format!("{running}[bluetooth]\nadapter = \"hci0\"\n[bluetooth.proxy]\n"),
                format!(
                    "{new}[controller.wifi]\nssid = \"home\"\n\
                     [bluetooth]\nadapter = \"hci1\"\nadvertise = true\n\
                     host_wifi = \"auto\"\n"
                ),
            )
        } else {
            (running, new)
        };
        // Thread networks exist in a build with them only.
        let new = if cfg!(feature = "thread-radio") {
            format!("{new}[thread]\n[thread.radio]\ndevice = \"/dev/ttyACM0\"\n")
        } else if cfg!(feature = "thread") {
            format!("{new}[thread]\n")
        } else {
            new
        };
        let new = format!("{new}[self_update]\nconfirm = \"local\"\n");
        let diff = diff(&running, &new);
        let expected: Vec<&str> = RESTART_ONLY_KEYS
            .iter()
            .copied()
            .filter(|key| {
                cfg!(feature = "role-controller")
                    || !(*key == "mode" || key.starts_with("controller."))
            })
            // Switching the radio off or on is tested on its own: the adapter of a radio that
            // is off is not compared.
            .filter(|key| {
                *key != "bluetooth.enabled"
                    && (cfg!(feature = "bluetooth")
                        || !(*key == "controller.wifi" || key.starts_with("bluetooth.")))
            })
            .filter(|key| cfg!(feature = "thread") || *key != "thread.enabled")
            .filter(|key| cfg!(feature = "thread-radio") || *key != "thread.radio")
            .collect();
        assert_eq!(diff.restart_required, expected);
        assert!(!RESTART_ONLY_KEYS.contains(&"log.level"));
        // The level is applied by a reload, so it is a change of its own.
        assert_eq!(diff.log_level, Some(LogLevel::Debug));
        assert!(diff.adapters.is_empty());
        assert!(!diff.is_empty());
        // The difference names keys, never values.
        let shown = format!("{diff:?}");
        for secret in [
            "13572468",
            "24681357",
            "a-token-of-sixteen-chars",
            "another-token",
        ] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }

    #[test]
    fn single_restart_only_keys_are_told_apart() {
        let base = format!("{NODE}[bridge]\n");
        for (change, expected) in [
            (base.replace("3840", "3841"), vec!["node.discriminator"]),
            (base.replace("13572468", "24681357"), vec!["node.passcode"]),
            (
                format!("{base}[network]\nport = 5541\n"),
                vec!["network.port"],
            ),
            // The level is applied by a reload and waits for no restart.
            (format!("{base}[log]\nlevel = \"debug\"\n"), vec![]),
            (
                format!("{base}[log]\nformat = \"json\"\n"),
                vec!["log.format"],
            ),
            (
                format!("{base}[log]\nengine_level = \"debug\"\n"),
                vec!["log.engine_level"],
            ),
            (base.replace("[bridge]\n", ""), vec!["bridge.enabled"]),
            (
                base.replace("discriminator", "max_endpoints = 18\ndiscriminator"),
                vec!["node.max_endpoints"],
            ),
            (
                format!("{base}[management]\nenabled = true\n"),
                vec!["management.enabled"],
            ),
            // A section that serves nothing is like no section.
            (format!("{base}[management]\n"), vec![]),
        ] {
            assert_eq!(diff(&base, &change).restart_required, expected, "{change}");
        }
        let raised = diff(&base, &format!("{base}[log]\nlevel = \"debug\"\n"));
        assert_eq!(raised.log_level, Some(LogLevel::Debug));
        assert!(!raised.is_empty());
        // Writing a default out changes nothing.
        let explicit = format!("{base}[network]\nport = 5540\n[log]\nlevel = \"info\"\n");
        assert!(diff(&base, &explicit).is_empty());

        let served = format!("{base}[management]\nenabled = true\n");
        for (change, expected) in [
            (
                format!("{served}listen = \"127.0.0.1:8081\"\n"),
                vec!["management.listen"],
            ),
            (
                format!("{served}token = \"a-token-of-sixteen-chars\"\n"),
                vec!["management.token"],
            ),
        ] {
            assert_eq!(
                diff(&served, &change).restart_required,
                expected,
                "{change}"
            );
        }
    }

    /// The derived limit follows the devices and is no key of the file: only a changed
    /// `max_endpoints` is reported.
    #[cfg(all(feature = "adapter-mqtt", feature = "role-bridge"))]
    #[test]
    fn a_derived_limit_that_moves_with_the_devices_needs_no_restart() {
        let running = format!(
            "{NODE}[bridge]\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://127.0.0.1:1883\"\n"
        );
        let mut new = running.clone();
        for index in 0..70 {
            new.push_str(&format!(
                "[devices.d{index}]\nkind = \"on-off-light\"\nadapter = \"home\"\n\
                 mapping = {{ source = \"lights/d{index}\" }}\n"
            ));
        }
        let (running, new) = (config(&running), config(&new));
        assert_ne!(running.node.endpoints.limit, new.node.endpoints.limit);
        let diff = ConfigDiff::between(&running, &new);
        assert!(diff.restart_required.is_empty(), "{diff:?}");
        assert_eq!(diff.devices.added.len(), 70);
        // The running node has room for 16 more endpoints, not for 70.
        let error = check_reload_capacity(&running.node.endpoints, &new.node.endpoints)
            .expect_err("the reload does not fit");
        assert_eq!(
            error,
            ReloadCapacityError {
                needed: 72,
                limit: 18
            }
        );
    }

    #[test]
    fn a_reload_fits_up_to_the_running_limit() {
        let running = EndpointCapacity::new(7, None).unwrap();
        assert_eq!(running.limit, 23);
        let fits = EndpointCapacity::new(23, None).unwrap();
        assert_eq!(check_reload_capacity(&running, &fits), Ok(()));
        let shrinks = EndpointCapacity::new(2, None).unwrap();
        assert_eq!(check_reload_capacity(&running, &shrinks), Ok(()));

        // The new file's own limit does not count: the node keeps the one it started with.
        let too_many = EndpointCapacity::new(24, Some(400)).unwrap();
        let error = check_reload_capacity(&running, &too_many).unwrap_err();
        assert_eq!(
            error,
            ReloadCapacityError {
                needed: 24,
                limit: 23
            }
        );
        assert_eq!(
            error.to_string(),
            "the new configuration needs 24 endpoints (endpoint 0, the aggregator and 22 for \
             the devices and their parts), but the node runs with a limit of 23, which is fixed \
             when the service starts; restart the service to size the node for the new \
             configuration"
        );
    }
}
