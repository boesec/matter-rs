//! The requests the running controller takes and the lines of the control socket.
//!
//! [`Request`] is the one list of what an operator can ask of the running controller. The
//! control socket, which `matter-rs nodes` talks to, and the management API both turn what
//! they receive into a [`Request`] and hand it to the same service, so the two cannot differ
//! in what they do. An answer is a JSON value or a [`Failure`] with a stable [`ErrorCode`].
//!
//! # The lines of the control socket
//!
//! One JSON object per line, in both directions; a line is at most [`MAX_LINE`] bytes. The
//! protocol is an internal contract between the service and the command line of the same
//! build, not a public interface: every line carries the version [`VERSION`] as `v`, and a
//! line with another version is refused with [`ErrorCode::UnsupportedVersion`], which is what
//! a command line of another build gets.
//!
//! A request names its operation as `op` and its arguments as further members:
//!
//! | `op` | Arguments | Answer |
//! |---|---|---|
//! | `state` | – | the controller's state and capacity |
//! | `nodes` | – | the list of nodes |
//! | `node` | `node` | one node with its structure and values |
//! | `discover` | `window_s`, `discriminator`, `vendor_id`, `product_id`, `over`, `announce` (all optional) | the commissionable devices found, where was looked, and why not over Bluetooth where that was asked for |
//! | `commission` | `code`, `label` (optional), `exposure` (optional: the members of `expose`), `over` (optional), `wifi` (optional: `ssid`, `password`), `thread` (optional: the name of a Thread network) | `event` lines while it runs, then its end |
//! | `commissioning` | `id` | the state of a commissioning |
//! | `cancel` | `id` (optional: the commissioning this connection started) | the state after the request |
//! | `label` | `node`, `label` (string or null) | the node's new label |
//! | `remove` | `node`, `wait_s` (optional) | how the removal ended, or that it still runs |
//! | `window_open` | `node`, `minutes` (optional, 3 to 15) | the pairing codes of the window, once |
//! | `window_close` | `node` | that the window is closed |
//! | `radio_open` | `minutes` (optional, 1 to 60) | the address a machine that lends its Bluetooth radio connects to, once |
//! | `radio_close` | – | that nobody is let in any more, and how many machines were connected |
//! | `admins` | `node` | the administrators the device has, read from it now |
//! | `admin_remove` | `node`, `fabric_index`, `vendor_id`, `fabric_id` | the administrator that was removed |
//! | `updates` | – | the firmware updates: for every node what it runs and what was found for it, the update in progress, the ledger and the folder |
//! | `update_check` | `node` (optional: every node) | the same after the ledger was asked and the folder read now; with `node`, that node alone |
//! | `update_status` | `node` | one node: what it runs, what was found, the update in progress, how the last one ended |
//! | `update_install` | `node`, `version` | the node as its update begins; refused unless `version` is the version found for it |
//! | `update_cancel` | `node` | the node after its update was cancelled |
//! | `exposure` | `node` | how the node is shown to the outside: settings, parts, endpoints that are none |
//! | `thread_networks` | – | the Thread networks the controller knows, and which one is the default |
//! | `thread_network` | `name` | one Thread network: what its dataset says that is no secret |
//! | `thread_import` | `dataset` (hexadecimal text), `name` (optional), `default` (optional) | the network as it is known now |
//! | `thread_forget` | `name`, `confirm` (needed for the network the Thread radio of this machine is on) | that it is forgotten, and the default afterwards |
//! | `thread_default` | `name` | the default afterwards |
//! | `thread_routers` | `window_s` (optional, 1 to 30) | the border routers that answered a search |
//! | `thread_radio` | – | the state of the Thread radio of this machine: the role, the network and the neighbours the border router agent reports, or the named reason it reports nothing |
//! | `thread_survey` | `window_s` (optional, 1 to 30) | what is around before a network is formed: the IEEE 802.15.4 networks the radio hears, the border routers that answered a search, the state of the radio |
//! | `thread_form` | `confirm` (must be `true`), `name`, `network_name`, `channel` (all optional) | the new network as it is known now; it is the default |
//! | `thread_join` | `name` (optional: the default network) | the network the radio joined |
//! | `thread_leave` | `confirm` (must be `true`), `extended_pan_id`, `name` (both optional: the network that was confirmed) | the network the radio left; it stays known |
//! | `groups` | – | the groups of the controller with their members and where each member stands |
//! | `group` | `group` | one group |
//! | `group_create` | `name`, `topic` (optional), `set` (optional) | the new group |
//! | `group_change` | `group`, `name`, `topic`, `set` (all optional: what to change) | the group after the change |
//! | `group_delete` | `group`, `confirm` (must be `true`), `wait_s` (optional) | which devices dropped the group and which still have to |
//! | `group_add` | `group`, `node`, `endpoint` (optional: every endpoint of the node that serves groups), `wait_s` (optional) | the group, with where the new member stands |
//! | `group_remove` | `group`, `node`, `endpoint` (optional: every member endpoint of the node), `wait_s` (optional) | the group, which has a new key that its other members are given |
//! | `group_send` | `group`, `command` (`on`, `off`, `toggle`, `level`), `level` (1 to 254, with `level`) | that the command was sent, and the members that are not ready to hear it |
//! | `expose` | `node`, `topic`, `mirrored`, `set`, `bridged` (all optional: what to change), `expected` (optional: an object with the same members, the settings the change was made for) | the same after the change; refused when the settings are not the expected ones |
//!
//! An answer is `{"v":1,"ok":<value>}` or `{"v":1,"error":{"code":..,"message":..,..}}`; a
//! commissioning in progress sends `{"v":1,"event":<its state>}` lines before its answer. A
//! discovery with `announce` sends one such line, `{"window_s":..,"over":..}`, before it
//! listens.
//!
//! Nothing here panics on any input: [`parse_request`] and [`parse_reply`] return an error
//! for every line they cannot use, and a fuzz target feeds both arbitrary bytes. This file
//! depends on nothing of the service, so that the fuzz crate can include it as it is.
//!
//! The pairing code of a `commission` request is a secret: it is kept in a [`Secret`], the
//! `Debug` output of a request does not show it, and no answer carries it. The same holds for
//! the Wi-Fi network a `commission` request names for a device found over Bluetooth: neither
//! its name nor its password is shown or answered.
//!
//! The dataset of a `thread_import` request holds the key of its network and is a secret in
//! the same way: it is kept in a [`Secret`], shown by no `Debug` output, repeated by no
//! message and carried by no answer. Of a network that is known, answers say what every
//! border router announces anyway, and of its keys only whether they are there.
//!
//! `over` says where devices are looked for: `"network"`, `"bluetooth"` or `"both"`. Without
//! it the service looks over both where it has Bluetooth switched on, and on the network
//! otherwise. The `over` of an answer is where it really looked: `"network"` when Bluetooth
//! was asked for as well and cannot be used.
//!
//! `thread_leave` takes the extended PAN id and the name of the network it was confirmed
//! for: with them nothing is left when the radio is on another network by then.
//!
//! The answer to `window_open` is the one answer that carries a secret: the pairing codes of
//! the window the controller opened on a device, which exist for that window alone. They go
//! to whoever asked, once, and are kept nowhere; no later answer repeats them.
//!
//! The answer to `radio_open` carries a secret in the same way: the address a machine that
//! lends its Bluetooth radio connects to ends in a secret that is made for this opening and
//! is worth nothing when its time is over, when the way in is closed or opened again, and
//! when the service stops.
//!
//! `group` names a group by its id (a number) or by its topic name (a string). The key of
//! a group appears in no request and in no answer.
//!
//! `update_install` names the version next to the node: nothing is installed that the
//! requester did not name, and a request that was made for an older finding installs nothing.
//!
//! `admin_remove` takes the vendor id and the fabric id of the administrator next to its
//! index as the confirmation of the removal: the index alone names whatever the device has
//! at it now, which need not be what the requester saw.

use std::fmt;
use std::time::Duration;

use matter_rs_engine::Secret;
use serde_json::{Map, Value, json};

/// The version of the socket's lines.
pub const VERSION: u64 = 1;

/// The longest line the socket reads or writes, in bytes, without its line feed. A node with
/// several thousand attributes is a few hundred kilobytes.
pub const MAX_LINE: usize = 4 * 1024 * 1024;

/// The longest request line: what a client may send is small.
pub const MAX_REQUEST_LINE: usize = 16 * 1024;

/// The longest pairing code taken, in bytes: a QR text with vendor data is far below it.
pub const MAX_CODE_LEN: usize = 256;

/// The longest label of a node, in characters.
pub const MAX_LABEL_CHARS: usize = 64;

/// The time a discovery listens when the request names none and it searches the network only.
pub const DEFAULT_DISCOVER_WINDOW: Duration = Duration::from_secs(5);

/// The time a discovery listens when the request names none and it searches over Bluetooth,
/// alone or next to the network: a device that advertises about once a second is often missed
/// within the shorter one.
pub const DEFAULT_BLUETOOTH_DISCOVER_WINDOW: Duration = Duration::from_secs(15);

/// The longest time a discovery listens.
pub const MAX_DISCOVER_WINDOW: Duration = Duration::from_secs(60);

/// The default time a `remove` waits for the removal to end before it answers that it still
/// runs.
pub const DEFAULT_REMOVE_WAIT: Duration = Duration::from_secs(30);

/// The longest time a `remove` waits.
pub const MAX_REMOVE_WAIT: Duration = Duration::from_secs(300);

/// The shortest time a commissioning window on a device stays open, in minutes.
pub const MIN_WINDOW_MINUTES: u64 = 3;

/// The longest time a commissioning window on a device stays open, in minutes, and the
/// default.
pub const MAX_WINDOW_MINUTES: u64 = 15;

/// The shortest time machines that lend their Bluetooth radio are let in, in minutes.
pub const MIN_RADIO_MINUTES: u64 = 1;

/// The longest time machines that lend their Bluetooth radio are let in, in minutes.
pub const MAX_RADIO_MINUTES: u64 = 60;

/// The time machines that lend their Bluetooth radio are let in when the request names
/// none, in minutes.
pub const DEFAULT_RADIO_MINUTES: u64 = 15;

/// The largest fabric index a device hands out.
pub const MAX_FABRIC_INDEX: u64 = 254;

/// The longest topic name of a node, in bytes.
pub const MAX_TOPIC_BYTES: usize = 64;

/// The most endpoints a request names to bridge on.
pub const MAX_BRIDGED_ENDPOINTS: usize = 256;

/// The longest name of a Thread network, in bytes.
pub const MAX_THREAD_NAME_LEN: usize = 32;

/// The longest network name of a Thread network, in bytes.
pub const MAX_THREAD_NETWORK_NAME_LEN: usize = 16;

/// The network name of a network the radio forms when the request names none.
#[cfg(feature = "thread-radio")]
pub const DEFAULT_THREAD_NETWORK_NAME: &str = "matter-rs";

/// The longest text of a Thread dataset, in bytes: 254 octets as hexadecimal digits, and
/// room for white space.
pub const MAX_THREAD_DATASET_TEXT_LEN: usize = 1016;

/// The time a search for border routers listens when the request names none.
pub const DEFAULT_ROUTERS_WINDOW: Duration = Duration::from_secs(3);

/// The longest time a search for border routers listens.
pub const MAX_ROUTERS_WINDOW: Duration = Duration::from_secs(30);

/// The longest name of a group, in characters.
pub const MAX_GROUP_NAME_CHARS: usize = 64;

/// The default time a change of a group waits for the devices it concerns before it
/// answers with where they stand.
pub const DEFAULT_GROUP_WAIT: Duration = Duration::from_secs(15);

/// The longest time a change of a group waits for its devices.
pub const MAX_GROUP_WAIT: Duration = Duration::from_secs(120);

/// A group as a request names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupRef {
    /// By its group id.
    Id(u16),
    /// By its topic name.
    Topic(String),
}

impl GroupRef {
    /// The group as a member of a request or an answer.
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Id(id) => json!(id),
            Self::Topic(topic) => json!(topic),
        }
    }

    /// The group a word of a command line names: a number is an id, anything else a
    /// topic name.
    #[cfg_attr(
        not(all(feature = "groups", unix)),
        allow(dead_code, reason = "for the command line of a build with groups")
    )]
    #[must_use]
    pub fn from_word(word: &str) -> Self {
        match word.parse::<u16>() {
            Ok(id) if id.to_string() == word => Self::Id(id),
            _ => Self::Topic(word.to_owned()),
        }
    }
}

/// What a group is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupCommandArg {
    /// Switch on.
    On,
    /// Switch off.
    Off,
    /// Switch to the other state.
    Toggle,
    /// Go to this level, 1 to 254; a member that is off switches on.
    Level(u8),
}

impl GroupCommandArg {
    /// The command as requests spell it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
            Self::Toggle => "toggle",
            Self::Level(_) => "level",
        }
    }
}

/// Which parts of a node are bridged on, as a request says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgedArg {
    /// Every part the node has, also the ones it gets later.
    All,
    /// The parts on these endpoints; none when the list is empty.
    Endpoints(Vec<u16>),
}

/// What a request says about how a node is shown to the outside. Every member is optional:
/// what is absent stays as it is, or at its default for a node that is being commissioned.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExposureArgs {
    /// The name of the node in topics: one topic level.
    pub topic: Option<String>,
    /// Whether the adapters show the node.
    pub mirrored: Option<bool>,
    /// Whether the adapters may control the node.
    pub set: Option<bool>,
    /// Which parts are bridged on.
    pub bridged: Option<BridgedArg>,
}

impl ExposureArgs {
    /// Whether the request changes nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The members as a request carries them; what is not set is left out.
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut object = Map::new();
        if let Some(topic) = &self.topic {
            object.insert(String::from("topic"), json!(topic));
        }
        if let Some(mirrored) = self.mirrored {
            object.insert(String::from("mirrored"), json!(mirrored));
        }
        if let Some(set) = self.set {
            object.insert(String::from("set"), json!(set));
        }
        match &self.bridged {
            None => {}
            Some(BridgedArg::All) => {
                object.insert(String::from("bridged"), json!("all"));
            }
            Some(BridgedArg::Endpoints(endpoints)) if endpoints.is_empty() => {
                object.insert(String::from("bridged"), json!("none"));
            }
            Some(BridgedArg::Endpoints(endpoints)) => {
                object.insert(String::from("bridged"), json!(endpoints));
            }
        }
        object
    }
}

/// Checks the name of a node in topics: one topic level of 1 to [`MAX_TOPIC_BYTES`] bytes,
/// without `/`, `+`, `#` and control characters.
///
/// # Errors
///
/// The reason the text is no such name.
pub fn check_topic(topic: &str) -> Result<(), Failure> {
    if topic.is_empty() || topic.len() > MAX_TOPIC_BYTES {
        return Err(invalid(format!(
            "a topic name has 1 to {MAX_TOPIC_BYTES} bytes"
        )));
    }
    if topic
        .chars()
        .any(|c| matches!(c, '/' | '+' | '#') || c.is_control())
    {
        return Err(invalid(
            "a topic name is one topic level: no `/`, `+`, `#` and no control characters",
        ));
    }
    Ok(())
}

/// A boolean member; `Ok(None)` when it is absent or null.
fn optional_bool(object: &Map<String, Value>, key: &str) -> Result<Option<bool>, Failure> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid(format!("`{key}` must be true or false"))),
    }
}

/// The members of an object that say how a node is shown to the outside.
fn exposure_args(object: &Map<String, Value>) -> Result<ExposureArgs, Failure> {
    let topic = match object.get("topic") {
        None | Some(Value::Null) => None,
        Some(Value::String(topic)) => {
            check_topic(topic)?;
            Some(topic.clone())
        }
        Some(_) => return Err(invalid("`topic` must be a string")),
    };
    let wrong = || {
        invalid(format!(
            "`bridged` must be \"all\", \"none\" or a list of up to {MAX_BRIDGED_ENDPOINTS} \
             endpoint numbers"
        ))
    };
    let bridged = match object.get("bridged") {
        None | Some(Value::Null) => None,
        Some(Value::String(all)) if all == "all" => Some(BridgedArg::All),
        Some(Value::String(none)) if none == "none" => Some(BridgedArg::Endpoints(Vec::new())),
        Some(Value::Array(endpoints)) if endpoints.len() <= MAX_BRIDGED_ENDPOINTS => {
            let mut numbers = endpoints
                .iter()
                .map(|endpoint| endpoint.as_u64().and_then(|n| u16::try_from(n).ok()))
                .collect::<Option<Vec<u16>>>()
                .ok_or_else(wrong)?;
            numbers.sort_unstable();
            numbers.dedup();
            Some(BridgedArg::Endpoints(numbers))
        }
        Some(_) => return Err(wrong()),
    };
    Ok(ExposureArgs {
        topic,
        mirrored: optional_bool(object, "mirrored")?,
        set: optional_bool(object, "set")?,
        bridged,
    })
}

/// The largest discriminator.
const MAX_DISCRIMINATOR: u64 = 0x0FFF;

/// The longest name of a Wi-Fi network, in bytes.
pub const MAX_WIFI_SSID_LEN: usize = 32;

/// The longest password of a Wi-Fi network, in bytes: a key of 64 hexadecimal digits.
pub const MAX_WIFI_PASSWORD_LEN: usize = 64;

/// Where commissionable devices are looked for, as a request says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Over {
    /// On the IP network: devices that are on the network already.
    Network,
    /// Over Bluetooth: devices that are not on a network yet.
    Bluetooth,
    /// Both at once.
    Both,
}

impl Over {
    /// Every choice.
    pub const ALL: [Over; 3] = [Self::Network, Self::Bluetooth, Self::Both];

    /// The choice as requests spell it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Bluetooth => "bluetooth",
            Self::Both => "both",
        }
    }

    /// The choice with this [`name`](Self::name).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|over| over.name() == name)
    }
}

impl fmt::Display for Over {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The Wi-Fi network a device is given when it is found over Bluetooth and joins one. The
/// password is a secret, and the name says where somebody lives: the `Debug` output shows
/// neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiArgs {
    /// The name of the network, 1 to [`MAX_WIFI_SSID_LEN`] bytes.
    pub ssid: Secret<String>,
    /// The password, at most [`MAX_WIFI_PASSWORD_LEN`] bytes; empty for an open network.
    pub password: Secret<String>,
}

/// Checks a Wi-Fi network as far as its form goes.
///
/// # Errors
///
/// The reason, which repeats neither the name nor the password.
pub fn check_wifi(ssid: &str, password: &str) -> Result<(), Failure> {
    if ssid.is_empty() || ssid.len() > MAX_WIFI_SSID_LEN {
        return Err(invalid(format!(
            "the name of a Wi-Fi network has 1 to {MAX_WIFI_SSID_LEN} bytes"
        )));
    }
    if password.len() > MAX_WIFI_PASSWORD_LEN {
        return Err(invalid(format!(
            "the password of a Wi-Fi network has at most {MAX_WIFI_PASSWORD_LEN} bytes"
        )));
    }
    Ok(())
}

/// The `over` member: where to look; `Ok(None)` when it is absent or null.
fn over(object: &Map<String, Value>) -> Result<Option<Over>, Failure> {
    match object.get("over") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .and_then(Over::from_name)
            .map(Some)
            .ok_or_else(|| invalid("`over` must be \"network\", \"bluetooth\" or \"both\"")),
    }
}

/// The `wifi` member: an object with `ssid` and, for a network with one, `password`;
/// `Ok(None)` when it is absent or null.
fn wifi(object: &Map<String, Value>) -> Result<Option<WifiArgs>, Failure> {
    let wifi = match object.get("wifi") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(wifi)) => wifi,
        Some(_) => {
            return Err(invalid(
                "`wifi` must be an object with `ssid` and `password`",
            ));
        }
    };
    let Some(Value::String(ssid)) = wifi.get("ssid") else {
        return Err(invalid(
            "`wifi.ssid` must be a string: the name of the network",
        ));
    };
    let password = match wifi.get("password") {
        None | Some(Value::Null) => "",
        Some(Value::String(password)) => password,
        Some(_) => return Err(invalid("`wifi.password` must be a string")),
    };
    if wifi.keys().any(|key| key != "ssid" && key != "password") {
        return Err(invalid("`wifi` has the members `ssid` and `password`"));
    }
    check_wifi(ssid, password)?;
    Ok(Some(WifiArgs {
        ssid: Secret::new(ssid.clone()),
        password: Secret::new(password.to_owned()),
    }))
}

/// What an operator asks of the running controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// The controller's state and capacity.
    State,
    /// The list of nodes.
    Nodes,
    /// One node with its structure and values.
    Node(u64),
    /// Look for commissionable devices.
    Discover {
        /// How long to listen; the service's default without it, which depends on whether
        /// it searches over Bluetooth.
        window: Option<Duration>,
        /// Only devices with this 12-bit discriminator.
        discriminator: Option<u16>,
        /// Only devices of this vendor.
        vendor_id: Option<u16>,
        /// Only devices with this product id.
        product_id: Option<u16>,
        /// Where to look; the service's default without it.
        over: Option<Over>,
        /// Whether the socket says in an event line, before it listens, for how long it
        /// does.
        announce: bool,
    },
    /// Commission the device with this pairing code.
    Commission {
        /// The manual pairing code or the text of the QR code. A secret.
        code: Secret<String>,
        /// The label the node gets in the registry.
        label: Option<String>,
        /// How the node is shown to the outside, where that is not the default.
        exposure: ExposureArgs,
        /// Where the device is looked for; the service's default without it.
        over: Option<Over>,
        /// The Wi-Fi network the device is given when it is found over Bluetooth and joins
        /// one; the configured default without it. A secret.
        wifi: Option<WifiArgs>,
        /// The Thread network the device is given when it is found over Bluetooth and joins
        /// one, by the name it is known under; the default network without it.
        thread: Option<String>,
    },
    /// The state of a commissioning.
    Commissioning(u64),
    /// Cancel a commissioning: the one with this id, or without an id the one the asking
    /// connection started.
    Cancel(Option<u64>),
    /// Set or clear the label of a node.
    Label {
        /// The node.
        node: u64,
        /// The new label; `None` clears it.
        label: Option<String>,
    },
    /// Remove a node.
    Remove {
        /// The node.
        node: u64,
        /// How long to wait for the removal to end.
        wait: Duration,
    },
    /// Open a commissioning window on a node, so that another administrator can join the
    /// device. The answer carries the window's pairing codes.
    WindowOpen {
        /// The node.
        node: u64,
        /// How long the window stays open: [`MIN_WINDOW_MINUTES`] to
        /// [`MAX_WINDOW_MINUTES`].
        minutes: u64,
    },
    /// Close the commissioning window that is open on a node.
    WindowClose(u64),
    /// Let machines in that lend their Bluetooth radio. The answer carries the address
    /// they connect to, with its secret.
    RadioOpen {
        /// For how long they are let in: [`MIN_RADIO_MINUTES`] to [`MAX_RADIO_MINUTES`].
        minutes: u64,
    },
    /// Let no machine in any more that lends its Bluetooth radio, and end the connections
    /// of those that are in.
    RadioClose,
    /// The administrators a node has: the fabrics the device is on.
    Admins(u64),
    /// Remove another administrator from a node.
    AdminRemove {
        /// The node.
        node: u64,
        /// The index of the administrator's entry on the device.
        fabric_index: u8,
        /// The vendor id of the entry, as the confirmation.
        vendor_id: Option<u16>,
        /// The fabric id of the entry, as the confirmation.
        fabric_id: Option<u64>,
    },
    /// The Thread networks the controller knows.
    ThreadNetworks,
    /// One Thread network, by its name.
    ThreadNetwork(String),
    /// Take the dataset of a Thread network in.
    ThreadImport {
        /// The name the network is known under; the network name of the dataset without it.
        name: Option<String>,
        /// The dataset as hexadecimal text. A secret: it holds the network key.
        dataset: Secret<String>,
        /// Whether the network becomes the default.
        default: bool,
    },
    /// Forget a Thread network.
    ThreadForget {
        /// The name of the network.
        name: String,
        /// The confirmation, which the network the radio of this machine is on needs.
        confirm: bool,
    },
    /// Make a Thread network the default.
    ThreadDefault(String),
    /// Look for the border routers that announce themselves on the local network.
    ThreadRouters {
        /// How long to listen.
        window: Duration,
    },
    /// The state of the Thread radio of this machine.
    ThreadRadio,
    /// What is around before a network is formed: the IEEE 802.15.4 networks the radio
    /// hears and the border routers that announce themselves on the local network.
    ThreadSurvey {
        /// How long to listen for border routers.
        window: Duration,
    },
    /// Form a new Thread network with the radio of this machine.
    ThreadForm {
        /// The name the network is known under; its network name without it.
        name: Option<String>,
        /// The network name the Thread network gets; `matter-rs` without it.
        network_name: Option<String>,
        /// The channel, 11 to 26; the agent chooses without it.
        channel: Option<u8>,
        /// The confirmation. Without it nothing is formed.
        confirm: bool,
    },
    /// Let the radio of this machine join a network that is known.
    ThreadJoin {
        /// The name of the network; the default network without it.
        name: Option<String>,
    },
    /// Let the radio of this machine leave its network.
    ThreadLeave {
        /// The confirmation. Without it nothing is left.
        confirm: bool,
        /// The extended PAN id of the network that was confirmed: another one is not left.
        extended_pan_id: Option<u64>,
        /// The name the controller knows the network under that was confirmed: another one
        /// is not left.
        name: Option<String>,
    },
    /// The firmware updates: every node with what it runs and what was found for it.
    Updates,
    /// Ask the ledger and read the folder now: for this node, or for every node.
    UpdateCheck(Option<u64>),
    /// The firmware update of one node: what was found, what is in progress, how the last
    /// one ended.
    UpdateStatus(u64),
    /// Install the update that was found for a node.
    UpdateInstall {
        /// The node.
        node: u64,
        /// The version to install: the one that was found, or nothing is installed.
        version: u32,
    },
    /// Cancel the update of a node.
    UpdateCancel(u64),
    /// How a node is shown to the outside: its settings, its parts and the endpoints that
    /// are none.
    Exposure(u64),
    /// Change how a node is shown to the outside.
    Expose {
        /// The node.
        node: u64,
        /// What to change.
        change: ExposureArgs,
        /// The settings the change was made for: with them nothing is changed unless the
        /// node still has them.
        expected: Option<ExposureArgs>,
    },
    /// The groups of the controller.
    Groups,
    /// One group.
    Group(GroupRef),
    /// Create a group without members.
    GroupCreate {
        /// Its name.
        name: String,
        /// Its topic name; made from the name without it.
        topic: Option<String>,
        /// Whether the adapters may switch it; they may without it.
        set: Option<bool>,
    },
    /// Change the settings of a group.
    GroupChange {
        /// The group.
        group: GroupRef,
        /// The new name.
        name: Option<String>,
        /// The new topic name.
        topic: Option<String>,
        /// Whether the adapters may switch it.
        set: Option<bool>,
    },
    /// Delete a group; its devices drop it.
    GroupDelete {
        /// The group.
        group: GroupRef,
        /// The confirmation. Without it nothing is deleted.
        confirm: bool,
        /// How long to wait for the devices before answering where they stand.
        wait: Duration,
    },
    /// Make endpoints of a node members of a group.
    GroupAdd {
        /// The group.
        group: GroupRef,
        /// The node.
        node: u64,
        /// The endpoint; without it every endpoint of the node that serves groups.
        endpoint: Option<u16>,
        /// How long to wait for the device before answering where it stands.
        wait: Duration,
    },
    /// Take endpoints of a node out of a group.
    GroupRemove {
        /// The group.
        group: GroupRef,
        /// The node.
        node: u64,
        /// The endpoint; without it every member endpoint of the node.
        endpoint: Option<u16>,
        /// How long to wait for the devices before answering where they stand.
        wait: Duration,
    },
    /// Send a command to a group.
    GroupSend {
        /// The group.
        group: GroupRef,
        /// The command.
        command: GroupCommandArg,
    },
}

/// Why a request failed, as a stable name for scripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// The request is no request: no JSON object, no known operation, a missing or unusable
    /// argument.
    InvalidRequest,
    /// The line has another version than this build speaks.
    UnsupportedVersion,
    /// The caller may not use the control socket: it is neither the service's user nor
    /// root.
    Forbidden,
    /// The service runs in bridge mode, or the build has no controller.
    NotControllerMode,
    /// The controller did not start or has failed; the message says why.
    ControllerUnavailable,
    /// The service is stopping.
    Stopping,
    /// The registry has no such node.
    UnknownNode,
    /// There is no commissioning with this id.
    UnknownCommissioning,
    /// A commissioning runs already; there is one at a time.
    CommissioningInProgress,
    /// The controller holds as many nodes as it is configured for.
    TooManyNodes,
    /// Too many discoveries run at the same time.
    Busy,
    /// The pairing code is no Matter pairing code.
    InvalidPairingCode,
    /// The commissioning failed at a step.
    CommissioningFailed,
    /// The device's attestation has findings the policy does not accept.
    AttestationRejected,
    /// The commissioning was cancelled.
    Cancelled,
    /// The request took longer than the service waits.
    Timeout,
    /// The controller could not write its state.
    Storage,
    /// The device did not answer: it is off the network or no longer knows the controller.
    NodeUnreachable,
    /// The device answered and refused what was asked; the message carries its status.
    DeviceRefused,
    /// The device has a commissioning window open already, or is being commissioned.
    WindowAlreadyOpen,
    /// The device has no commissioning window open.
    NoWindowOpen,
    /// The device has no administrator with this fabric index.
    UnknownAdmin,
    /// The entry is the controller's own fabric, which is not removed as an administrator:
    /// removing the node does that.
    OwnFabric,
    /// A request that needs a confirmation came without it: the removal of an administrator
    /// without the vendor id and the fabric id of the entry, forming a Thread network,
    /// leaving one or forgetting the one the radio is on without `confirm`.
    ConfirmationMissing,
    /// The device's entry with this fabric index is not the administrator that was
    /// confirmed: the list changed.
    AdminChanged,
    /// The topic name is taken by another node.
    TopicTaken,
    /// The settings of the node are not the ones the change was made for.
    ExposureChanged,
    /// Bluetooth was asked for and cannot be used; `reason` and the message say why.
    BluetoothUnavailable,
    /// A machine was to lend its Bluetooth radio, and the service accepts none: the build
    /// or the configuration has no part for it.
    RadioNotEnabled,
    /// Bluetooth was looked at and no device with the discriminator of the pairing code was
    /// seen there.
    DeviceNotFound,
    /// The device needs a network to join and none of its kind was given or configured.
    NetworkCredentialsMissing,
    /// The device did not take the network it was given, or did not join it.
    NetworkRefused,
    /// Thread networks were asked for, and the service keeps none: the build or the
    /// configuration has no part for it.
    ThreadNotEnabled,
    /// No Thread network is known under this name.
    UnknownThreadNetwork,
    /// Another Thread network is known under this name.
    ThreadNameTaken,
    /// What was given is no dataset of a Thread network.
    InvalidDataset,
    /// The Thread radio was asked for, and the service drives none: the build or the
    /// configuration has no part for it.
    ThreadRadioNotEnabled,
    /// The border router agent of the radio cannot be asked or refused; `reason` and the
    /// message say why.
    ThreadRadioUnavailable,
    /// The radio is on a Thread network already: it forms and joins none until it left.
    ThreadRadioInUse,
    /// The radio is on no Thread network.
    ThreadRadioIdle,
    /// The radio is on another Thread network than the one that was confirmed.
    ThreadNetworkChanged,
    /// The build has no groups, or the groups of the controller cannot be used; the
    /// message says which.
    GroupsNotEnabled,
    /// The controller has no such group.
    UnknownGroup,
    /// The endpoint is no member of the group.
    UnknownMember,
    /// The controller keeps no more groups, or its engine no more keys.
    TooManyGroups,
    /// The group takes no more members.
    GroupFull,
    /// The endpoint serves no groups: it has no Groups cluster.
    NoGroupsCluster,
    /// The node has no network that reaches a group: a group is reached by IPv6 multicast.
    NetworkUnavailable,
    /// An update is in progress already; there is one at a time.
    UpdateInProgress,
    /// No update of this node is in progress.
    NoUpdate,
    /// The device was told to apply its update already; that cannot be taken back.
    UpdateNotCancellable,
    /// The version asked for is not the update that was found for the node, or nothing was
    /// found for it.
    UpdateNotFound,
    /// Anything else; the message says what.
    Internal,
}

impl ErrorCode {
    /// Every code.
    pub const ALL: [ErrorCode; 53] = [
        Self::InvalidRequest,
        Self::UnsupportedVersion,
        Self::Forbidden,
        Self::NotControllerMode,
        Self::ControllerUnavailable,
        Self::Stopping,
        Self::UnknownNode,
        Self::UnknownCommissioning,
        Self::CommissioningInProgress,
        Self::TooManyNodes,
        Self::Busy,
        Self::InvalidPairingCode,
        Self::CommissioningFailed,
        Self::AttestationRejected,
        Self::Cancelled,
        Self::Timeout,
        Self::Storage,
        Self::NodeUnreachable,
        Self::DeviceRefused,
        Self::WindowAlreadyOpen,
        Self::NoWindowOpen,
        Self::UnknownAdmin,
        Self::OwnFabric,
        Self::ConfirmationMissing,
        Self::AdminChanged,
        Self::TopicTaken,
        Self::ExposureChanged,
        Self::BluetoothUnavailable,
        Self::RadioNotEnabled,
        Self::DeviceNotFound,
        Self::NetworkCredentialsMissing,
        Self::NetworkRefused,
        Self::ThreadNotEnabled,
        Self::UnknownThreadNetwork,
        Self::ThreadNameTaken,
        Self::InvalidDataset,
        Self::ThreadRadioNotEnabled,
        Self::ThreadRadioUnavailable,
        Self::ThreadRadioInUse,
        Self::ThreadRadioIdle,
        Self::ThreadNetworkChanged,
        Self::GroupsNotEnabled,
        Self::UnknownGroup,
        Self::UnknownMember,
        Self::TooManyGroups,
        Self::GroupFull,
        Self::NoGroupsCluster,
        Self::NetworkUnavailable,
        Self::UpdateInProgress,
        Self::NoUpdate,
        Self::UpdateNotCancellable,
        Self::UpdateNotFound,
        Self::Internal,
    ];

    /// The code as answers spell it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::UnsupportedVersion => "unsupported_version",
            Self::Forbidden => "forbidden",
            Self::NotControllerMode => "not_controller_mode",
            Self::ControllerUnavailable => "controller_unavailable",
            Self::Stopping => "stopping",
            Self::UnknownNode => "unknown_node",
            Self::UnknownCommissioning => "unknown_commissioning",
            Self::CommissioningInProgress => "commissioning_in_progress",
            Self::TooManyNodes => "too_many_nodes",
            Self::Busy => "busy",
            Self::InvalidPairingCode => "invalid_pairing_code",
            Self::CommissioningFailed => "commissioning_failed",
            Self::AttestationRejected => "attestation_rejected",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::Storage => "storage",
            Self::NodeUnreachable => "node_unreachable",
            Self::DeviceRefused => "device_refused",
            Self::WindowAlreadyOpen => "window_already_open",
            Self::NoWindowOpen => "no_window_open",
            Self::UnknownAdmin => "unknown_admin",
            Self::OwnFabric => "own_fabric",
            Self::ConfirmationMissing => "confirmation_missing",
            Self::AdminChanged => "admin_changed",
            Self::TopicTaken => "topic_taken",
            Self::ExposureChanged => "exposure_changed",
            Self::BluetoothUnavailable => "bluetooth_unavailable",
            Self::RadioNotEnabled => "radio_not_enabled",
            Self::DeviceNotFound => "device_not_found",
            Self::NetworkCredentialsMissing => "network_credentials_missing",
            Self::NetworkRefused => "network_refused",
            Self::ThreadNotEnabled => "thread_not_enabled",
            Self::UnknownThreadNetwork => "unknown_thread_network",
            Self::ThreadNameTaken => "thread_name_taken",
            Self::InvalidDataset => "invalid_dataset",
            Self::ThreadRadioNotEnabled => "thread_radio_not_enabled",
            Self::ThreadRadioUnavailable => "thread_radio_unavailable",
            Self::ThreadRadioInUse => "thread_radio_in_use",
            Self::ThreadRadioIdle => "thread_radio_idle",
            Self::ThreadNetworkChanged => "thread_network_changed",
            Self::GroupsNotEnabled => "groups_not_enabled",
            Self::UnknownGroup => "unknown_group",
            Self::UnknownMember => "unknown_member",
            Self::TooManyGroups => "too_many_groups",
            Self::GroupFull => "group_full",
            Self::NoGroupsCluster => "no_groups_cluster",
            Self::NetworkUnavailable => "network_unavailable",
            Self::UpdateInProgress => "update_in_progress",
            Self::NoUpdate => "no_update",
            Self::UpdateNotCancellable => "update_not_cancellable",
            Self::UpdateNotFound => "update_not_found",
            Self::Internal => "internal",
        }
    }

    /// The code with this [`name`](Self::name); `None` for a name this build does not know.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|code| code.name() == name)
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A request that failed: the code, a sentence for people, and for some codes further
/// members of the error object (the step a commissioning failed at, the findings of a
/// rejected attestation). Nothing in it may hold a secret or an attribute value.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    /// The stable name of the failure.
    pub code: ErrorCode,
    /// What went wrong, for people.
    pub message: String,
    /// Further members of the error object.
    pub details: Map<String, Value>,
}

impl Failure {
    /// A failure without further members.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: Map::new(),
        }
    }

    /// Adds a member to the error object. `code` and `message` are the failure's own and
    /// cannot be replaced.
    #[must_use]
    pub fn with(mut self, key: &str, value: Value) -> Self {
        if key != "code" && key != "message" {
            self.details.insert(key.to_owned(), value);
        }
        self
    }

    /// The error object: `code`, `message` and the further members.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert(String::from("code"), json!(self.code.name()));
        object.insert(String::from("message"), json!(self.message));
        for (key, value) in &self.details {
            object.insert(key.clone(), value.clone());
        }
        Value::Object(object)
    }

    /// Reads an error object back. An object with a code this build does not know is an
    /// [`ErrorCode::Internal`] failure that keeps the message.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let code = object.get("code")?.as_str()?;
        let message = object.get("message")?.as_str()?;
        let details = object
            .iter()
            .filter(|(key, _)| *key != "code" && *key != "message")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        Some(Self {
            code: ErrorCode::from_name(code).unwrap_or(ErrorCode::Internal),
            message: message.to_owned(),
            details,
        })
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

fn invalid(message: impl Into<String>) -> Failure {
    Failure::new(ErrorCode::InvalidRequest, message)
}

/// An unsigned member; `Ok(None)` when it is absent or null.
fn optional_number(
    object: &Map<String, Value>,
    key: &str,
    max: u64,
) -> Result<Option<u64>, Failure> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|number| *number <= max)
            .map(Some)
            .ok_or_else(|| invalid(format!("`{key}` must be a whole number from 0 to {max}"))),
    }
}

/// An unsigned member that must be there.
fn number(object: &Map<String, Value>, key: &str, max: u64) -> Result<u64, Failure> {
    optional_number(object, key, max)?.ok_or_else(|| invalid(format!("`{key}` is missing")))
}

/// A node id: operational node ids are not zero.
fn node(object: &Map<String, Value>) -> Result<u64, Failure> {
    match number(object, "node", u64::MAX)? {
        0 => Err(invalid("`node` must not be 0")),
        node => Ok(node),
    }
}

/// A 16-bit member.
fn optional_u16(object: &Map<String, Value>, key: &str, max: u64) -> Result<Option<u16>, Failure> {
    Ok(optional_number(object, key, max.min(u64::from(u16::MAX)))?
        .and_then(|number| u16::try_from(number).ok()))
}

/// A number of seconds from `min` to `max`, or `default` when the member is absent.
fn seconds(
    object: &Map<String, Value>,
    key: &str,
    default: Duration,
    min: u64,
    max: Duration,
) -> Result<Duration, Failure> {
    Ok(optional_seconds(object, key, min, max)?.unwrap_or(default))
}

/// A number of seconds in `min..=max`; `None` when the member is absent or null.
fn optional_seconds(
    object: &Map<String, Value>,
    key: &str,
    min: u64,
    max: Duration,
) -> Result<Option<Duration>, Failure> {
    match optional_number(object, key, max.as_secs())? {
        Some(seconds) if seconds < min => Err(invalid(format!(
            "`{key}` must be a whole number from {min} to {}",
            max.as_secs()
        ))),
        seconds => Ok(seconds.map(Duration::from_secs)),
    }
}

/// Checks a label: 1 to [`MAX_LABEL_CHARS`] characters, none of them a control character.
///
/// # Errors
///
/// The reason the text is no label.
pub fn check_label(label: &str) -> Result<(), Failure> {
    let chars = label.chars().count();
    if chars == 0 || chars > MAX_LABEL_CHARS {
        return Err(invalid(format!(
            "a label has 1 to {MAX_LABEL_CHARS} characters"
        )));
    }
    if label.chars().any(char::is_control) {
        return Err(invalid("a label has no control characters"));
    }
    Ok(())
}

/// A label member: a string that is a label, or absent or null for none.
fn label(object: &Map<String, Value>) -> Result<Option<String>, Failure> {
    match object.get("label") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(label)) => check_label(label).map(|()| Some(label.clone())),
        Some(_) => Err(invalid("`label` must be a string or null")),
    }
}

/// Checks a pairing code as far as its form goes without reading it: not empty, not longer
/// than [`MAX_CODE_LEN`], printable ASCII. Whether it is a Matter pairing code is the
/// engine's to say.
///
/// # Errors
///
/// The reason, which never repeats the code.
pub fn check_code(code: &str) -> Result<(), Failure> {
    if code.is_empty() {
        return Err(Failure::new(
            ErrorCode::InvalidPairingCode,
            "the pairing code is empty",
        ));
    }
    if code.len() > MAX_CODE_LEN || !code.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(Failure::new(
            ErrorCode::InvalidPairingCode,
            "the pairing code is no Matter pairing code: it is the 11 or 21 digits of the \
             manual code or the text of the QR code",
        ));
    }
    Ok(())
}

/// The text of a fabric id as answers carry it: its 16 hexadecimal digits. A fabric id is a
/// 64-bit number, which JSON numbers do not carry safely everywhere.
#[must_use]
pub fn fabric_id_text(fabric_id: u64) -> String {
    format!("{fabric_id:016X}")
}

/// Reads a fabric id from its text: 1 to 16 hexadecimal digits, with or without `0x`.
#[must_use]
pub fn parse_fabric_id(text: &str) -> Option<u64> {
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    if digits.is_empty() || digits.len() > 16 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(digits, 16).ok()
}

/// The fabric id member of a removal: its text, or absent or null for none.
fn optional_fabric_id(object: &Map<String, Value>) -> Result<Option<u64>, Failure> {
    match object.get("fabric_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => parse_fabric_id(text).map(Some).ok_or_else(|| {
            invalid("`fabric_id` must be the 1 to 16 hexadecimal digits of a fabric id")
        }),
        Some(_) => Err(invalid(
            "`fabric_id` must be a string: the hexadecimal digits of the fabric id",
        )),
    }
}

/// Checks the name of a Thread network as far as its form goes: 1 to
/// [`MAX_THREAD_NAME_LEN`] bytes, no control character, no white space at its ends.
///
/// # Errors
///
/// The reason the text is no name.
pub fn check_thread_name(name: &str) -> Result<(), Failure> {
    if name.is_empty()
        || name.len() > MAX_THREAD_NAME_LEN
        || name.chars().any(char::is_control)
        || name.trim() != name
    {
        return Err(invalid(format!(
            "the name of a Thread network has 1 to {MAX_THREAD_NAME_LEN} bytes, no control \
             characters and no space at its ends"
        )));
    }
    Ok(())
}

/// Checks the name a Thread network is to be known under from now on: a [name](check_thread_name)
/// that is not `.` or `..`. In the path of a URL these two name a directory, also when they
/// are written with percent signs, so a network with such a name could not be shown or
/// forgotten through the management API. A network that has one of them already keeps it.
///
/// # Errors
///
/// The reason the text is no name for a new network.
pub fn check_new_thread_name(name: &str) -> Result<(), Failure> {
    check_thread_name(name)?;
    if matches!(name, "." | "..") {
        return Err(invalid(format!(
            "a Thread network cannot be called {name:?}: a browser takes the name for a \
             directory of the address. Give it another name"
        )));
    }
    Ok(())
}

/// Checks the text of a Thread dataset as far as its form goes without reading it: not
/// empty and not longer than [`MAX_THREAD_DATASET_TEXT_LEN`]. Whether it is a dataset is
/// the service's to say.
///
/// # Errors
///
/// The reason, which never repeats the text.
pub fn check_thread_dataset(text: &str) -> Result<(), Failure> {
    if text.trim().is_empty() {
        return Err(Failure::new(
            ErrorCode::InvalidDataset,
            "the dataset is empty",
        ));
    }
    if text.len() > MAX_THREAD_DATASET_TEXT_LEN {
        return Err(Failure::new(
            ErrorCode::InvalidDataset,
            "the dataset is longer than a Thread dataset can be: it is at most 254 octets, \
             written as hexadecimal digits",
        ));
    }
    Ok(())
}

/// Checks the network name of a Thread network: 1 to 16 bytes, no control characters.
///
/// # Errors
///
/// [`ErrorCode::InvalidRequest`] for any other text.
pub fn check_thread_network_name(name: &str) -> Result<(), Failure> {
    if name.is_empty()
        || name.len() > MAX_THREAD_NETWORK_NAME_LEN
        || name.chars().any(char::is_control)
    {
        return Err(invalid(format!(
            "the network name of a Thread network has 1 to {MAX_THREAD_NETWORK_NAME_LEN} bytes \
             and no control characters"
        )));
    }
    Ok(())
}

/// The `name` member of a request about a Thread network; `None` when it may be left out
/// and is.
fn thread_name(
    object: &Map<String, Value>,
    key: &str,
    required: bool,
) -> Result<Option<String>, Failure> {
    match object.get(key) {
        None | Some(Value::Null) if !required => Ok(None),
        None | Some(Value::Null) => Err(invalid(format!(
            "`{key}` is missing: the name of the Thread network"
        ))),
        Some(Value::String(name)) => check_thread_name(name).map(|()| Some(name.clone())),
        Some(_) => Err(invalid(format!(
            "`{key}` must be a string: the name of the Thread network"
        ))),
    }
}

/// The `name` member of a request that names a Thread network anew; `None` when it is left
/// out.
fn new_thread_name(object: &Map<String, Value>) -> Result<Option<String>, Failure> {
    let name = thread_name(object, "name", false)?;
    name.as_deref().map_or(Ok(()), check_new_thread_name)?;
    Ok(name)
}

/// The `extended_pan_id` member of a request; `None` when it is left out.
fn optional_extended_pan_id(object: &Map<String, Value>) -> Result<Option<u64>, Failure> {
    let refusal = || {
        invalid(
            "`extended_pan_id` must be a string: the 16 hexadecimal digits of the extended \
             PAN id",
        )
    };
    match object.get("extended_pan_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text))
            if text.len() == 16 && text.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            u64::from_str_radix(text, 16)
                .map(Some)
                .map_err(|_| refusal())
        }
        Some(_) => Err(refusal()),
    }
}

/// The `name` member that a request must have.
fn required_thread_name(object: &Map<String, Value>) -> Result<String, Failure> {
    thread_name(object, "name", true).map(Option::unwrap_or_default)
}

/// Checks the name of a group: 1 to [`MAX_GROUP_NAME_CHARS`] characters, none of them a
/// control character.
///
/// # Errors
///
/// The reason the text is no name.
pub fn check_group_name(name: &str) -> Result<(), Failure> {
    let chars = name.chars().count();
    if chars == 0 || chars > MAX_GROUP_NAME_CHARS {
        return Err(invalid(format!(
            "the name of a group has 1 to {MAX_GROUP_NAME_CHARS} characters"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(invalid("the name of a group has no control characters"));
    }
    Ok(())
}

/// The group a request names: its id as a number or its topic name as a string.
fn group_ref(object: &Map<String, Value>) -> Result<GroupRef, Failure> {
    match object.get("group") {
        None | Some(Value::Null) => Err(invalid("`group` is missing")),
        Some(Value::String(topic)) => check_topic(topic).map(|()| GroupRef::Topic(topic.clone())),
        Some(value) => value
            .as_u64()
            .and_then(|id| u16::try_from(id).ok())
            .filter(|id| *id != 0)
            .map(GroupRef::Id)
            .ok_or_else(|| {
                invalid("`group` must be the id of a group (1 to 65535) or its topic name")
            }),
    }
}

/// An optional name of a group.
fn group_name(object: &Map<String, Value>) -> Result<Option<String>, Failure> {
    match object.get("name") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(name)) => check_group_name(name).map(|()| Some(name.clone())),
        Some(_) => Err(invalid("`name` must be a string")),
    }
}

/// An optional topic name.
fn optional_topic(object: &Map<String, Value>) -> Result<Option<String>, Failure> {
    match object.get("topic") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(topic)) => check_topic(topic).map(|()| Some(topic.clone())),
        Some(_) => Err(invalid("`topic` must be a string")),
    }
}

fn group_wait(object: &Map<String, Value>) -> Result<Duration, Failure> {
    seconds(object, "wait_s", DEFAULT_GROUP_WAIT, 0, MAX_GROUP_WAIT)
}

/// The command of a `group_send` request.
fn group_command(object: &Map<String, Value>) -> Result<GroupCommandArg, Failure> {
    let command = match object.get("command") {
        Some(Value::String(command)) => command.as_str(),
        Some(_) => return Err(invalid("`command` must be a string")),
        None => return Err(invalid("`command` is missing")),
    };
    let level = optional_number(object, "level", 254)?;
    match (command, level) {
        ("on", None) => Ok(GroupCommandArg::On),
        ("off", None) => Ok(GroupCommandArg::Off),
        ("toggle", None) => Ok(GroupCommandArg::Toggle),
        ("level", Some(level @ 1..=254)) => u8::try_from(level)
            .map(GroupCommandArg::Level)
            .map_err(|_| invalid("`level` must be a whole number from 1 to 254")),
        ("level", _) => Err(invalid("`level` must be a whole number from 1 to 254")),
        ("on" | "off" | "toggle", Some(_)) => {
            Err(invalid("`level` goes with the command `level` only"))
        }
        _ => Err(invalid(
            "`command` must be `on`, `off`, `toggle` or `level`",
        )),
    }
}

/// Builds a request from an operation and the object that carries its arguments. The
/// management API uses it for a request body, the socket for a line.
///
/// # Errors
///
/// [`ErrorCode::InvalidRequest`] for an unknown operation or an unusable argument,
/// [`ErrorCode::InvalidPairingCode`] for a code that has not the form of one. No message
/// repeats the pairing code.
pub fn request_from(op: &str, arguments: &Map<String, Value>) -> Result<Request, Failure> {
    match op {
        "state" => Ok(Request::State),
        "nodes" => Ok(Request::Nodes),
        "node" => node(arguments).map(Request::Node),
        "discover" => Ok(Request::Discover {
            window: optional_seconds(arguments, "window_s", 1, MAX_DISCOVER_WINDOW)?,
            discriminator: optional_u16(arguments, "discriminator", MAX_DISCRIMINATOR)?,
            vendor_id: optional_u16(arguments, "vendor_id", u64::from(u16::MAX))?,
            product_id: optional_u16(arguments, "product_id", u64::from(u16::MAX))?,
            over: over(arguments)?,
            announce: optional_bool(arguments, "announce")?.unwrap_or(false),
        }),
        "commission" => {
            let code = match arguments.get("code") {
                Some(Value::String(code)) => code.trim(),
                Some(_) => return Err(invalid("`code` must be a string")),
                None => return Err(invalid("`code` is missing")),
            };
            check_code(code)?;
            let exposure = match arguments.get("exposure") {
                None | Some(Value::Null) => ExposureArgs::default(),
                Some(Value::Object(exposure)) => exposure_args(exposure)?,
                Some(_) => return Err(invalid("`exposure` must be an object")),
            };
            Ok(Request::Commission {
                code: Secret::new(code.to_owned()),
                label: label(arguments)?,
                exposure,
                over: over(arguments)?,
                wifi: wifi(arguments)?,
                thread: thread_name(arguments, "thread", false)?,
            })
        }
        "commissioning" => number(arguments, "id", u64::MAX).map(Request::Commissioning),
        "cancel" => optional_number(arguments, "id", u64::MAX).map(Request::Cancel),
        "label" => Ok(Request::Label {
            node: node(arguments)?,
            label: label(arguments)?,
        }),
        "remove" => Ok(Request::Remove {
            node: node(arguments)?,
            // No wait at all is a request that only starts the removal.
            wait: seconds(arguments, "wait_s", DEFAULT_REMOVE_WAIT, 0, MAX_REMOVE_WAIT)?,
        }),
        "window_open" => Ok(Request::WindowOpen {
            node: node(arguments)?,
            minutes: match arguments.get("minutes") {
                None | Some(Value::Null) => MAX_WINDOW_MINUTES,
                Some(value) => value
                    .as_u64()
                    .filter(|minutes| (MIN_WINDOW_MINUTES..=MAX_WINDOW_MINUTES).contains(minutes))
                    .ok_or_else(|| {
                        invalid(format!(
                            "`minutes` must be a whole number from {MIN_WINDOW_MINUTES} to \
                             {MAX_WINDOW_MINUTES}"
                        ))
                    })?,
            },
        }),
        "window_close" => node(arguments).map(Request::WindowClose),
        "radio_open" => Ok(Request::RadioOpen {
            minutes: match arguments.get("minutes") {
                None | Some(Value::Null) => DEFAULT_RADIO_MINUTES,
                Some(value) => value
                    .as_u64()
                    .filter(|minutes| (MIN_RADIO_MINUTES..=MAX_RADIO_MINUTES).contains(minutes))
                    .ok_or_else(|| {
                        invalid(format!(
                            "`minutes` must be a whole number from {MIN_RADIO_MINUTES} to \
                             {MAX_RADIO_MINUTES}"
                        ))
                    })?,
            },
        }),
        "radio_close" => Ok(Request::RadioClose),
        "admins" => node(arguments).map(Request::Admins),
        "updates" => Ok(Request::Updates),
        "update_check" => match optional_number(arguments, "node", u64::MAX)? {
            Some(0) => Err(invalid("`node` must not be 0")),
            node => Ok(Request::UpdateCheck(node)),
        },
        "update_status" => node(arguments).map(Request::UpdateStatus),
        "update_install" => Ok(Request::UpdateInstall {
            node: node(arguments)?,
            version: u32::try_from(number(arguments, "version", u64::from(u32::MAX))?)
                .map_err(|_| invalid("`version` must be a whole number up to 4294967295"))?,
        }),
        "update_cancel" => node(arguments).map(Request::UpdateCancel),
        "admin_remove" => {
            let node = node(arguments)?;
            let fabric_index = match number(arguments, "fabric_index", MAX_FABRIC_INDEX)? {
                0 => return Err(invalid("`fabric_index` must not be 0")),
                index => u8::try_from(index)
                    .map_err(|_| invalid("`fabric_index` must be a whole number up to 254"))?,
            };
            Ok(Request::AdminRemove {
                node,
                fabric_index,
                vendor_id: optional_u16(arguments, "vendor_id", u64::from(u16::MAX))?,
                fabric_id: optional_fabric_id(arguments)?,
            })
        }
        "thread_networks" => Ok(Request::ThreadNetworks),
        "thread_network" => required_thread_name(arguments).map(Request::ThreadNetwork),
        "thread_import" => {
            let dataset = match arguments.get("dataset") {
                Some(Value::String(dataset)) => dataset.trim(),
                Some(_) => {
                    return Err(invalid(
                        "`dataset` must be a string: the dataset as hexadecimal digits",
                    ));
                }
                None => return Err(invalid("`dataset` is missing")),
            };
            check_thread_dataset(dataset)?;
            Ok(Request::ThreadImport {
                name: new_thread_name(arguments)?,
                dataset: Secret::new(dataset.to_owned()),
                default: match arguments.get("default") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(default)) => *default,
                    Some(_) => return Err(invalid("`default` must be true or false")),
                },
            })
        }
        "thread_forget" => Ok(Request::ThreadForget {
            name: required_thread_name(arguments)?,
            confirm: optional_bool(arguments, "confirm")?.unwrap_or(false),
        }),
        "thread_default" => required_thread_name(arguments).map(Request::ThreadDefault),
        "thread_routers" => Ok(Request::ThreadRouters {
            window: seconds(
                arguments,
                "window_s",
                DEFAULT_ROUTERS_WINDOW,
                1,
                MAX_ROUTERS_WINDOW,
            )?,
        }),
        "thread_radio" => Ok(Request::ThreadRadio),
        "thread_survey" => Ok(Request::ThreadSurvey {
            window: seconds(
                arguments,
                "window_s",
                DEFAULT_ROUTERS_WINDOW,
                1,
                MAX_ROUTERS_WINDOW,
            )?,
        }),
        "thread_form" => {
            let network_name = match arguments.get("network_name") {
                None | Some(Value::Null) => None,
                Some(Value::String(name)) => {
                    check_thread_network_name(name)?;
                    Some(name.clone())
                }
                Some(_) => return Err(invalid("`network_name` must be a string")),
            };
            let channel = match optional_number(arguments, "channel", 26)? {
                Some(channel @ 11..=26) => u8::try_from(channel).ok(),
                Some(_) => {
                    return Err(invalid(
                        "`channel` must be a channel of the 2.4 GHz band, 11 to 26",
                    ));
                }
                None => None,
            };
            let name = new_thread_name(arguments)?;
            // Without a name the network is known under its network name.
            if name.is_none()
                && let Some(network_name) = &network_name
            {
                check_new_thread_name(network_name)?;
            }
            Ok(Request::ThreadForm {
                name,
                network_name,
                channel,
                confirm: optional_bool(arguments, "confirm")?.unwrap_or(false),
            })
        }
        "thread_join" => Ok(Request::ThreadJoin {
            name: thread_name(arguments, "name", false)?,
        }),
        "thread_leave" => Ok(Request::ThreadLeave {
            confirm: optional_bool(arguments, "confirm")?.unwrap_or(false),
            extended_pan_id: optional_extended_pan_id(arguments)?,
            name: thread_name(arguments, "name", false)?,
        }),
        "exposure" => node(arguments).map(Request::Exposure),
        "expose" => Ok(Request::Expose {
            node: node(arguments)?,
            change: exposure_args(arguments)?,
            expected: match arguments.get("expected") {
                None | Some(Value::Null) => None,
                Some(Value::Object(expected)) => Some(exposure_args(expected)?),
                Some(_) => return Err(invalid("`expected` must be an object")),
            },
        }),
        "groups" => Ok(Request::Groups),
        "group" => group_ref(arguments).map(Request::Group),
        "group_create" => Ok(Request::GroupCreate {
            name: group_name(arguments)?.ok_or_else(|| invalid("`name` is missing"))?,
            topic: optional_topic(arguments)?,
            set: optional_bool(arguments, "set")?,
        }),
        "group_change" => Ok(Request::GroupChange {
            group: group_ref(arguments)?,
            name: group_name(arguments)?,
            topic: optional_topic(arguments)?,
            set: optional_bool(arguments, "set")?,
        }),
        "group_delete" => Ok(Request::GroupDelete {
            group: group_ref(arguments)?,
            confirm: optional_bool(arguments, "confirm")?.unwrap_or(false),
            wait: group_wait(arguments)?,
        }),
        "group_add" => Ok(Request::GroupAdd {
            group: group_ref(arguments)?,
            node: node(arguments)?,
            endpoint: optional_u16(arguments, "endpoint", u64::from(u16::MAX))?,
            wait: group_wait(arguments)?,
        }),
        "group_remove" => Ok(Request::GroupRemove {
            group: group_ref(arguments)?,
            node: node(arguments)?,
            endpoint: optional_u16(arguments, "endpoint", u64::from(u16::MAX))?,
            wait: group_wait(arguments)?,
        }),
        "group_send" => Ok(Request::GroupSend {
            group: group_ref(arguments)?,
            command: group_command(arguments)?,
        }),
        other => {
            // The name of an operation is short; what a client sent instead is not echoed
            // in full.
            let shown: String = other.chars().take(32).collect();
            Err(invalid(format!("unknown operation `{shown}`")))
        }
    }
}

/// Reads one line of a client: a JSON object with the version and an operation.
///
/// # Errors
///
/// [`ErrorCode::InvalidRequest`] for a line that is too long, no UTF-8, no JSON object or no
/// request, [`ErrorCode::UnsupportedVersion`] for another version, and what
/// [`request_from`] refuses. The messages never repeat what the line held beyond the name
/// of its operation.
pub fn parse_request(line: &[u8]) -> Result<Request, Failure> {
    if line.len() > MAX_REQUEST_LINE {
        return Err(invalid(format!(
            "the request is longer than {MAX_REQUEST_LINE} bytes"
        )));
    }
    let value: Value =
        serde_json::from_slice(line).map_err(|_| invalid("the request is no JSON object"))?;
    let Value::Object(object) = value else {
        return Err(invalid("the request is no JSON object"));
    };
    check_version(&object)?;
    let Some(Value::String(op)) = object.get("op") else {
        return Err(invalid("`op` is missing"));
    };
    request_from(op, &object)
}

/// Refuses an object whose `v` is not [`VERSION`].
fn check_version(object: &Map<String, Value>) -> Result<(), Failure> {
    match object.get("v").and_then(Value::as_u64) {
        Some(VERSION) => Ok(()),
        Some(other) => Err(Failure::new(
            ErrorCode::UnsupportedVersion,
            format!(
                "the line has version {other} and this build speaks version {VERSION}: the \
                 command and the running service are not the same build"
            ),
        )),
        None => Err(Failure::new(
            ErrorCode::UnsupportedVersion,
            format!(
                "the line has no version and this build speaks version {VERSION}: the command \
                 and the running service are not the same build"
            ),
        )),
    }
}

/// The line for a request, without its line feed. This is the one place the pairing code of
/// a `commission` request, the Wi-Fi network it names and the dataset of a `thread_import`
/// request are written out: into the line that goes to the socket.
#[must_use]
pub fn request_line(request: &Request) -> String {
    let mut object = Map::new();
    object.insert(String::from("v"), json!(VERSION));
    let mut put = |key: &str, value: Value| {
        object.insert(key.to_owned(), value);
    };
    match request {
        Request::State => put("op", json!("state")),
        Request::Nodes => put("op", json!("nodes")),
        Request::Node(node) => {
            put("op", json!("node"));
            put("node", json!(node));
        }
        Request::Discover {
            window,
            discriminator,
            vendor_id,
            product_id,
            over,
            announce,
        } => {
            put("op", json!("discover"));
            put("window_s", json!(window.map(|window| window.as_secs())));
            put("discriminator", json!(discriminator));
            put("vendor_id", json!(vendor_id));
            put("product_id", json!(product_id));
            put("over", json!(over.map(Over::name)));
            if *announce {
                put("announce", json!(true));
            }
        }
        Request::Commission {
            code,
            label,
            exposure,
            over,
            wifi,
            thread,
        } => {
            put("op", json!("commission"));
            put("code", json!(code.expose()));
            put("label", json!(label));
            if !exposure.is_empty() {
                put("exposure", Value::Object(exposure.to_json()));
            }
            put("over", json!(over.map(Over::name)));
            if let Some(wifi) = wifi {
                put(
                    "wifi",
                    json!({ "ssid": wifi.ssid.expose(), "password": wifi.password.expose() }),
                );
            }
            if let Some(thread) = thread {
                put("thread", json!(thread));
            }
        }
        Request::ThreadNetworks => put("op", json!("thread_networks")),
        Request::ThreadNetwork(name) => {
            put("op", json!("thread_network"));
            put("name", json!(name));
        }
        Request::ThreadImport {
            name,
            dataset,
            default,
        } => {
            put("op", json!("thread_import"));
            put("name", json!(name));
            put("dataset", json!(dataset.expose()));
            put("default", json!(default));
        }
        Request::ThreadForget { name, confirm } => {
            put("op", json!("thread_forget"));
            put("name", json!(name));
            put("confirm", json!(confirm));
        }
        Request::ThreadDefault(name) => {
            put("op", json!("thread_default"));
            put("name", json!(name));
        }
        Request::ThreadRouters { window } => {
            put("op", json!("thread_routers"));
            put("window_s", json!(window.as_secs()));
        }
        Request::ThreadRadio => put("op", json!("thread_radio")),
        Request::ThreadSurvey { window } => {
            put("op", json!("thread_survey"));
            put("window_s", json!(window.as_secs()));
        }
        Request::ThreadForm {
            name,
            network_name,
            channel,
            confirm,
        } => {
            put("op", json!("thread_form"));
            put("name", json!(name));
            put("network_name", json!(network_name));
            put("channel", json!(channel));
            put("confirm", json!(confirm));
        }
        Request::ThreadJoin { name } => {
            put("op", json!("thread_join"));
            put("name", json!(name));
        }
        Request::ThreadLeave {
            confirm,
            extended_pan_id,
            name,
        } => {
            put("op", json!("thread_leave"));
            put("confirm", json!(confirm));
            put(
                "extended_pan_id",
                json!(extended_pan_id.map(|id| format!("{id:016x}"))),
            );
            put("name", json!(name));
        }
        Request::Commissioning(id) => {
            put("op", json!("commissioning"));
            put("id", json!(id));
        }
        Request::Cancel(id) => {
            put("op", json!("cancel"));
            put("id", json!(id));
        }
        Request::Label { node, label } => {
            put("op", json!("label"));
            put("node", json!(node));
            put("label", json!(label));
        }
        Request::Remove { node, wait } => {
            put("op", json!("remove"));
            put("node", json!(node));
            put("wait_s", json!(wait.as_secs()));
        }
        Request::WindowOpen { node, minutes } => {
            put("op", json!("window_open"));
            put("node", json!(node));
            put("minutes", json!(minutes));
        }
        Request::WindowClose(node) => {
            put("op", json!("window_close"));
            put("node", json!(node));
        }
        Request::RadioOpen { minutes } => {
            put("op", json!("radio_open"));
            put("minutes", json!(minutes));
        }
        Request::RadioClose => put("op", json!("radio_close")),
        Request::Admins(node) => {
            put("op", json!("admins"));
            put("node", json!(node));
        }
        Request::Updates => put("op", json!("updates")),
        Request::UpdateCheck(node) => {
            put("op", json!("update_check"));
            put("node", json!(node));
        }
        Request::UpdateStatus(node) => {
            put("op", json!("update_status"));
            put("node", json!(node));
        }
        Request::UpdateInstall { node, version } => {
            put("op", json!("update_install"));
            put("node", json!(node));
            put("version", json!(version));
        }
        Request::UpdateCancel(node) => {
            put("op", json!("update_cancel"));
            put("node", json!(node));
        }
        Request::AdminRemove {
            node,
            fabric_index,
            vendor_id,
            fabric_id,
        } => {
            put("op", json!("admin_remove"));
            put("node", json!(node));
            put("fabric_index", json!(fabric_index));
            put("vendor_id", json!(vendor_id));
            put("fabric_id", json!(fabric_id.map(fabric_id_text)));
        }
        Request::Exposure(node) => {
            put("op", json!("exposure"));
            put("node", json!(node));
        }
        Request::Groups => put("op", json!("groups")),
        Request::Group(group) => {
            put("op", json!("group"));
            put("group", group.to_json());
        }
        Request::GroupCreate { name, topic, set } => {
            put("op", json!("group_create"));
            put("name", json!(name));
            put("topic", json!(topic));
            put("set", json!(set));
        }
        Request::GroupChange {
            group,
            name,
            topic,
            set,
        } => {
            put("op", json!("group_change"));
            put("group", group.to_json());
            put("name", json!(name));
            put("topic", json!(topic));
            put("set", json!(set));
        }
        Request::GroupDelete {
            group,
            confirm,
            wait,
        } => {
            put("op", json!("group_delete"));
            put("group", group.to_json());
            put("confirm", json!(confirm));
            put("wait_s", json!(wait.as_secs()));
        }
        Request::GroupAdd {
            group,
            node,
            endpoint,
            wait,
        } => {
            put("op", json!("group_add"));
            put("group", group.to_json());
            put("node", json!(node));
            put("endpoint", json!(endpoint));
            put("wait_s", json!(wait.as_secs()));
        }
        Request::GroupRemove {
            group,
            node,
            endpoint,
            wait,
        } => {
            put("op", json!("group_remove"));
            put("group", group.to_json());
            put("node", json!(node));
            put("endpoint", json!(endpoint));
            put("wait_s", json!(wait.as_secs()));
        }
        Request::GroupSend { group, command } => {
            put("op", json!("group_send"));
            put("group", group.to_json());
            put("command", json!(command.name()));
            if let GroupCommandArg::Level(level) = command {
                put("level", json!(level));
            }
        }
        Request::Expose {
            node,
            change,
            expected,
        } => {
            put("op", json!("expose"));
            put("node", json!(node));
            for (key, value) in change.to_json() {
                put(&key, value);
            }
            if let Some(expected) = expected {
                put("expected", Value::Object(expected.to_json()));
            }
        }
    }
    Value::Object(object).to_string()
}

/// One line of the service to a client.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// The request succeeded; its result.
    Ok(Value),
    /// The request failed.
    Error(Failure),
    /// A commissioning in progress changed; its state. The answer follows.
    Event(Value),
}

/// The line for a reply, without its line feed.
#[must_use]
pub fn reply_line(reply: &Reply) -> String {
    match reply {
        Reply::Ok(value) => json!({ "v": VERSION, "ok": value }),
        Reply::Error(failure) => json!({ "v": VERSION, "error": failure.to_json() }),
        Reply::Event(value) => json!({ "v": VERSION, "event": value }),
    }
    .to_string()
}

/// Reads one line of the service.
///
/// # Errors
///
/// [`ErrorCode::UnsupportedVersion`] for another version, [`ErrorCode::Internal`] for a line
/// that is none of the three kinds.
pub fn parse_reply(line: &[u8]) -> Result<Reply, Failure> {
    let unreadable = || {
        Failure::new(
            ErrorCode::Internal,
            "the service sent a line that is no answer",
        )
    };
    if line.len() > MAX_LINE {
        return Err(unreadable());
    }
    let value: Value = serde_json::from_slice(line).map_err(|_| unreadable())?;
    let Value::Object(mut object) = value else {
        return Err(unreadable());
    };
    check_version(&object)?;
    if let Some(value) = object.remove("ok") {
        return Ok(Reply::Ok(value));
    }
    if let Some(value) = object.remove("event") {
        return Ok(Reply::Event(value));
    }
    object
        .get("error")
        .and_then(Failure::from_json)
        .map(Reply::Error)
        .ok_or_else(unreadable)
}

/// Feeds arbitrary bytes to the two readers of the socket's lines; for the fuzz target.
/// Neither may panic, a request that was read is read back the same from its own line, and
/// a reply as the same kind of reply.
///
/// # Panics
///
/// When a request or a reply does not survive being written and read again.
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "the entry of the fuzz target, which includes this file"
    )
)]
pub fn fuzz_lines(data: &[u8]) {
    if let Ok(request) = parse_request(data) {
        let line = request_line(&request);
        assert_eq!(parse_request(line.as_bytes()).as_ref(), Ok(&request));
        // A request never shows its pairing code.
        if let Request::Commission { code, .. } = &request {
            assert!(code.expose().len() < 4 || !format!("{request:?}").contains(code.expose()));
        }
        // Nor the dataset of a Thread network.
        if let Request::ThreadImport { dataset, .. } = &request {
            let dataset = dataset.expose();
            assert!(dataset.len() < 4 || !format!("{request:?}").contains(dataset.as_str()));
        }
    }
    if let Ok(reply) = parse_reply(data) {
        // The kind is compared, not the value: a number with a fraction need not come back
        // bit for bit from its own text.
        let again = parse_reply(reply_line(&reply).as_bytes()).expect("a written reply is read");
        assert_eq!(
            std::mem::discriminant(&again),
            std::mem::discriminant(&reply)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Request, Failure> {
        parse_request(line.as_bytes())
    }

    fn code_of(line: &str) -> ErrorCode {
        parse(line).expect_err("the line is refused").code
    }

    #[test]
    fn every_request_survives_its_line() {
        let requests = [
            Request::State,
            Request::Nodes,
            Request::Node(17),
            Request::Discover {
                window: None,
                discriminator: None,
                vendor_id: None,
                product_id: None,
                over: None,
                announce: false,
            },
            Request::Discover {
                window: Some(Duration::from_secs(60)),
                discriminator: Some(3840),
                vendor_id: Some(0xFFF1),
                product_id: Some(0x8001),
                over: None,
                announce: true,
            },
            Request::Commission {
                code: Secret::new(String::from("34970112332")),
                label: Some(String::from("hall light")),
                exposure: ExposureArgs::default(),
                over: None,
                thread: None,
                wifi: None,
            },
            Request::Commission {
                code: Secret::new(String::from("MT:Y.K9042C00KA0648G00")),
                label: None,
                exposure: ExposureArgs::default(),
                over: None,
                thread: None,
                wifi: None,
            },
            Request::Commission {
                code: Secret::new(String::from("34970112332")),
                label: None,
                exposure: ExposureArgs {
                    topic: Some(String::from("hall")),
                    mirrored: Some(false),
                    set: Some(false),
                    bridged: Some(BridgedArg::All),
                },
                over: None,
                thread: None,
                wifi: None,
            },
            Request::Exposure(7),
            Request::Expose {
                node: 7,
                change: ExposureArgs::default(),
                expected: Some(ExposureArgs::default()),
            },
            Request::Expose {
                node: 7,
                change: ExposureArgs {
                    bridged: Some(BridgedArg::Endpoints(vec![1, 3])),
                    ..ExposureArgs::default()
                },
                expected: Some(ExposureArgs {
                    topic: Some(String::from("hall")),
                    mirrored: Some(true),
                    set: Some(false),
                    bridged: Some(BridgedArg::Endpoints(vec![1])),
                }),
            },
            Request::Expose {
                node: 7,
                change: ExposureArgs {
                    bridged: Some(BridgedArg::Endpoints(Vec::new())),
                    ..ExposureArgs::default()
                },
                expected: None,
            },
            Request::Commissioning(3),
            Request::Cancel(None),
            Request::Cancel(Some(3)),
            Request::Label {
                node: 17,
                label: Some(String::from("Küche")),
            },
            Request::Label {
                node: 17,
                label: None,
            },
            Request::Remove {
                node: u64::MAX,
                wait: Duration::from_secs(240),
            },
            Request::Discover {
                window: Some(Duration::from_secs(5)),
                discriminator: None,
                vendor_id: None,
                product_id: None,
                over: Some(Over::Bluetooth),
                announce: false,
            },
            Request::Commission {
                code: Secret::new(String::from("34970112332")),
                label: None,
                exposure: ExposureArgs::default(),
                over: Some(Over::Both),
                thread: None,
                wifi: Some(WifiArgs {
                    ssid: Secret::new(String::from("a home \"quoted\"")),
                    password: Secret::new(String::from(" pass word ")),
                }),
            },
            Request::Commission {
                code: Secret::new(String::from("34970112332")),
                label: None,
                exposure: ExposureArgs::default(),
                over: Some(Over::Network),
                // An open network.
                thread: None,
                wifi: Some(WifiArgs {
                    ssid: Secret::new(String::from("open")),
                    password: Secret::new(String::new()),
                }),
            },
            Request::WindowOpen {
                node: 17,
                minutes: 3,
            },
            Request::WindowClose(17),
            Request::RadioOpen { minutes: 1 },
            Request::RadioOpen { minutes: 60 },
            Request::RadioClose,
            Request::Admins(u64::MAX),
            Request::Updates,
            Request::UpdateCheck(None),
            Request::UpdateCheck(Some(9)),
            Request::UpdateStatus(u64::MAX),
            Request::UpdateInstall {
                node: 9,
                version: u32::MAX,
            },
            Request::UpdateCancel(9),
            Request::AdminRemove {
                node: 17,
                fabric_index: 254,
                vendor_id: Some(0xFFF2),
                fabric_id: Some(u64::MAX),
            },
            Request::AdminRemove {
                node: 17,
                fabric_index: 1,
                vendor_id: None,
                fabric_id: None,
            },
            Request::Groups,
            Request::Group(GroupRef::Id(3)),
            Request::Group(GroupRef::Topic(String::from("living_room"))),
            Request::GroupCreate {
                name: String::from("Living room"),
                topic: None,
                set: None,
            },
            Request::GroupCreate {
                name: "x".repeat(MAX_GROUP_NAME_CHARS),
                topic: Some(String::from("stube")),
                set: Some(false),
            },
            Request::GroupChange {
                group: GroupRef::Id(u16::MAX),
                name: Some(String::from("Stube")),
                topic: Some(String::from("stube")),
                set: Some(true),
            },
            Request::GroupChange {
                group: GroupRef::Topic(String::from("stube")),
                name: None,
                topic: None,
                set: None,
            },
            Request::GroupDelete {
                group: GroupRef::Id(1),
                confirm: true,
                wait: Duration::ZERO,
            },
            Request::GroupAdd {
                group: GroupRef::Id(1),
                node: 17,
                endpoint: None,
                wait: DEFAULT_GROUP_WAIT,
            },
            Request::GroupAdd {
                group: GroupRef::Topic(String::from("stube")),
                node: u64::MAX,
                endpoint: Some(u16::MAX),
                wait: MAX_GROUP_WAIT,
            },
            Request::GroupRemove {
                group: GroupRef::Id(1),
                node: 17,
                endpoint: Some(0),
                wait: DEFAULT_GROUP_WAIT,
            },
            Request::GroupSend {
                group: GroupRef::Id(1),
                command: GroupCommandArg::On,
            },
            Request::GroupSend {
                group: GroupRef::Id(1),
                command: GroupCommandArg::Off,
            },
            Request::GroupSend {
                group: GroupRef::Topic(String::from("stube")),
                command: GroupCommandArg::Toggle,
            },
            Request::GroupSend {
                group: GroupRef::Id(1),
                command: GroupCommandArg::Level(254),
            },
        ];
        for request in requests {
            let line = request_line(&request);
            assert!(!line.contains('\n'), "{line}");
            assert_eq!(parse(&line), Ok(request), "{line}");
        }
    }

    #[test]
    fn group_requests_are_checked() {
        for line in [
            // No group, or none a group can be.
            r#"{"v":1,"op":"group"}"#,
            r#"{"v":1,"op":"group","group":0}"#,
            r#"{"v":1,"op":"group","group":65536}"#,
            r#"{"v":1,"op":"group","group":1.5}"#,
            r#"{"v":1,"op":"group","group":"a/b"}"#,
            r#"{"v":1,"op":"group","group":""}"#,
            r#"{"v":1,"op":"group","group":true}"#,
            // Names and topics.
            r#"{"v":1,"op":"group_create"}"#,
            r#"{"v":1,"op":"group_create","name":""}"#,
            r#"{"v":1,"op":"group_create","name":7}"#,
            r#"{"v":1,"op":"group_create","name":"a\nb"}"#,
            r#"{"v":1,"op":"group_create","name":"a","topic":"x#"}"#,
            r#"{"v":1,"op":"group_create","name":"a","set":"yes"}"#,
            // Members.
            r#"{"v":1,"op":"group_add","group":1}"#,
            r#"{"v":1,"op":"group_add","group":1,"node":0}"#,
            r#"{"v":1,"op":"group_add","group":1,"node":2,"endpoint":65536}"#,
            r#"{"v":1,"op":"group_add","group":1,"node":2,"wait_s":121}"#,
            r#"{"v":1,"op":"group_remove","group":1,"node":2,"endpoint":-1}"#,
            // Commands.
            r#"{"v":1,"op":"group_send","group":1}"#,
            r#"{"v":1,"op":"group_send","group":1,"command":"dim"}"#,
            r#"{"v":1,"op":"group_send","group":1,"command":7}"#,
            r#"{"v":1,"op":"group_send","group":1,"command":"level"}"#,
            r#"{"v":1,"op":"group_send","group":1,"command":"level","level":0}"#,
            r#"{"v":1,"op":"group_send","group":1,"command":"level","level":255}"#,
            r#"{"v":1,"op":"group_send","group":1,"command":"on","level":3}"#,
        ] {
            assert_eq!(code_of(line), ErrorCode::InvalidRequest, "{line}");
        }
        let name = "x".repeat(MAX_GROUP_NAME_CHARS + 1);
        assert_eq!(
            code_of(&format!(r#"{{"v":1,"op":"group_create","name":"{name}"}}"#)),
            ErrorCode::InvalidRequest
        );
        // A deletion that is not confirmed is a request; the service refuses it.
        assert_eq!(
            parse(r#"{"v":1,"op":"group_delete","group":"stube"}"#),
            Ok(Request::GroupDelete {
                group: GroupRef::Topic(String::from("stube")),
                confirm: false,
                wait: DEFAULT_GROUP_WAIT,
            })
        );
        assert_eq!(GroupRef::from_word("12"), GroupRef::Id(12));
        assert_eq!(
            GroupRef::from_word("012"),
            GroupRef::Topic(String::from("012"))
        );
        assert_eq!(
            GroupRef::from_word("stube"),
            GroupRef::Topic(String::from("stube"))
        );
    }

    #[test]
    fn arguments_have_defaults() {
        assert_eq!(
            parse(r#"{"v":1,"op":"discover"}"#),
            Ok(Request::Discover {
                window: None,
                discriminator: None,
                vendor_id: None,
                product_id: None,
                over: None,
                announce: false,
            })
        );
        // A window that is given stays as it is, whatever it is.
        for seconds in [1, 5, 15, 60] {
            let line = format!(r#"{{"v":1,"op":"discover","window_s":{seconds}}}"#);
            assert!(
                matches!(
                    parse(&line),
                    Ok(Request::Discover { window: Some(window), .. })
                        if window == Duration::from_secs(seconds)
                ),
                "{line}"
            );
        }
        assert_eq!(
            parse(r#"{"v":1,"op":"remove","node":4}"#),
            Ok(Request::Remove {
                node: 4,
                wait: DEFAULT_REMOVE_WAIT,
            })
        );
        assert_eq!(
            parse(r#"{"v":1,"op":"window_open","node":4}"#),
            Ok(Request::WindowOpen {
                node: 4,
                minutes: 15,
            })
        );
        // The code is taken without the white space around it.
        assert_eq!(
            parse(r#"{"v":1,"op":"commission","code":" 34970112332\n"}"#),
            Ok(Request::Commission {
                code: Secret::new(String::from("34970112332")),
                label: None,
                exposure: ExposureArgs::default(),
                over: None,
                thread: None,
                wifi: None,
            })
        );
    }

    #[test]
    fn a_wifi_network_is_never_shown_or_repeated() {
        const SSID: &str = "the-name-of-a-home";
        const PASSWORD: &str = "the-password-of-a-home";
        let line = format!(
            r#"{{"v":1,"op":"commission","code":"34970112332","over":"bluetooth","wifi":{{"ssid":"{SSID}","password":"{PASSWORD}"}}}}"#
        );
        let request = parse(&line).expect("a request");
        let Request::Commission { over, wifi, .. } = &request else {
            panic!("a commissioning: {request:?}");
        };
        assert_eq!(*over, Some(Over::Bluetooth));
        let wifi = wifi.as_ref().expect("a network");
        assert_eq!(wifi.ssid.expose(), SSID);
        assert_eq!(wifi.password.expose(), PASSWORD);
        let shown = format!("{request:?}");
        assert!(!shown.contains(SSID), "{shown}");
        assert!(!shown.contains(PASSWORD), "{shown}");

        // What is refused is refused without repeating it.
        let long = "p".repeat(MAX_WIFI_PASSWORD_LEN + 1);
        for (ssid, password) in [(SSID, long.as_str()), ("", PASSWORD)] {
            let failure = check_wifi(ssid, password).expect_err("no network");
            assert_eq!(failure.code, ErrorCode::InvalidRequest);
            assert!(!failure.message.contains(PASSWORD), "{failure}");
            assert!(!failure.message.contains(&long), "{failure}");
        }
        let line = format!(
            r#"{{"v":1,"op":"commission","code":"34970112332","wifi":{{"ssid":"{SSID}","password":"{long}"}}}}"#
        );
        let failure = parse(&line).expect_err("too long");
        assert!(!failure.to_json().to_string().contains(SSID), "{failure}");
        assert!(!failure.to_json().to_string().contains(&long), "{failure}");
        // The longest of both is taken.
        assert_eq!(
            check_wifi(
                &"n".repeat(MAX_WIFI_SSID_LEN),
                &"p".repeat(MAX_WIFI_PASSWORD_LEN)
            ),
            Ok(())
        );
    }

    #[test]
    fn requests_about_thread_networks_survive_their_lines() {
        // The dataset of the chip-tool guide of the Matter SDK; its key is public.
        const DATASET: &str = "0e080000000000010000000300001335060004001fffe002084fe76e9a8b5edaf50708fde46f999f0698e20510d47f5027a414ffeebaefa92285cc84fa030f4f70656e5468726561642d653439630102e49c0410b92f8c7fbb4f9f3e08492ee3915fbd2f0c0402a0fff8";
        let requests = [
            Request::ThreadNetworks,
            Request::ThreadNetwork(String::from("home")),
            Request::ThreadImport {
                name: None,
                dataset: Secret::new(String::from(DATASET)),
                default: false,
            },
            Request::ThreadImport {
                name: Some(String::from("the house, upstairs")),
                dataset: Secret::new(String::from(DATASET)),
                default: true,
            },
            Request::ThreadForget {
                name: String::from("home"),
                confirm: false,
            },
            // A network that got such a name before is still named by it.
            Request::ThreadForget {
                name: String::from(".."),
                confirm: true,
            },
            Request::ThreadNetwork(String::from(".")),
            Request::ThreadDefault("n".repeat(MAX_THREAD_NAME_LEN)),
            Request::ThreadRouters {
                window: DEFAULT_ROUTERS_WINDOW,
            },
            Request::ThreadRouters {
                window: MAX_ROUTERS_WINDOW,
            },
            Request::ThreadRadio,
            Request::ThreadSurvey {
                window: DEFAULT_ROUTERS_WINDOW,
            },
            Request::ThreadForm {
                name: Some(String::from("the house")),
                network_name: Some("n".repeat(MAX_THREAD_NETWORK_NAME_LEN)),
                channel: Some(26),
                confirm: true,
            },
            Request::ThreadForm {
                name: None,
                network_name: None,
                channel: None,
                confirm: false,
            },
            Request::ThreadJoin {
                name: Some(String::from("home")),
            },
            Request::ThreadJoin { name: None },
            Request::ThreadLeave {
                confirm: true,
                extended_pan_id: None,
                name: None,
            },
            Request::ThreadLeave {
                confirm: true,
                extended_pan_id: Some(0x00aa_0000_0000_0001),
                name: Some(String::from("home")),
            },
            Request::Commission {
                code: Secret::new(String::from("34970112332")),
                label: None,
                exposure: ExposureArgs::default(),
                over: Some(Over::Bluetooth),
                thread: Some(String::from("home")),
                wifi: None,
            },
        ];
        for request in requests {
            let line = request_line(&request);
            assert!(!line.contains('\n'), "{line}");
            assert_eq!(parse(&line), Ok(request), "{line}");
        }
        assert_eq!(
            parse(r#"{"v":1,"op":"thread_routers"}"#),
            Ok(Request::ThreadRouters {
                window: DEFAULT_ROUTERS_WINDOW,
            })
        );
        // A request that does not say that it is confirmed is not.
        assert_eq!(
            parse(r#"{"v":1,"op":"thread_form"}"#),
            Ok(Request::ThreadForm {
                name: None,
                network_name: None,
                channel: None,
                confirm: false,
            })
        );
        assert_eq!(
            parse(r#"{"v":1,"op":"thread_leave"}"#),
            Ok(Request::ThreadLeave {
                confirm: false,
                extended_pan_id: None,
                name: None,
            })
        );
        assert_eq!(
            parse(r#"{"v":1,"op":"thread_forget","name":"home"}"#),
            Ok(Request::ThreadForget {
                name: String::from("home"),
                confirm: false,
            })
        );
        // The digits of an extended PAN id are read in both cases.
        assert_eq!(
            parse(
                r#"{"v":1,"op":"thread_leave","confirm":true,"extended_pan_id":"4FE76e9a8b5edaf5"}"#
            ),
            Ok(Request::ThreadLeave {
                confirm: true,
                extended_pan_id: Some(0x4fe7_6e9a_8b5e_daf5),
                name: None,
            })
        );
        // The dataset is taken without the white space around it.
        assert_eq!(
            parse(&format!(
                r#"{{"v":1,"op":"thread_import","dataset":" {DATASET}\n"}}"#
            )),
            Ok(Request::ThreadImport {
                name: None,
                dataset: Secret::new(String::from(DATASET)),
                default: false,
            })
        );
    }

    #[test]
    fn a_thread_dataset_is_never_shown_or_repeated() {
        // The dataset of the chip-tool guide of the Matter SDK; its key is public.
        const DATASET: &str = "0e080000000000010000000300001335060004001fffe002084fe76e9a8b5edaf50708fde46f999f0698e20510d47f5027a414ffeebaefa92285cc84fa030f4f70656e5468726561642d653439630102e49c0410b92f8c7fbb4f9f3e08492ee3915fbd2f0c0402a0fff8";
        const KEY: &str = "d47f5027a414ffeebaefa92285cc84fa";
        let request = parse(&format!(
            r#"{{"v":1,"op":"thread_import","dataset":"{DATASET}","name":"home"}}"#
        ))
        .expect("a request");
        let Request::ThreadImport { dataset, .. } = &request else {
            panic!("an import: {request:?}");
        };
        assert_eq!(dataset.expose(), DATASET);
        let shown = format!("{request:?}");
        assert!(!shown.contains(KEY), "{shown}");
        assert!(shown.contains("home"), "{shown}");

        // What is refused is refused without repeating the dataset.
        let long = format!("{DATASET}{}", "0".repeat(MAX_THREAD_DATASET_TEXT_LEN));
        for line in [
            format!(r#"{{"v":1,"op":"thread_import","dataset":"{long}"}}"#),
            format!(r#"{{"v":1,"op":"thread_import","dataset":"{DATASET}","name":""}}"#),
            format!(r#"{{"v":1,"op":"thread_import","dataset":"{DATASET}","name":7}}"#),
            format!(r#"{{"v":1,"op":"thread_import","dataset":"{DATASET}","default":"yes"}}"#),
            format!(r#"{{"v":1,"op":"thread_import","dataset":["{DATASET}"]}}"#),
        ] {
            let failure = parse(&line).expect_err("refused");
            let said = format!("{failure:?}{}", failure.to_json());
            assert!(!said.contains(KEY), "{said}");
        }
        assert_eq!(
            check_thread_dataset(" \n").expect_err("empty").code,
            ErrorCode::InvalidDataset
        );
        assert_eq!(
            check_thread_dataset(&long).expect_err("too long").code,
            ErrorCode::InvalidDataset
        );
        assert_eq!(
            check_thread_dataset(&"0".repeat(MAX_THREAD_DATASET_TEXT_LEN)),
            Ok(())
        );
    }

    #[test]
    fn the_name_of_a_thread_network_has_a_form() {
        for name in ["home", "the house, upstairs", "Zuhause-Süd", "n"] {
            assert_eq!(check_thread_name(name), Ok(()), "{name}");
        }
        let long = "n".repeat(MAX_THREAD_NAME_LEN + 1);
        for name in ["", " home", "home ", "ho\nme", "ho\u{1b}me", long.as_str()] {
            let failure = check_thread_name(name).expect_err("no name");
            assert_eq!(failure.code, ErrorCode::InvalidRequest, "{name:?}");
        }
        for line in [
            r#"{"v":1,"op":"thread_network"}"#,
            r#"{"v":1,"op":"thread_network","name":null}"#,
            r#"{"v":1,"op":"thread_forget","name":7}"#,
            r#"{"v":1,"op":"thread_default","name":""}"#,
            r#"{"v":1,"op":"thread_import"}"#,
            r#"{"v":1,"op":"thread_routers","window_s":0}"#,
            r#"{"v":1,"op":"thread_routers","window_s":31}"#,
            r#"{"v":1,"op":"thread_survey","window_s":31}"#,
            r#"{"v":1,"op":"thread_form","confirm":"yes"}"#,
            r#"{"v":1,"op":"thread_form","confirm":true,"channel":10}"#,
            r#"{"v":1,"op":"thread_form","confirm":true,"channel":27}"#,
            r#"{"v":1,"op":"thread_form","confirm":true,"network_name":""}"#,
            r#"{"v":1,"op":"thread_form","confirm":true,"network_name":"seventeen bytes .."}"#,
            r#"{"v":1,"op":"thread_form","confirm":true,"network_name":7}"#,
            r#"{"v":1,"op":"thread_form","confirm":true,"name":""}"#,
            r#"{"v":1,"op":"thread_join","name":7}"#,
            r#"{"v":1,"op":"thread_leave","confirm":1}"#,
            r#"{"v":1,"op":"thread_leave","confirm":true,"name":7}"#,
            r#"{"v":1,"op":"thread_leave","confirm":true,"extended_pan_id":7}"#,
            r#"{"v":1,"op":"thread_leave","confirm":true,"extended_pan_id":""}"#,
            r#"{"v":1,"op":"thread_leave","confirm":true,"extended_pan_id":"4fe76e9a8b5edaf"}"#,
            r#"{"v":1,"op":"thread_leave","confirm":true,"extended_pan_id":"+fe76e9a8b5edaf5"}"#,
            r#"{"v":1,"op":"thread_forget","name":"home","confirm":"yes"}"#,
            r#"{"v":1,"op":"commission","code":"34970112332","thread":7}"#,
            r#"{"v":1,"op":"commission","code":"34970112332","thread":" x"}"#,
        ] {
            let failure = parse(line).expect_err("refused");
            assert_eq!(failure.code, ErrorCode::InvalidRequest, "{line}");
        }
    }

    #[test]
    fn a_thread_network_is_not_named_like_a_directory_any_more() {
        for name in [".", ".."] {
            // It was a name, and still names a network that has it.
            assert_eq!(check_thread_name(name), Ok(()));
            assert_eq!(
                check_new_thread_name(name).expect_err("refused").code,
                ErrorCode::InvalidRequest
            );
            for arguments in [
                json!({"op": "thread_import", "dataset": "0e08", "name": name}),
                json!({"op": "thread_form", "confirm": true, "name": name}),
                json!({"op": "thread_form", "confirm": true, "network_name": name}),
            ] {
                let mut line = arguments.clone();
                line["v"] = json!(VERSION);
                let failure = parse(&line.to_string()).expect_err("refused");
                assert_eq!(failure.code, ErrorCode::InvalidRequest, "{arguments}");
                assert!(failure.message.contains("another name"), "{failure}");
            }
            for op in [
                "thread_network",
                "thread_forget",
                "thread_default",
                "thread_join",
            ] {
                let line = json!({"v": VERSION, "op": op, "name": name}).to_string();
                assert!(parse(&line).is_ok(), "{line}");
            }
            // The network name on the air is not the name in a path.
            let line = json!({"v": VERSION, "op": "thread_form", "confirm": true,
                              "network_name": name, "name": "house"});
            assert!(parse(&line.to_string()).is_ok(), "{line}");
        }
        for name in ["...", ".home", "a.b", "matter-rs"] {
            assert_eq!(check_new_thread_name(name), Ok(()), "{name}");
        }
    }

    #[test]
    fn where_to_look_has_three_names() {
        for over in Over::ALL {
            assert_eq!(Over::from_name(over.name()), Some(over));
            assert_eq!(over.to_string(), over.name());
        }
        assert_eq!(Over::ALL.map(Over::name), ["network", "bluetooth", "both"]);
        assert_eq!(Over::from_name("ble"), None);
    }

    #[test]
    fn broken_lines_are_refused_without_a_panic() {
        for line in [
            "",
            " ",
            "nodes",
            "[]",
            "null",
            "17",
            "\"nodes\"",
            "{",
            "{\"v\":1",
            r#"{"v":1}"#,
            r#"{"v":1,"op":7}"#,
            r#"{"v":1,"op":"dance"}"#,
            r#"{"v":1,"op":"node"}"#,
            r#"{"v":1,"op":"node","node":0}"#,
            r#"{"v":1,"op":"node","node":-1}"#,
            r#"{"v":1,"op":"node","node":1.5}"#,
            r#"{"v":1,"op":"node","node":"17"}"#,
            r#"{"v":1,"op":"node","node":18446744073709551616}"#,
            r#"{"v":1,"op":"discover","window_s":0}"#,
            r#"{"v":1,"op":"discover","window_s":61}"#,
            r#"{"v":1,"op":"discover","discriminator":4096}"#,
            r#"{"v":1,"op":"discover","vendor_id":65536}"#,
            r#"{"v":1,"op":"commission"}"#,
            r#"{"v":1,"op":"commission","code":123}"#,
            r#"{"v":1,"op":"commission","code":"34970112332","label":7}"#,
            r#"{"v":1,"op":"commission","code":"34970112332","label":""}"#,
            r#"{"v":1,"op":"commission","code":"34970112332","label":"a\nb"}"#,
            r#"{"v":1,"op":"discover","over":"radio"}"#,
            r#"{"v":1,"op":"discover","over":7}"#,
            r#"{"v":1,"op":"discover","over":"Bluetooth"}"#,
            r#"{"v":1,"op":"commission","code":"34970112332","over":["both"]}"#,
            r#"{"v":1,"op":"commission","code":"34970112332","wifi":"home"}"#,
            r#"{"v":1,"op":"commission","code":"34970112332","wifi":{}}"#,
            r#"{"v":1,"op":"commission","code":"34970112332","wifi":{"password":"x"}}"#,
            r#"{"v":1,"op":"commission","code":"34970112332","wifi":{"ssid":""}}"#,
            r#"{"v":1,"op":"commission","code":"34970112332","wifi":{"ssid":7}}"#,
            r#"{"v":1,"op":"commission","code":"34970112332","wifi":{"ssid":"home","password":7}}"#,
            r#"{"v":1,"op":"commission","code":"34970112332","wifi":{"ssid":"home","psk":"x"}}"#,
            r#"{"v":1,"op":"commission","code":"34970112332","wifi":{"ssid":"a-name-of-thirty-three-bytes-long!"}}"#,
            r#"{"v":1,"op":"commissioning"}"#,
            r#"{"v":1,"op":"cancel","id":"x"}"#,
            r#"{"v":1,"op":"label","label":"x"}"#,
            r#"{"v":1,"op":"remove","node":4,"wait_s":301}"#,
            r#"{"v":1,"op":"window_open"}"#,
            r#"{"v":1,"op":"window_open","node":0}"#,
            r#"{"v":1,"op":"window_open","node":4,"minutes":0}"#,
            r#"{"v":1,"op":"window_open","node":4,"minutes":2}"#,
            r#"{"v":1,"op":"window_open","node":4,"minutes":16}"#,
            r#"{"v":1,"op":"window_open","node":4,"minutes":7.5}"#,
            r#"{"v":1,"op":"window_open","node":4,"minutes":"15"}"#,
            r#"{"v":1,"op":"window_close"}"#,
            r#"{"v":1,"op":"radio_open","minutes":0}"#,
            r#"{"v":1,"op":"radio_open","minutes":61}"#,
            r#"{"v":1,"op":"radio_open","minutes":1.5}"#,
            r#"{"v":1,"op":"radio_open","minutes":"15"}"#,
            r#"{"v":1,"op":"admins"}"#,
            r#"{"v":1,"op":"update_check","node":0}"#,
            r#"{"v":1,"op":"update_check","node":"all"}"#,
            r#"{"v":1,"op":"update_status"}"#,
            r#"{"v":1,"op":"update_install","node":4}"#,
            r#"{"v":1,"op":"update_install","version":4}"#,
            r#"{"v":1,"op":"update_install","node":4,"version":4294967296}"#,
            r#"{"v":1,"op":"update_install","node":4,"version":"2"}"#,
            r#"{"v":1,"op":"update_install","node":4,"version":-1}"#,
            r#"{"v":1,"op":"update_cancel","node":0}"#,
            r#"{"v":1,"op":"admin_remove","node":4}"#,
            r#"{"v":1,"op":"admin_remove","node":4,"fabric_index":0}"#,
            r#"{"v":1,"op":"admin_remove","node":4,"fabric_index":255}"#,
            r#"{"v":1,"op":"admin_remove","node":4,"fabric_index":2,"vendor_id":65536}"#,
            r#"{"v":1,"op":"admin_remove","node":4,"fabric_index":2,"fabric_id":11}"#,
            r#"{"v":1,"op":"admin_remove","node":4,"fabric_index":2,"fabric_id":""}"#,
            r#"{"v":1,"op":"admin_remove","node":4,"fabric_index":2,"fabric_id":"xyz"}"#,
            r#"{"v":1,"op":"admin_remove","node":4,"fabric_index":2,"fabric_id":"11112222333344445"}"#,
            r#"{"v":1,"op":"discover","window_s":0}"#,
        ] {
            assert_eq!(code_of(line), ErrorCode::InvalidRequest, "{line}");
        }
        assert_eq!(
            parse_request(&[0xFF, 0xFE, b'{']).unwrap_err().code,
            ErrorCode::InvalidRequest
        );
        // A removal may be started without waiting for its end.
        assert_eq!(
            parse(r#"{"v":1,"op":"remove","node":4,"wait_s":0}"#),
            Ok(Request::Remove {
                node: 4,
                wait: Duration::ZERO
            })
        );
        let long = format!(
            r#"{{"v":1,"op":"nodes","pad":"{}"}}"#,
            "x".repeat(MAX_REQUEST_LINE)
        );
        assert_eq!(code_of(&long), ErrorCode::InvalidRequest);
        let label = "x".repeat(MAX_LABEL_CHARS + 1);
        assert_eq!(
            code_of(&format!(
                r#"{{"v":1,"op":"label","node":1,"label":"{label}"}}"#
            )),
            ErrorCode::InvalidRequest
        );
    }

    #[test]
    fn a_window_stays_open_for_three_to_fifteen_minutes() {
        for minutes in MIN_WINDOW_MINUTES..=MAX_WINDOW_MINUTES {
            assert_eq!(
                parse(&format!(
                    r#"{{"v":1,"op":"window_open","node":4,"minutes":{minutes}}}"#
                )),
                Ok(Request::WindowOpen { node: 4, minutes })
            );
        }
        for minutes in [0, 1, 2, 16, 60, 900] {
            let failure = parse(&format!(
                r#"{{"v":1,"op":"window_open","node":4,"minutes":{minutes}}}"#
            ))
            .unwrap_err();
            assert_eq!(failure.code, ErrorCode::InvalidRequest, "{minutes}");
            assert!(failure.message.contains("from 3 to 15"), "{failure}");
        }
    }

    #[test]
    fn a_removal_without_its_confirmation_is_a_request_that_the_service_refuses() {
        // Read as a request, so that the service can say what is missing by name.
        assert_eq!(
            parse(r#"{"v":1,"op":"admin_remove","node":4,"fabric_index":2}"#),
            Ok(Request::AdminRemove {
                node: 4,
                fabric_index: 2,
                vendor_id: None,
                fabric_id: None,
            })
        );
        assert_eq!(
            parse(
                r#"{"v":1,"op":"admin_remove","node":4,"fabric_index":2,"vendor_id":24582,"fabric_id":"0x1F"}"#
            ),
            Ok(Request::AdminRemove {
                node: 4,
                fabric_index: 2,
                vendor_id: Some(24582),
                fabric_id: Some(0x1F),
            })
        );
    }

    #[test]
    fn a_fabric_id_is_written_and_read_as_hexadecimal_digits() {
        assert_eq!(fabric_id_text(0xB), "000000000000000B");
        for id in [0, 1, 0xB, 0xFFF1_0000_0000_0001, u64::MAX] {
            assert_eq!(parse_fabric_id(&fabric_id_text(id)), Some(id));
        }
        assert_eq!(parse_fabric_id("b"), Some(0xB));
        assert_eq!(parse_fabric_id("0xb"), Some(0xB));
        for text in ["", "0x", "+1", "-1", " 1", "1 ", "g", "11112222333344445"] {
            assert_eq!(parse_fabric_id(text), None, "{text:?}");
        }
    }

    #[test]
    fn another_version_is_named() {
        for line in [
            r#"{"v":2,"op":"nodes"}"#,
            r#"{"v":0,"op":"nodes"}"#,
            r#"{"op":"nodes"}"#,
            r#"{"v":"1","op":"nodes"}"#,
        ] {
            let failure = parse(line).unwrap_err();
            assert_eq!(failure.code, ErrorCode::UnsupportedVersion, "{line}");
            assert!(failure.message.contains("not the same build"), "{failure}");
        }
    }

    #[test]
    fn a_code_that_has_not_the_form_of_one_is_refused_without_being_repeated() {
        let long = "1".repeat(MAX_CODE_LEN + 1);
        for code in [
            "",
            "   ",
            "3497 011 2332",
            "3497\u{e9}0112332",
            long.as_str(),
        ] {
            let line = json!({ "v": 1, "op": "commission", "code": code }).to_string();
            let failure = parse(&line).unwrap_err();
            assert_eq!(failure.code, ErrorCode::InvalidPairingCode, "{code:?}");
            assert!(!failure.message.contains("3497"), "{failure}");
            assert!(!failure.to_json().to_string().contains("3497"));
        }
    }

    #[test]
    fn a_request_does_not_show_its_pairing_code() {
        let request = parse(r#"{"v":1,"op":"commission","code":"34970112332"}"#).unwrap();
        assert!(!format!("{request:?}").contains("3497"));
        // The line for the socket is the one place that carries it.
        assert!(request_line(&request).contains("34970112332"));
    }

    #[test]
    fn an_unknown_operation_is_named_in_part() {
        let op = "x".repeat(500);
        let failure = parse(&format!(r#"{{"v":1,"op":"{op}"}}"#)).unwrap_err();
        assert!(failure.message.len() < 100, "{failure}");
    }

    #[test]
    fn replies_survive_their_lines() {
        let failure = Failure::new(
            ErrorCode::AttestationRejected,
            "the attestation was rejected",
        )
        .with("findings", json!(["unknown-root"]))
        .with("code", json!("spoofed"));
        assert_eq!(failure.to_json()["code"], "attestation_rejected");
        for reply in [
            Reply::Ok(json!({ "nodes": [] })),
            Reply::Ok(Value::Null),
            Reply::Event(json!({ "step": "discovering" })),
            Reply::Error(failure),
            Reply::Error(Failure::new(ErrorCode::UnknownNode, "no node 4")),
        ] {
            let line = reply_line(&reply);
            assert!(!line.contains('\n'), "{line}");
            assert_eq!(parse_reply(line.as_bytes()), Ok(reply), "{line}");
        }
    }

    #[test]
    fn lines_that_are_no_answer_are_refused() {
        for line in [
            "",
            "ok",
            "[]",
            r#"{"v":1}"#,
            r#"{"v":1,"error":7}"#,
            r#"{"v":1,"error":{"code":"unknown_node"}}"#,
        ] {
            let failure = parse_reply(line.as_bytes()).unwrap_err();
            assert_eq!(failure.code, ErrorCode::Internal, "{line}");
        }
        assert_eq!(
            parse_reply(br#"{"v":9,"ok":1}"#).unwrap_err().code,
            ErrorCode::UnsupportedVersion
        );
        // A code of a newer build keeps its message.
        let reply = parse_reply(br#"{"v":1,"error":{"code":"brand_new","message":"m"}}"#).unwrap();
        assert_eq!(reply, Reply::Error(Failure::new(ErrorCode::Internal, "m")));
    }

    #[test]
    fn codes_have_distinct_names() {
        let mut names: Vec<&str> = ErrorCode::ALL.iter().map(|code| code.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), ErrorCode::ALL.len());
        for code in ErrorCode::ALL {
            assert_eq!(ErrorCode::from_name(code.name()), Some(code));
        }
        assert_eq!(ErrorCode::from_name("nope"), None);
    }

    #[test]
    fn the_fuzz_entry_takes_requests_and_replies() {
        fuzz_lines(br#"{"v":1,"op":"commission","code":"34970112332","label":"x"}"#);
        fuzz_lines(br#"{"v":1,"op":"window_open","node":3,"minutes":5}"#);
        fuzz_lines(
            br#"{"v":1,"op":"admin_remove","node":3,"fabric_index":2,"vendor_id":1,"fabric_id":"0B"}"#,
        );
        fuzz_lines(br#"{"v":1,"ok":{"a":[1,2,3]}}"#);
        fuzz_lines(&[0, 159, 146, 150]);
    }
}
