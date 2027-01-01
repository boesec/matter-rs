//! The configuration file as written: one type per section. These types define the file format;
//! the JSON schema and the configuration reference are generated from them.

use std::collections::BTreeMap;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::adapters::AdapterConfig;
use crate::secret::SecretValue;

/// The configuration file of matter-rs.
///
/// One TOML file configures the service; it may name one more file that holds devices only.
/// Configuration and state are kept apart: the service never writes to these files, and
/// everything it learns at run time lives in the state directory.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(title = "matter-rs configuration")]
pub struct ConfigFile {
    /// What the service runs as. `bridge` is the bridge alone. `controller` is the bridge and,
    /// on the same node and the same UDP port, a Matter controller with a fabric of its own:
    /// it commissions Matter devices, keeps them in its registry and is operated with
    /// `matter-rs nodes` and the management API. `controller` needs a build with the Cargo
    /// feature `role-controller` and the `[bridge]` section; its settings are in
    /// `[controller]`. As a top-level key it has to stand before the first table header.
    /// Changing it takes a restart.
    #[cfg(feature = "role-controller")]
    #[serde(default)]
    pub mode: Mode,
    /// What the service runs as: `bridge`. This build has no controller (Cargo feature
    /// `role-controller`) and refuses `controller`.
    // The rules check the key; nothing reads the field. A build without the controller
    // carries neither the code to read a mode nor its description.
    #[cfg(not(feature = "role-controller"))]
    #[serde(default)]
    pub mode: String,
    /// Identity and commissioning data of the Matter node.
    pub node: NodeSection,
    /// How the node is reached on the network.
    #[serde(default)]
    pub network: NetworkSection,
    /// Where the service keeps its state (fabrics, keys, counters).
    #[serde(default)]
    pub state: StateSection,
    /// Logging.
    ///
    /// `level` applies to the service itself and its adapters. At `debug` they add the details for
    /// troubleshooting: MQTT topics and payloads, mapped values, read requests per endpoint,
    /// adapter health. The Matter engine (rs-matter, log targets `rs_matter` and `rs_matter_*`) is
    /// capped at `info` whatever `level` says, because its `debug` and `trace` records describe
    /// every command and message, and what they carry can be a secret: keys of the fabrics (the
    /// Identity Protection Key of `AddNOC`, the epoch keys of a group key set), the PAKE verifier
    /// and the salt of a commissioning window, the credentials of a network.
    /// `engine_level` lifts the cap on purpose. A non-empty `RUST_LOG` replaces both keys with a full
    /// filter (`RUST_LOG=debug`); the cap stays unless that filter names an engine target itself
    /// (`RUST_LOG=debug,rs_matter=debug`).
    #[serde(default)]
    pub log: LogSection,
    /// The bridge role. The section's presence enables the role. It needs a build with the Cargo
    /// feature `role-bridge`.
    #[serde(default)]
    pub bridge: Option<BridgeSection>,
    /// Adapter instances, one table `[adapters.<id>]` per instance. `kind` selects the adapter;
    /// the other keys depend on the kind. A kind needs a build with the Cargo feature
    /// `adapter-<kind>`.
    #[serde(default)]
    pub adapters: BTreeMap<String, AdapterConfig>,
    /// Bridged devices, one table `[devices.<id>]` per device. The id is the device's stable
    /// key; every device names the adapter that feeds it and, in `mapping`, where the adapter
    /// finds it. Needs the bridge role.
    #[serde(default)]
    pub devices: BTreeMap<String, DeviceSection>,
    /// A second file with more `[devices.<id>]` tables, for a long device list that is kept
    /// apart from the settings (`devices_file = "devices.toml"`). A relative path is relative
    /// to the directory of this file. The file holds `[devices.<id>]` tables and nothing else;
    /// they follow the same rules as the tables of this file, are checked with it, and count
    /// towards the endpoint capacity. An id that both files define is an error. As a top-level
    /// key it has to stand before the first table header. Needs the bridge role.
    #[serde(default)]
    pub devices_file: Option<PathBuf>,
    /// The local management API: an HTTP interface to read the status, the devices and the
    /// pairing information of the node and to read, check and write this file. It needs a build
    /// with the Cargo feature `mgmt-api`; the API itself is described in `doc/mgmt-api.md`.
    #[serde(default)]
    pub management: Option<ManagementSection>,
    /// The controller: how many devices it holds and how devices that are commissioned to this
    /// node are checked. The section is used with `mode = "controller"`; in bridge mode it has
    /// no effect and the validation says so. It needs a build with the Cargo feature
    /// `role-controller`; a build without it does not contain the section's types, so that it
    /// is not larger for them.
    #[cfg(feature = "role-controller")]
    #[serde(default)]
    pub controller: Option<ControllerSection>,
    /// Bluetooth LE: the radio the controller finds and commissions devices with that are not
    /// on a network yet, and the node itself advertises with where `advertise` says so. The
    /// section's presence switches Bluetooth on. The radio is the one of
    /// the machine itself, one that another machine lends (`[bluetooth.proxy]`), or both. The
    /// machine's own radio needs a build with the Cargo feature `ble` and, on Linux, the
    /// Bluetooth service of the system (`bluetoothd`), which the service talks to over D-Bus;
    /// a lent radio needs a build with the Cargo feature `ble-proxy`. The service starts and
    /// runs without a usable radio: `matter-rs nodes status` and the management API say why
    /// Bluetooth is not available, and a radio that appears later is used without a restart.
    /// In bridge mode the section has no effect and the validation says so. Changing it takes
    /// a restart.
    #[cfg(feature = "bluetooth")]
    #[serde(default)]
    pub bluetooth: Option<BluetoothSection>,
    /// Thread networks: the controller keeps the datasets of the Thread networks its operator
    /// imports (`matter-rs thread import`) and hands the right one to a Thread device while
    /// it commissions it over Bluetooth. The section's presence switches that on. The
    /// datasets are not part of this file: they hold the network keys and are kept in the
    /// state directory. Without a `[thread.radio]` table the service has no Thread radio and
    /// forms no network; the devices are reached through a border router of the network. It
    /// needs a build with the Cargo feature `thread`. In bridge mode the section has no
    /// effect and the validation says so. Changing it takes a restart.
    #[cfg(feature = "thread")]
    #[serde(default)]
    pub thread: Option<ThreadSection>,
    /// Updates of matter-rs itself over Matter: with `enabled = true` the node is an OTA
    /// requestor, so that an ecosystem or another controller it is paired with can offer it
    /// a newer release, and the service downloads an offered image and hands it to the update
    /// helper of the package (`matter-rs-update`), which checks its signature and installs it.
    /// The service itself never changes its program. Two switches are needed: this section
    /// and the helper, which root switches on with `matter-rs-update enable`. With only this
    /// one the service starts as always, says so in its log, and the node is no requestor.
    /// Only releases signed with the keys the helper was built with are installed, and only
    /// newer ones. `enabled = true` needs a build with the Cargo feature `self-update`.
    /// Changing the section takes a restart.
    #[serde(default)]
    pub self_update: Option<SelfUpdateSection>,
}

/// Updates of matter-rs itself.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SelfUpdateSection {
    /// Take updates of matter-rs over Matter. `false`, the default, keeps the section and
    /// changes nothing on the node.
    #[serde(default)]
    pub enabled: bool,
    /// Whose confirmation an installation needs. `"administrator"`: the node tells the
    /// provider that it cannot ask anybody, so the provider offers only what its own user
    /// agreed to, and an offer counts as the confirmation: the install button of an ecosystem
    /// is enough. `"local"`: nothing is installed unless it was allowed here, with
    /// `matter-rs self-update allow` (a window of some minutes) or `matter-rs self-update
    /// install <version>` for an offer that was seen, with the management API, or over MQTT
    /// with `mqtt_start`.
    #[serde(default)]
    pub confirm: UpdateConfirmation,
    /// Allow the installation of an update that is offered to be started over MQTT, with its
    /// version on `<name>/set/update` of every MQTT adapter instance. Off by default: whoever
    /// may write that topic on the broker can then start the update. It needs `confirm =
    /// "local"`, as `matter-rs self-update install` does; without it, or without an MQTT
    /// adapter, it has no effect and the validation says so. The state of an update is shown
    /// on `<name>/status/update` whatever this says.
    #[serde(default)]
    pub mqtt_start: bool,
    /// Ask the default providers the ecosystems set once a day whether there is a newer
    /// release. With `false` a provider is asked only when it announces itself or when
    /// `matter-rs self-update check` asks.
    #[serde(default = "default_true")]
    pub check: bool,
    /// The largest update image that is downloaded, in megabytes (1,000,000 bytes). A larger
    /// one is refused before it is fetched.
    #[serde(default = "default_self_update_image_size")]
    #[schemars(range(min = 1, max = 1024))]
    pub max_image_size: u16,
}

/// Whose confirmation an update of matter-rs itself needs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum UpdateConfirmation {
    /// The administrator that offers the update has confirmed it.
    #[default]
    Administrator,
    /// The installation is confirmed at this service.
    Local,
}

impl UpdateConfirmation {
    /// The value as the configuration file writes it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Administrator => "administrator",
            Self::Local => "local",
        }
    }
}

/// The default of `self_update.max_image_size`, in megabytes.
pub const DEFAULT_SELF_UPDATE_IMAGE_SIZE: u16 = 64;

const fn default_self_update_image_size() -> u16 {
    DEFAULT_SELF_UPDATE_IMAGE_SIZE
}

/// Thread networks.
#[cfg(feature = "thread")]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThreadSection {
    /// Whether Thread networks are used. `false` keeps the section and the stored networks
    /// and switches them off.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// A Thread radio of this machine: a radio stick with a radio co-processor (RCP)
    /// firmware, driven by the border router agent `otbr-agent`, which runs beside the service
    /// as a service of its own (package `matter-rs-otbr`). The unit of the agent reads this
    /// table and starts the agent with it; the service asks the agent for its state and
    /// tells it to form, join or leave a network (`matter-rs thread radio`). Nothing is
    /// formed or joined by itself. Needs a build with the Cargo feature `thread-radio`.
    #[serde(default)]
    pub radio: Option<ThreadRadioSection>,
}

/// The Thread radio of this machine.
#[cfg(feature = "thread")]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThreadRadioSection {
    /// Whether the radio is used. `false` keeps the table; the agent is then not started
    /// and the service does not ask for it.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// The serial device of the radio stick: an absolute path below `/dev/`, such as
    /// `"/dev/ttyACM0"`. A name below `/dev/serial/by-id/` stays the same when other
    /// devices are plugged in. Nothing else is accepted: the agent runs as root and is
    /// given this path.
    #[schemars(length(min = 6, max = 255))]
    pub device: String,
    /// The speed of the serial line, which is the one the firmware of the stick is built
    /// for. With the wrong one the radio does not answer.
    #[serde(default = "default_radio_baudrate")]
    pub baudrate: u32,
    /// Whether the serial line uses hardware flow control (RTS/CTS). Some sticks need it at
    /// their speed; the firmware's description says so.
    #[serde(default)]
    pub flow_control: bool,
    /// The name of the Thread network interface the agent creates: a lower-case letter,
    /// then lower-case letters, digits and `_`, at most 15 bytes. The agent's name on the
    /// system bus ends in it, and the bus policy of the package allows `wpan0`: another
    /// name needs a policy of your own (see the package's documentation).
    #[serde(default = "default_radio_interface")]
    #[schemars(length(min = 1, max = 15))]
    pub interface: String,
    /// The network interface of the local network the border router serves, such as
    /// `"eth0"`. Without it the agent's unit takes the interface the default route of the
    /// machine leaves through at the moment it starts.
    #[serde(default)]
    #[schemars(length(min = 1, max = 15))]
    pub backbone: Option<String>,
    /// Whether the start of the agent lets the kernel forward IPv6 between the interfaces
    /// (`net.ipv6.conf.all.forwarding`) and keeps the machine accepting the router
    /// advertisements of the local network on the backbone interface (`accept_ra = 2`,
    /// route information up to /64). A border router needs both. `false` leaves the
    /// kernel's settings alone, for a machine whose administrator sets them.
    #[serde(default = "default_true")]
    pub forwarding: bool,
}

/// Bluetooth LE.
#[cfg(feature = "bluetooth")]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BluetoothSection {
    /// Whether Bluetooth is used. `false` keeps the section and switches Bluetooth off.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// The Bluetooth adapter to use, by the name the system gives it, such as `"hci0"`
    /// (`bluetoothctl list` and `hciconfig` show the adapters). Without it the first adapter
    /// the Bluetooth service has is used. Needs a build with the Cargo feature `ble`.
    #[serde(default)]
    #[schemars(length(min = 1, max = 32))]
    pub adapter: Option<String>,
    /// Whether the node itself advertises over Bluetooth while its commissioning window is
    /// open and the machine has no network, so that a commissioner in radio range finds a
    /// node that cannot be found on a network; the QR code then names Bluetooth too. For the
    /// bridge and the controller alike. While the machine has a network the node does not
    /// advertise: it is found there, as a device on Ethernet. What a commissioner does with
    /// a node it found by radio is set by `host_wifi`; without that the node offers no
    /// network, a commissioner gives up on it, and the file is warned. It advertises with
    /// the radio of this machine (`adapter`), never with one that is lent, and a radio that
    /// is missing or switched off only leaves the node to the network. `false`, the
    /// default, is a node that is found on the network only. Needs a build with the Cargo
    /// feature `ble`.
    #[serde(default)]
    pub advertise: bool,
    /// Whether the commissioner that pairs the node over Bluetooth sets up the Wi-Fi of this
    /// machine, for a machine that is on no network yet. While the machine has no network,
    /// the node then describes itself as a Wi-Fi device: the commissioner names a network
    /// and its password, as it does for any Wi-Fi device, and the node has the network
    /// service of the machine join it. A commissioning that is not completed takes the
    /// network back. `"off"`, the default, leaves the network of the machine alone.
    /// `"auto"` uses the network service that runs the Wi-Fi of the machine:
    /// `NetworkManager` where it manages the Wi-Fi interface, `wpa_supplicant` otherwise,
    /// never both. `"network-manager"` and `"wpa-supplicant"` name one of the two.
    /// `wpa_supplicant` is supported where it runs with its D-Bus interface and a
    /// configuration file it may write (`update_config=1`), and a DHCP client serves the
    /// interface; `iwd` and `ConnMan` are not supported, and the service says so. The service
    /// makes one network of its own there, marked `matter-rs-wifi`, and changes no
    /// other. The password goes to the network service, which keeps it in its own files,
    /// and is kept nowhere else. Needs `advertise = true`, a build with the Cargo feature
    /// `host-wifi`, and the right to change the network connections of the machine.
    #[serde(default)]
    pub host_wifi: HostWifiBackend,
    /// A radio that another machine lends: a laptop or a small board next to the new device
    /// runs the program `matter-ble-proxy` and connects to the management API, and the
    /// controller scans and commissions through that machine's Bluetooth. The table's
    /// presence allows it; nobody can connect until the operator opens the way in for a
    /// limited time (`matter-rs nodes radio open`). Needs a build with the Cargo feature
    /// `ble-proxy` and a served management API (`[management]`).
    #[serde(default)]
    pub proxy: Option<BluetoothProxySection>,
}

/// What sets up the Wi-Fi of the machine for a node that is paired over Bluetooth.
#[cfg(feature = "bluetooth")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum HostWifiBackend {
    /// Nothing: the network of the machine is left alone.
    #[default]
    Off,
    /// The network service that runs the Wi-Fi of the machine: `NetworkManager` where it
    /// manages the Wi-Fi interface, `wpa_supplicant` otherwise.
    Auto,
    /// `NetworkManager`.
    NetworkManager,
    /// `wpa_supplicant`, on a machine without `NetworkManager` or whose `NetworkManager`
    /// leaves the Wi-Fi interface alone.
    WpaSupplicant,
}

#[cfg(feature = "bluetooth")]
impl HostWifiBackend {
    /// The value as the configuration file writes it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::NetworkManager => "network-manager",
            Self::WpaSupplicant => "wpa-supplicant",
        }
    }
}

/// A Bluetooth radio lent by another machine.
#[cfg(feature = "bluetooth")]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BluetoothProxySection {
    /// Whether lent radios are accepted. `false` keeps the table and accepts none.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// The address the lending machine reaches the management API at, as that machine sees
    /// it: `ws://` or `wss://`, a host, and a port and a path prefix where a reverse proxy
    /// adds them, such as `"wss://matter.example"`. It is used for one thing only: opening
    /// the way in prints the whole address to give to `matter-ble-proxy`. Without it the path
    /// is printed and the host is the operator's to add.
    #[serde(default)]
    #[schemars(length(min = 1, max = 200))]
    pub url: Option<String>,
}

/// The Wi-Fi network a device is given when it is commissioned over Bluetooth and no other
/// network is named for that commissioning.
///
/// A device that is not on a network yet needs one to be reached after its commissioning: the
/// controller hands it the name and the password over the encrypted Bluetooth session. A
/// device that is on the network already, or has a cable, is given nothing.
#[cfg(feature = "bluetooth")]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WifiSection {
    /// The name of the network (SSID), 1 to 32 bytes.
    #[schemars(length(min = 1, max = 32))]
    pub ssid: String,
    /// The password of the network, at most 64 bytes. Leave it out for an open network. What a
    /// file or an environment variable holds is used without its surrounding whitespace.
    #[serde(default)]
    pub password: Option<SecretValue<String>>,
}

/// The controller role.
#[cfg(feature = "role-controller")]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ControllerSection {
    /// The most devices the controller holds. A commissioning beyond it is refused before the
    /// device is touched. Every device takes a session and a subscription, and after a power
    /// cut every device also opens a session of its own while the controller subscribes
    /// again: the node has 256 sessions, so beyond about 120 devices such a recovery can
    /// need more sessions than there are and then takes longer. Changing it takes a restart.
    #[serde(default = "default_max_nodes")]
    #[schemars(range(min = 1, max = 200))]
    pub max_nodes: u16,
    /// The longest time without a report the controller asks its devices for, in seconds. A
    /// device that falls silent is noticed after this time plus the engine's allowance, and
    /// its values then count as last known. A shorter time notices a dead device sooner and
    /// costs battery-powered devices more reports; a device may settle on a longer time.
    /// Changing it takes a restart.
    #[serde(default = "default_report_interval")]
    #[schemars(range(min = 5, max = 300))]
    pub report_interval: u16,
    /// The name the controller gives its fabric on the devices it commissioned, which their
    /// other administrators (Home Assistant, Apple Home, Google Home) show. At most 32 bytes of
    /// UTF-8 without control characters; give each controller of a household a name of its own,
    /// because a device takes a label once. `""` leaves the devices' labels alone. A device
    /// gets the label with its next subscription. Changing it takes a restart.
    #[serde(default = "default_fabric_label")]
    #[schemars(length(max = 32))]
    pub fabric_label: String,
    /// Device attestation: which devices the controller commissions.
    #[serde(default)]
    pub attestation: AttestationSection,
    /// The Wi-Fi network devices are given that are commissioned over Bluetooth, unless a
    /// commissioning names its own. Needs a build with the Cargo feature `ble`. Changing it
    /// takes a restart.
    #[cfg(feature = "bluetooth")]
    #[serde(default)]
    pub wifi: Option<WifiSection>,
    /// Firmware updates for the devices of the controller: where they are looked for.
    #[serde(default)]
    pub updates: UpdatesSection,
}

#[cfg(feature = "role-controller")]
impl Default for ControllerSection {
    fn default() -> Self {
        Self {
            max_nodes: DEFAULT_MAX_NODES,
            report_interval: DEFAULT_REPORT_INTERVAL,
            fabric_label: default_fabric_label(),
            attestation: AttestationSection::default(),
            #[cfg(feature = "bluetooth")]
            wifi: None,
            updates: UpdatesSection::default(),
        }
    }
}

/// Firmware updates for the devices of the controller.
///
/// The controller looks for updates in two places. Vendors may enter their software versions
/// and an update file for each in the Distributed Compliance Ledger; the controller asks it
/// for the products of its devices when it starts and then once per `refresh`. And `dir` is a
/// folder of update files of your own, which needs no internet. Nothing is ever installed by
/// itself: an update is installed when it is asked for, for one device and one version
/// (`matter-rs nodes update install`), and only then is a file downloaded. Changing any key
/// takes a restart.
#[cfg(feature = "role-controller")]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdatesSection {
    /// Ask the ledger which software versions there are for the products of the controller's
    /// devices. The requests name vendor id, product id and version, nothing of the
    /// installation. With `false` the ledger is never asked for updates and no file is
    /// downloaded; `dir` works as before.
    #[serde(default = "default_true")]
    pub check: bool,
    /// How often the ledger is asked again: a whole number with a unit, `m` (minutes), `h`
    /// (hours) or `d` (days), such as `"12h"`; from `"1h"` to `"30d"`.
    #[serde(default = "default_dcl_refresh")]
    pub refresh: String,
    /// Also ask the test ledger (`TestNet`), where vendors enter development devices. For
    /// development only: what is entered there is not what vendors release.
    #[serde(default)]
    pub testnet: bool,
    /// Ask a ledger at this address instead of the public ones: a stand-in, for tests. An
    /// `https://` address, or `http://` on the loopback interface (`127.0.0.1`, `[::1]`,
    /// `localhost`), without credentials, query or fragment. Whoever answers there decides
    /// which files are offered to your devices.
    #[serde(default)]
    #[schemars(length(min = 1, max = 256))]
    pub ledger_url: Option<String>,
    /// A folder with update files (`*.ota`, the Matter OTA image format). Each file says in
    /// its header which product and version it is for; a file that cannot be read is named in
    /// the state of the updates and skipped. Files that are added are found within a minute,
    /// without a restart. The service only reads here: it never changes or deletes a file. For
    /// the same version the file of the folder is used, not the one of the ledger. A relative
    /// path is relative to the directory of the configuration file.
    #[serde(default)]
    pub dir: Option<PathBuf>,
    /// The largest update file that is downloaded or taken from `dir`, in megabytes
    /// (1,000,000 bytes). A larger file is not offered, and the state says why.
    #[serde(default = "default_max_image_size")]
    #[schemars(range(min = 1, max = 4096))]
    pub max_image_size: u16,
    /// The most space the service's own copies of update files take in the state directory,
    /// in megabytes; at least `max_image_size`. A file is copied there while it is installed
    /// and deleted afterwards.
    #[serde(default = "default_max_cache_size")]
    #[schemars(range(min = 1, max = 16384))]
    pub max_cache_size: u16,
}

#[cfg(feature = "role-controller")]
impl Default for UpdatesSection {
    fn default() -> Self {
        Self {
            check: true,
            refresh: default_dcl_refresh(),
            testnet: false,
            ledger_url: None,
            dir: None,
            max_image_size: DEFAULT_MAX_IMAGE_SIZE,
            max_cache_size: DEFAULT_MAX_CACHE_SIZE,
        }
    }
}

/// The default of `controller.updates.max_image_size`, in megabytes.
#[cfg(feature = "role-controller")]
pub const DEFAULT_MAX_IMAGE_SIZE: u16 = 256;

/// The default of `controller.updates.max_cache_size`, in megabytes.
#[cfg(feature = "role-controller")]
pub const DEFAULT_MAX_CACHE_SIZE: u16 = 512;

#[cfg(feature = "role-controller")]
const fn default_max_image_size() -> u16 {
    DEFAULT_MAX_IMAGE_SIZE
}

#[cfg(feature = "role-controller")]
const fn default_max_cache_size() -> u16 {
    DEFAULT_MAX_CACHE_SIZE
}

/// The default of `controller.max_nodes`.
#[cfg(feature = "role-controller")]
pub const DEFAULT_MAX_NODES: u16 = 128;

/// The default of `controller.report_interval`, in seconds: five minutes, the longest the
/// controller's subscription manager asks for.
#[cfg(feature = "role-controller")]
pub const DEFAULT_REPORT_INTERVAL: u16 = 300;

/// The default of `controller.fabric_label`.
#[cfg(feature = "role-controller")]
pub const DEFAULT_FABRIC_LABEL: &str = "matter-rs";

/// The longest `controller.fabric_label`, in bytes of UTF-8.
#[cfg(feature = "role-controller")]
pub const MAX_FABRIC_LABEL_LEN: usize = matter_rs_engine::MAX_FABRIC_LABEL_LEN;

#[cfg(feature = "role-controller")]
fn default_fabric_label() -> String {
    String::from(DEFAULT_FABRIC_LABEL)
}

#[cfg(feature = "role-controller")]
const fn default_max_nodes() -> u16 {
    DEFAULT_MAX_NODES
}

#[cfg(feature = "role-controller")]
const fn default_report_interval() -> u16 {
    DEFAULT_REPORT_INTERVAL
}

/// Device attestation.
///
/// Before a device is commissioned it proves its origin: a certificate chain up to the root
/// certificate of a Product Attestation Authority (PAA), and a Certification Declaration signed
/// by the Connectivity Standards Alliance. Everything that does not hold is a *finding*, and a
/// device with a finding is not commissioned. The trusted root certificates come from the
/// Distributed Compliance Ledger (`[controller.attestation.dcl]`) and from `trust_dir`; nothing
/// is built into the program.
#[cfg(feature = "role-controller")]
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttestationSection {
    /// A directory with further trusted root certificates: `*.der` files with one certificate
    /// each and `*.pem` files with one or more. The place for the test roots of development
    /// devices. A file that is not a self-signed attestation authority is skipped with a
    /// warning. A relative path is relative to the directory of the configuration file.
    #[serde(default)]
    pub trust_dir: Option<PathBuf>,
    /// Kinds of findings that are accepted, for development devices: a device whose findings
    /// are all of these kinds is commissioned and each finding is logged as a warning. Only
    /// findings about whom the controller trusts can be accepted: `unknown-root` (the chain
    /// ends in a root that is not trusted), `certificate-expired` (a certificate of the chain
    /// is not valid now), `test-declaration-signer` (the Certification Declaration is signed
    /// with the published test key) and `unknown-declaration-signer` (it is signed with a key
    /// the controller does not know). A finding that says the proof itself is broken is never
    /// accepted, and naming one here is an error.
    #[serde(default)]
    pub accept: Vec<String>,
    /// The Distributed Compliance Ledger as the source of trusted root certificates.
    #[serde(default)]
    pub dcl: DclSection,
}

/// The Distributed Compliance Ledger (DCL) of the Connectivity Standards Alliance.
///
/// The approved root certificates are fetched over HTTPS when the service starts and then once
/// per `refresh`, and kept in the state directory. Without a network the roots of the last
/// successful fetch are used. Each certificate is checked to be a self-signed attestation
/// authority before it is trusted.
#[cfg(feature = "role-controller")]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DclSection {
    /// Fetch the approved root certificates of the production ledger (`MainNet`). With `false`
    /// the service makes no request to the ledger and trusts the roots of `trust_dir` only.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Also trust the approved root certificates of the test ledger (`TestNet`), where vendors
    /// register development devices. For development only.
    #[serde(default)]
    pub testnet: bool,
    /// How often the root certificates are fetched again: a whole number with a unit, `m`
    /// (minutes), `h` (hours) or `d` (days), such as `"12h"`; from `"1h"` to `"30d"`.
    #[serde(default = "default_dcl_refresh")]
    pub refresh: String,
}

#[cfg(feature = "role-controller")]
impl Default for DclSection {
    fn default() -> Self {
        Self {
            enabled: true,
            testnet: false,
            refresh: default_dcl_refresh(),
        }
    }
}

/// The default of `controller.attestation.dcl.refresh`: once a day.
#[cfg(feature = "role-controller")]
pub const DEFAULT_DCL_REFRESH: &str = "24h";

#[cfg(feature = "role-controller")]
fn default_dcl_refresh() -> String {
    String::from(DEFAULT_DCL_REFRESH)
}

/// The local management API.
///
/// The API speaks plain HTTP. Without a token it must listen on a loopback address, where the
/// read endpoints are then open; the pairing codes and writing the configuration always need a
/// token.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ManagementSection {
    /// Serve the management API. `false` keeps the section without serving it.
    #[serde(default)]
    pub enabled: bool,
    /// The address and port to listen on, an IP address with a port: `127.0.0.1:8080`,
    /// `[::1]:8080`, `0.0.0.0:8080`. An address that is not a loopback address needs a token.
    /// Port `0` takes a free port, which the log names.
    #[serde(default = "default_management_listen")]
    #[schemars(length(min = 1))]
    pub listen: String,
    /// The bearer token clients present (`Authorization: Bearer <token>`): printable ASCII
    /// without spaces. A secret: write it here, or read it with `{ env = "NAME" }` or
    /// `{ file = "PATH" }`. With a token every endpoint needs it.
    #[serde(default)]
    pub token: Option<SecretValue<String>>,
    /// A file that holds the token; surrounding whitespace is ignored. The same as
    /// `token = { file = "PATH" }`; only one of `token` and `token_file` may be set.
    #[serde(default)]
    pub token_file: Option<PathBuf>,
}

/// The default of `management.listen`: loopback only.
pub const DEFAULT_MANAGEMENT_LISTEN: &str = "127.0.0.1:8080";

fn default_management_listen() -> String {
    String::from(DEFAULT_MANAGEMENT_LISTEN)
}

/// A bridged device fed by an adapter.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeviceSection {
    /// The device kind: `on-off-light`, `dimmable-light`, `color-temperature-light`,
    /// `extended-color-light`, `on-off-plug-in-unit`, `contact-sensor`, `temperature-sensor`,
    /// `humidity-sensor`, `pressure-sensor`, `light-sensor`, `occupancy-sensor`,
    /// `generic-switch`, `window-covering` or `thermostat`. A composed device lists its kinds
    /// in `parts` instead.
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub kind: Option<String>,
    /// The id of the `[adapters.<id>]` table that feeds the device.
    #[schemars(length(min = 1))]
    pub adapter: String,
    /// The label controllers show; the table's id when absent.
    #[serde(default)]
    #[schemars(length(min = 1, max = 32))]
    pub name: Option<String>,
    /// The parts of a composed device, in order, each a kind with an optional label (a power
    /// strip with two sockets and a sensor). Replaces `kind`.
    #[serde(default)]
    pub parts: Vec<PartSection>,
    /// How controllers see a device with several `parts`: `composed` is one device with a part
    /// per kind, `split` is one device per part, named after the device and the part's `label`
    /// (or the part's own `name`), without the endpoint of the composed device. The parts of a
    /// split device keep its adapter, its mapping and its reachability. Changing the layout
    /// gives controllers a new set of devices. Meaningless for a device with one kind.
    #[serde(default)]
    pub layout: DeviceLayout,
    /// Where the adapter finds the device. The keys depend on the adapter's kind and are
    /// listed per kind in the reference.
    pub mapping: serde_json::Map<String, serde_json::Value>,
}

/// One part of a composed device.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PartSection {
    /// The device kind of the part, as for `kind` of the device.
    #[schemars(length(min = 1))]
    pub kind: String,
    /// The label of the part, shown as a semantic tag when several parts share a kind. With
    /// `layout = "split"` it is added to the device's name to name the part.
    #[serde(default)]
    #[schemars(length(min = 1, max = 32))]
    pub label: Option<String>,
    /// With `layout = "split"`: the name controllers show for the part, in place of the
    /// device's name and the part's `label`. Not used in the `composed` layout.
    #[serde(default)]
    #[schemars(length(min = 1, max = 32))]
    pub name: Option<String>,
}

/// How controllers see a device with several parts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum DeviceLayout {
    /// One device with a part per kind.
    #[default]
    Composed,
    /// One device per part.
    Split,
}

/// Identity and commissioning data of the Matter node.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodeSection {
    /// Vendor id announced by the node. The default is the test vendor id `0xFFF1`.
    #[serde(default = "default_vendor_id")]
    #[schemars(range(min = 1))]
    pub vendor_id: u16,
    /// Product id announced by the node.
    #[serde(default = "default_product_id")]
    #[schemars(range(min = 1))]
    pub product_id: u16,
    /// Vendor name shown by controllers.
    #[serde(default = "default_vendor_name")]
    #[schemars(length(min = 1, max = 32))]
    pub vendor_name: String,
    /// Product name shown by controllers.
    #[serde(default = "default_product_name")]
    #[schemars(length(min = 1, max = 32))]
    pub product_name: String,
    /// User-visible label of the node.
    #[serde(default = "default_node_label")]
    #[schemars(length(max = 32))]
    pub node_label: String,
    /// Serial number announced by the node, if any.
    #[serde(default)]
    #[schemars(length(min = 1, max = 32))]
    pub serial_number: Option<String>,
    /// Version number of the hardware. Matter requires a node to have one; without this key it
    /// is reported as 0.
    #[serde(default)]
    pub hardware_version: Option<u16>,
    /// Version of the hardware as text, up to 64 bytes. Matter requires a node to have one;
    /// without this key it is reported empty.
    #[serde(default)]
    #[schemars(length(min = 1, max = 64))]
    pub hardware_version_string: Option<String>,
    /// Date of manufacture as `YYYYMMDD`; up to 8 characters of the vendor's own may follow.
    /// Not reported when absent.
    #[serde(default)]
    #[schemars(length(min = 8, max = 16))]
    pub manufacturing_date: Option<String>,
    /// Part number of the product, up to 32 bytes. Not reported when absent.
    #[serde(default)]
    #[schemars(length(min = 1, max = 32))]
    pub part_number: Option<String>,
    /// Address of a page about the product, starting with `https://`. Not reported when absent.
    #[serde(default)]
    #[schemars(length(min = 1, max = 256))]
    pub product_url: Option<String>,
    /// A more detailed name of the product, up to 64 bytes. Not reported when absent.
    #[serde(default)]
    #[schemars(length(min = 1, max = 64))]
    pub product_label: Option<String>,
    /// Setup passcode for commissioning: 1 to 99999998, without the trivial values the Matter
    /// specification forbids. A secret: write it here, or read it with `{ env = "NAME" }` or
    /// `{ file = "PATH" }`. Required, unless `[node.passcode_verifier]` stands in its place;
    /// both at once are refused.
    #[serde(default)]
    pub passcode: Option<SecretValue<u32>>,
    /// The verifier of a passcode the node is not to know, in place of `passcode`.
    #[serde(default)]
    pub passcode_verifier: Option<PasscodeVerifierSection>,
    /// The attestation credentials of a product of your own. When absent the node attests with
    /// the test credentials of vendor `0xFFF1`.
    #[serde(default)]
    pub attestation: Option<NodeAttestationSection>,
    /// Discriminator that commissioners use to find the node, 0 to 4095.
    #[schemars(range(max = 4095))]
    pub discriminator: u16,
    /// The most endpoints the node serves, with endpoint 0 and the aggregator counted. A
    /// single device takes one endpoint; a composed device takes one per part and one for
    /// itself, a split one (`layout = "split"`) one per part. When absent the limit follows
    /// the configured devices: what they need plus a quarter of that, at least 16, as room for
    /// devices that are added while the node runs. In `controller` mode this limit has 32
    /// endpoints more, for the parts of controlled devices that are bridged on; a value set
    /// here counts as it is, parts included.
    /// A file whose devices need more endpoints than the limit is refused. A device added
    /// beyond the limit while the node runs is refused on its own; the others keep working.
    #[serde(default)]
    #[schemars(range(min = 2, max = 65535))]
    pub max_endpoints: Option<u32>,
}

/// What a node needs to be commissioned with a passcode it does not know: the SPAKE2+ verifier
/// computed from the passcode, with the salt and the iteration count it was computed with. The
/// tool `spake2p` of the Matter SDK writes all three (`spake2p gen-verifier`). The node cannot
/// show a pairing code then: the code is where the passcode is, for example on a label.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PasscodeVerifierSection {
    /// The verifier, 97 bytes as base64. A secret: write it here, or read it with
    /// `{ env = "NAME" }` or `{ file = "PATH" }`.
    pub verifier: SecretValue<String>,
    /// The salt, 16 to 32 bytes as base64.
    pub salt: String,
    /// The iteration count, 1000 to 100000.
    #[schemars(range(min = 1000, max = 100_000))]
    pub iterations: u32,
}

/// The device attestation credentials of a product of your own, each in a file in DER form. The
/// section needs all four keys; every path is absolute. The files are read and checked when the
/// configuration is loaded: they must belong together and be issued for `vendor_id` and
/// `product_id`. A changed file takes effect with the next start.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodeAttestationSection {
    /// The certification declaration (CD).
    pub certification_declaration: PathBuf,
    /// The certificate of the product attestation intermediate (PAI).
    pub pai: PathBuf,
    /// The device attestation certificate (DAC).
    pub dac: PathBuf,
    /// The private key of the DAC: a DER `ECPrivateKey`, also inside PKCS#8, or the 32 bytes of
    /// the key itself. Keep the file readable for the service only; a file every user can read
    /// is warned about. The key is never logged or shown.
    pub dac_key: PathBuf,
}

/// How the node is reached on the network.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NetworkSection {
    /// Network interface to use, by name. When absent the node chooses one as it starts: the
    /// first with an IPv4 and a link-local IPv6 address. The node announces the addresses of
    /// this interface over DNS-SD and follows them while it runs: a new IPv6 prefix or a new
    /// IPv4 address is announced within some seconds, without a restart. An interface chosen by
    /// the node is given up for another one only after five minutes without an address, and
    /// only until it has one again; a named one never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1))]
    pub interface: Option<String>,
    /// Use IPv4.
    #[serde(default = "default_true")]
    pub ipv4: bool,
    /// Use IPv6.
    #[serde(default = "default_true")]
    pub ipv6: bool,
    /// UDP port of the Matter protocol. Port `0` takes a free port, which the log names and
    /// the node announces over DNS-SD; it changes with every start, so commissioned
    /// controllers have to find the node again by DNS-SD after a restart.
    #[serde(default = "default_port")]
    pub port: u16,
}

impl Default for NetworkSection {
    fn default() -> Self {
        Self {
            interface: None,
            ipv4: true,
            ipv6: true,
            port: default_port(),
        }
    }
}

/// Where the service keeps its state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StateSection {
    /// State directory. A relative path is relative to the directory of the configuration file.
    /// When absent: `/var/lib/matter-rs` for root and `$XDG_STATE_HOME/matter-rs` (or
    /// `~/.local/state/matter-rs`) otherwise on Linux; `%ProgramData%\matter-rs` when elevated and
    /// `%LOCALAPPDATA%\matter-rs` otherwise on Windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
}

/// Logging.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LogSection {
    /// Lowest level that is logged.
    #[serde(default)]
    pub level: LogLevel,
    /// Lowest level of the Matter engine's own records, in place of `level` capped at `info`.
    /// **Warning:** at `debug` and `trace` the engine may log secrets. These kinds are known:
    /// keys of the fabrics (the Identity Protection Key, the epoch keys of a group key set), the
    /// PAKE verifier and the salt of a commissioning window, from which the passcode of that
    /// window can be computed, and the credentials of a network. The log then holds key material
    /// of every controller that commissions or configures the node, and of every window that
    /// was opened on the node or by its controller. Set it for a short diagnosis only, then
    /// remove it and delete the log lines. A loaded configuration with `debug` or `trace` here
    /// warns. Changing it takes a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_level: Option<LogLevel>,
    /// Format of log lines.
    #[serde(default)]
    pub format: LogFormat,
    /// Log to the systemd journal. Linux only; ignored with a warning elsewhere.
    #[serde(default)]
    pub journald: bool,
}

/// Lowest level that is logged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    /// Errors only.
    Error,
    /// Errors and warnings.
    Warn,
    /// Normal operation.
    #[default]
    Info,
    /// Details for troubleshooting.
    Debug,
    /// Everything.
    Trace,
}

/// What the service runs as.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "role-controller",
    derive(Deserialize, Serialize, JsonSchema)
)]
#[cfg_attr(feature = "role-controller", serde(rename_all = "lowercase"))]
pub enum Mode {
    /// The bridge alone.
    #[default]
    Bridge,
    /// The bridge and a controller on the same node.
    Controller,
}

impl Mode {
    /// The mode as the configuration spells it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Bridge => "bridge",
            Self::Controller => "controller",
        }
    }
}

/// Format of log lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// Human-readable text.
    #[default]
    Text,
    /// One JSON object per line.
    Json,
}

/// The bridge role.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BridgeSection {
    /// Run the bridge role. Set to `false` to switch the role off without removing the section.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for BridgeSection {
    fn default() -> Self {
        Self { enabled: true }
    }
}

const fn default_true() -> bool {
    true
}

/// The speed of the radio's serial line when the file names none: what the firmware of most
/// radio sticks is built for.
#[cfg(feature = "thread")]
pub const DEFAULT_RADIO_BAUDRATE: u32 = 460_800;

/// The name of the Thread interface when the file names none.
#[cfg(feature = "thread")]
pub const DEFAULT_RADIO_INTERFACE: &str = "wpan0";

#[cfg(feature = "thread")]
const fn default_radio_baudrate() -> u32 {
    DEFAULT_RADIO_BAUDRATE
}

#[cfg(feature = "thread")]
fn default_radio_interface() -> String {
    String::from(DEFAULT_RADIO_INTERFACE)
}

/// The test vendor id of the Matter specification.
pub const DEFAULT_VENDOR_ID: u16 = 0xFFF1;

/// The default product id, from the range the test vendor id may use freely.
pub const DEFAULT_PRODUCT_ID: u16 = 0x8001;

/// The default UDP port of the Matter protocol.
pub const DEFAULT_PORT: u16 = 5540;

const fn default_vendor_id() -> u16 {
    DEFAULT_VENDOR_ID
}

const fn default_product_id() -> u16 {
    DEFAULT_PRODUCT_ID
}

const fn default_port() -> u16 {
    DEFAULT_PORT
}

fn default_vendor_name() -> String {
    String::from("matter-rs")
}

fn default_product_name() -> String {
    String::from("matter-rs bridge")
}

fn default_node_label() -> String {
    String::from("matter-rs")
}
