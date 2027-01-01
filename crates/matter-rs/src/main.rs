//! matter-rs: the service binary (layer 7).
//!
//! The binary wires together the engine implementation, the roles and the adapters that its
//! Cargo features select, reads the configuration and runs as a headless service. It is the only
//! package that sees every crate of the workspace. At its top level it may use a boxed dynamic
//! error; the library crates each have their own error type.
//!
//! `matter-rs run` runs the node (see the `service` module): the rs-matter engine on its own
//! thread, the bridge role on it, and the product side on a tokio runtime, until a stop signal;
//! on the reload signal or on request it applies a changed configuration file to the running
//! node (see the `reload` module).
//! With the Cargo feature `mgmt-api` and a `[management]` section it also serves the local
//! management API (see the `management` module). The other commands cover the configuration: writing a starter file, validating a file,
//! printing its schema and reference, printing the pairing information of the configured node,
//! and listing the compiled-in features. `matter-rs mqtt import-z2m` (Cargo feature `z2m-import`)
//! writes the devices of a `Zigbee2MQTT` instance into a devices file (see the `import` module).
//! `matter-rs commissioning open|close` (Unix) asks the running service to open or close its
//! commissioning window (see the `commissioning` module).
//! `matter-rs bluetooth setup|undo|show` (Cargo feature `ble`, Linux) makes, takes back and
//! shows two settings of the Bluetooth service of the machine (see the `bluetooth_setup` module).
//!
//! Exit codes: 0 on success (a valid file, warnings allowed; a clean stop of `run`), 1 when the
//! command failed (an invalid or unreadable file, a file that already exists, a node that could
//! not start or stop cleanly), 2 on wrong usage.

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

#[cfg(not(feature = "role-bridge"))]
compile_error!(
    "matter-rs needs at least one role feature; enable `role-bridge` (it is on by default, \
     so this build used `--no-default-features` without a role)"
);

use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[cfg(all(feature = "ble", target_os = "linux"))]
mod bluetooth_setup;
#[cfg(feature = "role-bridge")]
mod commissioning;
#[cfg(feature = "role-controller")]
mod control;
#[cfg(feature = "role-controller")]
mod controller;
#[cfg(feature = "role-bridge")]
mod fabrics;
#[cfg(feature = "host-wifi")]
mod host_wifi;
mod identity;
#[cfg(feature = "z2m-import")]
mod import;
#[cfg(feature = "ble-proxy")]
mod lent_radio;
mod logging;
#[cfg(all(feature = "mgmt-api", feature = "role-bridge"))]
mod management;
mod pairing_qr;
#[cfg(feature = "ble")]
mod pairing_state;
#[cfg(feature = "role-bridge")]
mod reload;
#[cfg(feature = "self-update")]
mod self_update;
mod service;
mod signals;
#[cfg(all(feature = "role-bridge", unix))]
mod terminal;
#[cfg(all(feature = "thread-radio", unix))]
mod thread_agent;
#[cfg(any(feature = "self-update", feature = "role-controller"))]
mod update_turn;

use crate::identity::{ServiceEnvironment, node_identity};
use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand};
use matter_rs_config::{CONFIG_ENV, Error, Loaded, load, new_starter_config, resolve_config_path};

/// Exit code of a command that failed.
const EXIT_FAILURE: u8 = 1;

/// Exit code of wrong usage, also of a command this build or this platform does not have.
#[cfg(not(all(
    feature = "schema",
    feature = "z2m-import",
    feature = "role-controller",
    feature = "thread",
    feature = "ble",
    feature = "self-update",
    target_os = "linux"
)))]
const EXIT_USAGE: u8 = 2;

/// The long help of `run`: what stops it, where its log goes and its exit codes.
const RUN_ABOUT: &str = "Run the node from the configuration file until it is stopped.

The node is the Matter engine with the bridge role. When it is not commissioned yet, the log says so; `matter-rs pairing-info` prints the pairing codes, the log never does.

Signals: SIGTERM and SIGINT (Unix), Ctrl-C, Ctrl-Break and closing the console (Windows) stop the node cleanly: the adapters stop, then the bridge, then the engine, which writes its state to the state directory before the process exits. A second stop signal during the shutdown exits at once with code 1. SIGUSR1 (Unix) opens a commissioning window for 900 seconds, so that a further controller can join a node that is commissioned already; SIGUSR2 closes it. `matter-rs commissioning open` and `close` send the two and report what the node did; see `matter-rs commissioning --help`. SIGHUP (Unix) reads the configuration file again and applies the adapters and devices that were added, removed or changed; an invalid file changes nothing, and settings that are fixed at start are named in the log as waiting for a restart. The management API offers the same reload on every platform.

Log: standard error, as text or JSON lines (`[log] format`), or the systemd journal (`[log] journald = true`, Linux). `[log] level` sets the level; the Matter engine (rs-matter) stays at `info` at most, because its debug records contain the keys of the fabrics, unless `[log] engine_level` asks for more. A non-empty RUST_LOG replaces both with a full filter such as `info,rs_matter=debug`; the engine stays capped unless that filter names an `rs_matter` target.

Exit codes: 0 after a clean stop; 1 when the node could not start (invalid configuration, port in use, engine failure) or did not stop cleanly (second signal, shutdown timeout); 2 on wrong usage.";

/// Matter bridge and controller.
#[derive(Debug, Parser)]
#[command(name = "matter-rs", version, about, arg_required_else_help = true)]
struct Cli {
    // The help text is given as an attribute because it names a variable and paths verbatim.
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help = "Configuration file. Without it, the environment variable MATTER_RS_CONFIG is \
                used, then the platform default (/etc/matter-rs/config.toml, \
                %ProgramData%\\matter-rs\\config.toml)"
    )]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Write a commented starter configuration with a fresh passcode and discriminator.
    Init {
        /// Where to write it. Without it, the configuration file path is used.
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,
        /// Overwrite an existing file.
        #[arg(long)]
        force: bool,
    },
    /// Check a configuration file and report every error and warning with its location.
    Validate {
        /// The file to check. Without it, the configuration file path is used.
        #[arg(value_name = "PATH")]
        path: Option<PathBuf>,
    },
    /// Print the pairing information of the node in a configuration file: the manual pairing
    /// code, the QR code text and the discriminator, and on a terminal the QR code as a
    /// picture. The codes encode the setup passcode and are shown here and nowhere else.
    PairingInfo {
        /// The file to read. Without it, the configuration file path is used.
        #[arg(value_name = "PATH")]
        path: Option<PathBuf>,
    },
    /// Run the node until a stop signal (SIGTERM, SIGINT, Ctrl-C); see --help for signals, log
    /// and exit codes.
    #[command(long_about = RUN_ABOUT)]
    Run,
    /// List the features compiled into this binary, one per line.
    Features,
    /// Print the JSON schema of the configuration file (Cargo feature `schema`).
    Schema {
        /// Print the configuration reference as Markdown instead.
        #[arg(long)]
        markdown: bool,
    },
    /// Commands for the MQTT adapter.
    Mqtt {
        #[command(subcommand)]
        command: MqttCommand,
    },
    /// Open or close the commissioning window of the running service (Unix); see --help.
    #[command(long_about = COMMISSIONING_ABOUT)]
    Commissioning {
        /// The state directory of the running service. Without it, the state directory of
        /// the configuration file is used.
        #[arg(long, global = true, value_name = "PATH")]
        state_dir: Option<PathBuf>,
        #[command(subcommand)]
        command: CommissioningCommand,
    },
    /// Show the ecosystems the bridge of the running service is paired with, and take it out
    /// of one (Unix); see --help.
    #[cfg(feature = "role-bridge")]
    #[command(long_about = FABRICS_ABOUT)]
    Fabrics {
        /// The state directory of the running service. Without it, the state directory of
        /// the configuration file is used.
        #[arg(long, global = true, value_name = "PATH")]
        state_dir: Option<PathBuf>,
        /// Print the answer, or the error, as one line of JSON.
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: FabricsCommand,
    },
    /// Operate the controller of the running service (Cargo feature `role-controller`,
    /// Unix): find, commission, list, show, label and remove Matter devices; see --help.
    #[cfg(feature = "role-controller")]
    #[command(long_about = NODES_ABOUT)]
    Nodes {
        /// The state directory of the running service. Without it, the state directory of
        /// the configuration file is used.
        #[arg(long, global = true, value_name = "PATH")]
        state_dir: Option<PathBuf>,
        /// Print the answer as JSON instead of text.
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: NodesCommand,
    },
    /// Keep the Thread networks of the controller of the running service (Cargo feature
    /// `thread`, Unix): import, list, show and forget them, choose the default; see --help.
    #[cfg(feature = "thread")]
    #[command(long_about = THREAD_ABOUT)]
    Thread {
        /// The state directory of the running service. Without it, the state directory of
        /// the configuration file is used.
        #[arg(long, global = true, value_name = "PATH")]
        state_dir: Option<PathBuf>,
        /// Print the answer as JSON instead of text.
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: ThreadCommand,
    },
    /// Show what the running service does about updates of itself over Matter, and confirm
    /// or end one (Cargo feature `self-update`, Unix); see --help.
    #[cfg(feature = "self-update")]
    #[command(name = "self-update", long_about = SELF_UPDATE_ABOUT)]
    SelfUpdate {
        /// The state directory of the running service. Without it, the state directory of
        /// the configuration file is used.
        #[arg(long, global = true, value_name = "PATH")]
        state_dir: Option<PathBuf>,
        /// Print the answer, or the error, as one line of JSON.
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: SelfUpdateCommand,
    },
    /// Keep and switch the groups of the controller of the running service (Cargo features
    /// `role-controller` and `groups`, Unix): several devices that one message switches;
    /// see --help.
    #[cfg(all(feature = "role-controller", feature = "groups"))]
    #[command(long_about = GROUPS_ABOUT)]
    Groups {
        /// The state directory of the running service. Without it, the state directory of
        /// the configuration file is used.
        #[arg(long, global = true, value_name = "PATH")]
        state_dir: Option<PathBuf>,
        /// Print the answer as JSON instead of text.
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: GroupsCommand,
    },
    /// Prepare the Bluetooth service of this machine, `BlueZ`, for matter-rs (Cargo feature
    /// `ble`, Linux), once and as root; see --help.
    #[cfg(feature = "ble")]
    #[command(long_about = BLUETOOTH_ABOUT)]
    Bluetooth {
        #[command(subcommand)]
        command: BluetoothCommand,
    },
}

/// The long help of `bluetooth`.
#[cfg(feature = "ble")]
const BLUETOOTH_ABOUT: &str = "Prepare the Bluetooth service of this machine, BlueZ, for matter-rs.

`sudo matter-rs bluetooth setup`, run once, makes two settings in /etc/bluetooth/main.conf, which only root can change, and restarts BlueZ:

- `ReverseServiceDiscovery = false` in the section [General]: an iPhone or iPad can pair the bridge over Bluetooth. Without it BlueZ asks the phone for its battery level, the phone refuses, and the connection ends after a second.
- `ConnectionSupervisionTimeout = 400` in the section [LE]: a Bluetooth LE connection this machine makes bears gaps of 4 seconds instead of 420 ms, so the controller can commission a device with a weak signal.

It first shows what it changes and asks. `--yes` does not ask; without a terminal and without `--yes` nothing is changed. `--dry-run` only shows, and needs no root. The restart disconnects the Bluetooth devices that are connected to the machine, keyboards and headphones too. When both settings are in place already, nothing is written and nothing is restarted.

Everything else in the file stays as it is. Above each line the command writes a comment that says so and holds the line that was there before. `undo` goes by these comments: it puts back exactly these lines and leaves alone what somebody else changed since. The file as it was before is kept beside it as main.conf.before-matter-rs; `undo` deletes that copy when the file is as before.

`show` says which of the settings are in place; it changes nothing and needs no root.

The command does not talk to the matter-rs service. Neither the service nor the package runs it, and removing the package does not take the settings back: run `undo` before.

Exit codes: 0 when the file is as asked for, also when there was nothing to do, and after `show` and `--dry-run`; 1 when nothing was changed (not root, answered with no, no terminal, a file BlueZ cannot read) or BlueZ could not be restarted; 2 on wrong usage, on another system than Linux and in a build without the feature. On a machine without systemd BlueZ is not restarted; the command says so and ends with 0.";

#[cfg(feature = "ble")]
#[derive(Debug, Subcommand)]
enum BluetoothCommand {
    /// Make the two settings and restart `BlueZ`, after a question.
    Setup(BluetoothChange),
    /// Take back what `setup` changed and restart `BlueZ`, after a question.
    Undo(BluetoothChange),
    /// Say which of the settings are in place.
    Show,
}

/// The options of `bluetooth setup` and `bluetooth undo`.
#[cfg(feature = "ble")]
#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "read where BlueZ is")
)]
#[derive(Debug, Clone, Copy, clap::Args)]
struct BluetoothChange {
    /// Do not ask.
    #[arg(long)]
    yes: bool,
    /// Show what would change and change nothing.
    #[arg(long)]
    dry_run: bool,
}

/// The long help of `groups`.
#[cfg(all(feature = "role-controller", feature = "groups"))]
const GROUPS_ABOUT: &str = "Keep and switch the groups of the controller of the running service.

A group is a set of endpoints of the controller's nodes that one message switches: the lamps of a room go on at the same moment instead of one after the other. The controller makes the group on every member device (a key of its own for the group, the membership of the endpoint, and the right of the group to operate exactly that endpoint) and sends `on`, `off`, `toggle` and `level` to it.

A group is named by its id or by its topic name, as `list` prints them. A member is an endpoint of a node; `add` without --endpoint takes every endpoint of the node that serves groups.

Every member is `done`, `pending` or `refused`. A device that is off when a member is added or removed is given the change when it is back, also after a restart of the service; until then the member is `pending` and the answer says why. A device without the Groups cluster, or without room for another group, is `refused` with the reason and keeps nothing of the group; the other members are not concerned.

After a member was removed the group has a new key, so that the device that left cannot follow it any more. The members that stay are given the new key at once; one that is off does not hear the group until it is back, and is `pending` until then.

Nobody answers a message for a group. `on`, `off`, `toggle` and `level` say that the message was sent and which members are not ready to hear it; what the devices did is what they report, at each node (`matter-rs nodes show`).

How it works: as `matter-rs nodes` does, over the Unix socket control.sock in the state directory of the service, which only the user of the service and root can open. It needs `mode = \"controller\"`. The management API offers the same operations under /api/v1/controller/groups, and MQTT the commands under <name>/set/groups/<group>/.";

#[cfg(all(feature = "role-controller", feature = "groups"))]
#[derive(Debug, Subcommand)]
enum GroupsCommand {
    /// List the groups with their members and where each member stands.
    List,
    /// Print one group.
    Show {
        /// The id or the topic name of the group, as `list` prints them.
        #[arg(value_name = "GROUP")]
        group: String,
    },
    /// Create a group without members.
    Create {
        /// The name of the group, up to 64 characters.
        #[arg(value_name = "NAME")]
        name: String,
        /// The name of the group in MQTT topics: one topic level. Without it the name is
        /// made from the name of the group.
        #[arg(long, value_name = "NAME")]
        topic: Option<String>,
        /// Take no `set` messages for the group.
        #[arg(long)]
        read_only: bool,
    },
    /// Change the name, the topic name or the `set` switch of a group. No device is
    /// concerned.
    Change {
        /// The id or the topic name of the group.
        #[arg(value_name = "GROUP")]
        group: String,
        /// The new name, up to 64 characters.
        #[arg(long, value_name = "TEXT")]
        name: Option<String>,
        /// The new name in MQTT topics: one topic level.
        #[arg(long, value_name = "NAME")]
        topic: Option<String>,
        /// Take `set` messages for the group, or not.
        #[arg(long, value_name = "on|off", value_parser = on_off_argument)]
        set: Option<bool>,
    },
    /// Delete a group, after a confirmation: every member device drops it.
    Delete {
        /// The id or the topic name of the group.
        #[arg(value_name = "GROUP")]
        group: String,
        /// How many seconds to wait for the devices, up to 120.
        #[arg(long, value_name = "SECONDS", default_value_t = 15, value_parser = clap::value_parser!(u64).range(0..=120))]
        wait: u64,
        /// Do not ask for the confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Make endpoints of a node members of a group.
    Add {
        /// The id or the topic name of the group.
        #[arg(value_name = "GROUP")]
        group: String,
        /// The node id.
        #[arg(value_name = "NODE")]
        node: u64,
        /// The endpoint. Without it: every endpoint of the node that serves groups.
        #[arg(long, value_name = "ENDPOINT")]
        endpoint: Option<u16>,
        /// How many seconds to wait for the device, up to 120.
        #[arg(long, value_name = "SECONDS", default_value_t = 15, value_parser = clap::value_parser!(u64).range(0..=120))]
        wait: u64,
    },
    /// Take endpoints of a node out of a group. The group gets a new key, which its other
    /// members are given.
    Remove {
        /// The id or the topic name of the group.
        #[arg(value_name = "GROUP")]
        group: String,
        /// The node id.
        #[arg(value_name = "NODE")]
        node: u64,
        /// The endpoint. Without it: every member endpoint of the node.
        #[arg(long, value_name = "ENDPOINT")]
        endpoint: Option<u16>,
        /// How many seconds to wait for the devices, up to 120.
        #[arg(long, value_name = "SECONDS", default_value_t = 15, value_parser = clap::value_parser!(u64).range(0..=120))]
        wait: u64,
    },
    /// Switch the members of a group on.
    On {
        /// The id or the topic name of the group.
        #[arg(value_name = "GROUP")]
        group: String,
    },
    /// Switch the members of a group off.
    Off {
        /// The id or the topic name of the group.
        #[arg(value_name = "GROUP")]
        group: String,
    },
    /// Switch every member of a group to its other state.
    Toggle {
        /// The id or the topic name of the group.
        #[arg(value_name = "GROUP")]
        group: String,
    },
    /// Set the level of the members of a group; a member that is off switches on.
    Level {
        /// The id or the topic name of the group.
        #[arg(value_name = "GROUP")]
        group: String,
        /// The level, 1 to 254.
        #[arg(value_name = "LEVEL", value_parser = clap::value_parser!(u8).range(1..=254))]
        level: u8,
    },
}

/// The long help of `thread`; `$radio` is what it says about a radio of this machine.
#[cfg(feature = "thread")]
macro_rules! thread_about {
    ($radio:literal) => {
        concat!(
            "Keep the Thread networks of the controller of the running service.

A Thread device joins a Thread network when it is commissioned: the controller hands it the dataset of that network over Bluetooth. These commands keep the datasets of the networks you have. `import` takes the dataset of a network as a border router gives it out, in hexadecimal (for example `ot-ctl dataset active -x`, or the app of the border router); `list` and `show` print what is known, `forget` drops a network (the one the radio of this machine is on only after a question, which `--yes` answers), `default` chooses the network a device is given when its commissioning names none (the first one imported, until you choose). `routers` looks for the border routers that announce themselves on the local network and says which known network each one is on. `matter-rs nodes commission --thread-network <name>` gives a device a certain network.

The dataset holds the key of the network: whoever has it can join the network. It is never an argument, where every user of the machine could read it in the process list. `import` asks for it on the terminal without showing it; when standard input is no terminal it reads the dataset from there, and `--file` reads it from a file (`-` is standard input). The service keeps it in its state directory, readable by the user of the service only, and never gives it out again: `show` prints the names, the channel and the ids of a network, which every border router announces, and of its keys only whether they are there.

",
            $radio,
            "

How it works: as `matter-rs nodes` does, over the Unix socket control.sock in the state directory of the service, which only the user of the service and root can open. It needs `mode = \"controller\"` and a `[thread]` section in the configuration. The management API offers the same operations under /api/v1/controller/thread.

With --json the answer is printed as one JSON object on standard output; a failure is `{\"error\": {\"code\": ..., \"message\": ...}}` and the message also goes to standard error.

Exit codes: 0 when the service did it; 1 when no controller runs on the state directory or the request failed; 2 on wrong usage, on Windows and in a build without the feature; 130 after Ctrl-C at the prompt for the dataset."
        )
    };
}

#[cfg(all(feature = "thread", not(feature = "thread-radio")))]
const THREAD_ABOUT: &str = thread_about!(
    "The service has no Thread radio and forms no network. A device on a Thread network is reached through a border router of that network on the same local network as the service."
);

#[cfg(feature = "thread-radio")]
const THREAD_ABOUT: &str = thread_about!(
    "A device on a Thread network is reached through a border router of that network on the same local network as the service. That can be the border router of somebody else, or this machine with a radio stick of its own (a build with the Cargo feature `thread-radio`, a `[thread.radio]` table and the border router agent of the package `matter-rs-otbr`): `radio` prints the state of that radio, `form` lets it form a new network, `join` lets it join a network that is known, `leave` takes it off its network. Nothing is formed by itself: `form` shows the networks the radio hears and the border routers on the local network and asks before it changes anything, `leave` asks too, and `--yes` answers for scripts. A network the radio formed is kept like an imported one and becomes the default network. `agent` is not for people: the unit of the border router agent starts the agent with it."
);

#[cfg(feature = "thread")]
#[derive(Debug, Subcommand)]
enum ThreadCommand {
    /// List the Thread networks the controller knows.
    List,
    /// Print one Thread network: its names, channel and ids, and whether its keys are
    /// there. The keys themselves are never printed.
    Show {
        /// The name of the network, as `list` prints it.
        #[arg(value_name = "NAME")]
        name: String,
    },
    /// Take the dataset of a Thread network in. The dataset is asked for or read from
    /// standard input or a file, never given as an argument.
    Import {
        /// Read the dataset from this file; `-` is standard input.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
        /// The name the network is known under, up to 32 bytes. Without it: the network
        /// name of the dataset, or the name the network has here already.
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Make the network the default.
        #[arg(long)]
        default: bool,
    },
    /// Forget a Thread network. Devices that joined it stay on it. The network the radio of
    /// this machine is on is forgotten only after a confirmation.
    Forget {
        /// The name of the network.
        #[arg(value_name = "NAME")]
        name: String,
        /// Forget the network without asking, also the one the radio is on.
        #[arg(long)]
        yes: bool,
    },
    /// Make a Thread network the default: the one a device is given when its commissioning
    /// names none.
    Default {
        /// The name of the network.
        #[arg(value_name = "NAME")]
        name: String,
    },
    /// Look for the border routers that announce themselves on the local network.
    Routers {
        /// How many seconds to listen, up to 30.
        #[arg(long, value_name = "SECONDS", default_value_t = 3, value_parser = clap::value_parser!(u64).range(1..=30))]
        window: u64,
    },
    /// Print the state of the Thread radio of this machine (Cargo feature `thread-radio`):
    /// whether its border router agent runs and why not, its role, its network and its
    /// neighbours.
    #[cfg(feature = "thread-radio")]
    Radio,
    /// Form a new Thread network with the radio of this machine. The command first shows
    /// the networks the radio hears and the border routers on the local network, then asks.
    /// The new network is kept and becomes the default network.
    #[cfg(feature = "thread-radio")]
    Form {
        /// The name the network is known under, up to 32 bytes. Without it: its network
        /// name.
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// The network name the Thread network announces, up to 16 bytes.
        #[arg(long, value_name = "NAME", default_value = control::protocol::DEFAULT_THREAD_NETWORK_NAME)]
        network_name: String,
        /// The channel, 11 to 26. Without it the radio chooses one.
        #[arg(long, value_name = "CHANNEL", value_parser = clap::value_parser!(u8).range(11..=26))]
        channel: Option<u8>,
        /// How many seconds to listen for border routers before asking, up to 30.
        #[arg(long, value_name = "SECONDS", default_value_t = 3, value_parser = clap::value_parser!(u64).range(1..=30))]
        window: u64,
        /// Form the network without looking around and without asking.
        #[arg(long)]
        yes: bool,
    },
    /// Let the radio of this machine join a Thread network the controller knows.
    #[cfg(feature = "thread-radio")]
    Join {
        /// The name of the network, as `list` prints it. Without it: the default network.
        #[arg(value_name = "NAME")]
        name: Option<String>,
    },
    /// Let the radio of this machine leave its Thread network, after a confirmation. The
    /// radio forgets the network; a network the controller knows stays known.
    #[cfg(feature = "thread-radio")]
    Leave {
        /// The network to leave, as `list` prints it. A radio that is on another one stays
        /// on it. Without it: the network the radio is on.
        #[arg(value_name = "NAME")]
        name: Option<String>,
        /// Leave without asking.
        #[arg(long)]
        yes: bool,
    },
    /// Start the border router agent with what `[thread.radio]` says. This is the command
    /// the unit of the agent runs; it does not talk to the service.
    #[cfg(feature = "thread-radio")]
    Agent {
        /// The agent to start.
        #[arg(long, value_name = "PATH")]
        agent: Option<PathBuf>,
        /// Print the agent and its arguments, one a line, and start nothing.
        #[arg(long)]
        print: bool,
    },
}

/// The long help of `nodes`.
#[cfg(feature = "role-controller")]
const NODES_ABOUT: &str = "Operate the controller of the running service.

With `mode = \"controller\"` in the configuration the node also holds a fabric of its own and commissions Matter devices into it. These commands talk to the running service: `discover` looks for commissionable devices on the network, `commission` adds one with its pairing code, `list` and `show` print what the controller knows about its nodes, `label` names one, `remove` takes one out again, `status` prints the controller's state and capacity.

The pairing code is never an argument, where every user of the machine could read it in the process list. `commission` asks for it on the terminal without showing it; when standard input is no terminal it reads the code from there, and `--code-file` reads it from a file (`-` is standard input). It takes the 11 or 21 digits of the manual code or the text of the QR code (MT:...). The steps are printed as they happen; Ctrl-C cancels the commissioning and leaves the device commissionable. The controller commissions one device at a time.

A device whose attestation is not accepted is not commissioned; the answer names the findings. `controller.attestation` in the configuration says which roots are trusted and which findings a development device may have.

`remove` asks the device to drop the controller's fabric and deletes the node in any case. When the device cannot be told, it says so: the device then still holds the fabric until it is reset.

`window open` opens a commissioning window on a device of the controller, so that another ecosystem can add it as well, and prints the pairing codes of that window: the manual code and the text of the QR code. They are made for this one window, are printed this once and are stored nowhere; the window closes by itself after 15 minutes (`--minutes`, 3 to 15) or with `window close`. `admins list` reads from the device which administrators it has, this controller among them; `admins remove` takes another one off the device after a confirmation that names it (`--yes` skips the question), and never the controller itself.

`update list` shows for every node the version it runs and the firmware update that was found for it; `update check` asks the ledger of the Connectivity Standards Alliance and reads the folder of update files now. Nothing is installed by itself: `update install NODE --version NUMBER` installs the update found for one node, and only then is its file downloaded; the version is named so that nothing else is installed than what was looked at. It prints the steps and ends with 0 when the device runs the new version. There is one update at a time. `update cancel` ends it, until the device was told to apply it. `update status` shows what is in progress and how the last update of a node ended. Where updates come from is configured in `[controller.updates]`.

`radio open` lets a machine lend its Bluetooth radio to a controller that has none where the new device is: a laptop or a small board next to the device runs `matter-ble-proxy` (from PyPI) with the address this command prints, and `discover` and `commission --over bluetooth` then go through that machine's radio. The address ends in a secret made for this opening; it is printed this once, stored nowhere, and worth nothing after 15 minutes (`--minutes`, 1 to 60), after `radio close`, after another `radio open` and after a restart of the service. A machine that is in stays connected until `radio close`. It needs `[bluetooth.proxy]` in the configuration and a build with the Cargo feature `ble-proxy`.

How it works: `matter-rs run` in controller mode listens on the Unix socket control.sock in its state directory, which only the user of the service and root can open. Run the command as one of them. The state directory is taken from the configuration file; name it with --state-dir when the command's environment differs from the service's. The management API offers the same operations under /api/v1/controller.

With --json the answer is printed as one JSON object on standard output; a failure is `{\"error\": {\"code\": ..., \"message\": ...}}` and the message also goes to standard error.

Not available on Windows, which has no such socket, and in a build without the Cargo feature `role-controller`.

Exit codes: 0 when the service did it; 1 when no controller runs on the state directory or the request failed; 2 on wrong usage, on Windows and in a build without the feature; 130 after Ctrl-C at the prompt for the pairing code.";

#[cfg(feature = "role-controller")]
#[derive(Debug, Subcommand)]
enum NodesCommand {
    /// Print the controller's state: whether it runs, its fabric, how many nodes it holds,
    /// the trust roots and what went wrong.
    Status,
    /// Look for commissionable devices on the network and, where the service has Bluetooth,
    /// over Bluetooth.
    Discover {
        /// Where to look: on the network, over Bluetooth or both. Without it: both where
        /// the service has Bluetooth switched on, the network otherwise.
        #[arg(long, value_name = "WHERE", value_parser = parse_over)]
        over: Option<control::protocol::Over>,
        #[arg(long, value_name = "SECONDS", help = discover_window_help(), value_parser = clap::value_parser!(u64).range(1..=60))]
        window: Option<u64>,
        /// Only devices with this discriminator (0 to 4095).
        #[arg(long, value_name = "NUMBER", value_parser = clap::value_parser!(u16).range(0..=4095))]
        discriminator: Option<u16>,
        /// Only devices of this vendor.
        #[arg(long, value_name = "ID")]
        vendor_id: Option<u16>,
        /// Only devices with this product id.
        #[arg(long, value_name = "ID")]
        product_id: Option<u16>,
    },
    /// Commission a device with its pairing code, which is asked for or read from standard
    /// input or a file, never given as an argument.
    Commission {
        /// Read the pairing code from this file; `-` is standard input.
        #[arg(long, value_name = "PATH")]
        code_file: Option<PathBuf>,
        /// Where to look for the device: on the network, over Bluetooth or both. Without
        /// it: both where the service has Bluetooth switched on, the network otherwise.
        #[arg(long, value_name = "WHERE", value_parser = parse_over)]
        over: Option<control::protocol::Over>,
        /// The Wi-Fi network a device found over Bluetooth is given, by its name (SSID),
        /// instead of the one in `[controller.wifi]`. Its password is asked for, or read
        /// with `--wifi-password-file`; it is never an argument.
        #[arg(long, value_name = "NAME")]
        wifi_ssid: Option<String>,
        /// Read the password of the `--wifi-ssid` network from this file; `-` is standard
        /// input. An empty file is an open network.
        #[arg(long, value_name = "PATH", requires = "wifi_ssid")]
        wifi_password_file: Option<PathBuf>,
        /// The Thread network a device found over Bluetooth is given, by the name `matter-rs
        /// thread list` prints, instead of the default network.
        #[cfg(feature = "thread")]
        #[arg(long, value_name = "NAME")]
        thread_network: Option<String>,
        /// The label the node gets, up to 64 characters.
        #[arg(long, value_name = "TEXT")]
        label: Option<String>,
        /// The name of the node in MQTT topics: one topic level. Without it the name is
        /// made from the label, or is `node-<id>`.
        #[arg(long, value_name = "NAME")]
        topic: Option<String>,
        /// Do not mirror the node to MQTT.
        #[arg(long)]
        no_mirror: bool,
        /// Mirror the node without taking `set` messages for it.
        #[arg(long)]
        read_only: bool,
        /// Bridge every part of the device on to the ecosystems this node is paired with.
        #[arg(long)]
        bridge_all: bool,
    },
    /// Print or change how a node is shown to the outside: its name in MQTT topics,
    /// whether it is mirrored there and takes `set` messages, and which of its parts are
    /// bridged on. Without an option the settings, the parts and the endpoints that are no
    /// part are printed.
    Expose {
        /// The node id.
        #[arg(value_name = "NODE")]
        node: u64,
        /// The name of the node in MQTT topics: one topic level.
        #[arg(long, value_name = "NAME")]
        topic: Option<String>,
        /// Mirror the node to MQTT, or not.
        #[arg(long, value_name = "on|off", value_parser = on_off_argument)]
        mirror: Option<bool>,
        /// Take `set` messages for the node, or not.
        #[arg(long, value_name = "on|off", value_parser = on_off_argument)]
        set: Option<bool>,
        /// The parts to bridge on: `all`, `none`, or endpoint numbers separated by commas.
        #[arg(long, value_name = "all|none|ENDPOINTS", value_parser = bridge_argument)]
        bridge: Option<control::protocol::BridgedArg>,
    },
    /// List the nodes of the controller.
    List,
    /// Print one node: its structure and the last value of every attribute.
    Show {
        /// The node id, as `list` prints it.
        #[arg(value_name = "NODE")]
        node: u64,
    },
    /// Set the label of a node, or clear it when no text is given.
    Label {
        /// The node id.
        #[arg(value_name = "NODE")]
        node: u64,
        /// The new label, up to 64 characters.
        #[arg(value_name = "TEXT")]
        label: Option<String>,
    },
    /// Remove a node: the device is asked to drop the controller's fabric, and the node is
    /// deleted whether it answers or not.
    Remove {
        /// The node id.
        #[arg(value_name = "NODE")]
        node: u64,
        /// How many seconds to wait for the device, up to 300.
        #[arg(long, value_name = "SECONDS", default_value_t = 30, value_parser = clap::value_parser!(u64).range(0..=300))]
        wait: u64,
    },
    /// Open or close a commissioning window on a node, so that another ecosystem can add
    /// the device as well.
    Window {
        #[command(subcommand)]
        command: NodeWindowCommand,
    },
    /// List the administrators of a node, or remove another administrator from it.
    Admins {
        #[command(subcommand)]
        command: NodeAdminsCommand,
    },
    /// Let a machine lend its Bluetooth radio to the controller, or stop that.
    Radio {
        #[command(subcommand)]
        command: NodeRadioCommand,
    },
    /// Find firmware updates for the nodes and install one.
    Update {
        #[command(subcommand)]
        command: NodeUpdateCommand,
    },
}

#[cfg(feature = "role-controller")]
#[derive(Debug, Subcommand)]
enum NodeUpdateCommand {
    /// List the nodes with the version each runs and the update that was found for it,
    /// and say what the ledger and the folder of update files gave.
    List,
    /// Ask the ledger and read the folder of update files now, for one node or for all.
    /// Nothing is downloaded and nothing is installed.
    Check {
        /// The node id; every node without it.
        #[arg(value_name = "NODE")]
        node: Option<u64>,
    },
    /// Print the update of one node: what was found, what is in progress, how the last
    /// update ended.
    Status {
        /// The node id.
        #[arg(value_name = "NODE")]
        node: u64,
    },
    /// Install the update that was found for a node. The version is named, so that nothing
    /// else is installed than what was looked at; it is refused unless it is the version
    /// found. The steps are printed as they happen.
    Install {
        /// The node id.
        #[arg(value_name = "NODE")]
        node: u64,
        /// The version to install: the number `update list` prints.
        #[arg(long, value_name = "NUMBER")]
        version: u32,
        /// Start the update and do not follow it.
        #[arg(long)]
        no_wait: bool,
    },
    /// Cancel the update of a node. Once the device was told to apply the update, it
    /// cannot be cancelled any more.
    Cancel {
        /// The node id.
        #[arg(value_name = "NODE")]
        node: u64,
    },
}

#[cfg(feature = "role-controller")]
#[derive(Debug, Subcommand)]
enum NodeRadioCommand {
    /// Let machines in that lend their Bluetooth radio, and print the address to give to
    /// `matter-ble-proxy` on such a machine, once. The address ends in a secret that is
    /// made for this opening.
    Open {
        /// For how many minutes machines are let in, 1 to 60. One that is in stays.
        #[arg(long, value_name = "MINUTES", default_value_t = 15, value_parser = clap::value_parser!(u64).range(1..=60))]
        minutes: u64,
    },
    /// Let no machine in any more and end the connections of those that are in.
    Close,
}

#[cfg(feature = "role-controller")]
#[derive(Debug, Subcommand)]
enum NodeWindowCommand {
    /// Open a commissioning window on the device and print its pairing codes, once. The
    /// codes are made for this window and end with it.
    Open {
        /// The node id.
        #[arg(value_name = "NODE")]
        node: u64,
        /// How many minutes the window stays open, 3 to 15.
        #[arg(long, value_name = "MINUTES", default_value_t = 15, value_parser = clap::value_parser!(u64).range(3..=15))]
        minutes: u64,
    },
    /// Close the commissioning window that is open on the device.
    Close {
        /// The node id.
        #[arg(value_name = "NODE")]
        node: u64,
    },
}

/// Reads `on` or `off`.
#[cfg(feature = "role-controller")]
fn on_off_argument(text: &str) -> Result<bool, String> {
    match text {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err(String::from("give `on` or `off`")),
    }
}

/// Reads which parts to bridge on: `all`, `none` or endpoint numbers separated by commas.
#[cfg(feature = "role-controller")]
fn bridge_argument(text: &str) -> Result<control::protocol::BridgedArg, String> {
    use control::protocol::BridgedArg;
    match text {
        "all" => Ok(BridgedArg::All),
        "none" => Ok(BridgedArg::Endpoints(Vec::new())),
        list => {
            let mut endpoints = list
                .split(',')
                .map(|number| number.trim().parse::<u16>())
                .collect::<Result<Vec<u16>, _>>()
                .map_err(|_| {
                    String::from("give `all`, `none` or endpoint numbers separated by commas")
                })?;
            endpoints.sort_unstable();
            endpoints.dedup();
            Ok(BridgedArg::Endpoints(endpoints))
        }
    }
}

/// Reads a fabric id as the list prints it: hexadecimal digits.
#[cfg(feature = "role-bridge")]
fn fabric_id_argument(text: &str) -> Result<u64, String> {
    fabrics::parse_fabric_id(text)
        .ok_or_else(|| String::from("a fabric id is 1 to 16 hexadecimal digits"))
}

#[cfg(feature = "role-controller")]
#[derive(Debug, Subcommand)]
enum NodeAdminsCommand {
    /// List the administrators the device has now: this controller and every other one.
    List {
        /// The node id.
        #[arg(value_name = "NODE")]
        node: u64,
    },
    /// Remove another administrator from the device, after a confirmation. This
    /// controller's own entry is refused: `nodes remove` takes the controller off a device.
    Remove {
        /// The node id.
        #[arg(value_name = "NODE")]
        node: u64,
        /// The fabric index of the administrator, as `admins list` prints it.
        #[arg(value_name = "INDEX", value_parser = clap::value_parser!(u8).range(1..=254))]
        fabric_index: u8,
        /// Remove only when the entry has this vendor id. Without it, the vendor id the
        /// device lists now is taken.
        #[arg(long, value_name = "ID")]
        vendor_id: Option<u16>,
        /// Remove only when the entry has this fabric id (hexadecimal, as the list prints
        /// it). Without it, the fabric id the device lists now is taken.
        #[arg(long, value_name = "HEX", value_parser = fabric_id_argument)]
        fabric_id: Option<u64>,
        /// Do not ask for the confirmation.
        #[arg(long)]
        yes: bool,
    },
}

#[cfg(feature = "self-update")]
#[derive(Debug, Subcommand)]
enum SelfUpdateCommand {
    /// Show whether the node takes updates of matter-rs, what is going on, the offer that
    /// waits for a confirmation, how the last attempt ended and what the update helper says.
    Status,
    /// Ask the providers the ecosystems named whether there is a newer release, now.
    Check,
    /// With `confirm = "local"`: install what is offered during the next minutes without a
    /// further confirmation. The window closes with the first installation.
    Allow {
        /// How long the window stays open, in minutes (1 to 1440). Without it: 15.
        #[arg(long, value_name = "MINUTES", value_parser = clap::value_parser!(u32).range(1..=1440))]
        minutes: Option<u32>,
    },
    /// With `confirm = "local"`: install the update that is offered and has this version.
    Install {
        /// The version, as `status` shows it: its text (`1.2.4`) or its number.
        #[arg(value_name = "VERSION")]
        version: String,
    },
    /// End what is under way (a question, a download, an image the update helper has not
    /// taken yet), forget the offer and close the window.
    Cancel,
}

/// The long help of `self-update`.
#[cfg(feature = "self-update")]
const SELF_UPDATE_ABOUT: &str = "Show what the running service does about updates of itself over Matter, and confirm or end one.

With `[self_update] enabled = true` and the update helper switched on (`sudo matter-rs-update enable`), the node is an OTA requestor: an ecosystem or another controller it is paired with can offer it a newer release of matter-rs. The service downloads an offered image, looks at it and hands it to the update helper, which checks its signature, installs it and goes back to the version before when the new one does not start. The service never changes its program itself, and only releases signed with the keys the helper was built with are installed.

`status` prints the installed version, whether the node takes updates and why not, the state of an update, the providers the ecosystems named, an offer that waits for a confirmation, how the last attempt ended, and what the update helper says. `check` asks the providers now instead of once a day.

Whose confirmation an installation needs is `self_update.confirm`. With \"administrator\", the default, the confirmation is given where the update is offered, in the ecosystem, and `allow` and `install` are refused here. With \"local\" nothing is installed unless it is confirmed here: `install <version>` installs the offer `status` shows, and asks the provider again first, so that nothing else is installed when the offer has changed by then; `allow` opens a window of some minutes in which whatever is offered is installed, and which closes with the first installation.

`cancel` ends what is under way in every state, forgets the offer and closes the window. Only an image the update helper has taken cannot be taken back; the command says so.

It works in bridge and in controller mode. The command finds the service like `matter-rs fabrics` does, through matter-rs.pid in the state directory: it leaves its request in self-update.request there, sends SIGURG, waits up to 10 seconds for self-update.result, prints what it says and removes it. Run it as root or as the user of the service. The management API offers the same under /api/v1/self-update.

Not available on Windows, which has no such signal.

Exit codes: 0 when the service did it; 1 when it refused, no service runs on the state directory or it did not answer; 2 on wrong usage, on Windows and in a build without the Cargo feature `self-update`. With --json a refusal is printed as {\"error\": {\"code\", \"message\"}} with one of the codes self_update_off, update_in_progress, no_provider, unknown_offer, confirmation_not_local, too_late, invalid_request and self_update_unavailable.";

#[cfg(feature = "role-bridge")]
#[derive(Debug, Subcommand)]
enum FabricsCommand {
    /// List the fabrics the bridge is in: one for each ecosystem it is paired with (Apple
    /// makes two), and the one of its own controller.
    List,
    /// Take the bridge out of a fabric, after a confirmation. The fabric of its own controller
    /// is refused.
    Remove {
        /// The index of the fabric, as `fabrics list` prints it.
        #[arg(value_name = "INDEX", value_parser = clap::value_parser!(u8).range(1..=254))]
        fabric_index: u8,
        /// Remove only when the fabric has this vendor id. Without it, the vendor id the
        /// service lists now is taken.
        #[arg(long, value_name = "ID")]
        vendor_id: Option<u16>,
        /// Remove only when the fabric has this fabric id (hexadecimal, as the list prints
        /// it). Without it, the fabric id the service lists now is taken.
        #[arg(long, value_name = "HEX", value_parser = fabric_id_argument)]
        fabric_id: Option<u64>,
        /// Do not ask for the confirmation.
        #[arg(long)]
        yes: bool,
    },
}

/// The long help of `fabrics`.
#[cfg(feature = "role-bridge")]
const FABRICS_ABOUT: &str = "Show the ecosystems the bridge of the running service is paired with, and take it out of one.

Every ecosystem the bridge is paired with put it into a fabric, and the number of fabrics is limited. `list` prints for each one its index, the vendor id of the ecosystem with its name where that is known for certain (Amazon, Google, Apple, Home Assistant), the fabric id, whether it is the fabric of this service's own controller, and the label the ecosystem gave it. Apple makes two fabrics for one home: Apple Home and Apple Keychain. No key and no code is printed; the bridge has none to show.

`remove` takes the bridge out of the fabric with the index the list shows, after a question that names it (`--yes` skips the question). The service checks the vendor id and the fabric id again and refuses when the index stands for another fabric by then. The ecosystem is not told: it may go on showing the devices as unreachable until the bridge is removed in its app as well. After the last ecosystem is removed the bridge is not commissioned any more and opens its commissioning window by itself. The fabric of the service's own controller is never removed.

It works in bridge and in controller mode. The command finds the service like `matter-rs commissioning` does, through matter-rs.pid in the state directory: it leaves its request in fabrics.request there, sends SIGURG, waits up to 10 seconds for fabrics.result, prints what it says and removes it. Run it as root or as the user of the service. SIGURG without a request does nothing. The management API offers the same under /api/v1/pairing/fabrics.

Not available on Windows, which has no such signal.

Exit codes: 0 when the service did it; 1 when it refused, nobody confirmed, no service runs on the state directory or it did not answer; 2 on wrong usage and on Windows. With --json a refusal is printed as {\"error\": {\"code\", \"message\"}} with one of the codes confirmation_missing, unknown_fabric, fabric_changed, own_fabric and fabrics_unavailable.";

#[derive(Debug, Subcommand)]
enum CommissioningCommand {
    /// Open a commissioning window, so that a further controller can join the node. A window
    /// that is open already is replaced.
    Open {
        /// How many seconds the window stays open, 180 to 900.
        #[arg(long, value_name = "SECONDS", default_value_t = 900)]
        duration: u64,
    },
    /// Close the commissioning window. Does nothing when none is open.
    Close,
}

/// The long help of `commissioning`.
const COMMISSIONING_ABOUT: &str = "Open or close the commissioning window of the running service.

A node that is commissioned keeps its commissioning window closed. To add a further controller (a second ecosystem), open a window with `matter-rs commissioning open` and pair within its time. The window is a basic one: the controller joins with the setup code of the bridge, the one `matter-rs pairing-info` prints. No new code comes into being, and this command prints none. The window closes by itself when its time is over or a commissioning completes; `matter-rs commissioning close` closes it at once. Opening while a window is open replaces that window (also one a controller opened), so that the time counts from now.

How it works: `matter-rs run` writes its process id to matter-rs.pid in its state directory. `open` and `close` leave what they ask for in commissioning.request there, with a token of their own, and send SIGUSR1 or SIGUSR2 to the service; the service writes the token and what the node did to commissioning.result, and the command waits for the result with its token (5 seconds) and prints it. A signal without a request file is answered there too, without a token; one command at a time. Run the command as root or as the user of the service: it has to read and write the state directory and signal the service. It only signals a process that runs as the owner of matter-rs.pid, which in turn has to belong to the owner of the state directory; anything else is refused with exit code 1 and no signal is sent. The state directory is taken from the configuration file; when the command's environment differs from the service's (another user, a password read from an environment variable), name it with --state-dir instead.

The signals work without the command: `systemctl kill -s USR1 matter-rs` opens a window for 900 seconds, `systemctl kill -s USR2 matter-rs` closes it. The service logs every request with its route and duration, and the MQTT adapter shows the state on <name>/status/commissioning/window_open. With `commissioning_set = true` in an MQTT adapter table the window is also opened and closed from the broker.

Not available on Windows, which has no such signals and no service.

Exit codes: 0 when the service did it (also when there was no window to close); 1 when no service runs on the state directory, it could not be signalled, it did not answer, or the node refused; 2 on wrong usage and on Windows.";

#[derive(Debug, Subcommand)]
enum MqttCommand {
    /// Write the devices of `Zigbee2MQTT` into a devices file (Cargo feature `z2m-import`); see
    /// --help.
    #[command(name = "import-z2m", long_about = IMPORT_ABOUT)]
    ImportZ2m(ImportArgs),
}

/// The long help of `mqtt import-z2m`.
const IMPORT_ABOUT: &str = "Write the devices of Zigbee2MQTT into a devices file.

Reads the device list Zigbee2MQTT retains on <base topic>/bridge/devices from the broker of the configured MQTT adapter (with its credentials and TLS settings) and writes a [devices.<id>] table for every device whose exposes map to a supported device kind. Each table carries a comment that says what was mapped. Devices that cannot be mapped are not written; they are listed with the reason.

The file is yours afterwards: when it exists, the import only appends the tables of devices it does not have yet and never changes or removes a line. Devices that are gone from Zigbee2MQTT and tables that differ from what Zigbee2MQTT exposes now are only reported. The id of a table is made from the IEEE address of the device, so a rename in Zigbee2MQTT does not make a second device.

The configuration includes the file with the top-level key devices_file. The report goes to standard output.

Exit codes: 0 when the import ran (also when some devices could not be mapped); 1 when it failed (invalid configuration, broker not reachable, no device list on the topic, a devices file that cannot be read or appended to); 2 on wrong usage or in a build without the feature.";

/// The options of `mqtt import-z2m`.
#[derive(Debug, clap::Args)]
struct ImportArgs {
    /// The base topic of `Zigbee2MQTT`, one topic level.
    #[arg(long, value_name = "TOPIC", default_value = "zigbee2mqtt")]
    base_topic: String,
    /// The devices file to write or append to. Without it: the file the configuration names
    /// with `devices_file`, else `devices.toml` next to the configuration file.
    #[arg(long, value_name = "PATH")]
    output: Option<PathBuf>,
    /// The id of the MQTT adapter whose broker `Zigbee2MQTT` is on. Needed only when the
    /// configuration has several.
    #[arg(long, value_name = "ID")]
    adapter: Option<String>,
    /// How many seconds to wait for the device list.
    #[arg(long, value_name = "SECONDS", default_value_t = 10)]
    timeout: u64,
    /// How controllers see the devices with several parts that the import adds: as one composed
    /// device (`composed`), or as one device per part (`split`, writes `layout = "split"`).
    /// Tables already in the file keep their layout.
    #[arg(long, value_enum, default_value_t = ImportLayout::Composed)]
    layout: ImportLayout,
}

/// The `--layout` of `mqtt import-z2m`: the values of a device's `layout` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum ImportLayout {
    /// One device with a part per kind.
    Composed,
    /// One device per part.
    Split,
}

fn main() -> ExitCode {
    #[cfg(all(
        feature = "role-controller",
        feature = "thread",
        feature = "ble",
        feature = "self-update"
    ))]
    let cli = Cli::parse();
    // A build without the controller, Thread networks or Bluetooth has nothing of the command
    // that operates them, not even its name; it still answers with the reason instead of as
    // an unknown command.
    #[cfg(not(all(
        feature = "role-controller",
        feature = "thread",
        feature = "ble",
        feature = "self-update"
    )))]
    let cli = Cli::try_parse().unwrap_or_else(|error| {
        if error.kind() == ErrorKind::InvalidSubcommand {
            #[cfg(not(feature = "role-controller"))]
            if std::env::args().any(|argument| argument == "nodes") {
                eprintln!(
                    "error: this build has no controller (feature `role-controller`); \
                     `matter-rs nodes` needs a build that has it"
                );
                std::process::exit(i32::from(EXIT_USAGE));
            }
            #[cfg(not(feature = "thread"))]
            if std::env::args().any(|argument| argument == "thread") {
                eprintln!(
                    "error: this build keeps no Thread networks (feature `thread`); `matter-rs \
                     thread` needs a build that has it"
                );
                std::process::exit(i32::from(EXIT_USAGE));
            }
            #[cfg(not(feature = "self-update"))]
            if std::env::args().any(|argument| argument == "self-update") {
                eprintln!(
                    "error: this build takes no updates of itself (feature `self-update`); \
                     `matter-rs self-update` needs a build that has it"
                );
                std::process::exit(i32::from(EXIT_USAGE));
            }
            #[cfg(not(feature = "ble"))]
            if std::env::args().any(|argument| argument == "bluetooth") {
                eprintln!(
                    "error: this build has no Bluetooth (feature `ble`); `matter-rs bluetooth` \
                     needs a build that has it"
                );
                std::process::exit(i32::from(EXIT_USAGE));
            }
        }
        error.exit()
    });
    match cli.command {
        Command::Init { output, force } => init(output.or(cli.config), force),
        Command::Validate { path } => {
            if path.is_some() && cli.config.is_some() {
                Cli::command()
                    .error(
                        ErrorKind::ArgumentConflict,
                        "give the file either as PATH or with --config, not both",
                    )
                    .exit();
            }
            validate(path.or(cli.config))
        }
        Command::PairingInfo { path } => {
            if path.is_some() && cli.config.is_some() {
                Cli::command()
                    .error(
                        ErrorKind::ArgumentConflict,
                        "give the file either as PATH or with --config, not both",
                    )
                    .exit();
            }
            pairing_info(path.or(cli.config))
        }
        Command::Run => match config_path(cli.config) {
            Ok(path) => service::run(&path),
            Err(message) => fail(&message),
        },
        Command::Features => {
            for feature in enabled_features() {
                println!("{feature}");
            }
            ExitCode::SUCCESS
        }
        Command::Schema { markdown } => schema(markdown),
        Command::Mqtt {
            command: MqttCommand::ImportZ2m(args),
        } => import_z2m(cli.config, &args),
        Command::Commissioning { state_dir, command } => {
            let action = match command {
                CommissioningCommand::Open { duration } => {
                    match commissioning::Action::open(duration) {
                        Ok(action) => action,
                        Err(message) => Cli::command()
                            .error(ErrorKind::ValueValidation, format!("--duration: {message}"))
                            .exit(),
                    }
                }
                CommissioningCommand::Close => commissioning::Action::Close,
            };
            commissioning_window(cli.config, state_dir, action)
        }
        #[cfg(feature = "role-bridge")]
        Command::Fabrics {
            state_dir,
            json,
            command,
        } => node_fabrics(cli.config, state_dir, json, &command),
        #[cfg(feature = "role-controller")]
        Command::Nodes {
            state_dir,
            json,
            command,
        } => nodes(cli.config, state_dir, json, command),
        #[cfg(feature = "thread")]
        Command::Thread {
            state_dir,
            json,
            command,
        } => thread(cli.config, state_dir, json, command),
        #[cfg(feature = "self-update")]
        Command::SelfUpdate {
            state_dir,
            json,
            command,
        } => own_updates(cli.config, state_dir, json, command),
        #[cfg(all(feature = "role-controller", feature = "groups"))]
        Command::Groups {
            state_dir,
            json,
            command,
        } => groups(cli.config, state_dir, json, command),
        #[cfg(feature = "ble")]
        Command::Bluetooth { command } => bluetooth(&command),
    }
}

/// Makes, takes back or shows the settings of `BlueZ`.
#[cfg(all(feature = "ble", target_os = "linux"))]
fn bluetooth(command: &BluetoothCommand) -> ExitCode {
    use bluetooth_setup::{Action, How};

    let how = |change: &BluetoothChange| How {
        yes: change.yes,
        dry_run: change.dry_run,
    };
    bluetooth_setup::run(match command {
        BluetoothCommand::Setup(change) => Action::Setup(how(change)),
        BluetoothCommand::Undo(change) => Action::Undo(how(change)),
        BluetoothCommand::Show => Action::Show,
    })
}

/// Another system keeps the subcommand, so that it answers with the reason instead of as an
/// unknown command.
#[cfg(all(feature = "ble", not(target_os = "linux")))]
fn bluetooth(_command: &BluetoothCommand) -> ExitCode {
    eprintln!(
        "error: `matter-rs bluetooth` is for Linux only: it changes settings of BlueZ, the \
         Bluetooth service of Linux"
    );
    ExitCode::from(EXIT_USAGE)
}

/// Asks the controller of the running service about its groups.
#[cfg(all(feature = "role-controller", feature = "groups", unix))]
fn groups(
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    json: bool,
    command: GroupsCommand,
) -> ExitCode {
    use std::time::Duration;

    use control::client::Action;
    use control::protocol::{GroupCommandArg, GroupRef, Request, check_group_name, check_topic};

    let refuse = |failure: control::protocol::Failure| -> ! {
        Cli::command()
            .error(ErrorKind::ValueValidation, failure.message)
            .exit()
    };
    let named = |group: String| {
        let group = GroupRef::from_word(&group);
        match &group {
            GroupRef::Id(0) => refuse(control::protocol::Failure::new(
                control::protocol::ErrorCode::InvalidRequest,
                "the id of a group is 1 to 65535",
            )),
            GroupRef::Topic(topic) => {
                if let Err(failure) = check_topic(topic) {
                    refuse(failure);
                }
            }
            GroupRef::Id(_) => {}
        }
        group
    };
    let name_of = |name: Option<String>| {
        if let Some(Err(failure)) = name.as_deref().map(check_group_name) {
            refuse(failure);
        }
        name
    };
    let topic_of = |topic: Option<String>| {
        if let Some(Err(failure)) = topic.as_deref().map(check_topic) {
            refuse(failure);
        }
        topic
    };
    let send = |group: String, command: GroupCommandArg| {
        Action::Ask(Request::GroupSend {
            group: named(group),
            command,
        })
    };
    let action = match command {
        GroupsCommand::List => Action::Ask(Request::Groups),
        GroupsCommand::Show { group } => Action::Ask(Request::Group(named(group))),
        GroupsCommand::Create {
            name,
            topic,
            read_only,
        } => Action::Ask(Request::GroupCreate {
            name: name_of(Some(name)).unwrap_or_default(),
            topic: topic_of(topic),
            set: read_only.then_some(false),
        }),
        GroupsCommand::Change {
            group,
            name,
            topic,
            set,
        } => Action::Ask(Request::GroupChange {
            group: named(group),
            name: name_of(name),
            topic: topic_of(topic),
            set,
        }),
        GroupsCommand::Delete { group, wait, yes } => Action::GroupDelete {
            group: named(group),
            wait: Duration::from_secs(wait),
            yes,
        },
        GroupsCommand::Add {
            group,
            node,
            endpoint,
            wait,
        } => Action::Ask(Request::GroupAdd {
            group: named(group),
            node,
            endpoint,
            wait: Duration::from_secs(wait),
        }),
        GroupsCommand::Remove {
            group,
            node,
            endpoint,
            wait,
        } => Action::Ask(Request::GroupRemove {
            group: named(group),
            node,
            endpoint,
            wait: Duration::from_secs(wait),
        }),
        GroupsCommand::On { group } => send(group, GroupCommandArg::On),
        GroupsCommand::Off { group } => send(group, GroupCommandArg::Off),
        GroupsCommand::Toggle { group } => send(group, GroupCommandArg::Toggle),
        GroupsCommand::Level { group, level } => send(group, GroupCommandArg::Level(level)),
    };
    control::client::run(config, state_dir, action, json)
}

/// Windows keeps the subcommand, so that it answers with the reason instead of as an unknown
/// command.
#[cfg(all(feature = "role-controller", feature = "groups", not(unix)))]
fn groups(
    _config: Option<PathBuf>,
    _state_dir: Option<PathBuf>,
    _json: bool,
    _command: GroupsCommand,
) -> ExitCode {
    eprintln!(
        "error: `matter-rs groups` is not supported on Windows: it talks to the running \
         service over a Unix socket. The management API offers the same operations under \
         /api/v1/controller/groups"
    );
    ExitCode::from(2)
}

/// Asks the controller of the running service about its Thread networks.
#[cfg(all(feature = "thread", unix))]
fn thread(
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    json: bool,
    command: ThreadCommand,
) -> ExitCode {
    use std::time::Duration;

    use control::client::Action;
    use control::protocol::{Failure, Request, check_new_thread_name, check_thread_name};

    let check = |name: String, rule: fn(&str) -> Result<(), Failure>| {
        if let Err(failure) = rule(&name) {
            Cli::command()
                .error(ErrorKind::ValueValidation, failure.message)
                .exit();
        }
        name
    };
    // A name that a network may have, and one that a network can be given.
    let checked = |name: String| check(name, check_thread_name);
    let checked_new = |name: String| check(name, check_new_thread_name);
    #[cfg(feature = "thread-radio")]
    let command = match command {
        // Not a request to the service: the unit of the agent runs it.
        ThreadCommand::Agent { agent, print } => return thread_agent::run(config, agent, print),
        command => command,
    };
    let action = match command {
        #[cfg(feature = "thread-radio")]
        ThreadCommand::Agent { .. } => unreachable!("handled above"),
        #[cfg(feature = "thread-radio")]
        ThreadCommand::Radio => Action::Ask(Request::ThreadRadio),
        #[cfg(feature = "thread-radio")]
        ThreadCommand::Form {
            name,
            network_name,
            channel,
            window,
            yes,
        } => {
            if let Err(failure) = control::protocol::check_thread_network_name(&network_name) {
                Cli::command()
                    .error(ErrorKind::ValueValidation, failure.message)
                    .exit();
            }
            let name = name.map(checked_new);
            // Without a name the network is known under its network name.
            let network_name = match &name {
                Some(_) => network_name,
                None => checked_new(network_name),
            };
            Action::ThreadForm {
                name,
                network_name: Some(network_name),
                channel,
                window: Duration::from_secs(window),
                yes,
            }
        }
        #[cfg(feature = "thread-radio")]
        ThreadCommand::Join { name } => Action::Ask(Request::ThreadJoin {
            name: name.map(checked),
        }),
        #[cfg(feature = "thread-radio")]
        ThreadCommand::Leave { name, yes } => Action::ThreadLeave {
            name: name.map(checked),
            yes,
        },
        ThreadCommand::List => Action::Ask(Request::ThreadNetworks),
        ThreadCommand::Show { name } => Action::Ask(Request::ThreadNetwork(checked(name))),
        ThreadCommand::Import {
            file,
            name,
            default,
        } => Action::ThreadImport {
            file,
            name: name.map(checked_new),
            default,
        },
        ThreadCommand::Forget { name, yes } => Action::ThreadForget {
            name: checked(name),
            yes,
        },
        ThreadCommand::Default { name } => Action::Ask(Request::ThreadDefault(checked(name))),
        ThreadCommand::Routers { window } => Action::Ask(Request::ThreadRouters {
            window: Duration::from_secs(window),
        }),
    };
    control::client::run(config, state_dir, action, json)
}

/// Windows keeps the subcommand, so that it answers with the reason instead of as an unknown
/// command.
#[cfg(all(feature = "thread", not(unix)))]
fn thread(
    _config: Option<PathBuf>,
    _state_dir: Option<PathBuf>,
    _json: bool,
    _command: ThreadCommand,
) -> ExitCode {
    eprintln!(
        "error: `matter-rs thread` is not supported on Windows: it talks to the running \
         service over a Unix socket. The management API offers the same operations under \
         /api/v1/controller/thread"
    );
    ExitCode::from(2)
}

/// The help of `nodes discover --window`, with the service's defaults.
#[cfg(feature = "role-controller")]
fn discover_window_help() -> String {
    use control::protocol::{DEFAULT_BLUETOOTH_DISCOVER_WINDOW, DEFAULT_DISCOVER_WINDOW};
    format!(
        "How many seconds to listen, up to 60. Without it: {} where the service searches \
         over Bluetooth, {} for the network alone",
        DEFAULT_BLUETOOTH_DISCOVER_WINDOW.as_secs(),
        DEFAULT_DISCOVER_WINDOW.as_secs()
    )
}

/// Reads where to look for devices: `network`, `bluetooth` or `both`.
#[cfg(feature = "role-controller")]
fn parse_over(text: &str) -> Result<control::protocol::Over, String> {
    control::protocol::Over::from_name(text)
        .ok_or_else(|| String::from("give `network`, `bluetooth` or `both`"))
}

/// Asks the controller of the running service.
#[cfg(all(feature = "role-controller", unix))]
fn nodes(
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    json: bool,
    command: NodesCommand,
) -> ExitCode {
    use std::time::Duration;

    use control::client::Action;
    use control::protocol::{Request, check_label};

    let checked = |label: Option<String>| {
        if let Some(label) = &label
            && let Err(failure) = check_label(label)
        {
            Cli::command()
                .error(ErrorKind::ValueValidation, failure.message)
                .exit();
        }
        label
    };
    let checked_topic = |topic: Option<String>| {
        if let Some(topic) = &topic
            && let Err(failure) = control::protocol::check_topic(topic)
        {
            Cli::command()
                .error(ErrorKind::ValueValidation, failure.message)
                .exit();
        }
        topic
    };
    let usage = |message: &str| -> ! {
        Cli::command()
            .error(ErrorKind::ValueValidation, message)
            .exit()
    };
    // What the command line can say about a Wi-Fi network before anything is read: its
    // name is one, it is of use, and standard input holds one secret at most.
    let checked_wifi = |over: Option<control::protocol::Over>,
                        ssid: Option<String>,
                        password_file: Option<PathBuf>,
                        code_from_stdin: bool| {
        let ssid = ssid?;
        if let Err(failure) = control::protocol::check_wifi(&ssid, "") {
            usage(&failure.message);
        }
        if over == Some(control::protocol::Over::Network) {
            usage(
                "`--wifi-ssid` names the network of a device found over Bluetooth; with \
                 `--over network` no device is given one",
            );
        }
        let password_from_stdin = password_file.as_deref() == Some(std::path::Path::new("-"));
        if password_from_stdin && code_from_stdin {
            usage(
                "the pairing code and the Wi-Fi password cannot both come from standard input: \
                 read one of them from a file",
            );
        }
        Some(control::client::WifiSource {
            ssid,
            password_file,
        })
    };
    // What the command line can say about a Thread network: its name is one, and it is of
    // use.
    #[cfg(feature = "thread")]
    let checked_thread = |over: Option<control::protocol::Over>, name: Option<String>| {
        let name = name?;
        if let Err(failure) = control::protocol::check_thread_name(&name) {
            usage(&failure.message);
        }
        if over == Some(control::protocol::Over::Network) {
            usage(
                "`--thread-network` names the network of a device found over Bluetooth; with \
                 `--over network` no device is given one",
            );
        }
        Some(name)
    };
    let code_file_is_stdin = match &command {
        NodesCommand::Commission { code_file, .. } => {
            use std::io::IsTerminal as _;
            match code_file.as_deref() {
                Some(path) => path == std::path::Path::new("-"),
                None => !std::io::stdin().is_terminal(),
            }
        }
        _ => false,
    };
    let action = match command {
        NodesCommand::Status => Action::Ask(Request::State),
        NodesCommand::Discover {
            over,
            window,
            discriminator,
            vendor_id,
            product_id,
        } => Action::Ask(Request::Discover {
            window: window.map(Duration::from_secs),
            discriminator,
            vendor_id,
            product_id,
            over,
            announce: true,
        }),
        NodesCommand::Commission {
            code_file,
            over,
            wifi_ssid,
            wifi_password_file,
            #[cfg(feature = "thread")]
            thread_network,
            label,
            topic,
            no_mirror,
            read_only,
            bridge_all,
        } => Action::Commission {
            code_file,
            over,
            wifi: checked_wifi(over, wifi_ssid, wifi_password_file, code_file_is_stdin),
            #[cfg(feature = "thread")]
            thread: checked_thread(over, thread_network),
            #[cfg(not(feature = "thread"))]
            thread: None,
            label: checked(label),
            exposure: control::protocol::ExposureArgs {
                topic: checked_topic(topic),
                mirrored: no_mirror.then_some(false),
                set: read_only.then_some(false),
                bridged: bridge_all.then_some(control::protocol::BridgedArg::All),
            },
        },
        NodesCommand::Expose {
            node,
            topic,
            mirror,
            set,
            bridge,
        } => {
            let change = control::protocol::ExposureArgs {
                topic: checked_topic(topic),
                mirrored: mirror,
                set,
                bridged: bridge,
            };
            Action::Ask(if change.is_empty() {
                Request::Exposure(node)
            } else {
                Request::Expose {
                    node,
                    change,
                    expected: None,
                }
            })
        }
        NodesCommand::List => Action::Ask(Request::Nodes),
        NodesCommand::Show { node } => Action::Ask(Request::Node(node)),
        NodesCommand::Label { node, label } => Action::Ask(Request::Label {
            node,
            label: checked(label),
        }),
        NodesCommand::Remove { node, wait } => Action::Ask(Request::Remove {
            node,
            wait: Duration::from_secs(wait),
        }),
        NodesCommand::Window {
            command: NodeWindowCommand::Open { node, minutes },
        } => Action::Ask(Request::WindowOpen { node, minutes }),
        NodesCommand::Window {
            command: NodeWindowCommand::Close { node },
        } => Action::Ask(Request::WindowClose(node)),
        NodesCommand::Radio {
            command: NodeRadioCommand::Open { minutes },
        } => Action::Ask(Request::RadioOpen { minutes }),
        NodesCommand::Radio {
            command: NodeRadioCommand::Close,
        } => Action::Ask(Request::RadioClose),
        NodesCommand::Update {
            command: NodeUpdateCommand::List,
        } => Action::Ask(Request::Updates),
        NodesCommand::Update {
            command: NodeUpdateCommand::Check { node },
        } => Action::Ask(Request::UpdateCheck(node)),
        NodesCommand::Update {
            command: NodeUpdateCommand::Status { node },
        } => Action::Ask(Request::UpdateStatus(node)),
        NodesCommand::Update {
            command:
                NodeUpdateCommand::Install {
                    node,
                    version,
                    no_wait,
                },
        } => Action::Install {
            node,
            version,
            wait: !no_wait,
        },
        NodesCommand::Update {
            command: NodeUpdateCommand::Cancel { node },
        } => Action::Ask(Request::UpdateCancel(node)),
        NodesCommand::Admins {
            command: NodeAdminsCommand::List { node },
        } => Action::Ask(Request::Admins(node)),
        NodesCommand::Admins {
            command:
                NodeAdminsCommand::Remove {
                    node,
                    fabric_index,
                    vendor_id,
                    fabric_id,
                    yes,
                },
        } => Action::RemoveAdmin {
            node,
            fabric_index,
            vendor_id,
            fabric_id,
            yes,
        },
    };
    control::client::run(config, state_dir, action, json)
}

/// Windows keeps the subcommand, so that it answers with the reason instead of as an unknown
/// command.
#[cfg(all(feature = "role-controller", not(unix)))]
fn nodes(
    _config: Option<PathBuf>,
    _state_dir: Option<PathBuf>,
    _json: bool,
    _command: NodesCommand,
) -> ExitCode {
    eprintln!(
        "error: `matter-rs nodes` is not supported on Windows: it talks to the running \
         service over a Unix socket. The management API offers the same operations under \
         /api/v1/controller"
    );
    ExitCode::from(EXIT_USAGE)
}

/// Asks the running service to open or close its commissioning window.
#[cfg(unix)]
fn commissioning_window(
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    action: commissioning::Action,
) -> ExitCode {
    commissioning::cli::run(config, state_dir, action)
}

/// Windows has neither the signals nor a service to send them to; the subcommand is kept, so
/// that it answers with the reason instead of as an unknown command.
#[cfg(not(unix))]
fn commissioning_window(
    _config: Option<PathBuf>,
    _state_dir: Option<PathBuf>,
    _action: commissioning::Action,
) -> ExitCode {
    eprintln!(
        "error: `matter-rs commissioning` is not supported on Windows: it signals the running \
         service with SIGUSR1 and SIGUSR2, which only Unix has. With an MQTT adapter and \
         `commissioning_set = true` the commissioning window is opened and closed from the \
         broker instead"
    );
    ExitCode::from(EXIT_USAGE)
}

/// Asks the running service about the updates of itself.
#[cfg(all(feature = "self-update", unix))]
fn own_updates(
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    json: bool,
    command: SelfUpdateCommand,
) -> ExitCode {
    use self_update::Request;
    let request = match command {
        SelfUpdateCommand::Status => Request::Status,
        SelfUpdateCommand::Check => Request::Check,
        SelfUpdateCommand::Allow { minutes } => Request::Allow { minutes },
        SelfUpdateCommand::Install { version } => Request::Install { version },
        SelfUpdateCommand::Cancel => Request::Cancel,
    };
    self_update::cli::run(config, state_dir, json, &request)
}

/// Windows has no signal to reach the service with; the subcommand is kept, so that it answers
/// with the reason instead of as an unknown command.
#[cfg(all(feature = "self-update", not(unix)))]
fn own_updates(
    _config: Option<PathBuf>,
    _state_dir: Option<PathBuf>,
    _json: bool,
    _command: SelfUpdateCommand,
) -> ExitCode {
    eprintln!(
        "error: `matter-rs self-update` is not supported on Windows: it reaches the running \
         service with a signal only Unix has. The management API offers the same under \
         /api/v1/self-update"
    );
    ExitCode::from(EXIT_USAGE)
}

/// Asks the running service for its fabrics, or to leave one.
#[cfg(all(feature = "role-bridge", unix))]
fn node_fabrics(
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    json: bool,
    command: &FabricsCommand,
) -> ExitCode {
    use fabrics::cli::Action;
    let action = match *command {
        FabricsCommand::List => Action::List,
        FabricsCommand::Remove {
            fabric_index,
            vendor_id,
            fabric_id,
            yes,
        } => Action::Remove {
            fabric_index,
            vendor_id,
            fabric_id,
            yes,
        },
    };
    fabrics::cli::run(config, state_dir, json, action)
}

/// Windows has no signal to reach the service with; the subcommand is kept, so that it answers
/// with the reason instead of as an unknown command.
#[cfg(all(feature = "role-bridge", not(unix)))]
fn node_fabrics(
    _config: Option<PathBuf>,
    _state_dir: Option<PathBuf>,
    _json: bool,
    _command: &FabricsCommand,
) -> ExitCode {
    eprintln!(
        "error: `matter-rs fabrics` is not supported on Windows: it reaches the running service \
         with a signal only Unix has. The management API offers the same under \
         /api/v1/pairing/fabrics"
    );
    ExitCode::from(EXIT_USAGE)
}

/// Imports the devices of `Zigbee2MQTT` into a devices file.
#[cfg(feature = "z2m-import")]
fn import_z2m(config: Option<PathBuf>, args: &ImportArgs) -> ExitCode {
    import::run(config, args)
}

/// A build without the import keeps the subcommand, so that it answers with the reason instead
/// of as an unknown command.
#[cfg(not(feature = "z2m-import"))]
fn import_z2m(_config: Option<PathBuf>, _args: &ImportArgs) -> ExitCode {
    eprintln!(
        "error: this build has no Zigbee2MQTT import (feature `z2m-import`); run the import \
         with a build that has it and copy the devices file"
    );
    ExitCode::from(EXIT_USAGE)
}

/// Prints the JSON schema or the Markdown reference of the configuration file.
#[cfg(feature = "schema")]
fn schema(markdown: bool) -> ExitCode {
    if markdown {
        print!("{}", matter_rs_config::reference_markdown());
    } else {
        print!("{}", matter_rs_config::json_schema());
    }
    ExitCode::SUCCESS
}

/// A build without the schema export keeps the subcommand, so that it answers with the reason
/// instead of as an unknown command.
#[cfg(not(feature = "schema"))]
fn schema(_markdown: bool) -> ExitCode {
    eprintln!(
        "error: this build has no schema export (feature `schema`); the JSON schema and the \
         configuration reference are published with the source as doc/config.schema.json and \
         doc/config.md"
    );
    ExitCode::from(EXIT_USAGE)
}

/// Names of the features compiled into this binary, in a fixed order.
fn enabled_features() -> Vec<&'static str> {
    let mut features = Vec::new();
    if cfg!(feature = "role-bridge") {
        features.push("role-bridge");
    }
    if cfg!(feature = "role-controller") {
        features.push("role-controller");
    }
    if cfg!(feature = "adapter-mqtt") {
        features.push("adapter-mqtt");
    }
    if cfg!(feature = "mqtt-tls") {
        features.push("mqtt-tls");
    }
    if cfg!(feature = "adapter-process") {
        features.push("adapter-process");
    }
    if cfg!(feature = "journald") {
        features.push("journald");
    }
    if cfg!(feature = "log-json") {
        features.push("log-json");
    }
    if cfg!(feature = "schema") {
        features.push("schema");
    }
    if cfg!(feature = "mgmt-api") {
        features.push("mgmt-api");
    }
    if cfg!(feature = "ui") {
        features.push("ui");
    }
    if cfg!(feature = "z2m-import") {
        features.push("z2m-import");
    }
    if cfg!(feature = "groups") {
        features.push("groups");
    }
    if cfg!(feature = "ble") {
        features.push("ble");
    }
    if cfg!(feature = "host-wifi") {
        features.push("host-wifi");
    }
    if cfg!(feature = "ble-proxy") {
        features.push("ble-proxy");
    }
    if cfg!(feature = "thread") {
        features.push("thread");
    }
    if cfg!(feature = "thread-radio") {
        features.push("thread-radio");
    }
    if cfg!(feature = "self-update") {
        features.push("self-update");
    }
    features
}

/// The configuration file to use, or a message why there is none.
fn config_path(given: Option<PathBuf>) -> Result<PathBuf, String> {
    resolve_config_path(given, &ServiceEnvironment)
        .map(|(path, _)| path)
        .ok_or_else(|| {
            format!(
                "no configuration file given and no platform default available; use --config or \
                 set {CONFIG_ENV}"
            )
        })
}

fn init(output: Option<PathBuf>, force: bool) -> ExitCode {
    let path = match config_path(output) {
        Ok(path) => path,
        Err(message) => return fail(&message),
    };
    let text = match new_starter_config() {
        Ok(text) => text,
        Err(error) => return fail(&error.to_string()),
    };
    match write_private(&path, &text, force) {
        Ok(()) => {
            println!("wrote a starter configuration to {}", path.display());
            println!("check it with: matter-rs validate {}", path.display());
            ExitCode::SUCCESS
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => fail(&format!(
            "{} already exists; use --force to overwrite it",
            path.display()
        )),
        Err(error) => fail(&format!("cannot write {}: {error}", path.display())),
    }
}

/// Writes a file that only its owner may read on Unix, because it holds a secret. Creates the
/// parent directory. Without `force` an existing file is an error.
fn write_private(path: &Path, text: &str, force: bool) -> io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.write(true);
    if force {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

fn validate(given: Option<PathBuf>) -> ExitCode {
    let path = match config_path(given) {
        Ok(path) => path,
        Err(message) => return fail(&message),
    };
    match load(&path, &ServiceEnvironment) {
        Ok(loaded) => {
            print_valid(&path, &loaded);
            ExitCode::SUCCESS
        }
        Err(Error::Invalid(report)) => {
            eprint!("{report}");
            let errors = report.errors().count();
            let warnings = report.warnings().count();
            println!(
                "{}: invalid, {errors} {}, {warnings} {}",
                path.display(),
                plural(errors, "error", "errors"),
                plural(warnings, "warning", "warnings")
            );
            ExitCode::from(EXIT_FAILURE)
        }
        Err(error) => fail(&error_chain(&error)),
    }
}

/// Why there is no pairing code to show for a node that has only a passcode verifier.
const NO_PAIRING_CODE: &str = "the configuration has the verifier of the setup passcode \
     (`[node.passcode_verifier]`) and not the passcode itself, so the pairing codes are not known \
     here; they are where the passcode was made, for example on the label of the device";

/// Prints the pairing information of the configured node, on a terminal with the QR code as a
/// picture. This is the one place the pairing code and the QR text are shown; `validate` and the logs never print them.
fn pairing_info(given: Option<PathBuf>) -> ExitCode {
    let path = match config_path(given) {
        Ok(path) => path,
        Err(message) => return fail(&message),
    };
    let loaded = match load(&path, &ServiceEnvironment) {
        Ok(loaded) => loaded,
        Err(Error::Invalid(report)) => {
            eprint!("{report}");
            return fail(&format!("{} is not valid", path.display()));
        }
        Err(error) => return fail(&error_chain(&error)),
    };
    let node = &loaded.config.node;
    if node.setup.passcode().is_none() {
        return fail(NO_PAIRING_CODE);
    }
    // The unique id, which comes from the state directory, does not enter the codes.
    let identity = node_identity(node, String::new());
    match service::pairing_codes(&loaded.config, &identity) {
        Ok(info) => {
            println!("configuration: {}", path.display());
            println!("discriminator: {}", info.discriminator);
            println!("manual pairing code: {}", info.manual_code.expose());
            println!("qr code text: {}", info.qr_text.expose());
            let terminal = io::stdout().is_terminal();
            if let Some(picture) = pairing_qr::picture(info.qr_text.expose(), terminal) {
                print!("\n{picture}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => fail(&error_chain(&error)),
    }
}

fn print_valid(path: &Path, loaded: &Loaded) {
    eprint!("{}", loaded.report);
    let warnings = loaded.report.warnings().count();
    println!(
        "{}: valid, {warnings} {}",
        path.display(),
        plural(warnings, "warning", "warnings")
    );
    let state = &loaded.config.state;
    println!(
        "state directory: {} ({}, not created by validate)",
        state.dir.display(),
        if state.is_default {
            "default"
        } else {
            "configured"
        }
    );
    let sections: Vec<String> = loaded
        .sections
        .iter()
        .map(|section| match (section.as_str(), &loaded.config.bridge) {
            ("bridge", Some(bridge)) if !bridge.enabled => String::from("bridge (disabled)"),
            _ => section.clone(),
        })
        .collect();
    println!("sections: {}", sections.join(", "));
}

fn plural(count: usize, one: &'static str, many: &'static str) -> &'static str {
    if count == 1 { one } else { many }
}

/// An error with its sources, separated by colons.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

fn fail(message: &str) -> ExitCode {
    eprintln!("error: {message}");
    ExitCode::from(EXIT_FAILURE)
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::{Cli, enabled_features, error_chain, plural};

    #[test]
    fn command_line_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[cfg(feature = "role-controller")]
    #[test]
    fn a_discovery_without_a_window_leaves_it_to_the_service() {
        use clap::Parser as _;

        let window = |arguments: &[&str]| {
            let line = ["matter-rs", "nodes", "discover"].iter().chain(arguments);
            match Cli::try_parse_from(line).expect("a command line").command {
                super::Command::Nodes {
                    command: super::NodesCommand::Discover { window, .. },
                    ..
                } => window,
                _ => panic!("no discovery"),
            }
        };
        assert_eq!(window(&[]), None);
        assert_eq!(window(&["--over", "bluetooth"]), None);
        assert_eq!(window(&["--window", "5"]), Some(5));
        assert_eq!(window(&["--window", "60"]), Some(60));
        // The help names both defaults.
        let help = super::discover_window_help();
        assert!(
            help.contains("15 where the service searches over Bluetooth, 5 for the network"),
            "{help}"
        );
    }

    #[cfg(feature = "role-controller")]
    #[test]
    fn an_installation_names_its_node_and_its_version() {
        use clap::Parser as _;

        let update = |arguments: &[&str]| {
            let line = ["matter-rs", "nodes", "update"].iter().chain(arguments);
            Cli::try_parse_from(line).map(|cli| match cli.command {
                super::Command::Nodes {
                    command: super::NodesCommand::Update { command },
                    ..
                } => command,
                _ => panic!("no update"),
            })
        };
        assert!(matches!(
            update(&["install", "5", "--version", "6650"]),
            Ok(super::NodeUpdateCommand::Install {
                node: 5,
                version: 6650,
                no_wait: false
            })
        ));
        // Never "the newest" and never "every node".
        assert!(update(&["install", "5"]).is_err());
        assert!(update(&["install", "--version", "6650"]).is_err());
        assert!(update(&["install", "5", "--version", "latest"]).is_err());
        assert!(matches!(
            update(&["check"]),
            Ok(super::NodeUpdateCommand::Check { node: None })
        ));
        assert!(matches!(
            update(&["check", "5"]),
            Ok(super::NodeUpdateCommand::Check { node: Some(5) })
        ));
        assert!(matches!(
            update(&["list"]),
            Ok(super::NodeUpdateCommand::List)
        ));
        assert!(matches!(
            update(&["status", "5"]),
            Ok(super::NodeUpdateCommand::Status { node: 5 })
        ));
        assert!(matches!(
            update(&["cancel", "5"]),
            Ok(super::NodeUpdateCommand::Cancel { node: 5 })
        ));
    }

    #[test]
    fn enabled_features_match_cfg() {
        let features = enabled_features();
        assert_eq!(
            features.contains(&"role-bridge"),
            cfg!(feature = "role-bridge")
        );
        assert_eq!(
            features.contains(&"adapter-mqtt"),
            cfg!(feature = "adapter-mqtt")
        );
        assert_eq!(features.contains(&"mqtt-tls"), cfg!(feature = "mqtt-tls"));
        assert_eq!(
            features.contains(&"adapter-process"),
            cfg!(feature = "adapter-process")
        );
        assert_eq!(features.contains(&"journald"), cfg!(feature = "journald"));
        assert_eq!(features.contains(&"log-json"), cfg!(feature = "log-json"));
        assert_eq!(features.contains(&"schema"), cfg!(feature = "schema"));
        assert_eq!(features.contains(&"mgmt-api"), cfg!(feature = "mgmt-api"));
        assert_eq!(features.contains(&"ui"), cfg!(feature = "ui"));
        assert_eq!(
            features.contains(&"z2m-import"),
            cfg!(feature = "z2m-import")
        );
        assert_eq!(features.contains(&"groups"), cfg!(feature = "groups"));
        assert_eq!(features.contains(&"ble"), cfg!(feature = "ble"));
        assert_eq!(features.contains(&"host-wifi"), cfg!(feature = "host-wifi"));
    }

    #[test]
    fn error_chain_joins_sources() {
        let error = matter_rs_config::Error::Read {
            path: "x.toml".into(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "gone"),
        };
        assert_eq!(
            error_chain(&error),
            "cannot read the configuration file `x.toml`: gone"
        );
    }

    #[test]
    fn plural_picks_the_form() {
        assert_eq!(plural(1, "error", "errors"), "error");
        assert_eq!(plural(0, "error", "errors"), "errors");
    }
}
