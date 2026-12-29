//! `matter-rs nodes ...`: the command line of the running controller (Unix).
//!
//! The command connects to the control socket in the state directory of the running
//! service, sends one request and prints the answer: as text for people, or with `--json`
//! as the answer's JSON for scripts. A commissioning shows its steps as they happen; Ctrl-C
//! cancels it and the command waits for the service to say that the device is free again.
//!
//! The pairing code is never a command-line argument, where every user of the machine could
//! read it in the process list: it is read from a prompt without echo, from standard input
//! or from a file. The same holds for the password of the Wi-Fi network a device found over
//! Bluetooth is given (`--wifi-ssid`): it is asked for without echo or read from a file.
//!
//! The pairing codes of a commissioning window the controller opened on a device are the
//! answer to `nodes window open` and are printed once, on standard output, for whoever ran
//! the command. Removing another administrator from a device asks for a confirmation that
//! names the entry, unless `--yes` is given. Forming a Thread network with the radio of this
//! machine first shows what is around, the networks the radio hears and the border routers on
//! the local network, and asks; leaving a network asks too.

use matter_rs_engine::Secret;
use serde_json::Value;
use std::io::{self, IsTerminal as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use tokio::io::AsyncWriteExt as _;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use super::lines::{Line, Lines};
use super::protocol::{
    ErrorCode, ExposureArgs, Failure, MAX_CODE_LEN, MAX_LINE, MAX_WIFI_PASSWORD_LEN, Over, Reply,
    Request, WifiArgs, check_code, check_wifi, fabric_id_text, parse_fabric_id, parse_reply,
    request_line,
};
use super::socket::{SOCKET_NAME, path_in};
use crate::commissioning::cli::configured_state_dir;
use crate::{EXIT_FAILURE, fail};

/// The exit code after Ctrl-C at the prompt, as shells report an interrupted command.
const EXIT_INTERRUPTED: u8 = 130;

/// A Wi-Fi network as the command line names it: the name is an argument, the password
/// never is.
#[derive(Debug)]
pub(crate) struct WifiSource {
    /// The name of the network.
    pub(crate) ssid: String,
    /// The file with the password; `-` is standard input. Without it the password is asked
    /// for.
    pub(crate) password_file: Option<PathBuf>,
}

/// What the command line asks for.
#[derive(Debug)]
pub(crate) enum Action {
    /// A request whose answer is printed.
    Ask(Request),
    /// A commissioning; the pairing code is still to be read.
    Commission {
        /// The file with the pairing code; `-` is standard input.
        code_file: Option<PathBuf>,
        /// The label the node gets.
        label: Option<String>,
        /// How the node is shown to the outside, where that is not the default.
        exposure: ExposureArgs,
        /// Where the device is looked for; the service's default without it.
        over: Option<Over>,
        /// The Wi-Fi network the device is given; its password is still to be read.
        wifi: Option<WifiSource>,
        /// The Thread network the device is given, by its name.
        thread: Option<String>,
    },
    /// The import of a Thread network; its dataset is still to be read.
    #[cfg(feature = "thread")]
    ThreadImport {
        /// The file with the dataset; `-` is standard input.
        file: Option<PathBuf>,
        /// The name the network is known under.
        name: Option<String>,
        /// Whether it becomes the default network.
        default: bool,
    },
    /// A new Thread network with the radio of this machine; what is around is still to be
    /// shown and the forming to be confirmed.
    #[cfg(feature = "thread-radio")]
    ThreadForm {
        /// The name the network is known under.
        name: Option<String>,
        /// The network name of the Thread network.
        network_name: Option<String>,
        /// The channel.
        channel: Option<u8>,
        /// How long to listen for border routers.
        window: std::time::Duration,
        /// Do not look around and do not ask.
        yes: bool,
    },
    /// The radio of this machine leaves its network; it is still to be confirmed.
    #[cfg(feature = "thread-radio")]
    ThreadLeave {
        /// The network that is to be left; the one the radio is on without a name.
        name: Option<String>,
        /// Do not ask.
        yes: bool,
    },
    /// A Thread network is forgotten; the one the radio of this machine is on is still to
    /// be confirmed.
    #[cfg(feature = "thread")]
    ThreadForget {
        /// The name of the network.
        name: String,
        /// Do not ask.
        yes: bool,
    },
    /// The deletion of a group; it is still to be confirmed.
    #[cfg(feature = "groups")]
    GroupDelete {
        /// The group.
        group: crate::control::protocol::GroupRef,
        /// How long to wait for the devices.
        wait: std::time::Duration,
        /// Do not ask.
        yes: bool,
    },
    /// A firmware update of a node; with `wait` it is followed until it has ended.
    Install {
        /// The node.
        node: u64,
        /// The version to install.
        version: u32,
        /// Whether to follow the update until it has ended.
        wait: bool,
    },
    /// The removal of another administrator from a node; it is still to be confirmed.
    RemoveAdmin {
        /// The node.
        node: u64,
        /// The index of the administrator's entry on the device.
        fabric_index: u8,
        /// The vendor id the entry must have; without it, the one the device lists now.
        vendor_id: Option<u16>,
        /// The fabric id the entry must have; without it, the one the device lists now.
        fabric_id: Option<u64>,
        /// Do not ask.
        yes: bool,
    },
}

/// Runs the command; the exit code is 0 when the service did what was asked and 1
/// otherwise.
pub(crate) fn run(
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    action: Action,
    json: bool,
) -> ExitCode {
    let state_dir = match state_dir.map_or_else(|| configured_state_dir(config), Ok) {
        Ok(state_dir) => state_dir,
        Err(message) => return fail(&message),
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return fail(&format!("cannot start the runtime: {error}")),
    };
    let result = runtime.block_on(async {
        let mut connection = None;
        let request = match action {
            Action::Ask(request) => request,
            Action::Commission {
                code_file,
                label,
                exposure,
                over,
                wifi,
                thread,
            } => {
                // The code first: it is the one that may come from standard input unasked.
                let code = pairing_code(code_file.as_deref()).await?;
                let wifi = match wifi {
                    Some(source) => Some(wifi_network(source).await?),
                    None => None,
                };
                Request::Commission {
                    code,
                    label,
                    exposure,
                    over,
                    wifi,
                    thread,
                }
            }
            #[cfg(feature = "thread")]
            Action::ThreadImport {
                file,
                name,
                default,
            } => Request::ThreadImport {
                name,
                dataset: thread_dataset(file.as_deref()).await?,
                default,
            },
            #[cfg(feature = "thread-radio")]
            Action::ThreadForm {
                name,
                network_name,
                channel,
                window,
                yes,
            } => {
                let request = Request::ThreadForm {
                    name,
                    network_name,
                    channel,
                    confirm: true,
                };
                if !yes {
                    // What is around first: whoever forms a network sees the ones that are
                    // there already, and the border routers a device could be given instead.
                    let mut open = Connection::open(&state_dir).await?;
                    let survey = Request::ThreadSurvey { window };
                    if !json {
                        eprintln!(
                            "looking for Thread networks and border routers around ({} seconds) ...",
                            window.as_secs()
                        );
                    }
                    let around = match open.ask(&survey, json).await {
                        Ok(around) => around,
                        Err(failure) => return Ok((survey, Err(failure))),
                    };
                    if let Err(failure) = radio_is_free(&around) {
                        return Ok((survey, Err(failure)));
                    }
                    eprint!("{}", lines(&render_thread_survey(&around)));
                    match confirmed(&form_question(&request), FORM_UNASKED).await {
                        Ok(true) => {}
                        Ok(false) => return Err(String::from("no network was formed")),
                        Err(failure) => return Ok((request, Err(failure))),
                    }
                    connection = Some(open);
                }
                request
            }
            #[cfg(feature = "thread-radio")]
            Action::ThreadLeave { name, yes } => {
                let mut request = Request::ThreadLeave {
                    confirm: true,
                    extended_pan_id: None,
                    name,
                };
                if !yes {
                    let mut open = Connection::open(&state_dir).await?;
                    let radio = match open.ask(&Request::ThreadRadio, json).await {
                        Ok(radio) => radio,
                        Err(failure) => return Ok((Request::ThreadRadio, Err(failure))),
                    };
                    // What is asked about is what is left, and no network the radio joins
                    // while the question stands.
                    let ask = names_shown_network(&mut request, &radio);
                    if ask {
                        match confirmed(&leave_question(&radio), LEAVE_UNASKED).await {
                            Ok(true) => {}
                            Ok(false) => {
                                return Err(String::from("the radio stays on its network"));
                            }
                            Err(failure) => return Ok((request, Err(failure))),
                        }
                    }
                    connection = Some(open);
                }
                request
            }
            #[cfg(feature = "thread")]
            Action::ThreadForget { name, yes } => {
                let mut request = Request::ThreadForget { name, confirm: yes };
                if !yes {
                    // The service knows whether the radio of this machine is on the network,
                    // and refuses then: only that is asked about.
                    let mut open = Connection::open(&state_dir).await?;
                    let refused = match open.ask(&request, json).await {
                        Err(failure) if forget_question(&failure).is_some() => failure,
                        answer => return Ok((request, answer)),
                    };
                    let question = forget_question(&refused).unwrap_or_default();
                    match confirmed(&question, FORGET_UNASKED).await {
                        Ok(true) => {}
                        Ok(false) => return Err(String::from("nothing was forgotten")),
                        Err(failure) => return Ok((request, Err(failure))),
                    }
                    if let Request::ThreadForget { confirm, .. } = &mut request {
                        *confirm = true;
                    }
                    connection = Some(open);
                }
                request
            }
            #[cfg(feature = "groups")]
            Action::GroupDelete { group, wait, yes } => {
                let request = Request::GroupDelete {
                    group: group.clone(),
                    confirm: true,
                    wait,
                };
                if !yes {
                    // The group as it is now: the question names it and its members.
                    let mut open = Connection::open(&state_dir).await?;
                    let show = Request::Group(group);
                    let shown = match open.ask(&show, json).await {
                        Ok(shown) => shown,
                        Err(failure) => return Ok((show, Err(failure))),
                    };
                    match confirmed(&group_delete_question(&shown), GROUP_DELETE_UNASKED).await {
                        Ok(true) => {}
                        Ok(false) => return Err(String::from("nothing was deleted")),
                        Err(failure) => return Ok((request, Err(failure))),
                    }
                    connection = Some(open);
                }
                request
            }
            Action::Install {
                node,
                version,
                wait,
            } => {
                let request = Request::UpdateInstall { node, version };
                if wait {
                    let mut open = Connection::open(&state_dir).await?;
                    let mut state = match open.ask(&request, json).await {
                        Ok(begun) => begun,
                        Err(failure) => return Ok((request, Err(failure))),
                    };
                    if !json {
                        eprintln!(
                            "the update goes on when this command is stopped; `matter-rs nodes \
                             update cancel {node}` cancels it"
                        );
                    }
                    // Followed by asking: the update is the service's, not this command's.
                    let mut shown_step = String::new();
                    while !state["update"].is_null() {
                        let step = update_progress(&state["update"]);
                        if !json && step != shown_step {
                            eprintln!("{}", lines(&step));
                            shown_step = step;
                        }
                        tokio::time::sleep(INSTALL_POLL).await;
                        state = match open.ask(&Request::UpdateStatus(node), json).await {
                            Ok(state) => state,
                            Err(failure) => return Ok((request, Err(failure))),
                        };
                    }
                    return Ok((request, Ok(state)));
                }
                request
            }
            Action::RemoveAdmin {
                node,
                fabric_index,
                vendor_id,
                fabric_id,
                yes,
            } => {
                // The list the device has now: the removal names the entry as it is shown
                // here, and the service refuses when the device has another one by then.
                let mut open = Connection::open(&state_dir).await?;
                let listed = match open.ask(&Request::Admins(node), json).await {
                    Ok(listed) => listed,
                    Err(failure) => return Ok((Request::Admins(node), Err(failure))),
                };
                // What can be said from the list is said here, by the name the service would
                // give it, before anybody is asked to confirm.
                let (request, question) =
                    match removal(&listed, node, fabric_index, vendor_id, fabric_id) {
                        Ok(removal) => removal,
                        Err(failure) => return Ok((Request::Admins(node), Err(failure))),
                    };
                if !yes {
                    match confirmed(&question, REMOVAL_UNASKED).await {
                        Ok(true) => {}
                        Ok(false) => return Err(String::from("nothing was removed")),
                        Err(failure) => return Ok((request, Err(failure))),
                    }
                }
                connection = Some(open);
                request
            }
        };
        let mut connection = match connection {
            Some(connection) => connection,
            None => Connection::open(&state_dir).await?,
        };
        let answer = connection.ask(&request, json).await;
        Ok::<_, String>((request, answer))
    });
    // A thread that still reads the terminal must not keep the process.
    runtime.shutdown_background();
    match result {
        Err(message) => fail(&message),
        Ok((request, Ok(answer))) => {
            if json {
                println!("{}", json_line(&answer));
            } else {
                print!("{}", lines(&render(&request, &answer)));
            }
            // An update that was followed to its end and did not update the device.
            if matches!(request, Request::UpdateInstall { .. }) && update_failed(&answer) {
                return ExitCode::from(EXIT_FAILURE);
            }
            ExitCode::SUCCESS
        }
        Ok((_, Err(failure))) => {
            if json {
                println!(
                    "{}",
                    json_line(&serde_json::json!({ "error": failure.to_json() }))
                );
            }
            eprintln!("error: {}", lines(&explain(&failure)));
            ExitCode::from(EXIT_FAILURE)
        }
    }
}

/// A failure for people: the message, and for a rejected attestation or a failed step what
/// to look at.
fn explain(failure: &Failure) -> String {
    // The message may quote a device; what is added to it here is ours.
    let mut text = shown(&failure.message);
    match failure.code {
        ErrorCode::AttestationRejected => text.push_str(
            "\nThe device was not commissioned and is still commissionable. A finding is \
             accepted with `controller.attestation.accept` in the configuration, which is \
             meant for development devices; `matter-rs nodes status` shows the trust roots in \
             use",
        ),
        ErrorCode::CommissioningFailed | ErrorCode::Cancelled => {
            text.push_str("\nThe device was not commissioned and is still commissionable");
        }
        ErrorCode::BluetoothUnavailable => text.push_str(
            "\n`matter-rs nodes status` shows the state of Bluetooth; devices that are on the \
             network are found with `--over network`",
        ),
        ErrorCode::NetworkCredentialsMissing
            if failure.details.get("kind") == Some(&serde_json::json!("thread")) =>
        {
            text.push_str(
                "\nImport the dataset of the Thread network with `matter-rs thread import` (a \
                 build with the Cargo feature `thread` and a `[thread]` section), or name a \
                 known one with `--thread-network <name>`",
            );
        }
        ErrorCode::NetworkCredentialsMissing => text.push_str(
            "\nGive the network with `--wifi-ssid <name>` (the password is asked for), or \
             configure `[controller.wifi]`",
        ),
        ErrorCode::ThreadNotEnabled => text.push_str(
            "\nThread networks need a build with the Cargo feature `thread` and a `[thread]` \
             section in the configuration",
        ),
        ErrorCode::UnknownThreadNetwork => {
            text.push_str("\n`matter-rs thread list` shows the Thread networks that are known");
        }
        ErrorCode::InvalidDataset => text.push_str(
            "\nA dataset is the hexadecimal text a border router gives out for its network, \
             for example with `ot-ctl dataset active -x`",
        ),
        ErrorCode::RadioNotEnabled => text.push_str(
            "\nA lent radio needs a build with the Cargo feature `ble-proxy`, \
             `[bluetooth.proxy]` and `[management]` in the configuration",
        ),
        ErrorCode::WindowAlreadyOpen => text.push_str(
            "\n`matter-rs nodes window close` closes a window that is open; a window that \
             another administrator opened has pairing codes only that one knows",
        ),
        ErrorCode::ThreadRadioNotEnabled => text.push_str(
            "\nThe radio of this machine needs a build with the Cargo feature `thread-radio`, a \
             `[thread.radio]` table in the configuration and the border router agent beside \
             the service",
        ),
        ErrorCode::ThreadRadioUnavailable => text.push_str(
            "\n`matter-rs thread radio` shows the state of the radio; the border router agent \
             is the unit `matter-rs-otbr.service`, whose log says more (`journalctl -u \
             matter-rs-otbr`). Devices on other networks are not concerned",
        ),
        ErrorCode::ThreadNetworkChanged => {
            text.push_str("\n`matter-rs thread radio` shows the network the radio is on");
        }
        ErrorCode::UnknownGroup | ErrorCode::UnknownMember => {
            text.push_str("\n`matter-rs groups list` shows the groups and their members");
        }
        ErrorCode::GroupsNotEnabled => text.push_str(
            "\nGroups need a build with the Cargo feature `groups` and `mode = \"controller\"`",
        ),
        ErrorCode::NoGroupsCluster => text.push_str(
            "\n`matter-rs nodes show` lists the clusters of every endpoint of a node; the \
             Groups cluster has the id 4",
        ),
        ErrorCode::ConfirmationMissing
            if failure.details.get("kind") == Some(&serde_json::json!("thread-radio"))
                || failure.details.get("kind") == Some(&serde_json::json!("thread-network"))
                || failure.details.get("kind") == Some(&serde_json::json!("group"))
                || failure.details.contains_key("group") => {}
        ErrorCode::ConfirmationMissing | ErrorCode::AdminChanged => {
            text.push_str(
                "\n`matter-rs nodes admins list` shows the administrators as they are now",
            );
        }
        _ => {}
    }
    text
}

/// The request that removes the administrator with `fabric_index` from the node, and the
/// question to confirm it with, from the list the device gave just now.
///
/// The vendor id and the fabric id of the request are the ones given on the command line
/// or, without them, the ones the list shows for the entry: the question names them, and
/// the service removes only an entry that still has them.
fn removal(
    listed: &Value,
    node: u64,
    fabric_index: u8,
    vendor_id: Option<u16>,
    fabric_id: Option<u64>,
) -> Result<(Request, String), Failure> {
    let refused = |code: ErrorCode, message: String| {
        Failure::new(code, message)
            .with("node", serde_json::json!(node))
            .with("fabric_index", serde_json::json!(fabric_index))
    };
    let admins = listed["admins"].as_array().map_or(&[][..], Vec::as_slice);
    let Some(entry) = admins
        .iter()
        .find(|entry| entry["fabric_index"].as_u64() == Some(u64::from(fabric_index)))
    else {
        return Err(refused(
            ErrorCode::UnknownAdmin,
            format!(
                "node {node} has no administrator with fabric index {fabric_index}; `matter-rs \
                 nodes admins list {node}` shows the ones it has"
            ),
        ));
    };
    if entry["ours"] == true {
        return Err(refused(
            ErrorCode::OwnFabric,
            format!(
                "fabric index {fabric_index} is this controller's own fabric on node {node}; \
                 `matter-rs nodes remove {node}` takes the controller off the device"
            ),
        ));
    }
    let listed_vendor = entry["vendor_id"]
        .as_u64()
        .and_then(|vendor| u16::try_from(vendor).ok());
    let listed_fabric = entry["fabric_id"].as_str().and_then(parse_fabric_id);
    let (Some(vendor_id), Some(fabric_id)) =
        (vendor_id.or(listed_vendor), fabric_id.or(listed_fabric))
    else {
        return Err(refused(
            ErrorCode::ConfirmationMissing,
            format!(
                "the device of node {node} does not name the vendor id and the fabric id of \
                 the administrator with fabric index {fabric_index}, so the removal cannot be \
                 confirmed. Give them with --vendor-id and --fabric-id when you know them"
            ),
        ));
    };
    let question = format!(
        "Remove the administrator with fabric index {fabric_index} (vendor {vendor_id}, fabric \
         {}, label {}) from node {node}? It loses the device and this cannot be undone here. \
         [y/N] ",
        fabric_id_text(fabric_id),
        label(&entry["label"]),
    );
    Ok((
        Request::AdminRemove {
            node,
            fabric_index,
            vendor_id: Some(vendor_id),
            fabric_id: Some(fabric_id),
        },
        question,
    ))
}

/// What deleting a group says when nobody can be asked.
#[cfg(feature = "groups")]
const GROUP_DELETE_UNASKED: &str = "deleting a group needs a confirmation and standard input \
                                    is no terminal: give --yes to delete without being asked";

/// The question that confirms the deletion of a group.
#[cfg(feature = "groups")]
fn group_delete_question(group: &Value) -> String {
    let members = group["members"].as_array().map_or(0, Vec::len);
    format!(
        "Delete group {} ({}) with {members} member{}? Every member device drops the group, \
         and this cannot be undone. [y/N] ",
        group["group"],
        text(&group["name"]),
        if members == 1 { "" } else { "s" },
    )
}

/// What a removal says when nobody can be asked.
const REMOVAL_UNASKED: &str = "the removal needs a confirmation and standard input is no \
                               terminal: give --yes to remove without being asked";

/// What forming a network says when nobody can be asked.
#[cfg(feature = "thread-radio")]
const FORM_UNASKED: &str = "forming a Thread network needs a confirmation and standard input \
                            is no terminal: nothing was changed. Give --yes to form it \
                            without being asked";

/// What leaving a network says when nobody can be asked.
#[cfg(feature = "thread-radio")]
const LEAVE_UNASKED: &str = "leaving the Thread network needs a confirmation and standard \
                             input is no terminal: nothing was changed. Give --yes to leave \
                             without being asked";

/// What forgetting the network in use says when nobody can be asked.
#[cfg(feature = "thread")]
const FORGET_UNASKED: &str = "forgetting the Thread network the radio of this machine is on, or \
                              may be on, needs a confirmation and standard input is no \
                              terminal: nothing was changed. Give --yes to forget it without \
                              being asked";

/// Whether the radio a survey describes is on no network; otherwise the failure the service
/// would answer a request to form one with, before anybody is asked to confirm it.
#[cfg(feature = "thread-radio")]
fn radio_is_free(around: &Value) -> Result<(), Failure> {
    let radio = &around["radio"];
    if radio["role"] == "disabled" && radio["network"].is_null() {
        return Ok(());
    }
    let which = match &radio["network"]["known_as"] {
        Value::String(name) => format!("the network {name:?}"),
        _ => String::from("a network the controller does not know"),
    };
    Err(Failure::new(
        ErrorCode::ThreadRadioInUse,
        format!(
            "the Thread radio is on {which} already: nothing was changed. It forms or joins \
             another one after `matter-rs thread leave`"
        ),
    ))
}

/// The question before a network is formed.
#[cfg(feature = "thread-radio")]
fn form_question(request: &Request) -> String {
    let Request::ThreadForm {
        name,
        network_name,
        channel,
        ..
    } = request
    else {
        return String::new();
    };
    let network_name = network_name
        .as_deref()
        .unwrap_or(super::protocol::DEFAULT_THREAD_NETWORK_NAME);
    let known = name.as_deref().unwrap_or(network_name);
    let channel = channel.map_or_else(
        || String::from("a channel the radio chooses"),
        |channel| format!("channel {channel}"),
    );
    format!(
        "Form a new Thread network {network_name:?} on {channel} with the radio of this \
         machine? It gets a new network key, is kept as {known:?} and becomes the default \
         network for the Thread devices commissioned from now on. [y/N] "
    )
}

/// The question before the radio leaves its network.
#[cfg(feature = "thread-radio")]
fn leave_question(radio: &Value) -> String {
    let network = &radio["network"];
    let which = match (&network["known_as"], &network["network_name"]) {
        (Value::String(name), _) => format!("the Thread network {name:?}"),
        (_, Value::String(name)) => {
            format!("the Thread network {name:?}, which the controller does not know")
        }
        _ => String::from("its Thread network"),
    };
    format!(
        "Let the radio of this machine leave {which}? The devices of that network are not \
         reached through this machine afterwards and the radio forgets the network; a network \
         the controller knows stays known. [y/N] "
    )
}

/// Names in a request to leave the network `radio` is on: the one that is shown is the one
/// that is confirmed. Whether there is something to ask: not when the command names another
/// network, which the service then refuses.
#[cfg(feature = "thread-radio")]
fn names_shown_network(request: &mut Request, radio: &Value) -> bool {
    let Request::ThreadLeave {
        extended_pan_id,
        name,
        ..
    } = request
    else {
        return true;
    };
    let network = &radio["network"];
    *extended_pan_id = network["extended_pan_id"]
        .as_str()
        .and_then(|id| u64::from_str_radix(id, 16).ok());
    let known = network["known_as"].as_str();
    if let (Some(named), true) = (name.as_deref(), network.is_object())
        && Some(named) != known
    {
        return false;
    }
    if name.is_none() {
        *name = known.map(String::from);
    }
    true
}

/// The question before a network is forgotten that the radio of this machine is on or may be
/// on, from the refusal of the service; `None` for any other failure.
#[cfg(feature = "thread")]
fn forget_question(failure: &Failure) -> Option<String> {
    let detail = |key: &str| failure.details.get(key).unwrap_or(&Value::Null);
    if failure.code != ErrorCode::ConfirmationMissing || *detail("kind") != "thread-network" {
        return None;
    }
    let network = match detail("thread_network") {
        Value::String(name) => format!("the Thread network {name:?}"),
        _ => String::from("the Thread network"),
    };
    let which = if *detail("in_use") == true {
        format!("Forget {network}, which the radio of this machine is on?")
    } else {
        format!(
            "Forget {network}? It is not known whether the radio of this machine is on it, \
             because the radio cannot be asked."
        )
    };
    Some(format!(
        "{which} The radio stays on its network, but the controller has the key of the \
         forgotten one no longer: once the radio has left it, no device and no radio joins \
         it again without its dataset. [y/N] "
    ))
}

/// Whether an answer to a yes-or-no question is a yes.
fn is_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Asks the question on the terminal; anything but a yes is a no. Without a terminal there
/// is nobody to ask, and nothing is taken as a yes.
///
/// `unasked` is the message for that case; it says what was not done and how to do it
/// without being asked.
async fn confirmed(question: &str, unasked: &str) -> Result<bool, Failure> {
    if !io::stdin().is_terminal() {
        return Err(Failure::new(ErrorCode::ConfirmationMissing, unasked).with(
            "kind",
            serde_json::json!(match unasked {
                REMOVAL_UNASKED => "admin",
                #[cfg(feature = "groups")]
                GROUP_DELETE_UNASKED => "group",
                #[cfg(feature = "thread")]
                FORGET_UNASKED => "thread-network",
                _ => "thread-radio",
            }),
        ));
    }
    eprint!("{}", lines(question));
    let _ = io::stderr().flush();
    let read = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        io::stdin().read_line(&mut line).map(|_| line)
    });
    match read.await {
        Ok(Ok(line)) => Ok(is_yes(&line)),
        Ok(Err(error)) => Err(Failure::new(
            ErrorCode::Internal,
            format!("cannot read the terminal: {error}"),
        )),
        Err(error) => Err(Failure::new(
            ErrorCode::Internal,
            format!("cannot read the terminal: {error}"),
        )),
    }
}

/// Reads the pairing code: from the file, from standard input when that is no terminal, and
/// from a prompt without echo otherwise.
async fn pairing_code(file: Option<&Path>) -> Result<Secret<String>, String> {
    let text = match file {
        Some(path) if path != Path::new("-") => read_limited(
            std::fs::File::open(path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?,
        )
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?,
        Some(_) => read_limited(io::stdin().lock())
            .map_err(|error| format!("cannot read standard input: {error}"))?,
        None if !io::stdin().is_terminal() => read_limited(io::stdin().lock())
            .map_err(|error| format!("cannot read standard input: {error}"))?,
        None => prompt("Pairing code (manual code or QR text, not shown): ").await?,
    };
    // The first line: a file written with an editor ends with a line feed.
    let code = text.lines().next().unwrap_or("").trim();
    if code.is_empty() {
        return Err(String::from("the pairing code is empty"));
    }
    check_code(code).map_err(|failure| failure.message)?;
    Ok(Secret::new(String::from(code)))
}

/// Reads the password of the Wi-Fi network: from the file, or from a prompt without echo.
/// Standard input that is no terminal is read only when it is asked for with `-`: it may
/// hold the pairing code.
async fn wifi_network(source: WifiSource) -> Result<WifiArgs, String> {
    let text = match source.password_file.as_deref() {
        Some(path) if path != Path::new("-") => read_limited(
            std::fs::File::open(path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?,
        )
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?,
        Some(_) => read_limited(io::stdin().lock())
            .map_err(|error| format!("cannot read standard input: {error}"))?,
        None if io::stdin().is_terminal() => {
            prompt("Wi-Fi password (not shown; empty for an open network): ").await?
        }
        None => {
            return Err(String::from(
                "the Wi-Fi password cannot be asked for without a terminal: give \
                 `--wifi-password-file <path>` (it is never an argument)",
            ));
        }
    };
    let password = password_line(&text);
    check_wifi(&source.ssid, password).map_err(|failure| failure.message)?;
    Ok(WifiArgs {
        ssid: Secret::new(source.ssid),
        password: Secret::new(String::from(password)),
    })
}

/// Reads the dataset of a Thread network: from the file, from standard input when that is
/// no terminal, and from a prompt without echo otherwise. It is never an argument.
#[cfg(feature = "thread")]
async fn thread_dataset(file: Option<&Path>) -> Result<Secret<String>, String> {
    use crate::control::protocol::{MAX_THREAD_DATASET_TEXT_LEN, check_thread_dataset};

    // Twice what a dataset can be: a text that is too long is told apart from one that
    // was cut.
    let limited = |source: &mut dyn io::Read| {
        let mut text = String::new();
        source
            .take(2 * MAX_THREAD_DATASET_TEXT_LEN as u64)
            .read_to_string(&mut text)
            .map(|_| text)
    };
    let text = match file {
        Some(path) if path != Path::new("-") => limited(
            &mut std::fs::File::open(path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?,
        )
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?,
        Some(_) => limited(&mut io::stdin().lock())
            .map_err(|error| format!("cannot read standard input: {error}"))?,
        None if !io::stdin().is_terminal() => limited(&mut io::stdin().lock())
            .map_err(|error| format!("cannot read standard input: {error}"))?,
        None => prompt("Thread dataset (hexadecimal, not shown): ").await?,
    };
    let text = text.trim();
    check_thread_dataset(text).map_err(|failure| failure.message)?;
    Ok(Secret::new(String::from(text)))
}

/// The password in what a prompt or a file gave: its first line without the line end. A
/// password may begin or end with a space, so nothing else is cut off.
fn password_line(text: &str) -> &str {
    text.split(['\n', '\r']).next().unwrap_or("")
}

/// Reads a source that holds a pairing code and little else.
fn read_limited(source: impl io::Read) -> io::Result<String> {
    let mut text = String::new();
    source
        .take(4 * MAX_CODE_LEN.max(MAX_WIFI_PASSWORD_LEN) as u64)
        .read_to_string(&mut text)?;
    Ok(text)
}

/// Asks for a secret on the terminal with the echo switched off, and switches it back on
/// however the prompt ends.
async fn prompt(question: &str) -> Result<String, String> {
    use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};

    let stdin = io::stdin();
    let saved = tcgetattr(&stdin).map_err(|error| format!("cannot read the terminal: {error}"))?;
    let mut silent = saved.clone();
    silent.local_modes.remove(LocalModes::ECHO);
    silent.local_modes.insert(LocalModes::ECHONL);
    tcsetattr(&stdin, OptionalActions::Flush, &silent)
        .map_err(|error| format!("cannot switch the terminal's echo off: {error}"))?;
    eprint!("{question}");
    let _ = io::stderr().flush();
    let read = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        io::stdin().read_line(&mut line).map(|_| line)
    });
    let line = tokio::select! {
        line = read => line,
        _ = tokio::signal::ctrl_c() => {
            let _ = tcsetattr(&stdin, OptionalActions::Now, &saved);
            eprintln!();
            std::process::exit(i32::from(EXIT_INTERRUPTED));
        }
    };
    let _ = tcsetattr(&stdin, OptionalActions::Now, &saved);
    match line {
        Ok(Ok(line)) => Ok(line),
        Ok(Err(error)) => Err(format!("cannot read the terminal: {error}")),
        Err(error) => Err(format!("cannot read the terminal: {error}")),
    }
}

/// A connection to the control socket.
struct Connection {
    lines: Lines<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl Connection {
    async fn open(state_dir: &Path) -> Result<Self, String> {
        let path = path_in(state_dir);
        let directory = state_dir.display();
        let stream = UnixStream::connect(&path)
            .await
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => format!(
                    "no matter-rs controller runs on the state directory {directory}: it has no \
                 {SOCKET_NAME}. Start the service with `mode = \"controller\"`, or name its \
                 state directory with `--state-dir`"
                ),
                io::ErrorKind::ConnectionRefused => format!(
                    "no matter-rs controller runs on the state directory {directory}: nobody \
                 answers on its {SOCKET_NAME}, which a service that was killed left behind"
                ),
                io::ErrorKind::PermissionDenied => format!(
                    "{} is for the user of the service and for root: run the command as one of \
                 them",
                    path.display()
                ),
                _ => format!("cannot connect to {}: {error}", path.display()),
            })?;
        let (reader, writer) = stream.into_split();
        Ok(Self {
            lines: Lines::new(reader, MAX_LINE),
            writer,
        })
    }

    async fn send(&mut self, request: &Request) -> Result<(), Failure> {
        // The line holds the pairing code of a commissioning: it goes to the socket and
        // nowhere else.
        let mut line = request_line(request);
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .map_err(|error| lost(&error))
    }

    async fn reply(&mut self) -> Result<Reply, Failure> {
        match self.lines.next().await {
            Ok(Line::Text(line)) => parse_reply(&line),
            Ok(Line::TooLong) => Err(Failure::new(
                ErrorCode::Internal,
                "the service sent an answer that is too long",
            )),
            Ok(Line::End) => Err(Failure::new(
                ErrorCode::Stopping,
                "the service closed the connection: it is stopping",
            )),
            Err(error) => Err(lost(&error)),
        }
    }

    /// Sends the request and waits for its answer. The steps of a commissioning are shown
    /// on standard error as they happen, and Ctrl-C cancels it.
    async fn ask(&mut self, request: &Request, json: bool) -> Result<Value, Failure> {
        self.send(request).await?;
        if matches!(request, Request::Discover { .. }) {
            // The service says first how long it listens: only it knows whether it
            // searches over Bluetooth.
            loop {
                match self.reply().await? {
                    Reply::Ok(value) => return Ok(value),
                    Reply::Error(failure) => return Err(failure),
                    Reply::Event(event) => {
                        if !json && let Some(line) = searching(&event) {
                            eprintln!("{line}");
                        }
                    }
                }
            }
        }
        if !matches!(request, Request::Commission { .. }) {
            return match self.reply().await? {
                Reply::Ok(value) => Ok(value),
                Reply::Error(failure) => Err(failure),
                Reply::Event(_) => Err(Failure::new(
                    ErrorCode::Internal,
                    "the service sent a line that is no answer",
                )),
            };
        }
        let mut shown = 0;
        let mut cancelled = false;
        loop {
            let reply = tokio::select! {
                reply = self.reply() => reply?,
                _ = tokio::signal::ctrl_c(), if !cancelled => {
                    cancelled = true;
                    eprintln!("cancelling the commissioning ...");
                    self.send(&Request::Cancel(None)).await?;
                    continue;
                }
            };
            match reply {
                Reply::Ok(value) => return Ok(value),
                Reply::Error(failure) => return Err(failure),
                Reply::Event(event) => {
                    if !json {
                        shown = show_progress(&event, shown);
                    }
                }
            }
        }
    }
}

fn lost(error: &io::Error) -> Failure {
    Failure::new(
        ErrorCode::Stopping,
        format!("the connection to the service was lost: {error}"),
    )
}

/// What is said at the start of a discovery, from what the service announced; nothing when
/// it names no time.
fn searching(announcement: &Value) -> Option<String> {
    let seconds = announcement["window_s"].as_u64()?;
    Some(format!(
        "looking for commissionable devices ({seconds} seconds) ..."
    ))
}

/// Prints the steps of a commissioning that were not shown yet; returns how many are shown.
fn show_progress(event: &Value, shown: usize) -> usize {
    let steps = event["steps"].as_array().map_or(&[][..], Vec::as_slice);
    if shown == 0 && steps.is_empty() {
        eprintln!(
            "commissioning {} as node {} ...",
            event["id"], event["node"]
        );
    }
    for step in steps.iter().skip(shown) {
        eprintln!("  {}", self::shown(step.as_str().unwrap_or("?")));
    }
    steps.len().max(shown)
}

/// Whether a character changes what a terminal shows instead of being shown: the control
/// characters (C0, DEL, C1), and the invisible format characters of Unicode, among them
/// the ones that reorder text (bidirectional marks, embeddings, overrides and isolates),
/// zero-width characters, line and paragraph separators and tags.
fn is_unsafe_to_show(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{ad}'
                | '\u{61c}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{e0000}'..='\u{e007f}'
        )
}

/// Text that did not come from this program, as it is safe to show on a terminal.
///
/// A device chooses its names, another administrator the label of its fabric, and an error
/// may quote either. Shown as they come, an escape sequence, a carriage return or a line
/// break in them could overwrite or imitate a row of a table or the question before a
/// removal, and a bidirectional override could reorder what is read. Every character that
/// is not shown as itself is therefore written as a visible escape such as `\u{1b}`; a
/// column is as wide as what is shown.
fn shown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        if is_unsafe_to_show(character) {
            out.push_str(&format!("\\u{{{:x}}}", u32::from(character)));
        } else {
            out.push(character);
        }
    }
    out
}

/// What this program wrote for people, line by line, as it goes to the terminal. Text from
/// elsewhere is made safe where it is put in ([`shown`], [`text`]), line breaks included;
/// this is the last look at everything else on the way out, and it keeps the line breaks,
/// which by then are only ours.
fn lines(text: &str) -> String {
    text.split('\n').map(shown).collect::<Vec<_>>().join("\n")
}

/// A value of an answer as text for people: a string without its quotes, anything else as
/// JSON, and nothing in it that a terminal would act on.
fn text(value: &Value) -> String {
    match value {
        Value::Null => String::from("-"),
        Value::String(text) => shown(text),
        // JSON escapes the C0 characters of the strings inside itself, and nothing else.
        other => shown(&other.to_string()),
    }
}

/// An answer or an error as one line of JSON for scripts. It is the same JSON, whatever
/// reads it gets the same strings: the characters JSON leaves as they are and a terminal
/// acts on (DEL, C1, invisible format characters) are written as JSON's own `\uXXXX`
/// escapes. Outside its strings JSON is ASCII, so only strings are touched.
fn json_line(value: &Value) -> String {
    let line = value.to_string();
    let mut out = String::with_capacity(line.len());
    for character in line.chars() {
        if is_unsafe_to_show(character) {
            let mut units = [0_u16; 2];
            for unit in character.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            out.push(character);
        }
    }
    out
}

/// Rows as a table with the columns as wide as their widest cell.
fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|cell| cell.chars().count()).collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    let mut line = |cells: Vec<&str>| {
        let mut text = String::new();
        for (index, cell) in cells.iter().enumerate() {
            if index > 0 {
                text.push_str("  ");
            }
            text.push_str(cell);
            if index + 1 < cells.len() {
                let pad = widths[index].saturating_sub(cell.chars().count());
                text.extend(std::iter::repeat_n(' ', pad));
            }
        }
        out.push_str(text.trim_end());
        out.push('\n');
    };
    line(header.to_vec());
    for row in rows {
        line(row.iter().map(String::as_str).collect());
    }
    out
}

fn findings(list: &Value) -> String {
    let mut out = String::new();
    for finding in list.as_array().map_or(&[][..], Vec::as_slice) {
        out.push_str(&format!(
            "  attestation finding {} ({}): {}\n",
            text(&finding["kind"]),
            if finding["accepted"] == true {
                "accepted by the configuration"
            } else {
                "not accepted"
            },
            text(&finding["detail"]),
        ));
    }
    out
}

/// The answer to a request as text for people.
fn render(request: &Request, answer: &Value) -> String {
    match request {
        Request::State => render_state(answer),
        Request::Nodes => render_nodes(answer),
        Request::Node(_) => render_node(answer),
        Request::Discover { .. } => render_discovered(answer),
        Request::Commission { .. } | Request::Commissioning(_) | Request::Cancel(_) => {
            let mut out = findings(&answer["findings"]);
            out.push_str(&format!(
                "commissioning {}: {}, node {}\n",
                answer["id"],
                text(&answer["state"]),
                answer["node"]
            ));
            out
        }
        Request::Label { .. } => match &answer["label"] {
            Value::Null => format!("node {}: label cleared\n", answer["node"]),
            label => format!("node {}: label set to {}\n", answer["node"], text(label)),
        },
        Request::Remove { .. } => render_removal(answer),
        Request::WindowOpen { .. } => render_window(answer),
        Request::WindowClose(_) => {
            format!("commissioning window of node {} closed\n", answer["node"])
        }
        Request::RadioOpen { .. } => render_radio(answer),
        Request::RadioClose => format!(
            "no machine is let in any more to lend its Bluetooth radio; {} disconnected\n",
            answer["disconnected"]
        ),
        Request::Admins(_) => render_admins(answer),
        Request::Updates | Request::UpdateCheck(None) => render_updates(answer),
        Request::UpdateCheck(Some(_))
        | Request::UpdateStatus(_)
        | Request::UpdateInstall { .. }
        | Request::UpdateCancel(_) => render_update(answer),
        Request::ThreadNetworks => render_thread_networks(answer),
        Request::ThreadNetwork(_) => render_thread_network(answer),
        Request::ThreadImport { .. } => format!(
            "Thread network {} {}{}\n",
            text(&answer["name"]),
            if answer["replaced"] == true {
                "updated with its new dataset"
            } else {
                "imported"
            },
            if answer["default"] == true {
                "; it is the default network"
            } else {
                ""
            },
        ),
        Request::ThreadForget { .. } => match &answer["default"] {
            Value::Null => format!(
                "Thread network {} forgotten; no network is known any more\n",
                text(&answer["name"])
            ),
            default => format!(
                "Thread network {} forgotten; the default network is {}\n",
                text(&answer["name"]),
                text(default)
            ),
        },
        Request::ThreadDefault(_) => {
            format!(
                "the default Thread network is {}\n",
                text(&answer["default"])
            )
        }
        Request::ThreadRouters { .. } => render_thread_routers(answer),
        Request::ThreadRadio => render_thread_radio(answer),
        Request::ThreadSurvey { .. } => render_thread_survey(answer),
        Request::ThreadForm { .. } => format!(
            "Thread network {} formed on channel {} (network name {}, extended PAN id {}); it \
             is the default network\n{}",
            text(&answer["name"]),
            text(&answer["channel"]),
            text(&answer["network_name"]),
            text(&answer["extended_pan_id"]),
            render_thread_radio(&answer["radio"]),
        ),
        Request::ThreadJoin { .. } => format!(
            "{}\n{}",
            if answer["joined"] == true {
                format!(
                    "the Thread radio joined the network {}",
                    text(&answer["name"])
                )
            } else {
                format!(
                    "the Thread radio is on the network {} already",
                    text(&answer["name"])
                )
            },
            render_thread_radio(&answer["radio"]),
        ),
        Request::ThreadLeave { .. } => match &answer["name"] {
            Value::Null => String::from("the Thread radio left its network\n"),
            name => format!(
                "the Thread radio left the network {}; the controller still knows it\n",
                text(name)
            ),
        },
        Request::Exposure(_) | Request::Expose { .. } => render_exposure(answer),
        Request::Groups => render_groups(answer),
        Request::Group(_)
        | Request::GroupCreate { .. }
        | Request::GroupChange { .. }
        | Request::GroupAdd { .. }
        | Request::GroupRemove { .. } => render_group(answer),
        Request::GroupDelete { .. } => {
            let mut out = format!("group {} deleted\n", answer["group"]);
            out.push_str(&render_leaving(&answer["leaving"]));
            out
        }
        Request::GroupSend { .. } => {
            let mut out = format!(
                "{} sent to group {}; what its members did is what they report\n",
                text(&answer["command"]),
                answer["group"]
            );
            let not_ready = answer["not_ready"]
                .as_array()
                .map_or(&[][..], Vec::as_slice);
            if !not_ready.is_empty() {
                out.push_str("not ready to hear it:\n");
                out.push_str(&render_members(not_ready));
            }
            out
        }
        Request::AdminRemove { .. } => {
            let removed = &answer["removed"];
            format!(
                "administrator with fabric index {} (vendor {}, fabric {}) removed from node {}\n",
                removed["fabric_index"],
                text(&removed["vendor_id"]),
                text(&removed["fabric_id"]),
                answer["node"]
            )
        }
    }
}

/// How often an update that is followed is asked for.
const INSTALL_POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether the answer to an installation is an update that has ended without updating the
/// device. An update that is still in progress has not failed.
fn update_failed(node: &Value) -> bool {
    node["update"].is_null() && node["last"]["end"] != "updated"
}

/// A version as people read it: the number, and the vendor's text for it where there is one.
fn version_words(version: &Value, version_string: &Value) -> String {
    match (version, version_string.as_str()) {
        (Value::Null, _) => String::from("-"),
        (version, Some(name)) => format!("{version} ({})", shown(name)),
        (version, None) => version.to_string(),
    }
}

/// Where an update that was found comes from.
fn found_source(found: &Value) -> String {
    match found["source"].as_str() {
        Some("folder") => format!("folder, file {}", text(&found["file"])),
        Some("ledger") => format!("ledger {}", text(&found["ledger"])),
        _ => text(&found["source"]),
    }
}

/// Where an update in progress is, in one line.
fn update_progress(update: &Value) -> String {
    let mut out = format!(
        "update to version {}: {}",
        update["version"],
        text(&update["step"])
    );
    let amount = match update["step"].as_str() {
        Some("downloading" | "copying") => &update["download"],
        _ => &update["transfer"],
    };
    if amount.is_object() && update["step"] != "applying" {
        out.push_str(&format!(", {} of {} bytes", amount["done"], amount["size"]));
    }
    if let Some(waiting) = update["waiting"].as_str() {
        out.push_str(&format!("; the device says it is {}", shown(waiting)));
    }
    out
}

/// What there is for a node, in a few words for a table.
fn availability_words(node: &Value) -> String {
    match node["availability"].as_str() {
        Some("available") => {
            version_words(&node["found"]["version"], &node["found"]["version_string"])
        }
        Some("up-to-date") => String::from("up to date"),
        Some("no-information") => String::from("no information"),
        Some("newer-without-file") => {
            format!("{} is listed, no file", node["newer"]["version"])
        }
        Some("not-supported") => String::from("takes no updates"),
        Some("unknown") => String::from("not known"),
        _ => text(&node["availability"]),
    }
}

/// The firmware updates of every node.
fn render_updates(answer: &Value) -> String {
    let nodes = answer["nodes"].as_array().map_or(&[][..], Vec::as_slice);
    let mut out = if nodes.is_empty() {
        String::from("no nodes; `matter-rs nodes commission` adds a device\n")
    } else {
        let rows: Vec<Vec<String>> = nodes
            .iter()
            .map(|node| {
                vec![
                    text(&node["node"]),
                    version_words(
                        &node["installed"]["version"],
                        &node["installed"]["version_string"],
                    ),
                    availability_words(node),
                    if node["found"].is_object() {
                        found_source(&node["found"])
                    } else {
                        String::from("-")
                    },
                    if node["update"].is_object() {
                        text(&node["update"]["step"])
                    } else {
                        text(&node["last"]["end"])
                    },
                    text(&node["label"]),
                ]
            })
            .collect();
        table(
            &["NODE", "INSTALLED", "UPDATE", "SOURCE", "LAST", "LABEL"],
            &rows,
        )
    };
    let ledger = &answer["ledger"];
    if ledger["check"] == true {
        let names: Vec<String> = ledger["ledgers"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(text)
            .collect();
        out.push_str(&format!("ledger: {}", names.join(", ")));
        match &ledger["last_check"] {
            Value::Null => out.push_str("; not asked yet\n"),
            check => match check["error"].as_str() {
                None => out.push_str("; the last question was answered\n"),
                Some(error) => out.push_str(&format!(
                    "; could not be asked: {}; what was known before is shown\n",
                    shown(error)
                )),
            },
        }
    } else {
        out.push_str(
            "ledger: not asked (`controller.updates.check` is off); \"no information\" does \
             not mean up to date\n",
        );
    }
    let folder = &answer["folder"];
    if folder.is_object() {
        out.push_str(&format!(
            "folder: {}: {} image file(s)\n",
            text(&folder["path"]),
            folder["images"]
        ));
        if let Some(error) = folder["error"].as_str() {
            out.push_str(&format!("folder: {}\n", shown(error)));
        }
        for problem in folder["problems"].as_array().map_or(&[][..], Vec::as_slice) {
            out.push_str(&format!(
                "folder: {} is left out: {}\n",
                text(&problem["file"]),
                text(&problem["problem"])
            ));
        }
    }
    if let Some(node) = answer["in_progress"].as_u64() {
        out.push_str(&format!("an update of node {node} is in progress\n"));
    }
    out
}

/// The firmware update of one node.
fn render_update(node: &Value) -> String {
    let id = &node["node"];
    let mut out = format!(
        "node {id}{}: runs version {}\n",
        match node["label"].as_str() {
            Some(label) => format!(" ({})", shown(label)),
            None => String::new(),
        },
        version_words(
            &node["installed"]["version"],
            &node["installed"]["version_string"],
        ),
    );
    let found = &node["found"];
    match node["availability"].as_str() {
        Some("available") => {
            out.push_str(&format!(
                "update: version {} from the {}, {} bytes\n",
                version_words(&found["version"], &found["version_string"]),
                found_source(found),
                found["size"],
            ));
            if let Some(notes) = found["release_notes"].as_str() {
                out.push_str(&format!("release notes: {}\n", shown(notes)));
            }
            if node["update"].is_null() {
                out.push_str(&format!(
                    "install it with `matter-rs nodes update install {id} --version {}`\n",
                    found["version"]
                ));
            }
        }
        Some("up-to-date") => {
            out.push_str("update: none; the ledger lists nothing newer for this product\n");
        }
        Some("no-information") => out.push_str(
            "update: no information: the ledger has no entry for this product or is not asked, \
             and the folder has nothing newer. This does not mean the device is up to date\n",
        ),
        Some("newer-without-file") => out.push_str(&format!(
            "update: the ledger lists version {}, which cannot be installed: {}\n",
            node["newer"]["version"],
            text(&node["newer"]["reason"])
        )),
        Some("not-supported") => {
            out.push_str("update: the device takes no updates over Matter\n");
        }
        _ => out.push_str("update: not known yet\n"),
    }
    if let Some(error) = node["checked"]["error"].as_str() {
        out.push_str(&format!(
            "ledger: could not be asked: {}{}\n",
            shown(error),
            if node["known_since"].is_null() {
                ""
            } else {
                "; what was known before is shown"
            }
        ));
    }
    if node["update"].is_object() {
        out.push_str(&format!(
            "in progress: {}\n",
            update_progress(&node["update"])
        ));
    }
    let last = &node["last"];
    if last.is_object() {
        out.push_str(&format!(
            "last update: to version {} from the {}: {}: {}\n",
            last["version"],
            text(&last["source"]),
            text(&last["end"]),
            text(&last["message"])
        ));
    }
    out
}

/// The members of a group as a table.
fn render_members(members: &[Value]) -> String {
    let rows: Vec<Vec<String>> = members
        .iter()
        .map(|member| {
            vec![
                text(&member["node"]),
                text(&member["endpoint"]),
                match &member["kind"] {
                    Value::Null => text(&member["state"]),
                    kind => format!("{} ({})", text(&member["state"]), text(kind)),
                },
                match &member["reason"] {
                    Value::Null => String::new(),
                    reason => text(reason),
                },
            ]
        })
        .collect();
    table(&["NODE", "ENDPOINT", "STATE", "REASON"], &rows)
}

/// The devices that still have to drop a group.
fn render_leaving(leaving: &Value) -> String {
    let mut out = String::new();
    for device in leaving.as_array().map_or(&[][..], Vec::as_slice) {
        let endpoints: Vec<String> = device["endpoints"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(text)
            .collect();
        out.push_str(&format!(
            "node {} still has to drop it (endpoint {}); it is told when it is back\n",
            device["node"],
            endpoints.join(", ")
        ));
    }
    out
}

/// One group with its members.
fn render_group(group: &Value) -> String {
    let mut out = format!(
        "group {}: {} (topic {}, `set` {})\n",
        group["group"],
        text(&group["name"]),
        text(&group["topic"]),
        if group["set"] == true { "on" } else { "off" },
    );
    let members = group["members"].as_array().map_or(&[][..], Vec::as_slice);
    if members.is_empty() {
        out.push_str("no members\n");
    } else {
        out.push_str(&render_members(members));
    }
    out.push_str(&render_leaving(&group["leaving"]));
    out
}

/// The groups of the controller.
fn render_groups(answer: &Value) -> String {
    let groups = answer["groups"].as_array().map_or(&[][..], Vec::as_slice);
    if groups.is_empty() {
        return String::from("no groups\n");
    }
    let rows: Vec<Vec<String>> = groups
        .iter()
        .map(|group| {
            vec![
                text(&group["group"]),
                text(&group["name"]),
                text(&group["topic"]),
                String::from(if group["set"] == true { "on" } else { "off" }),
                text(&group["done"]),
                text(&group["pending"]),
                text(&group["refused"]),
            ]
        })
        .collect();
    let mut out = table(
        &[
            "GROUP", "NAME", "TOPIC", "SET", "DONE", "PENDING", "REFUSED",
        ],
        &rows,
    );
    if let Some(max) = answer["max_groups"].as_u64() {
        out.push_str(&format!("{} of {max} groups\n", groups.len()));
    }
    out
}

/// Whether a key of a dataset is there. The key itself is in no answer.
fn key_word(present: &Value) -> &'static str {
    if present == true {
        "present"
    } else {
        "missing"
    }
}

/// The Thread networks the controller knows.
fn render_thread_networks(answer: &Value) -> String {
    let networks = answer["networks"].as_array().map_or(&[][..], Vec::as_slice);
    if networks.is_empty() {
        return String::from(
            "no Thread network is known; `matter-rs thread import` takes the dataset of one\n",
        );
    }
    let rows: Vec<Vec<String>> = networks
        .iter()
        .map(|network| {
            vec![
                text(&network["name"]),
                String::from(if network["default"] == true {
                    "yes"
                } else {
                    "-"
                }),
                text(&network["network_name"]),
                text(&network["channel"]),
                text(&network["pan_id"]),
                text(&network["extended_pan_id"]),
                String::from(key_word(&network["has_network_key"])),
            ]
        })
        .collect();
    table(
        &[
            "NAME",
            "DEFAULT",
            "NETWORK NAME",
            "CHANNEL",
            "PAN ID",
            "EXTENDED PAN ID",
            "NETWORK KEY",
        ],
        &rows,
    )
}

/// One Thread network: what its dataset says that is no secret.
fn render_thread_network(network: &Value) -> String {
    let mut out = format!(
        "Thread network {}{}\n",
        text(&network["name"]),
        if network["default"] == true {
            " (the default network)"
        } else {
            ""
        }
    );
    for (title, value) in [
        ("network name", text(&network["network_name"])),
        ("channel", text(&network["channel"])),
        ("PAN id", text(&network["pan_id"])),
        ("extended PAN id", text(&network["extended_pan_id"])),
        ("mesh-local prefix", text(&network["mesh_local_prefix"])),
        ("active timestamp", text(&network["active_timestamp"])),
        (
            "network key",
            format!("{} (never shown)", key_word(&network["has_network_key"])),
        ),
        (
            "PSKc",
            format!("{} (never shown)", key_word(&network["has_pskc"])),
        ),
    ] {
        out.push_str(&format!("  {title}: {value}\n"));
    }
    out
}

/// The border routers that answered a search.
fn render_thread_routers(answer: &Value) -> String {
    let routers = answer["border_routers"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    if routers.is_empty() {
        return format!(
            "no border router answered within {} seconds\n",
            answer["window_s"]
        );
    }
    let rows: Vec<Vec<String>> = routers
        .iter()
        .map(|router| {
            vec![
                text(&router["instance"]),
                text(&router["vendor"]),
                text(&router["model"]),
                text(&router["network_name"]),
                text(&router["extended_pan_id"]),
                text(&router["known_as"]),
                text(&router["omr_prefix"]),
            ]
        })
        .collect();
    table(
        &[
            "BORDER ROUTER",
            "VENDOR",
            "MODEL",
            "NETWORK NAME",
            "EXTENDED PAN ID",
            "KNOWN AS",
            "PREFIX",
        ],
        &rows,
    )
}

/// The network a radio is on, in a few words.
fn radio_network_words(radio: &Value) -> String {
    let network = &radio["network"];
    if !network.is_object() {
        return String::from("on no network");
    }
    let which = match &network["known_as"] {
        Value::String(name) => format!("on the network {}", shown(name)),
        _ => format!(
            "on a network the controller does not know (network name {}, extended PAN id {})",
            text(&network["network_name"]),
            text(&network["extended_pan_id"])
        ),
    };
    format!("{which}, channel {}", text(&network["channel"]))
}

/// The radio of this machine: its state, its network and its neighbours, or why it cannot
/// be used.
fn render_thread_radio(radio: &Value) -> String {
    if radio["configured"] != true {
        return String::from("no Thread radio is configured (`[thread.radio]`)\n");
    }
    let mut out = format!(
        "Thread radio {} (interface {})\n",
        text(&radio["settings"]["device"]),
        text(&radio["settings"]["interface"]),
    );
    if radio["state"] != "running" {
        out.push_str(&format!(
            "  state: cannot be used: {} ({})\n",
            text(&radio["message"]),
            text(&radio["reason"])
        ));
        if let Some(status) = radio["exit_status"].as_i64() {
            out.push_str(&format!("  exit status of the agent: {status}\n"));
        }
        return out;
    }
    out.push_str(&format!(
        "  state: running, role {}, {}\n",
        text(&radio["role"]),
        radio_network_words(radio)
    ));
    let network = &radio["network"];
    if network.is_object() {
        out.push_str(&format!(
            "  network name: {}\n  PAN id: {}\n  extended PAN id: {}\n",
            text(&network["network_name"]),
            text(&network["pan_id"]),
            text(&network["extended_pan_id"]),
        ));
    }
    out.push_str(&format!(
        "  radio: {}\n  agent: {}\n",
        text(&radio["radio_version"]),
        text(&radio["agent_version"])
    ));
    match radio["neighbours"].as_array() {
        None => out.push_str("  neighbours: not known\n"),
        Some(neighbours) if neighbours.is_empty() => out.push_str("  neighbours: none\n"),
        Some(neighbours) => {
            out.push_str(&format!("  neighbours: {}\n", neighbours.len()));
            let rows: Vec<Vec<String>> = neighbours
                .iter()
                .map(|neighbour| {
                    vec![
                        text(&neighbour["extended_address"]),
                        text(&neighbour["rloc16"]),
                        String::from(if neighbour["child"] == true {
                            "child"
                        } else {
                            "router"
                        }),
                        text(&neighbour["average_rssi"]),
                        text(&neighbour["link_quality_in"]),
                        text(&neighbour["age_s"]),
                    ]
                })
                .collect();
            out.push_str(&table(
                &["NEIGHBOUR", "RLOC16", "KIND", "RSSI", "LQI", "AGE S"],
                &rows,
            ));
        }
    }
    out
}

/// What is around the radio: the networks it hears and the border routers on the local
/// network.
fn render_thread_survey(answer: &Value) -> String {
    let mut out = render_thread_radio(&answer["radio"]);
    let heard = answer["heard"].as_array().map_or(&[][..], Vec::as_slice);
    if heard.is_empty() {
        out.push_str("the radio hears no IEEE 802.15.4 network (Thread or Zigbee)\n");
    } else {
        out.push_str("IEEE 802.15.4 networks the radio hears (Thread or Zigbee):\n");
        let rows: Vec<Vec<String>> = heard
            .iter()
            .map(|beacon| {
                vec![
                    text(&beacon["channel"]),
                    text(&beacon["pan_id"]),
                    text(&beacon["rssi"]),
                    text(&beacon["lqi"]),
                    text(&beacon["extended_address"]),
                ]
            })
            .collect();
        out.push_str(&table(
            &["CHANNEL", "PAN ID", "RSSI", "LQI", "ADDRESS"],
            &rows,
        ));
    }
    if answer["border_routers"].is_null() {
        out.push_str("the local network could not be searched for border routers\n");
    } else {
        out.push_str("border routers on the local network:\n");
        out.push_str(&render_thread_routers(answer));
    }
    out
}

/// What became of a part, in a word or two: bridged on, or why it is not. A part that is not
/// to be bridged on has none.
fn bridged_word(part: &Value) -> &'static str {
    if part["bridged"] != true {
        return "-";
    }
    match part["outcome"].as_str() {
        Some("bridged") => "yes",
        Some("no-room") => "no room",
        Some("refused") => "refused",
        _ => "not known yet",
    }
}

/// The parts that are to be bridged on and are not, with what to do about it: a line per
/// reason, empty when there are none.
fn not_bridged(exposure: &Value) -> String {
    let endpoints = |outcome: &str| -> Option<String> {
        let endpoints: Vec<String> = exposure["parts"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .filter(|part| part["bridged"] == true && part["outcome"] == outcome)
            .map(|part| text(&part["endpoint"]))
            .collect();
        (!endpoints.is_empty()).then(|| endpoints.join(", "))
    };
    let mut out = String::new();
    if let Some(endpoints) = endpoints("no-room") {
        // A service that does not name the number gets no number made up.
        let to = exposure["max_endpoints_needed"]
            .as_u64()
            .map_or_else(String::new, |needed| format!(" to at least {needed}"));
        out.push_str(&format!(
            "not bridged on, no room on this node: endpoint {endpoints}. Raise \
             `node.max_endpoints`{to} in the configuration and restart the service\n"
        ));
    }
    if let Some(endpoints) = endpoints("refused") {
        out.push_str(&format!(
            "not bridged on, refused by the bridge: endpoint {endpoints}. The log of the \
             service says why\n"
        ));
    }
    out
}

/// How a node is shown to the outside: its settings, its parts with what became of each, and
/// the endpoints that are no part.
fn render_exposure(answer: &Value) -> String {
    let on = |value: &Value| if *value == true { "on" } else { "off" };
    let list = |value: &Value| -> String {
        let items: Vec<String> = value
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(text)
            .collect();
        if items.is_empty() {
            String::from("-")
        } else {
            items.join(", ")
        }
    };
    let bridged = match &answer["bridged"] {
        Value::Array(_) => format!("endpoints {}", list(&answer["bridged"])),
        other => text(other),
    };
    let mut out = format!(
        "node {}: {}\ntopic:    {}\nmirrored: {}\nset:      {}\nbridged:  {}\n",
        answer["node"],
        shown(&text(&answer["name"])),
        shown(&text(&answer["topic"])),
        on(&answer["mirrored"]),
        on(&answer["set"]),
        bridged,
    );
    if answer["own_node"] == true {
        out.push_str("this is the node itself: its parts are never bridged on\n");
    }
    let parts = answer["parts"].as_array().map_or(&[][..], Vec::as_slice);
    if parts.is_empty() {
        out.push_str("parts: none\n");
    } else {
        let rows: Vec<Vec<String>> = parts
            .iter()
            .map(|part| {
                vec![
                    text(&part["endpoint"]),
                    text(&part["kind"]),
                    list(&part["features"]),
                    String::from(bridged_word(part)),
                    part["label"]
                        .as_str()
                        .map_or_else(|| String::from("-"), shown),
                ]
            })
            .collect();
        out.push_str(&table(
            &["ENDPOINT", "KIND", "FEATURES", "BRIDGED", "LABEL"],
            &rows,
        ));
        out.push_str(&not_bridged(answer));
    }
    let others = answer["not_exposed"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    if !others.is_empty() {
        out.push_str("not exposed:\n");
        for entry in others {
            out.push_str(&format!(
                "  endpoint {} (device types: {}): {}\n",
                entry["endpoint"],
                list(&entry["device_types"]),
                text(&entry["reason"])
            ));
        }
    }
    out
}

/// The pairing codes of a window the controller opened: this is where they are shown.
fn render_window(answer: &Value) -> String {
    format!(
        "commissioning window open on node {node} for {minutes} minutes\n\
         manual pairing code: {manual}\n\
         QR code text:        {qr}\n\
         Enter one of the two in the other ecosystem to add the device there. They are for \
         this window only and are shown this once. `matter-rs nodes window close {node}` \
         closes the window early\n",
        node = answer["node"],
        minutes = answer["minutes"],
        manual = text(&answer["manual_code"]),
        qr = text(&answer["qr_text"]),
    )
}

/// The address a machine that lends its Bluetooth radio is started with.
fn render_radio(answer: &Value) -> String {
    let address = match answer["url"].as_str() {
        Some(url) => shown(url),
        // The configuration names no address: the host is the operator's to add.
        None => format!(
            "ws://<address of the management API>{}",
            text(&answer["path"])
        ),
    };
    format!(
        "machines that lend their Bluetooth radio are let in for {minutes} minutes\n\
         On a machine next to the device run:\n\
         \x20 matter-ble-proxy --server {address}\n\
         The address ends in a secret that is made for this opening and is shown this once: \
         whoever has it can connect a radio until the time is over. A machine that is in \
         stays connected; `matter-rs nodes radio close` ends that\n",
        minutes = answer["minutes"],
    )
}

/// The label of an administrator's fabric; many leave it empty.
fn label(value: &Value) -> String {
    match value.as_str() {
        Some("") => String::from("-"),
        _ => text(value),
    }
}

fn render_admins(answer: &Value) -> String {
    let admins = answer["admins"].as_array().map_or(&[][..], Vec::as_slice);
    let rows: Vec<Vec<String>> = admins
        .iter()
        .map(|admin| {
            vec![
                text(&admin["fabric_index"]),
                text(&admin["vendor_id"]),
                text(&admin["fabric_id"]),
                text(&admin["node_id"]),
                String::from(if admin["ours"] == true { "yes" } else { "-" }),
                label(&admin["label"]),
            ]
        })
        .collect();
    table(
        &["INDEX", "VENDOR", "FABRIC", "NODE ID", "OURS", "LABEL"],
        &rows,
    )
}

fn render_removal(answer: &Value) -> String {
    let node = &answer["node"];
    if answer["removed"] != true {
        return format!(
            "node {node} is being removed: the device has not answered yet. `matter-rs nodes \
             status` shows how the removal ended\n"
        );
    }
    if answer["fabric"] == "removed" {
        return format!("node {node} removed; the device dropped our fabric\n");
    }
    format!(
        "node {node} removed from the controller. The device could not be told ({}): it may \
         still hold our fabric until it is reset\n",
        text(&answer["reason"])
    )
}

/// The line about an optional part the service does not have, by what its state says of the
/// part; nothing for a part that is there, and for a service that does not say.
fn missing_part(
    state: &Value,
    part: &str,
    not_built: &'static str,
    not_configured: &'static str,
) -> &'static str {
    match state["setup"][part].as_str() {
        Some("not-built") => not_built,
        Some("not-configured") => not_configured,
        _ => "",
    }
}

/// What a node that is paired over Bluetooth does about it, and where it stands with the
/// Wi-Fi of its machine; nothing for a state that does not speak of it.
fn bluetooth_pairing(pairing: &Value) -> String {
    if !pairing.is_object() {
        return String::new();
    }
    let advertising = match pairing["advertising"].as_str().unwrap_or_default() {
        "off" => String::from("off"),
        "idle" => String::from("waiting for a commissioning window"),
        "not-needed" => String::from("not needed, the machine has a network"),
        "advertising" => String::from("on the air"),
        "connected" => String::from("a commissioner is connected"),
        "unavailable" => format!("not possible ({})", text(&pairing["advertising_reason"])),
        other => shown(other),
    };
    let mut out = format!("pairing over bluetooth: {advertising}\n");
    let wifi = match pairing["host_wifi"].as_str().unwrap_or_default() {
        "off" => return out,
        "not-needed" => String::from("not set up here, the machine has a network"),
        "offered" => {
            String::from("none yet; the commissioner that pairs the node over Bluetooth names one")
        }
        "trial" => String::from("joined on trial, until the commissioning completes"),
        "joined" => String::from("set up by a commissioner"),
        other => shown(other),
    };
    out.push_str(&format!("wifi of this machine: {wifi}\n"));
    if !pairing["host_wifi_fault"].is_null() {
        out.push_str(&format!(
            "  cannot be set up: {} ({})\n",
            text(&pairing["host_wifi_message"]),
            text(&pairing["host_wifi_fault"])
        ));
    }
    let rights: Vec<String> = pairing["missing_rights"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(shown)
        .collect();
    if !rights.is_empty() {
        out.push_str(&format!("  missing rights: {}\n", rights.join(", ")));
    }
    out
}

fn render_state(state: &Value) -> String {
    let mut out = format!("controller: {}\n", text(&state["state"]));
    if let Some(reason) = state["reason"].as_str() {
        out.push_str(&format!("reason: {}\n", shown(reason)));
    }
    let fabric = &state["fabric"];
    if fabric.is_object() {
        out.push_str(&format!(
            "fabric: {} (compressed {}), own node {}\n",
            text(&fabric["fabric_id"]),
            text(&fabric["compressed_fabric_id"]),
            fabric["node_id"]
        ));
    }
    let nodes = &state["nodes"];
    if nodes.is_object() {
        out.push_str(&format!(
            "nodes: {} of at most {}, {} subscribed\n",
            nodes["count"], state["max_nodes"], nodes["subscribed"]
        ));
    } else {
        out.push_str(&format!("nodes: at most {}\n", state["max_nodes"]));
    }
    out.push_str(&bluetooth_pairing(&state["bluetooth_pairing"]));
    let bluetooth = &state["bluetooth"];
    if bluetooth.is_object() {
        let adapter = match bluetooth["adapter"].as_str() {
            Some(adapter) => format!(" (adapter {})", shown(adapter)),
            None => String::new(),
        };
        if bluetooth["available"] == true {
            out.push_str(&format!("bluetooth: ready{adapter}\n"));
        } else {
            out.push_str(&format!(
                "bluetooth: not available{adapter}: {} ({})\n",
                text(&bluetooth["message"]),
                text(&bluetooth["reason"])
            ));
        }
        let lent = &bluetooth["lent"];
        if lent.is_object() {
            let way_in = match lent["open_s"].as_u64() {
                Some(left) => format!("open for {} more minutes", left.div_ceil(60)),
                None => String::from("closed (`matter-rs nodes radio open`)"),
            };
            out.push_str(&format!(
                "lent radios: {} of at most {} connected, the way in is {way_in}\n",
                lent["radios"], lent["max_radios"]
            ));
        }
        out.push_str(missing_part(
            state,
            "lent_radios",
            "lent radios: not in this build (Cargo feature `ble-proxy`)\n",
            "lent radios: not configured (`[bluetooth.proxy]`)\n",
        ));
        if bluetooth["enabled"] == true {
            out.push_str(if bluetooth["default_wifi"] == true {
                "wifi: a default network is configured\n"
            } else {
                "wifi: no default network; a commissioning names its own (`--wifi-ssid`)\n"
            });
        }
    }
    // Only a build with groups says anything about them.
    let groups = &state["groups"];
    match (&groups["error"], groups["groups"].as_u64()) {
        (Value::String(error), _) => {
            out.push_str(&format!("groups: not available: {}\n", shown(error)));
        }
        (_, Some(count)) => {
            out.push_str(&format!("groups: {count}"));
            if let Some(max) = groups["max_groups"].as_u64() {
                out.push_str(&format!(" of {max}"));
            }
            if let Some(pending @ 1..) = groups["pending_members"].as_u64() {
                out.push_str(&format!(
                    ", {pending} member{} still to be given the group (`matter-rs groups list`)",
                    if pending == 1 { "" } else { "s" }
                ));
            }
            out.push('\n');
        }
        _ => {}
    }
    // Only a build with Thread networks says anything about them.
    let thread = &state["thread"];
    if thread["enabled"] == true {
        match (&thread["error"], thread["networks"].as_u64()) {
            (Value::String(error), _) => {
                out.push_str(&format!("thread: not available: {}\n", shown(error)));
            }
            (_, Some(0) | None) => out.push_str(
                "thread: no network is known; `matter-rs thread import` takes the dataset of one\n",
            ),
            (_, Some(count)) => out.push_str(&format!(
                "thread: {count} known, the default network is {}\n",
                text(&thread["default"])
            )),
        }
    } else if thread.is_object() {
        out.push_str("thread: not switched on (`[thread]`)\n");
    } else {
        out.push_str(missing_part(
            state,
            "thread",
            "thread: not in this build (Cargo feature `thread`)\n",
            "thread: not switched on (`[thread]`)\n",
        ));
    }
    // Only a build with the radio of this machine says anything about it.
    let radio = &thread["radio"];
    if radio["configured"] == true {
        if radio["state"] == "running" {
            out.push_str(&format!(
                "thread radio: role {}, {}\n",
                text(&radio["role"]),
                radio_network_words(radio)
            ));
        } else {
            out.push_str(&format!(
                "thread radio: cannot be used: {} ({})\n",
                text(&radio["message"]),
                text(&radio["reason"])
            ));
        }
    } else if thread["enabled"] == true {
        // Without Thread networks there is no radio to speak of.
        out.push_str(missing_part(
            state,
            "thread_radio",
            "thread radio: not in this build (Cargo feature `thread-radio`)\n",
            "thread radio: not configured (`[thread.radio]`)\n",
        ));
    }
    let commissioning = &state["commissioning"];
    if commissioning.is_object() {
        out.push_str(&format!(
            "last commissioning: {} {}, node {}\n",
            commissioning["id"],
            text(&commissioning["state"]),
            commissioning["node"]
        ));
    }
    let attestation = &state["attestation"];
    let accepted: Vec<String> = attestation["accept"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(text)
        .collect();
    out.push_str(&format!(
        "attestation: accepts {}\n",
        if accepted.is_empty() {
            String::from("no finding")
        } else {
            accepted.join(", ")
        }
    ));
    let trust = &attestation["trust"];
    if trust.is_object() {
        let ledgers: Vec<String> = trust["ledgers"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(text)
            .collect();
        out.push_str(&format!(
            "trust roots: {}; ledgers: {}\n",
            trust["roots"],
            if ledgers.is_empty() {
                String::from("none")
            } else {
                ledgers.join(", ")
            }
        ));
        if let Some(message) = trust["last_error"]["message"].as_str() {
            out.push_str(&format!("ledger: last fetch failed: {}\n", shown(message)));
        }
    }
    if let Some(message) = state["storage"]["last_error"]["message"].as_str() {
        out.push_str(&format!("storage: last write failed: {}\n", shown(message)));
    }
    for record in state["storage"]["unreadable_records"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
    {
        out.push_str(&format!(
            "storage: record {} of node {} cannot be read: {}\n",
            text(&record["record"]),
            record["node"],
            text(&record["problem"])
        ));
    }
    for removal in state["removals"].as_array().map_or(&[][..], Vec::as_slice) {
        out.push_str(&render_removal(removal));
    }
    out
}

fn render_nodes(answer: &Value) -> String {
    let nodes = answer["nodes"].as_array().map_or(&[][..], Vec::as_slice);
    if nodes.is_empty() {
        return String::from("no nodes; `matter-rs nodes commission` adds a device\n");
    }
    let rows: Vec<Vec<String>> = nodes
        .iter()
        .map(|node| {
            vec![
                text(&node["node"]),
                text(&node["state"]),
                text(&node["freshness"]),
                text(&node["endpoints"]),
                text(&node["attributes"]),
                text(&node["label"]),
            ]
        })
        .collect();
    table(
        &[
            "NODE",
            "STATE",
            "VALUES",
            "ENDPOINTS",
            "ATTRIBUTES",
            "LABEL",
        ],
        &rows,
    )
}

fn render_discovered(answer: &Value) -> String {
    let mut out = render_found(answer);
    let missed = &answer["not_searched"];
    if missed["over"] == "bluetooth" {
        out.push_str(&format!(
            "Bluetooth was not searched: {} ({})\n",
            text(&missed["message"]),
            text(&missed["reason"])
        ));
    }
    out
}

fn render_found(answer: &Value) -> String {
    let devices = answer["devices"].as_array().map_or(&[][..], Vec::as_slice);
    if devices.is_empty() {
        let over = match answer["over"].as_str() {
            Some("bluetooth") => " over Bluetooth",
            Some("both") => " on the network or over Bluetooth",
            Some("network") => " on the network",
            _ => "",
        };
        return format!(
            "no commissionable device answered{over} within {} seconds\n",
            answer["window_s"]
        );
    }
    let rows: Vec<Vec<String>> = devices
        .iter()
        .map(|device| {
            let addresses: Vec<String> = device["addresses"]
                .as_array()
                .map_or(&[][..], Vec::as_slice)
                .iter()
                .map(text)
                .collect();
            vec![
                text(&device["discriminator"]),
                text(&device["vendor_id"]),
                text(&device["product_id"]),
                text(&device["medium"]),
                text(&device["window"]),
                text(&device["device_name"]),
                addresses.join(","),
            ]
        })
        .collect();
    table(
        &[
            "DISCRIMINATOR",
            "VENDOR",
            "PRODUCT",
            "OVER",
            "WINDOW",
            "NAME",
            "ADDRESSES",
        ],
        &rows,
    )
}

fn render_node(node: &Value) -> String {
    let mut out = format!(
        "node {}: {}, values {}\n",
        node["node"],
        text(&node["state"]),
        text(&node["freshness"])
    );
    if let Some(label) = node["label"].as_str() {
        out.push_str(&format!("label: {}\n", shown(label)));
    }
    let exposure = &node["exposure"];
    if exposure.is_object() {
        let on = |value: &Value| if *value == true { "on" } else { "off" };
        out.push_str(&format!(
            "topic: {}, mirrored {}, set {}, bridged {}\n",
            shown(&text(&exposure["topic"])),
            on(&exposure["mirrored"]),
            on(&exposure["set"]),
            match &exposure["bridged"] {
                Value::Array(endpoints) => format!(
                    "endpoints {}",
                    endpoints.iter().map(text).collect::<Vec<_>>().join(", ")
                ),
                other => text(other),
            }
        ));
        out.push_str(&not_bridged(exposure));
    }
    let attributes = |out: &mut String, list: &Value| {
        for attribute in list.as_array().map_or(&[][..], Vec::as_slice) {
            match attribute.get("value") {
                // As JSON, so that a string keeps its quotes and is told from a number.
                Some(value) => out.push_str(&format!(
                    "    attribute {}: {}\n",
                    attribute["attribute"],
                    shown(&value.to_string())
                )),
                None => out.push_str(&format!(
                    "    attribute {}: (not reported)\n",
                    attribute["attribute"]
                )),
            }
        }
    };
    for endpoint in node["endpoints"].as_array().map_or(&[][..], Vec::as_slice) {
        let kinds: Vec<String> = endpoint["device_types"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(|kind| text(&kind["id"]))
            .collect();
        out.push_str(&format!(
            "endpoint {} (device types: {})\n",
            endpoint["endpoint"],
            if kinds.is_empty() {
                String::from("none")
            } else {
                kinds.join(", ")
            }
        ));
        for cluster in endpoint["clusters"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
        {
            out.push_str(&format!("  cluster {}\n", cluster["cluster"]));
            attributes(&mut out, &cluster["attributes"]);
        }
    }
    for group in node["unplaced"].as_array().map_or(&[][..], Vec::as_slice) {
        out.push_str(&format!(
            "endpoint {} cluster {} (not in the structure yet)\n",
            group["endpoint"], group["cluster"]
        ));
        attributes(&mut out, &group["attributes"]);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::{Value, json};
    use tokio::io::AsyncWriteExt as _;
    use tokio::net::UnixStream;

    #[cfg(feature = "thread")]
    use super::forget_question;
    #[cfg(feature = "groups")]
    use super::group_delete_question;
    use super::{
        Connection, Lines, MAX_LINE, bluetooth_pairing, explain, is_unsafe_to_show, is_yes,
        json_line, lines, password_line, read_limited, removal, render, render_admins,
        render_discovered, render_node, render_nodes, render_state, searching, shown, table,
        update_failed,
    };
    #[cfg(feature = "thread-radio")]
    use super::{form_question, leave_question, names_shown_network, radio_is_free};
    use crate::control::protocol::{ErrorCode, Failure, GroupCommandArg, GroupRef, Request};

    #[test]
    fn a_table_is_as_wide_as_its_cells() {
        assert_eq!(
            table(
                &["NODE", "LABEL"],
                &[
                    vec![String::from("2"), String::from("lamp")],
                    vec![String::from("1234"), String::from("-")],
                    vec![String::from("12345"), String::from("x")],
                ]
            ),
            "NODE   LABEL\n2      lamp\n1234   -\n12345  x\n"
        );
    }

    #[test]
    fn the_list_names_every_node() {
        let answer = json!({"nodes": [
            {"node": 2, "label": "lamp", "state": "subscribed", "freshness": "current",
             "endpoints": 2, "attributes": 40},
            {"node": 3, "label": null, "state": "unreachable", "freshness": "last-known",
             "endpoints": 1, "attributes": 7},
        ], "max_nodes": 128});
        assert_eq!(
            render(&Request::Nodes, &answer),
            "NODE  STATE        VALUES      ENDPOINTS  ATTRIBUTES  LABEL\n\
             2     subscribed   current     2          40          lamp\n\
             3     unreachable  last-known  1          7           -\n"
        );
        assert!(render(&Request::Nodes, &json!({"nodes": []})).starts_with("no nodes"));
    }

    #[test]
    fn a_node_shows_its_values() {
        let answer = json!({
            "node": 2, "label": "lamp", "state": "subscribed", "freshness": "current",
            "endpoints": [{
                "endpoint": 1, "device_types": [{"id": 256, "revision": 1}],
                "clusters": [{"cluster": 6, "attributes": [
                    {"attribute": 0, "value": true, "data_version": 9},
                    {"attribute": 16384},
                ]}],
            }],
        });
        assert_eq!(
            render(&Request::Node(2), &answer),
            "node 2: subscribed, values current\n\
             label: lamp\n\
             endpoint 1 (device types: 256)\n  cluster 6\n    attribute 0: true\n    \
             attribute 16384: (not reported)\n"
        );
    }

    #[test]
    fn a_removal_says_when_the_fabric_may_remain() {
        let request = Request::Remove {
            node: 2,
            wait: Duration::ZERO,
        };
        assert_eq!(
            render(
                &request,
                &json!({"node": 2, "removed": true, "fabric": "removed"})
            ),
            "node 2 removed; the device dropped our fabric\n"
        );
        let remains = render(
            &request,
            &json!({"node": 2, "removed": true, "fabric": "may-remain",
                    "reason": "node 2 cannot be reached"}),
        );
        assert!(
            remains.contains("may still hold our fabric until it is reset"),
            "{remains}"
        );
        assert!(remains.contains("node 2 cannot be reached"), "{remains}");
        let pending = render(
            &request,
            &json!({"node": 2, "removed": false, "state": "removing"}),
        );
        assert!(pending.contains("is being removed"), "{pending}");
    }

    #[test]
    fn a_commissioning_names_its_findings() {
        let answer = json!({
            "id": 1, "state": "succeeded", "node": 2,
            "findings": [{"kind": "unknown-root", "detail": "no such root", "accepted": true}],
        });
        let text = render(&Request::Commissioning(1), &answer);
        assert!(text.contains("unknown-root (accepted by the configuration): no such root"));
        assert!(
            text.ends_with("commissioning 1: succeeded, node 2\n"),
            "{text}"
        );
        let rejected = explain(&Failure::new(
            ErrorCode::AttestationRejected,
            "the attestation of the device was rejected: unknown-root",
        ));
        assert!(rejected.contains("unknown-root"));
        assert!(rejected.contains("still commissionable"));
    }

    #[test]
    fn the_state_says_why_a_controller_is_off() {
        let text = render(
            &Request::State,
            &json!({
                "state": "failed", "reason": "the node registry cannot be loaded",
                "fabric": null, "max_nodes": 128, "nodes": null, "commissioning": null,
                "attestation": {"accept": [], "trust": {"roots": 0, "ledgers": ["mainnet"],
                    "last_error": {"time": 1, "message": "ledger mainnet: no route"}}},
                "storage": {"last_error": null, "unreadable_records": []},
                "removals": [],
            }),
        );
        assert!(
            text.starts_with("controller: failed\nreason: the node registry cannot be loaded\n")
        );
        assert!(text.contains("attestation: accepts no finding\n"));
        assert!(
            text.contains("ledger: last fetch failed: ledger mainnet: no route\n"),
            "{text}"
        );
    }

    #[test]
    fn the_state_says_whether_bluetooth_can_be_used_and_why_not() {
        let state = |bluetooth: Value| {
            render(
                &Request::State,
                &json!({
                    "state": "running", "reason": null, "fabric": null, "max_nodes": 128,
                    "nodes": null, "commissioning": null, "bluetooth": bluetooth,
                    "attestation": {"accept": [], "trust": null},
                    "storage": {"last_error": null, "unreadable_records": []},
                    "removals": [],
                }),
            )
        };
        let ready = state(json!({
            "enabled": true, "adapter": "hci0", "available": true, "reason": null,
            "message": null, "default_wifi": true,
        }));
        assert!(
            ready.contains("bluetooth: ready (adapter hci0)\n"),
            "{ready}"
        );
        assert!(
            ready.contains("wifi: a default network is configured\n"),
            "{ready}"
        );
        let missing = state(json!({
            "enabled": true, "adapter": null, "available": false, "reason": "no-adapter",
            "message": "the Bluetooth service has no adapter", "default_wifi": false,
        }));
        assert!(
            missing.contains(
                "bluetooth: not available: the Bluetooth service has no adapter (no-adapter)\n"
            ),
            "{missing}"
        );
        assert!(missing.contains("wifi: no default network"), "{missing}");
        let off = state(json!({
            "enabled": false, "adapter": null, "available": false, "reason": "disabled",
            "message": "Bluetooth is not switched on", "default_wifi": false,
        }));
        assert!(
            off.contains("bluetooth: not available: Bluetooth is not switched on (disabled)\n"),
            "{off}"
        );
        assert!(!off.contains("wifi:"), "{off}");
    }

    #[test]
    fn the_start_of_a_discovery_names_the_time_the_service_gave() {
        for seconds in [5, 15, 42] {
            assert_eq!(
                searching(&json!({"window_s": seconds, "over": "both"})),
                Some(format!(
                    "looking for commissionable devices ({seconds} seconds) ..."
                ))
            );
        }
        // Without a time from the service none is guessed.
        assert_eq!(searching(&json!({})), None);
        assert_eq!(searching(&json!({"window_s": "soon"})), None);
    }

    /// The client takes the announcement before the answer, and an answer without one, as
    /// a service that does not announce gives it.
    #[tokio::test]
    async fn a_discovery_is_answered_with_and_without_an_announcement() {
        for lines in [
            &[
                r#"{"v":1,"event":{"window_s":15}}"#,
                r#"{"v":1,"ok":{"n":1}}"#,
            ][..],
            &[r#"{"v":1,"ok":{"n":1}}"#][..],
        ] {
            let (ours, theirs) = UnixStream::pair().expect("a pair");
            let (reader, writer) = ours.into_split();
            let mut connection = Connection {
                lines: Lines::new(reader, MAX_LINE),
                writer,
            };
            let (service_reader, mut service) = theirs.into_split();
            for line in lines {
                service
                    .write_all(format!("{line}\n").as_bytes())
                    .await
                    .expect("written");
            }
            let request = Request::Discover {
                window: None,
                discriminator: None,
                vendor_id: None,
                product_id: None,
                over: None,
                announce: true,
            };
            assert_eq!(connection.ask(&request, false).await, Ok(json!({"n": 1})));
            drop(service_reader);
        }
    }

    #[test]
    fn a_discovery_says_how_each_device_was_seen() {
        let found = json!({"window_s": 5, "over": "both", "devices": [
            {"discriminator": 3840, "vendor_id": 65521, "product_id": 32768, "medium": "bluetooth",
             "window": "basic", "device_name": null, "addresses": []},
            {"discriminator": 1, "vendor_id": 1, "product_id": 1, "medium": "network",
             "window": "basic", "device_name": "lamp", "addresses": ["fe80::1"]},
        ]});
        let out = render_discovered(&found);
        let rows: Vec<Vec<&str>> = out
            .lines()
            .map(|line| line.split_whitespace().collect())
            .collect();
        assert_eq!(rows[0][3], "OVER", "{out}");
        assert_eq!(rows[1][3], "bluetooth", "{out}");
        assert_eq!(rows[2][3], "network", "{out}");
        for (over, words) in [
            ("bluetooth", "answered over Bluetooth within 5 seconds"),
            (
                "both",
                "answered on the network or over Bluetooth within 5 seconds",
            ),
            ("network", "answered on the network within 5 seconds"),
        ] {
            let none = render_discovered(&json!({"window_s": 5, "over": over, "devices": []}));
            assert!(none.contains(words), "{none}");
        }
    }

    #[test]
    fn a_discovery_says_that_bluetooth_was_not_searched() {
        for devices in [
            json!([]),
            json!([{"discriminator": 1, "vendor_id": 1, "product_id": 1, "medium": "network",
                    "window": "basic", "device_name": "lamp", "addresses": ["fe80::1"]}]),
        ] {
            let mut found = json!({"window_s": 5, "over": "network", "devices": devices,
                "not_searched": {"over": "bluetooth", "reason": "no-adapter",
                                 "message": "plug one in"}});
            assert!(
                render_discovered(&found)
                    .ends_with("\nBluetooth was not searched: plug one in (no-adapter)\n"),
                "{found}"
            );
            found["not_searched"] = Value::Null;
            assert!(!render_discovered(&found).contains("Bluetooth"), "{found}");
        }
    }

    #[test]
    fn groups_are_shown_with_where_every_member_stands() {
        let group = json!({
            "group": 1, "name": "Living room", "topic": "living_room", "set": true,
            "members": [
                {"node": 2, "endpoint": 1, "state": "done", "reason": null},
                {"node": 3, "endpoint": 1, "state": "pending",
                 "reason": "the device is not reachable; it is given the change when it is back"},
                {"node": 4, "endpoint": 2, "state": "refused", "kind": "no-room",
                 "reason": "the device has no room for another group or key: status 0x89"},
            ],
            "done": 1, "pending": 1, "refused": 1,
            "leaving": [{"node": 9, "endpoints": [1, 2]}],
        });
        let one = render(&Request::Group(GroupRef::Id(1)), &group);
        assert!(
            one.starts_with("group 1: Living room (topic living_room, `set` on)\n"),
            "{one}"
        );
        for said in [
            "done",
            "pending",
            "it is given the change when it is back",
            "refused (no-room)",
            "status 0x89",
            "node 9 still has to drop it (endpoint 1, 2)",
        ] {
            assert!(one.contains(said), "{said}: {one}");
        }
        let list = render(
            &Request::Groups,
            &json!({"groups": [group], "max_groups": 32, "max_members": 256}),
        );
        assert!(list.contains("GROUP"), "{list}");
        assert!(list.contains("living_room"), "{list}");
        assert!(list.ends_with("\n1 of 32 groups\n"), "{list}");
        assert_eq!(
            render(&Request::Groups, &json!({"groups": []})),
            "no groups\n"
        );

        // A command says that it was sent, and who may not hear it.
        let request = Request::GroupSend {
            group: GroupRef::Id(1),
            command: GroupCommandArg::On,
        };
        let sent = render(
            &request,
            &json!({"group": 1, "command": "on", "result": "sent", "not_ready": []}),
        );
        assert_eq!(
            sent,
            "on sent to group 1; what its members did is what they report\n"
        );
        let sent = render(
            &request,
            &json!({"group": 1, "command": "on", "result": "sent",
                    "not_ready": [{"node": 3, "endpoint": 1, "state": "pending",
                                   "reason": "the device was not asked yet"}]}),
        );
        assert!(sent.contains("not ready to hear it"), "{sent}");
        assert!(sent.contains("the device was not asked yet"), "{sent}");

        let deleted = render(
            &Request::GroupDelete {
                group: GroupRef::Id(1),
                confirm: true,
                wait: Duration::ZERO,
            },
            &json!({"group": 1, "deleted": true, "leaving": [{"node": 3, "endpoints": [1]}]}),
        );
        assert!(deleted.starts_with("group 1 deleted\n"), "{deleted}");
        assert!(deleted.contains("node 3 still has to drop it"), "{deleted}");

        // The state names the groups and what is still due.
        let state = render(
            &Request::State,
            &json!({"mode": "controller", "state": "running",
                    "groups": {"enabled": true, "groups": 2, "max_groups": 32,
                               "pending_members": 1, "error": null}}),
        );
        assert!(
            state.contains("groups: 2 of 32, 1 member still to be given the group"),
            "{state}"
        );
        for (code, said) in [
            (ErrorCode::UnknownGroup, "matter-rs groups list"),
            (ErrorCode::GroupsNotEnabled, "Cargo feature `groups`"),
            (ErrorCode::NoGroupsCluster, "the id 4"),
        ] {
            assert!(explain(&Failure::new(code, "no")).contains(said), "{said}");
        }
    }

    #[cfg(feature = "groups")]
    #[test]
    fn the_question_before_a_group_is_deleted_names_it() {
        let question = group_delete_question(&json!({
            "group": 3, "name": "Hall",
            "members": [{"node": 2, "endpoint": 1, "state": "done", "reason": null}],
        }));
        assert!(
            question.starts_with("Delete group 3 (Hall) with 1 member?"),
            "{question}"
        );
        assert!(question.ends_with("[y/N] "), "{question}");
    }

    #[test]
    fn thread_networks_are_shown_without_their_keys() {
        let home = json!({
            "name": "home", "default": true, "network_name": "OpenThread-e49c",
            "channel": 19, "channel_page": 0, "pan_id": "e49c",
            "extended_pan_id": "4fe76e9a8b5edaf5",
            "mesh_local_prefix": "fde4:6f99:9f06:98e2::/64", "active_timestamp": 1,
            "has_network_key": true, "has_pskc": false,
        });
        let list = render(
            &Request::ThreadNetworks,
            &json!({"networks": [home], "default": "home"}),
        );
        let lines: Vec<&str> = list.lines().collect();
        assert_eq!(lines.len(), 2, "{list}");
        assert!(lines[0].starts_with("NAME"), "{list}");
        for cell in [
            "home",
            "yes",
            "OpenThread-e49c",
            "19",
            "e49c",
            "4fe76e9a8b5edaf5",
            "present",
        ] {
            assert!(lines[1].contains(cell), "{cell}: {list}");
        }
        assert_eq!(
            render(
                &Request::ThreadNetworks,
                &json!({"networks": [], "default": null})
            ),
            "no Thread network is known; `matter-rs thread import` takes the dataset of one\n"
        );

        let shown = render(&Request::ThreadNetwork(String::from("home")), &home);
        assert_eq!(
            shown,
            "Thread network home (the default network)\n  network name: OpenThread-e49c\n  \
             channel: 19\n  PAN id: e49c\n  extended PAN id: 4fe76e9a8b5edaf5\n  mesh-local \
             prefix: fde4:6f99:9f06:98e2::/64\n  active timestamp: 1\n  network key: present \
             (never shown)\n  PSKc: missing (never shown)\n"
        );

        let import = Request::ThreadImport {
            name: None,
            dataset: matter_rs_engine::Secret::new(String::from("00")),
            default: false,
        };
        assert_eq!(
            render(
                &import,
                &json!({"name": "home", "default": true, "replaced": false})
            ),
            "Thread network home imported; it is the default network\n"
        );
        assert_eq!(
            render(
                &import,
                &json!({"name": "home", "default": false, "replaced": true})
            ),
            "Thread network home updated with its new dataset\n"
        );
        let forget = Request::ThreadForget {
            name: String::from("home"),
            confirm: false,
        };
        assert_eq!(
            render(
                &forget,
                &json!({"name": "home", "forgotten": true, "default": "garden"})
            ),
            "Thread network home forgotten; the default network is garden\n"
        );
        assert_eq!(
            render(
                &forget,
                &json!({"name": "home", "forgotten": true, "default": null})
            ),
            "Thread network home forgotten; no network is known any more\n"
        );
        assert_eq!(
            render(
                &Request::ThreadDefault(String::from("home")),
                &json!({"default": "home"})
            ),
            "the default Thread network is home\n"
        );
    }

    #[test]
    fn border_routers_are_shown_with_what_they_say_and_what_is_known() {
        let search = Request::ThreadRouters {
            window: Duration::from_secs(3),
        };
        assert_eq!(
            render(&search, &json!({"window_s": 3, "border_routers": []})),
            "no border router answered within 3 seconds\n"
        );
        let found = render(
            &search,
            &json!({"window_s": 3, "border_routers": [
                {"instance": "ours", "vendor": "Example", "model": "Border Router",
                 "network_name": "OpenThread-e49c", "extended_pan_id": "4fe76e9a8b5edaf5",
                 "known_as": "home", "omr_prefix": "fd11:22::/64"},
                // One that says nothing of itself, with a name that tries to clear the screen.
                {"instance": "quiet\u{1b}[2J", "vendor": null, "model": null,
                 "network_name": null, "extended_pan_id": null, "known_as": null,
                 "omr_prefix": null},
            ]}),
        );
        let lines: Vec<&str> = found.lines().collect();
        assert_eq!(lines.len(), 3, "{found}");
        assert!(lines[0].starts_with("BORDER ROUTER"), "{found}");
        for cell in ["ours", "Example", "Border Router", "home", "fd11:22::/64"] {
            assert!(lines[1].contains(cell), "{cell}: {found}");
        }
        assert!(!found.contains('\u{1b}'), "{found:?}");
        assert!(lines[2].starts_with("quiet"), "{found}");
    }

    #[test]
    fn the_state_and_the_failures_say_what_to_do_about_thread() {
        let state = |thread: Value| {
            let mut state = json!({
                "mode": "controller", "state": "running", "reason": null,
                "max_nodes": 8, "report_interval_s": 60,
                "nodes": {"count": 0, "subscribed": 0, "by_state": {}},
            });
            state["thread"] = thread;
            render(&Request::State, &state)
        };
        let known =
            state(json!({"enabled": true, "networks": 2, "default": "home", "error": null}));
        assert!(
            known.contains("thread: 2 known, the default network is home\n"),
            "{known}"
        );
        let none = state(json!({"enabled": true, "networks": 0, "default": null, "error": null}));
        assert!(none.contains("thread: no network is known"), "{none}");
        let broken = state(json!({"enabled": true, "networks": null, "default": null,
                                  "error": "the record is damaged"}));
        assert!(
            broken.contains("thread: not available: the record is damaged\n"),
            "{broken}"
        );
        let off = state(json!({"enabled": false, "networks": null, "default": null,
                               "error": null}));
        assert!(
            off.contains("thread: not switched on (`[thread]`)\n"),
            "{off}"
        );
        // A service without the feature says nothing, and nothing is shown.
        assert!(!state(Value::Null).contains("thread"));

        let missing = Failure::new(ErrorCode::NetworkCredentialsMissing, "needs a network")
            .with("kind", json!("thread"));
        assert!(explain(&missing).contains("matter-rs thread import"));
        let wifi = Failure::new(ErrorCode::NetworkCredentialsMissing, "needs a network")
            .with("kind", json!("wifi"));
        assert!(explain(&wifi).contains("--wifi-ssid"));
        assert!(!explain(&wifi).contains("thread"));
        for (code, said) in [
            (ErrorCode::ThreadNotEnabled, "`[thread]`"),
            (ErrorCode::UnknownThreadNetwork, "matter-rs thread list"),
            (ErrorCode::InvalidDataset, "ot-ctl dataset active -x"),
        ] {
            assert!(explain(&Failure::new(code, "no")).contains(said), "{said}");
        }
    }

    /// A node that advertises says what it does about it, and where it stands with the
    /// Wi-Fi of its machine; a state without the key adds no line.
    #[test]
    fn the_state_of_a_node_that_is_paired_over_bluetooth_is_said_in_words() {
        assert_eq!(bluetooth_pairing(&Value::Null), "");
        let waiting = json!({
            "advertising": "advertising", "advertising_reason": null,
            "host_wifi": "offered", "host_wifi_fault": null, "host_wifi_message": null,
            "missing_rights": [],
        });
        assert_eq!(
            bluetooth_pairing(&waiting),
            "pairing over bluetooth: on the air\n\
             wifi of this machine: none yet; the commissioner that pairs the node over \
             Bluetooth names one\n"
        );
        let refused = json!({
            "advertising": "unavailable", "advertising_reason": "adapter-off",
            "host_wifi": "offered", "host_wifi_fault": "access-denied",
            "host_wifi_message": "the system does not let the service",
            "missing_rights": ["org.example.one", "org.example.two"],
        });
        assert_eq!(
            bluetooth_pairing(&refused),
            "pairing over bluetooth: not possible (adapter-off)\n\
             wifi of this machine: none yet; the commissioner that pairs the node over \
             Bluetooth names one\n  \
             cannot be set up: the system does not let the service (access-denied)\n  \
             missing rights: org.example.one, org.example.two\n"
        );
        let unasked = json!({
            "advertising": "not-needed", "advertising_reason": null,
            "host_wifi": "off", "host_wifi_fault": null, "host_wifi_message": null,
            "missing_rights": [],
        });
        assert_eq!(
            bluetooth_pairing(&unasked),
            "pairing over bluetooth: not needed, the machine has a network\n"
        );
    }

    fn running_radio() -> Value {
        json!({
            "configured": true,
            "settings": {"device": "/dev/ttyACM0", "interface": "wpan0"},
            "state": "running", "reason": null, "message": null, "exit_status": null,
            "role": "leader",
            "network": {"network_name": "matter-rs", "channel": 15, "pan_id": "1201",
                        "extended_pan_id": "fa4e000000000001", "known_as": "house"},
            "neighbours": [{
                "extended_address": "1122334455667788", "rloc16": "2c01", "age_s": 7,
                "average_rssi": -61, "last_rssi": -58, "link_quality_in": 3, "child": true,
                "full_thread_device": false, "rx_on_when_idle": false,
            }],
            "radio_version": "OPENTHREAD/1.4; NRF52840", "agent_version": "0.3.0",
        })
    }

    fn idle_radio() -> Value {
        let mut radio = running_radio();
        radio["role"] = json!("disabled");
        radio["network"] = Value::Null;
        radio["neighbours"] = json!([]);
        radio
    }

    fn down_radio() -> Value {
        json!({
            "configured": true,
            "settings": {"device": "/dev/ttyACM0", "interface": "wpan0"},
            "state": "down", "reason": "radio-missing",
            "message": "the radio is missing: is the stick plugged in?", "exit_status": 66,
            "role": null, "network": null, "neighbours": null,
            "radio_version": null, "agent_version": null,
        })
    }

    #[test]
    fn the_radio_is_shown_with_its_network_or_with_why_it_cannot_be_used() {
        let shown = render(&Request::ThreadRadio, &running_radio());
        assert_eq!(
            shown,
            "Thread radio /dev/ttyACM0 (interface wpan0)\n  state: running, role leader, on \
             the network house, channel 15\n  network name: matter-rs\n  PAN id: 1201\n  \
             extended PAN id: fa4e000000000001\n  radio: OPENTHREAD/1.4; NRF52840\n  agent: \
             0.3.0\n  neighbours: 1\n"
                .to_owned()
                + &table(
                    &["NEIGHBOUR", "RLOC16", "KIND", "RSSI", "LQI", "AGE S"],
                    &[vec![
                        String::from("1122334455667788"),
                        String::from("2c01"),
                        String::from("child"),
                        String::from("-61"),
                        String::from("3"),
                        String::from("7"),
                    ]]
                )
        );
        let idle = render(&Request::ThreadRadio, &idle_radio());
        assert!(
            idle.contains("state: running, role disabled, on no network\n"),
            "{idle}"
        );
        assert!(idle.contains("neighbours: none\n"), "{idle}");
        // Neighbours that are not known are not none.
        let mut unknown = idle_radio();
        unknown["neighbours"] = Value::Null;
        assert!(render(&Request::ThreadRadio, &unknown).contains("neighbours: not known\n"));
        // A network the controller has no dataset of is named by what the radio says.
        let mut theirs = running_radio();
        theirs["network"]["known_as"] = Value::Null;
        assert!(render(&Request::ThreadRadio, &theirs).contains(
            "on a network the controller does not know (network name matter-rs, extended \
                 PAN id fa4e000000000001), channel 15"
        ));

        assert_eq!(
            render(&Request::ThreadRadio, &down_radio()),
            "Thread radio /dev/ttyACM0 (interface wpan0)\n  state: cannot be used: the radio \
             is missing: is the stick plugged in? (radio-missing)\n  exit status of the \
             agent: 66\n"
        );
        assert_eq!(
            render(&Request::ThreadRadio, &json!({"configured": false})),
            "no Thread radio is configured (`[thread.radio]`)\n"
        );
    }

    #[test]
    fn what_is_around_is_shown_and_the_changes_are_named() {
        let around = json!({
            "radio": idle_radio(),
            "heard": [{"pan_id": "beef", "channel": 25, "rssi": -70, "lqi": 120,
                       "extended_address": "0011223344556677"}],
            "border_routers": [{
                "instance": "Other", "vendor": "Example", "model": "BR",
                "network_name": "OpenThread-e49c", "extended_pan_id": "4fe76e9a8b5edaf5",
                "known_as": null, "omr_prefix": "fd11:22::/64",
            }],
            "window_s": 3,
        });
        let request = Request::ThreadSurvey {
            window: std::time::Duration::from_secs(3),
        };
        let shown = render(&request, &around);
        assert!(
            shown.contains("IEEE 802.15.4 networks the radio hears (Thread or Zigbee):\n"),
            "{shown}"
        );
        assert!(shown.contains("beef"), "{shown}");
        assert!(
            shown.contains("border routers on the local network:\n"),
            "{shown}"
        );
        assert!(shown.contains("OpenThread-e49c"), "{shown}");

        let mut nothing = around.clone();
        nothing["heard"] = json!([]);
        nothing["border_routers"] = json!([]);
        let shown = render(&request, &nothing);
        assert!(
            shown.contains("the radio hears no IEEE 802.15.4 network (Thread or Zigbee)\n"),
            "{shown}"
        );
        assert!(
            shown.contains("no border router answered within 3 seconds\n"),
            "{shown}"
        );
        // A local network that could not be asked is not one without border routers.
        nothing["border_routers"] = Value::Null;
        let shown = render(&request, &nothing);
        assert!(
            shown.contains("the local network could not be searched for border routers\n"),
            "{shown}"
        );
        assert!(!shown.contains("no border router answered"), "{shown}");

        let form = Request::ThreadForm {
            name: None,
            network_name: None,
            channel: None,
            confirm: true,
        };
        let formed = json!({
            "name": "house", "default": true, "network_name": "matter-rs", "channel": 15,
            "extended_pan_id": "fa4e000000000001", "has_network_key": true, "formed": true,
            "radio": running_radio(),
        });
        let shown = render(&form, &formed);
        assert!(
            shown.starts_with(
                "Thread network house formed on channel 15 (network name matter-rs, extended \
                 PAN id fa4e000000000001); it is the default network\n"
            ),
            "{shown}"
        );
        let join = Request::ThreadJoin { name: None };
        assert!(
            render(
                &join,
                &json!({"name": "house", "joined": true, "radio": running_radio()})
            )
            .starts_with("the Thread radio joined the network house\n")
        );
        assert!(
            render(
                &join,
                &json!({"name": "house", "joined": false, "radio": running_radio()})
            )
            .starts_with("the Thread radio is on the network house already\n")
        );
        let leave = Request::ThreadLeave {
            confirm: true,
            extended_pan_id: None,
            name: None,
        };
        assert_eq!(
            render(&leave, &json!({"left": true, "name": "house"})),
            "the Thread radio left the network house; the controller still knows it\n"
        );
        assert_eq!(
            render(&leave, &json!({"left": true, "name": null})),
            "the Thread radio left its network\n"
        );
    }

    #[cfg(feature = "thread-radio")]
    #[test]
    fn the_questions_name_what_is_formed_and_what_is_left() {
        let question = form_question(&Request::ThreadForm {
            name: Some(String::from("house")),
            network_name: Some(String::from("home")),
            channel: Some(15),
            confirm: true,
        });
        assert_eq!(
            question,
            "Form a new Thread network \"home\" on channel 15 with the radio of this \
             machine? It gets a new network key, is kept as \"house\" and becomes the default \
             network for the Thread devices commissioned from now on. [y/N] "
        );
        let question = form_question(&Request::ThreadForm {
            name: None,
            network_name: None,
            channel: None,
            confirm: true,
        });
        assert!(
            question.contains("\"matter-rs\" on a channel the radio chooses"),
            "{question}"
        );
        assert!(question.contains("kept as \"matter-rs\""), "{question}");

        // A radio on a network is not asked about: the answer is known.
        assert_eq!(radio_is_free(&json!({"radio": idle_radio()})), Ok(()));
        let failure = radio_is_free(&json!({"radio": running_radio()})).unwrap_err();
        assert_eq!(failure.code, ErrorCode::ThreadRadioInUse);
        assert!(
            failure.message.contains("the network \"house\""),
            "{failure:?}"
        );
        assert!(
            failure.message.contains("nothing was changed"),
            "{failure:?}"
        );

        let question = leave_question(&running_radio());
        assert!(
            question
                .starts_with("Let the radio of this machine leave the Thread network \"house\"?"),
            "{question}"
        );
        assert!(question.ends_with("[y/N] "), "{question}");
        let mut theirs = running_radio();
        theirs["network"]["known_as"] = Value::Null;
        assert!(
            leave_question(&theirs).contains("\"matter-rs\", which the controller does not know")
        );
        // What the question shows is what the request is for.
        let leave = |name: Option<&str>| Request::ThreadLeave {
            confirm: true,
            extended_pan_id: None,
            name: name.map(String::from),
        };
        for (name, radio, asks, expected_id, expected_name) in [
            (None, running_radio(), true, true, Some("house")),
            (Some("house"), running_radio(), true, true, Some("house")),
            (Some("garden"), running_radio(), false, true, Some("garden")),
            (None, theirs.clone(), true, true, None),
            (Some("house"), theirs.clone(), false, true, Some("house")),
            (None, idle_radio(), true, false, None),
        ] {
            let mut request = leave(name);
            assert_eq!(names_shown_network(&mut request, &radio), asks, "{name:?}");
            assert_eq!(
                request,
                Request::ThreadLeave {
                    confirm: true,
                    extended_pan_id: expected_id.then_some(0xfa4e_0000_0000_0001),
                    name: expected_name.map(String::from),
                }
            );
        }
        // A name from elsewhere cannot rewrite the question.
        theirs["network"]["network_name"] = json!("x\u{1b}[2K\ryes");
        let hostile = lines(&leave_question(&theirs));
        assert_safe(&hostile);
    }

    #[cfg(feature = "thread")]
    #[test]
    fn forgetting_the_network_in_use_is_asked_about_and_nothing_else_is() {
        let refused = |in_use: Value| {
            Failure::new(ErrorCode::ConfirmationMissing, "needs a confirmation")
                .with("kind", json!("thread-network"))
                .with("thread_network", json!("house"))
                .with("in_use", in_use)
        };
        let question = forget_question(&refused(json!(true))).expect("a question");
        assert!(
            question.starts_with(
                "Forget the Thread network \"house\", which the radio of this machine is on?"
            ),
            "{question}"
        );
        assert!(question.ends_with("[y/N] "), "{question}");
        let question = forget_question(&refused(Value::Null)).expect("a question");
        assert!(question.contains("It is not known"), "{question}");
        assert!(!explain(&refused(json!(true))).contains("admins"));
        for other in [
            Failure::new(ErrorCode::ConfirmationMissing, "needs a confirmation"),
            Failure::new(ErrorCode::UnknownThreadNetwork, "no network")
                .with("kind", json!("thread-network")),
        ] {
            assert_eq!(forget_question(&other), None);
        }
        let changed = Failure::new(ErrorCode::ThreadNetworkChanged, "another network");
        assert!(explain(&changed).contains("matter-rs thread radio"));
    }

    #[test]
    fn the_state_tells_a_part_that_is_not_built_from_one_that_is_not_configured() {
        let state = |setup: Value, thread: Value| {
            render(
                &Request::State,
                &json!({
                    "mode": "controller", "state": "running", "reason": null, "max_nodes": 8,
                    "nodes": {"count": 0, "subscribed": 0, "by_state": {}},
                    "bluetooth": {"enabled": true, "available": true, "lent": null},
                    "thread": thread, "setup": setup,
                }),
            )
        };
        let on = json!({"enabled": true, "networks": 0, "default": null, "error": null});
        let bare = state(
            json!({"lent_radios": "not-built", "thread": "not-built", "thread_radio": "not-built"}),
            Value::Null,
        );
        assert!(
            bare.contains("lent radios: not in this build (Cargo feature `ble-proxy`)\n"),
            "{bare}"
        );
        assert!(
            bare.contains("thread: not in this build (Cargo feature `thread`)\n"),
            "{bare}"
        );
        assert!(!bare.contains("thread radio:"), "{bare}");
        let missing = state(
            json!({"lent_radios": "not-configured", "thread": "present",
                   "thread_radio": "not-configured"}),
            on.clone(),
        );
        assert!(
            missing.contains("lent radios: not configured (`[bluetooth.proxy]`)\n"),
            "{missing}"
        );
        assert!(
            missing.contains("thread radio: not configured (`[thread.radio]`)\n"),
            "{missing}"
        );
        let unbuilt = state(
            json!({"lent_radios": "present", "thread": "present", "thread_radio": "not-built"}),
            on.clone(),
        );
        assert!(
            unbuilt.contains("thread radio: not in this build (Cargo feature `thread-radio`)\n"),
            "{unbuilt}"
        );
        assert!(!unbuilt.contains("lent radios"), "{unbuilt}");
        // A service that does not say is not guessed about.
        let silent = state(Value::Null, on);
        assert!(!silent.contains("lent radios"), "{silent}");
        assert!(!silent.contains("thread radio"), "{silent}");
    }

    #[test]
    fn the_state_and_the_failures_say_what_to_do_about_the_radio() {
        let state = |radio: Value| {
            let state = json!({
                "mode": "controller", "state": "running", "reason": null,
                "max_nodes": 8, "report_interval_s": 60,
                "nodes": {"count": 0, "subscribed": 0, "by_state": {}},
                "thread": {"enabled": true, "networks": 1, "default": "house", "error": null,
                           "radio": radio},
            });
            render(&Request::State, &state)
        };
        assert!(
            state(running_radio())
                .contains("thread radio: role leader, on the network house, channel 15\n")
        );
        assert!(state(down_radio()).contains(
            "thread radio: cannot be used: the radio is missing: is the stick plugged in? \
             (radio-missing)\n"
        ));
        // No radio is configured, or the service has not the feature: nothing is said.
        assert!(!state(json!({"configured": false})).contains("thread radio"));
        assert!(!state(Value::Null).contains("thread radio"));

        for (code, said) in [
            (ErrorCode::ThreadRadioNotEnabled, "`[thread.radio]`"),
            (ErrorCode::ThreadRadioUnavailable, "matter-rs thread radio"),
        ] {
            assert!(explain(&Failure::new(code, "no")).contains(said), "{said}");
        }
        // A confirmation that is missing for the radio does not point at administrators.
        let unconfirmed = Failure::new(ErrorCode::ConfirmationMissing, "needs a confirmation")
            .with("kind", json!("thread-radio"));
        assert!(!explain(&unconfirmed).contains("admins"));
        let removal = Failure::new(ErrorCode::ConfirmationMissing, "needs a confirmation");
        assert!(explain(&removal).contains("matter-rs nodes admins list"));
    }

    #[test]
    fn a_password_is_the_first_line_as_it_stands() {
        assert_eq!(password_line("secret\n"), "secret");
        assert_eq!(password_line(" two words \r\nmore\n"), " two words ");
        // An open network.
        assert_eq!(password_line(""), "");
        assert_eq!(password_line("\n"), "");
    }

    #[test]
    fn a_failure_of_bluetooth_says_what_to_do() {
        let unavailable = Failure::new(
            ErrorCode::BluetoothUnavailable,
            "Bluetooth is not available",
        );
        assert!(explain(&unavailable).contains("--over network"));
        let missing = Failure::new(ErrorCode::NetworkCredentialsMissing, "no network");
        assert!(explain(&missing).contains("--wifi-ssid"));
    }

    #[test]
    fn an_opened_window_shows_both_codes_and_how_to_close_it() {
        let text = render(
            &Request::WindowOpen {
                node: 2,
                minutes: 15,
            },
            &json!({"node": 2, "manual_code": "34970112332",
                    "qr_text": "MT:Y.K9042C00KA0648G00", "minutes": 15}),
        );
        assert!(
            text.starts_with(
                "commissioning window open on node 2 for 15 minutes\n\
                 manual pairing code: 34970112332\n\
                 QR code text:        MT:Y.K9042C00KA0648G00\n"
            ),
            "{text}"
        );
        assert!(text.contains("shown this once"), "{text}");
        assert!(text.contains("matter-rs nodes window close 2"), "{text}");
        assert_eq!(
            render(
                &Request::WindowClose(2),
                &json!({"node": 2, "closed": true})
            ),
            "commissioning window of node 2 closed\n"
        );
    }

    #[test]
    fn an_opened_way_in_shows_the_address_to_start_the_lending_machine_with() {
        let open = Request::RadioOpen { minutes: 15 };
        let path = "/api/v1/controller/bluetooth/proxy/the-secret-of-the-opening";
        let text = render(
            &open,
            &json!({"url": format!("wss://matter.example{path}"), "path": path,
                    "minutes": 15, "valid_s": 900}),
        );
        assert!(
            text.contains(&format!(
                "\n  matter-ble-proxy --server wss://matter.example{path}\n"
            )),
            "{text}"
        );
        assert!(text.starts_with("machines that lend their Bluetooth radio are let in for 15"));
        assert!(text.contains("shown this once"), "{text}");
        assert!(text.contains("matter-rs nodes radio close"), "{text}");
        // Without a configured address the host is left to the operator.
        let text = render(
            &open,
            &json!({"url": null, "path": path, "minutes": 15, "valid_s": 900}),
        );
        assert!(
            text.contains(&format!(
                "matter-ble-proxy --server ws://<address of the management API>{path}\n"
            )),
            "{text}"
        );
        assert_eq!(
            render(
                &Request::RadioClose,
                &json!({"closed": true, "was_open": true, "disconnected": 1})
            ),
            "no machine is let in any more to lend its Bluetooth radio; 1 disconnected\n"
        );
        let refused = Failure::new(ErrorCode::RadioNotEnabled, "no lent radios");
        assert!(explain(&refused).contains("ble-proxy"));
    }

    #[test]
    fn a_part_that_found_no_room_is_not_called_bridged_on() {
        let part = |endpoint: u16, bridged: bool, outcome: serde_json::Value| {
            json!({"endpoint": endpoint, "kind": "on-off-light", "features": [], "label": null,
                   "bridged": bridged, "outcome": outcome})
        };
        let mut answer = json!({
            "node": 2, "name": "Hall", "topic": "hall", "mirrored": true, "set": true,
            "bridged": "all", "not_exposed": [],
            "parts": [
                part(1, true, json!("bridged")),
                part(2, true, json!("no-room")),
                part(3, true, json!("no-room")),
                part(4, true, json!("refused")),
                part(5, true, json!("unknown")),
                part(6, false, json!(null)),
            ],
        });
        let notes = "not bridged on, no room on this node: endpoint 2, 3. Raise \
                     `node.max_endpoints` in the configuration and restart the service\n\
                     not bridged on, refused by the bridge: endpoint 4. The log of the service \
                     says why\n";
        assert_eq!(
            render(&Request::Exposure(2), &answer),
            format!(
                "node 2: Hall\ntopic:    hall\nmirrored: on\nset:      on\nbridged:  all\n\
                 ENDPOINT  KIND          FEATURES  BRIDGED        LABEL\n\
                 1         on-off-light  -         yes            -\n\
                 2         on-off-light  -         no room        -\n\
                 3         on-off-light  -         no room        -\n\
                 4         on-off-light  -         refused        -\n\
                 5         on-off-light  -         not known yet  -\n\
                 6         on-off-light  -         -              -\n{notes}"
            )
        );
        // With the number the service names.
        let mut counted = answer.clone();
        counted["max_endpoints_needed"] = json!(52);
        let shown = render(&Request::Exposure(2), &counted);
        assert!(
            shown.contains(
                "Raise `node.max_endpoints` to at least 52 in the configuration and restart"
            ),
            "{shown}"
        );
        // The node's own page says it as well.
        let node = json!({"node": 2, "state": "subscribed", "freshness": "current",
                          "label": null, "endpoints": [], "exposure": answer});
        assert!(render(&Request::Node(2), &node).contains(notes));
        // An answer that does not say what became of the part is not read as bridged on.
        answer["parts"] = json!([{"endpoint": 1, "kind": "on-off-light", "bridged": true}]);
        let shown = render(&Request::Exposure(2), &answer);
        assert!(shown.contains("not known yet"), "{shown}");
        assert!(!shown.contains("not bridged on"), "{shown}");
    }

    fn two_admins() -> serde_json::Value {
        json!({"node": 2, "admins": [
            {"fabric_index": 1, "vendor_id": 65521, "fabric_id": "0000000000000FAB",
             "node_id": "0000000000000001", "label": "", "ours": true,
             "root_public_key": "04aa"},
            {"fabric_index": 2, "vendor_id": 24582, "fabric_id": "00000000000011AA",
             "node_id": "89ABCDEF01234567", "label": "Google Home", "ours": false,
             "root_public_key": "04bb"},
            {"fabric_index": 3, "vendor_id": null, "fabric_id": null,
             "node_id": null, "label": null, "ours": false, "root_public_key": null},
        ]})
    }

    #[test]
    fn the_administrators_are_listed_with_ours_marked() {
        assert_eq!(
            render(&Request::Admins(2), &two_admins()),
            "INDEX  VENDOR  FABRIC            NODE ID           OURS  LABEL\n\
             1      65521   0000000000000FAB  0000000000000001  yes   -\n\
             2      24582   00000000000011AA  89ABCDEF01234567  -     Google Home\n\
             3      -       -                 -                 -     -\n"
        );
    }

    #[test]
    fn a_removal_is_confirmed_with_the_entry_the_list_shows() {
        let (request, question) = removal(&two_admins(), 2, 2, None, None).expect("a request");
        assert_eq!(
            request,
            Request::AdminRemove {
                node: 2,
                fabric_index: 2,
                vendor_id: Some(24582),
                fabric_id: Some(0x11AA),
            }
        );
        assert!(
            question.starts_with(
                "Remove the administrator with fabric index 2 (vendor 24582, fabric \
                 00000000000011AA, label Google Home) from node 2?"
            ),
            "{question}"
        );
        assert!(question.ends_with("[y/N] "), "{question}");
        // What the command line names wins over the list: the service compares it with the
        // device and refuses when the two differ.
        let (request, _) = removal(&two_admins(), 2, 2, Some(1), Some(7)).expect("a request");
        assert_eq!(
            request,
            Request::AdminRemove {
                node: 2,
                fabric_index: 2,
                vendor_id: Some(1),
                fabric_id: Some(7),
            }
        );
    }

    #[test]
    fn a_removal_that_cannot_be_confirmed_is_not_asked_for() {
        // Each by the name the service gives the same refusal.
        let own = removal(&two_admins(), 2, 1, None, None).unwrap_err();
        assert_eq!(own.code, ErrorCode::OwnFabric);
        assert!(
            own.message.contains("this controller's own fabric"),
            "{own}"
        );
        assert!(own.message.contains("matter-rs nodes remove 2"), "{own}");
        // Also when the command line names it.
        assert_eq!(
            removal(&two_admins(), 2, 1, Some(65521), Some(0xFAB))
                .unwrap_err()
                .code,
            ErrorCode::OwnFabric
        );
        let unknown = removal(&two_admins(), 2, 9, None, None).unwrap_err();
        assert_eq!(unknown.code, ErrorCode::UnknownAdmin);
        assert_eq!(unknown.details["fabric_index"], 9);
        let unnamed = removal(&two_admins(), 2, 3, None, None).unwrap_err();
        assert_eq!(unnamed.code, ErrorCode::ConfirmationMissing);
        assert!(unnamed.message.contains("cannot be confirmed"), "{unnamed}");
        // With both given by hand, an entry the device does not describe can be named.
        assert!(removal(&two_admins(), 2, 3, Some(5), Some(6)).is_ok());
        assert!(removal(&json!({}), 2, 1, None, None).is_err());
    }

    /// What a device or another administrator may put into a name: an escape sequence
    /// that clears the line, a carriage return, a line break, DEL, a C1 control sequence
    /// introducer, a right-to-left override and a zero-width space.
    const HOSTILE: &str = "a\u{1b}[2K\rb\nc\u{7f}\u{9b}d\u{202e}e\u{200b}f";
    const HOSTILE_SHOWN: &str = "a\\u{1b}[2K\\u{d}b\\u{a}c\\u{7f}\\u{9b}d\\u{202e}e\\u{200b}f";

    /// Nothing a terminal acts on is left, apart from the line breaks of the layout.
    fn assert_safe(output: &str) {
        for character in output.chars() {
            assert!(
                character == '\n' || !is_unsafe_to_show(character),
                "{character:?} in {output:?}"
            );
        }
    }

    #[test]
    fn text_from_elsewhere_is_shown_with_visible_escapes() {
        assert_eq!(shown(HOSTILE), HOSTILE_SHOWN);
        assert_eq!(shown("Küche 灯 💡"), "Küche 灯 💡");
        for character in [
            '\0',
            '\u{7}',
            '\u{8}',
            '\t',
            '\n',
            '\r',
            '\u{1b}',
            '\u{7f}',
            '\u{80}',
            '\u{9f}',
            '\u{ad}',
            '\u{61c}',
            '\u{200b}',
            '\u{200f}',
            '\u{2028}',
            '\u{202e}',
            '\u{2060}',
            '\u{2069}',
            '\u{feff}',
            '\u{e0001}',
        ] {
            let escaped = shown(&character.to_string());
            assert_eq!(escaped, format!("\\u{{{:x}}}", u32::from(character)));
        }
        // The layout keeps its own line breaks and nothing else.
        assert_eq!(lines("one\ntwo\u{1b}\n"), "one\ntwo\\u{1b}\n");
    }

    #[test]
    fn a_hostile_label_stays_in_its_cell_of_the_administrators_table() {
        let mut admins = two_admins();
        admins["admins"][1]["label"] = json!(HOSTILE);
        let out = lines(&render_admins(&admins));
        assert_safe(&out);
        assert!(out.contains(HOSTILE_SHOWN), "{out}");
        // Header and one row for each administrator: the label added no line.
        assert_eq!(out.lines().count(), 4, "{out}");
        // The columns are as wide as what is shown.
        let mut wide = two_admins();
        wide["admins"][0]["vendor_id"] = json!(HOSTILE);
        let out = render_admins(&wide);
        assert_safe(&out);
        let offsets: Vec<usize> = out
            .lines()
            .zip(["FABRIC", "0000000000000FAB", "00000000000011AA"])
            .map(|(line, cell)| line.find(cell).expect("the cell is in its line"))
            .collect();
        assert_eq!(offsets.len(), 3, "{out}");
        assert_eq!(offsets[0], offsets[1], "{out}");
        assert_eq!(offsets[1], offsets[2], "{out}");
        assert_eq!(
            offsets[0],
            "INDEX".len() + 2 + HOSTILE_SHOWN.chars().count() + 2,
            "{out}"
        );
    }

    #[test]
    fn a_hostile_label_cannot_rewrite_the_question_before_a_removal() {
        let mut admins = two_admins();
        admins["admins"][1]["label"] = json!(HOSTILE);
        let index = u8::try_from(admins["admins"][1]["fabric_index"].as_u64().unwrap()).unwrap();
        let (_, question) = removal(&admins, 7, index, None, None).expect("a removal");
        let asked = lines(&question);
        assert_safe(&asked);
        assert_eq!(asked.lines().count(), 1, "{asked}");
        assert!(
            asked.contains(&format!("label {HOSTILE_SHOWN})")),
            "{asked}"
        );
        assert!(asked.ends_with("[y/N] "), "{asked}");
    }

    #[test]
    fn hostile_names_stay_in_their_cells_of_the_discovery_and_the_node_list() {
        let discovered = json!({"window_s": 5, "devices": [
            {"discriminator": 3840, "vendor_id": 65521, "product_id": 32768,
             "window": "basic", "device_name": HOSTILE, "addresses": [HOSTILE]},
            {"discriminator": 1, "vendor_id": 1, "product_id": 1,
             "window": "basic", "device_name": "lamp", "addresses": ["fe80::1"]},
        ]});
        let out = lines(&render_discovered(&discovered));
        assert_safe(&out);
        assert_eq!(out.lines().count(), 3, "{out}");
        assert!(
            out.contains(&format!("{HOSTILE_SHOWN}  {HOSTILE_SHOWN}")),
            "{out}"
        );
        // The short name is padded to the width of the shown one.
        let pad = HOSTILE_SHOWN.chars().count() - "lamp".len() + 2;
        assert!(
            out.contains(&format!("lamp{}fe80::1", " ".repeat(pad))),
            "{out}"
        );

        let nodes = json!({"nodes": [
            {"node": 1, "state": "subscribed", "freshness": "live", "endpoints": 2,
             "attributes": 40, "label": HOSTILE},
            {"node": 2, "state": HOSTILE, "freshness": "live", "endpoints": 2,
             "attributes": 40, "label": null},
        ]});
        let out = lines(&render_nodes(&nodes));
        assert_safe(&out);
        assert_eq!(out.lines().count(), 3, "{out}");
        assert!(out.contains(HOSTILE_SHOWN), "{out}");
    }

    #[test]
    fn hostile_values_labels_and_errors_of_a_node_are_shown_escaped() {
        let node = json!({"node": 1, "state": "subscribed", "freshness": "live",
            "label": HOSTILE,
            "endpoints": [{"endpoint": 0, "device_types": [{"id": HOSTILE}], "clusters": [
                {"cluster": 40, "attributes": [{"attribute": 5, "value": HOSTILE}]}]}],
            "unplaced": []});
        let out = lines(&render_node(&node));
        assert_safe(&out);
        // Label, endpoint, cluster, attribute, and the first line: five lines.
        assert_eq!(out.lines().count(), 5, "{out}");

        let label = Request::Label {
            node: 1,
            label: Some(String::from(HOSTILE)),
        };
        let out = lines(&render(&label, &json!({"node": 1, "label": HOSTILE})));
        assert_safe(&out);
        assert_eq!(out.lines().count(), 1, "{out}");

        // An error that quotes a device keeps the lines this program adds to it.
        let failure = Failure::new(ErrorCode::AdminChanged, format!("refused: {HOSTILE}"));
        let out = lines(&explain(&failure));
        assert_safe(&out);
        assert_eq!(out.lines().count(), 2, "{out}");
        assert!(
            out.starts_with(&format!("refused: {HOSTILE_SHOWN}\n")),
            "{out}"
        );

        let state = json!({"state": "off", "reason": HOSTILE, "max_nodes": 1,
            "attestation": {"accept": [HOSTILE], "trust": {"roots": 0, "ledgers": [HOSTILE],
                "last_error": {"message": HOSTILE}}},
            "storage": {"last_error": {"message": HOSTILE}, "unreadable_records": [
                {"record": HOSTILE, "node": 1, "problem": HOSTILE}]}});
        let out = lines(&render_state(&state));
        assert_safe(&out);
        assert_eq!(out.lines().count(), 8, "{out}");
    }

    #[test]
    fn json_for_scripts_is_the_same_json_without_a_raw_control_character() {
        let answer = json!({"label": HOSTILE, "astral": "\u{e0001}"});
        let line = json_line(&answer);
        assert_safe(&line);
        assert!(!line.contains('\n'), "{line}");
        assert!(line.is_ascii(), "{line}");
        let read: serde_json::Value = serde_json::from_str(&line).expect("JSON");
        assert_eq!(read, answer);
        // What needs no escape is left as it is.
        assert_eq!(
            json_line(&json!({"label": "Küche"})),
            r#"{"label":"Küche"}"#
        );
    }

    #[test]
    fn only_a_yes_is_a_yes() {
        for answer in ["y", "Y", "yes", "YES\n", " y \n"] {
            assert!(is_yes(answer), "{answer:?}");
        }
        for answer in ["", "\n", "n", "no", "j", "ja", "yes please", "1"] {
            assert!(!is_yes(answer), "{answer:?}");
        }
    }

    #[test]
    fn a_removed_administrator_is_named() {
        let text = render(
            &Request::AdminRemove {
                node: 2,
                fabric_index: 2,
                vendor_id: Some(24582),
                fabric_id: Some(0x11AA),
            },
            &json!({"node": 2, "removed": two_admins()["admins"][1]}),
        );
        assert_eq!(
            text,
            "administrator with fabric index 2 (vendor 24582, fabric 00000000000011AA) removed \
             from node 2\n"
        );
    }

    #[test]
    fn a_source_of_a_code_is_read_up_to_a_limit() {
        let long = vec![b'1'; 100_000];
        assert_eq!(read_limited(&long[..]).expect("read").len(), 1024);
        assert_eq!(
            read_limited(&b"34970112332\n"[..]).expect("read"),
            "34970112332\n"
        );
    }

    fn update_node() -> Value {
        json!({
            "node": 5, "label": "Desk", "state": "subscribed",
            "vendor_id": 4874, "product_id": 80,
            "installed": {"version": 6200, "version_string": "1.2.0"},
            "updatable": true, "availability": "available",
            "found": {
                "version": 6650, "version_string": "1.4.0", "source": "ledger",
                "ledger": "MainNet", "file": null, "size": 881_923,
                "release_notes": "https://example.org/notes",
            },
            "newer": null, "checked": {"time": 1_700_000_000, "error": null},
            "known_since": 1_700_000_000, "update": null, "last": null,
        })
    }

    #[test]
    fn the_updates_are_listed_with_their_source_and_what_was_asked() {
        let mut folder = update_node();
        folder["node"] = json!(6);
        folder["label"] = Value::Null;
        folder["found"] = json!({
            "version": 7, "version_string": null, "source": "folder", "ledger": null,
            "file": "plug-7.ota", "size": 5000, "release_notes": null,
        });
        folder["last"] = json!({"version": 6, "source": "folder", "end": "cancelled"});
        let mut quiet = update_node();
        quiet["node"] = json!(7);
        quiet["availability"] = json!("no-information");
        quiet["found"] = Value::Null;
        let answer = json!({
            "nodes": [update_node(), folder, quiet],
            "in_progress": null,
            "ledger": {
                "check": true, "ledgers": ["MainNet"], "refresh_s": 86400,
                "last_check": {"time": 1_700_000_000, "error": null},
            },
            "folder": {
                "path": "/srv/updates", "images": 1,
                "problems": [{"file": "broken.ota", "problem": "it is no image"}],
                "error": null,
            },
            "limits": {"max_image_size": 256_000_000_u64, "max_cache_size": 512_000_000_u64},
        });
        let text = render(&Request::Updates, &answer);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("NODE"), "{text}");
        assert!(lines[1].contains("6200 (1.2.0)") && lines[1].contains("6650 (1.4.0)"));
        assert!(lines[1].contains("ledger MainNet") && lines[1].contains("Desk"));
        assert!(lines[2].contains("folder, file plug-7.ota") && lines[2].contains("cancelled"));
        assert!(lines[3].contains("no information"));
        assert!(text.contains("ledger: MainNet; the last question was answered\n"));
        assert!(text.contains("folder: /srv/updates: 1 image file(s)\n"));
        assert!(text.contains("folder: broken.ota is left out: it is no image\n"));

        let off = json!({
            "nodes": [], "in_progress": 5,
            "ledger": {"check": false, "ledgers": [], "refresh_s": 86400, "last_check": null},
            "folder": null,
        });
        let text = render(&Request::Updates, &off);
        assert!(text.contains("does not mean up to date"), "{text}");
        assert!(text.contains("an update of node 5 is in progress\n"));

        let mut failed = answer.clone();
        failed["ledger"]["last_check"]["error"] = json!("ledger MainNet: no answer");
        let text = render(&Request::Updates, &failed);
        assert!(text.contains("could not be asked: ledger MainNet: no answer; what was known"));
    }

    #[test]
    fn the_update_of_a_node_says_how_to_install_it_and_how_the_last_one_ended() {
        let text = render(&Request::UpdateStatus(5), &update_node());
        assert_eq!(
            text,
            "node 5 (Desk): runs version 6200 (1.2.0)\n\
             update: version 6650 (1.4.0) from the ledger MainNet, 881923 bytes\n\
             release notes: https://example.org/notes\n\
             install it with `matter-rs nodes update install 5 --version 6650`\n"
        );

        let mut running = update_node();
        running["update"] = json!({
            "version": 6650, "source": "ledger", "step": "transferring", "cancellable": true,
            "download": {"done": 881_923, "size": 881_923},
            "transfer": {"done": 4096, "size": 881_923}, "waiting": null,
        });
        let text = render(&Request::UpdateStatus(5), &running);
        assert!(!text.contains("install it with"), "{text}");
        assert!(
            text.contains(
                "in progress: update to version 6650: transferring, 4096 of 881923 bytes\n"
            )
        );
        assert!(!update_failed(&running), "one in progress has not failed");

        let mut ended = update_node();
        ended["availability"] = json!("newer-without-file");
        ended["found"] = Value::Null;
        ended["newer"] =
            json!({"version": 9082, "reason": "the vendor entered no update file for it"});
        ended["checked"]["error"] = json!("ledger MainNet: no answer");
        ended["last"] = json!({
            "version": 6650, "source": "ledger", "end": "device-refused",
            "message": "the device refused the update",
        });
        let text = render(&Request::UpdateCheck(Some(5)), &ended);
        assert!(text.contains(
            "update: the ledger lists version 9082, which cannot be installed: the vendor \
             entered no update file for it\n"
        ));
        assert!(
            text.contains("ledger: could not be asked: ledger MainNet: no answer; what was known")
        );
        assert!(text.contains(
            "last update: to version 6650 from the ledger: device-refused: the device refused \
             the update\n"
        ));
        assert!(update_failed(&ended));
        ended["last"]["end"] = json!("updated");
        assert!(!update_failed(&ended));

        for (availability, words) in [
            ("up-to-date", "nothing newer"),
            ("no-information", "does not mean the device is up to date"),
            ("not-supported", "takes no updates over Matter"),
            ("unknown", "not known yet"),
        ] {
            let mut node = update_node();
            node["availability"] = json!(availability);
            node["found"] = Value::Null;
            let text = render(&Request::UpdateStatus(5), &node);
            assert!(text.contains(words), "{availability}: {text}");
        }
    }

    #[test]
    fn hostile_text_of_a_ledger_a_file_name_or_a_device_is_shown_escaped() {
        let mut node = update_node();
        node["label"] = json!(HOSTILE);
        node["installed"]["version_string"] = json!(HOSTILE);
        node["found"]["version_string"] = json!(HOSTILE);
        node["found"]["release_notes"] = json!(HOSTILE);
        node["found"]["ledger"] = json!(HOSTILE);
        node["checked"]["error"] = json!(HOSTILE);
        node["update"] = json!({"version": 2, "step": HOSTILE, "waiting": HOSTILE});
        node["last"] = json!({"version": 2, "source": HOSTILE, "end": HOSTILE, "message": HOSTILE});
        assert_safe(&render(&Request::UpdateStatus(5), &node));
        let mut folder = node.clone();
        folder["found"]["source"] = json!("folder");
        folder["found"]["file"] = json!(HOSTILE);
        folder["availability"] = json!(HOSTILE);
        let answer = json!({
            "nodes": [node, folder],
            "ledger": {"check": true, "ledgers": [HOSTILE], "last_check": {"error": HOSTILE}},
            "folder": {
                "path": HOSTILE, "images": 0, "error": HOSTILE,
                "problems": [{"file": HOSTILE, "problem": HOSTILE}],
            },
        });
        assert_safe(&render(&Request::Updates, &answer));
    }
}
