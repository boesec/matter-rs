//! Words for Bluetooth, lent radios, Thread networks and the Thread radio.

use super::{full, number, or_unknown, quoted};
use crate::controller::{
    Bluetooth, BorderRouter, Discovery, Lent, Missed, Over, Plan, RadioChange, RadioNetwork,
    RadioOn, Removing, Setup, Thread, ThreadNetwork, ThreadRadio,
};
use crate::text::{Tone, visible};

/// What is said when the state says nothing of Bluetooth.
const BLUETOOTH_NOT_SAID: &str = "This service does not say whether it has Bluetooth; it may be \
    an older version. Devices are looked for as it always does.";

/// What Bluetooth is for, said above its state.
pub const BLUETOOTH_PURPOSE: &str = "A new device is often on no network yet and can be reached \
    over Bluetooth only. Bluetooth is needed while such a device is added, not afterwards.";

/// Whether Bluetooth can be used, in a word or two, and the tone of it. One that nobody
/// switched on is not a fault.
#[must_use]
pub fn bluetooth_state(bluetooth: Option<&Bluetooth>) -> (&'static str, Tone) {
    let Some(bluetooth) = bluetooth else {
        return (super::UNKNOWN, Tone::Neutral);
    };
    match (bluetooth.available, bluetooth.reason.as_deref()) {
        (Some(true), _) => ("ready", Tone::Good),
        (Some(false), Some("not-built")) => ("not part of this build", Tone::Neutral),
        (Some(false), Some("disabled")) => ("not switched on", Tone::Neutral),
        (Some(false), _) => ("cannot be used right now", Tone::Warning),
        (None, _) => (super::UNKNOWN, Tone::Neutral),
    }
}

/// Why Bluetooth cannot be used and what to do about it; `None` while it can.
#[must_use]
pub fn bluetooth_reason(bluetooth: Option<&Bluetooth>) -> Option<String> {
    let Some(bluetooth) = bluetooth else {
        return Some(String::from(BLUETOOTH_NOT_SAID));
    };
    match (bluetooth.available, bluetooth.reason.as_deref()) {
        (Some(true), _) => None,
        // The service names the command for it, and this page has a button.
        (_, Some("no-remote-radio")) => Some(String::from(
            "The service uses Bluetooth radios that other machines lend, and none is connected. \
             Lend it one below.",
        )),
        (None, _) => Some(String::from(BLUETOOTH_NOT_SAID)),
        (_, reason) => Some(
            match bluetooth.message.as_deref().filter(|text| !text.is_empty()) {
                Some(message) => full(message),
                None => full(&format!(
                    "the service gives this reason: {}",
                    or_unknown(reason)
                )),
            },
        ),
    }
}

/// Where devices are looked for when there is nothing to choose, and why.
#[must_use]
pub fn only_network(bluetooth: Option<&Bluetooth>) -> Option<String> {
    let bluetooth = bluetooth?;
    let reason = bluetooth_reason(Some(bluetooth))?;
    bluetooth.available?;
    Some(format!(
        "Devices are looked for on this network only, because Bluetooth cannot be used. {reason}"
    ))
}

/// A place to look in, as a choice.
#[must_use]
pub const fn place(over: Over) -> &'static str {
    match over {
        Over::Both => "On this network and over Bluetooth",
        Over::Network => "On this network only",
        Over::Bluetooth => "Over Bluetooth only",
    }
}

/// How a device answered.
#[must_use]
pub fn medium(medium: Option<&str>) -> String {
    match medium {
        Some("network") => String::from("network"),
        Some("bluetooth") => String::from("Bluetooth"),
        other => or_unknown(other),
    }
}

/// That Bluetooth was not searched although it was to be, and why, as the answer to a search
/// says it; `None` when nothing was missed, and for an older service, which does not say.
#[must_use]
pub fn not_searched(found: &Discovery) -> Option<String> {
    let Missed::Bluetooth { reason, message } = &found.missed else {
        return None;
    };
    let bluetooth = Bluetooth {
        available: Some(false),
        reason: reason.clone(),
        message: message.clone(),
        ..Bluetooth::default()
    };
    Some(without_bluetooth(&bluetooth))
}

fn without_bluetooth(bluetooth: &Bluetooth) -> String {
    format!(
        "Bluetooth was not searched. {}",
        bluetooth_reason(Some(bluetooth)).unwrap_or_default()
    )
}

/// That a search found nothing, naming what was searched. The answer says it; the other two are
/// for an older service: `asked` is the place the user chose and `bluetooth` what the state says
/// now, because there a search in both places goes on over the network alone when Bluetooth
/// cannot be used, and its answer does not say so.
#[must_use]
pub fn nothing_found(
    found: &Discovery,
    asked: Option<Over>,
    bluetooth: Option<&Bluetooth>,
) -> String {
    let over = found.over.as_deref().map_or(asked, Over::from_name);
    let concluded = bluetooth
        .filter(|bluetooth| bluetooth.available == Some(false))
        .filter(|_| found.missed == Missed::NotSaid && over == Some(Over::Both))
        .map(without_bluetooth);
    let place = match over {
        Some(Over::Both) if concluded.is_none() => " on this network or over Bluetooth",
        Some(Over::Both | Over::Network) => " on this network",
        Some(Over::Bluetooth) => " over Bluetooth",
        None => "",
    };
    let hint = not_searched(found)
        .or(concluded)
        .map_or_else(String::new, |hint| format!(" {hint}"));
    let time = found
        .window_s
        .map_or_else(String::new, |seconds| format!(" within {seconds} seconds"));
    let near = if hint.is_empty() && matches!(over, Some(Over::Both | Over::Bluetooth)) {
        " A device has to be close to the Bluetooth radio, and one that has waited for a while \
         answers seldom: put it into pairing mode again, or listen longer."
    } else {
        ""
    };
    format!("No device in pairing mode answered{place}{time}.{near}{hint}")
}

/// What a device that is reached over Bluetooth is given when the user names no network.
#[must_use]
pub fn usual_network(bluetooth: Option<&Bluetooth>, thread: Option<&Thread>) -> String {
    let wifi = bluetooth.and_then(|bluetooth| bluetooth.default_wifi);
    let thread = thread
        .and_then(|thread| thread.default.as_deref())
        .map(|name| quoted(Some(name)));
    match (wifi, thread) {
        (Some(true), Some(name)) => {
            format!("The Wi-Fi of the configuration or the Thread network {name}")
        }
        (Some(true), None) => String::from("The Wi-Fi of the configuration"),
        (Some(false), Some(name)) => format!("The Thread network {name}"),
        (Some(false), None) => String::from("None: the device is on a network already"),
        (None, _) => String::from("What the service has for it"),
    }
}

/// The choice of a Wi-Fi network that is named in the form.
pub const NAMED_WIFI: &str = "A Wi-Fi network I name here";

/// What is said when the network of a Wi-Fi was chosen and not named.
pub const WIFI_WITHOUT_NAME: &str = "Enter the name of the Wi-Fi network the device is to join. \
    Nothing was sent.";

/// What a lent radio is, said above the button.
pub const LENDING_PURPOSE: &str = "Bluetooth reaches about ten metres. Another computer that \
    stands close to the new device can lend its Bluetooth radio to this service: a small \
    program there (`matter-ble-proxy`) connects to it. Opening the way in shows the command to \
    start it with.";

/// Why no radio can be lent, for a service that accepts none.
pub const NOT_LENT: &str = "This service accepts no Bluetooth radios of other computers. That \
    needs a build with the Cargo feature `ble-proxy`, `[bluetooth]` and `[bluetooth.proxy]` in \
    the configuration file and a restart.";

/// Why no radio can be lent, as far as the service says it: a build without the part is
/// another matter than a configuration without it.
#[must_use]
pub fn not_lent(setup: Option<&Setup>) -> &'static str {
    match setup.and_then(|setup| setup.lent_radios.as_deref()) {
        Some("not-built") => {
            "This build of the service cannot use Bluetooth radios of other computers: that \
             needs a build with the Cargo feature `ble-proxy`."
        }
        Some("not-configured") => {
            "This service accepts no Bluetooth radios of other computers: add `[bluetooth]` and \
             `[bluetooth.proxy]` to the configuration file and restart it."
        }
        _ => NOT_LENT,
    }
}

/// What is said beside the command.
pub const LENDING_COMMAND: &str = "Start this on the other computer. The address ends in a \
    secret and is shown this once: whoever has it can connect a radio until the time is up. It \
    is gone when this page is left.";

/// What is said beside a command with the address of the page.
pub const ADDRESS_OF_THE_PAGE: &str = "The configuration does not say how other computers reach \
    this service (`bluetooth.proxy.url`), so the command has the address you opened this page \
    with.";

/// What is said beside a command without a host.
pub const ADDRESS_TO_FILL_IN: &str = "Put the name or the address of this service, with its \
    port, in the place of `<address of this service>`: you opened this page on the machine \
    itself, and the configuration does not say how other computers reach it \
    (`bluetooth.proxy.url`).";

/// What is said when an opening answered without an address.
pub const LENDING_WITHOUT_ADDRESS: &str = "The way in was opened, but the answer of the service \
    has no address to show. Close it and open it again.";

/// What is added when nobody knows whether the way in was opened.
pub const LENDING_PERHAPS_OPEN: &str = "The way in may be open all the same. Its address is lost \
    then: open it again for a new one, or close it.";

/// What is said when the way in was closed here.
pub const LENDING_CLOSED: &str = "No computer is let in any more, and those that were connected \
    are disconnected.";

/// What is said when the way in ended by itself or was closed elsewhere.
pub const LENDING_ENDED: &str = "The way in is closed and its address is worth nothing any \
    more. A computer whose time ran out while it was connected stays connected.";

/// How many radios are lent and whether further ones are let in.
#[must_use]
pub fn lent(lent: &Lent) -> String {
    let connected = format!(
        "{} of at most {} connected",
        number(lent.radios),
        number(lent.max_radios)
    );
    let way_in = match (lent.open, lent.open_s) {
        (Some(true), Some(seconds)) => {
            let minutes = seconds.div_ceil(60);
            let plural = if minutes == 1 { "" } else { "s" };
            format!("the way in is open for {minutes} more minute{plural}")
        }
        (Some(true), None) => String::from("the way in is open"),
        (Some(false), _) => String::from("the way in is closed"),
        (None, _) => String::from("whether the way in is open is unknown"),
    };
    format!("{connected}, {way_in}")
}

/// What Thread is, said above the networks.
pub const THREAD_PURPOSE: &str = "Thread is a radio network for small devices. A device joins \
    it with the dataset of the network, which this service keeps and hands to the device while \
    it is added.";

/// What is said where Thread networks are built and not configured.
const THREAD_OFF: &str = "Thread networks are not switched on: add a `[thread]` section to the \
    configuration file and restart the service.";

/// What is said where a Thread radio is built and not configured.
const RADIO_OFF: &str = "No Thread radio is set up: add `[thread.radio]` with the device of the \
    radio stick to the configuration file and restart the service.";

/// Why there are no Thread networks here; `None` where there are.
#[must_use]
pub fn no_thread(thread: Option<&Thread>, setup: Option<&Setup>) -> Option<String> {
    let Some(thread) = thread else {
        match setup.and_then(|setup| setup.thread.as_deref()) {
            Some("not-built") => {
                return Some(String::from(
                    "This build of the service has no Thread networks: they need a build with \
                     the Cargo feature `thread`.",
                ));
            }
            Some("not-configured") => return Some(String::from(THREAD_OFF)),
            _ => {}
        }
        return Some(String::from(
            "This service says nothing of Thread networks. They need a build with the Cargo \
             feature `thread`, a `[thread]` section in the configuration file and a restart.",
        ));
    };
    match (thread.enabled, thread.error.as_deref()) {
        (Some(false), _) => Some(String::from(THREAD_OFF)),
        (_, Some(error)) => Some(format!(
            "The Thread networks cannot be read, and none can be changed. {}",
            full(error)
        )),
        (_, None) => None,
    }
}

/// Why there is no Thread radio here; `None` where there is one.
#[must_use]
pub fn no_radio(radio: Option<&ThreadRadio>, setup: Option<&Setup>) -> Option<&'static str> {
    let said = setup.and_then(|setup| setup.thread_radio.as_deref());
    match (radio.map(|radio| radio.configured), said) {
        (None, Some("not-built")) => Some(
            "This build of the service drives no Thread radio of its own: that needs a build \
             with the Cargo feature `thread-radio`.",
        ),
        (None, Some("not-configured")) | (Some(Some(false)), _) => Some(RADIO_OFF),
        (None, _) => Some(
            "This service says nothing of a Thread radio of its own. It needs a build with the \
             Cargo feature `thread-radio`, a radio stick, `[thread.radio]` in the configuration \
             file and a restart.",
        ),
        (Some(_), _) => None,
    }
}

/// Whether the radio can be used and what it does in its network, and the tone of it.
#[must_use]
pub fn radio_state(radio: &ThreadRadio) -> (String, Tone) {
    match (radio.state.as_deref(), radio.role.as_deref()) {
        (Some("down"), _) => (String::from("cannot be used"), Tone::Warning),
        (Some("running"), role) => match role {
            Some("disabled") => (String::from("ready, on no network"), Tone::Neutral),
            Some("detached") => (
                String::from("has a network and does not reach it"),
                Tone::Warning,
            ),
            Some("child" | "router" | "leader") => (
                format!("connected ({})", role.unwrap_or_default()),
                Tone::Good,
            ),
            other => (or_unknown(other), Tone::Neutral),
        },
        (other, _) => (or_unknown(other), Tone::Neutral),
    }
}

/// Why the radio cannot be used and what to do about it; `None` while it can.
#[must_use]
pub fn radio_reason(radio: &ThreadRadio) -> Option<String> {
    if radio.state.as_deref() != Some("down") {
        return None;
    }
    let mut text = match radio.message.as_deref().filter(|text| !text.is_empty()) {
        Some(message) => full(message),
        None => full(&format!(
            "the service gives this reason: {}",
            or_unknown(radio.reason.as_deref())
        )),
    };
    if let Some(status) = radio.exit_status {
        text.push_str(&format!(" The program ended with the status {status}."));
    }
    text.push_str(" Devices on other networks are not affected.");
    Some(text)
}

/// The network the radio is on, in one line.
#[must_use]
pub fn radio_network(network: Option<&RadioNetwork>) -> String {
    let Some(network) = network else {
        return String::from("none");
    };
    let name = match network.known_as.as_deref() {
        Some(name) => quoted(Some(name)),
        None => format!(
            "{}, which this controller does not know",
            network_name(network)
        ),
    };
    format!("{name}, channel {}", number(network.channel))
}

fn network_name(network: &RadioNetwork) -> String {
    match network
        .network_name
        .as_deref()
        .filter(|name| !name.is_empty())
    {
        Some(name) => quoted(Some(name)),
        None => String::from("a network without a name"),
    }
}

/// A signal strength.
#[must_use]
pub fn signal(dbm: Option<i64>) -> String {
    dbm.map_or_else(|| super::UNKNOWN.to_owned(), |dbm| format!("{dbm} dBm"))
}

/// Whether the key of a network is there, and the tone of it.
#[must_use]
pub const fn network_key(there: Option<bool>) -> (&'static str, Tone) {
    match there {
        Some(true) => ("stored", Tone::Good),
        Some(false) => ("missing: no device can join", Tone::Warning),
        None => (super::UNKNOWN, Tone::Neutral),
    }
}

/// What is said when a border router was looked for and none answered.
pub const NO_BORDER_ROUTER: &str = "No border router answered on the local network. A firewall \
    on the machine of the service can hide them.";

/// What is said when the local network could not be searched.
pub const ROUTERS_NOT_SEARCHED: &str = "The local network could not be searched for border \
    routers.";

/// The vendor and the model of a border router.
#[must_use]
pub fn border_router(router: &BorderRouter) -> String {
    let parts: Vec<String> = [&router.vendor, &router.model]
        .into_iter()
        .flatten()
        .filter(|text| !text.is_empty())
        .map(|text| visible(text))
        .collect();
    if parts.is_empty() {
        super::UNKNOWN.to_owned()
    } else {
        parts.join(" ")
    }
}

/// What is said when the field of the dataset was empty.
pub const DATASET_MISSING: &str = "Paste the dataset of the Thread network. Nothing was sent.";

/// What is said when a network was removed.
pub const NETWORK_REMOVED: &str = "The Thread network and its key were deleted here.";

/// What is said of a name that cannot be part of an address.
pub const NAME_WITHOUT_ADDRESS: &str = "A browser cannot name this network to the service. \
    Remove it with `matter-rs thread forget` on the machine of the service. Nothing was changed.";

/// What is said of a name for a new network that names a directory.
pub const NAME_OF_A_DIRECTORY: &str = "A Thread network cannot be called `.` or `..` in this \
    controller: a browser takes such a name for a directory. Give it another name. Nothing was \
    changed.";

/// That a dataset was taken in, and the tone of it.
#[must_use]
pub fn imported(network: &ThreadNetwork) -> (String, Tone) {
    let name = quoted(network.name.as_deref());
    let mut text = if network.replaced == Some(true) {
        format!("The network was known already: the dataset of {name} was replaced.")
    } else {
        format!("The Thread network {name} was added.")
    };
    if network.default == Some(true) {
        text.push_str(" It is the default network for new Thread devices.");
    }
    if network.has_network_key == Some(false) {
        text.push_str(
            " Its dataset has no key, so no device can join with it: import the whole active \
             dataset of the network.",
        );
        return (text, Tone::Warning);
    }
    (text, Tone::Good)
}

/// That a network is the default now.
#[must_use]
pub fn default_set(name: &str) -> String {
    format!(
        "{} is the default network for new Thread devices now.",
        quoted(Some(name))
    )
}

/// Whether the question before a removal says that the Thread radio is on the network or may
/// be: the service asked back for it, or the state says it.
pub(in crate::controller) fn removal_names_the_radio(
    removing: &Removing,
    thread: Option<&Thread>,
) -> bool {
    let on = thread.and_then(|thread| thread.radio.as_ref()?.network.as_ref()?.known_as.as_deref());
    removing.asked_back.is_some() || on == Some(removing.name.as_str())
}

/// What the page asks before it removes a network, a sentence for each thing that is lost.
#[must_use]
pub fn network_removal(removing: &Removing, thread: Option<&Thread>) -> Vec<String> {
    let name = removing.name.as_str();
    let mut out = vec![
        format!(
            "Remove the Thread network {} from this controller?",
            quoted(Some(name))
        ),
        String::from(
            "Its dataset with the key is deleted here, and this service never shows a dataset: \
             without a copy of your own, no further device can be added to the network from \
             here. Devices that are in the network stay in it and go on working.",
        ),
    ];
    if removal_names_the_radio(removing, thread) {
        out.push(String::from(
            if removing.asked_back == Some(RadioOn::NotKnown) {
                "The service cannot tell whether the Thread radio of this machine is on this \
                 network, and has removed nothing yet. A radio that is on it stays on it, but \
                 when it leaves the network later, it cannot come back without a copy of the \
                 dataset."
            } else {
                "The Thread radio of this machine is on this network. It stays on it, but when \
                 it leaves the network later, it cannot come back without a copy of the dataset."
            },
        ));
    }
    if thread.and_then(|thread| thread.default.as_deref()) == Some(name) {
        out.push(String::from(
            "It is the default network. If another one is known, the first of them becomes the \
             default.",
        ));
    }
    out
}

/// What is wrong with the network name of a new network.
pub const BAD_NETWORK_NAME: &str = "The network name is too long or has characters that do not \
    show: it has at most 16 bytes, and letters beyond ASCII take more than one. Nothing was \
    changed.";

/// What is wrong with the name of a network in the controller.
pub const BAD_NAME: &str = "The name in this controller is too long or has characters that do \
    not show: it has at most 32 bytes, and letters beyond ASCII take more than one. Nothing was \
    changed.";

/// What is said above what is around, before a network is formed.
pub const LOOK_FIRST: &str = "Look at what is there first. A Thread network that exists \
    already, of a smart speaker or a hub for example, is usually the better one to use: import \
    its dataset, then let the radio join it. Devices of two Thread networks do not help each \
    other to reach further.";

/// What the page asks before a network is formed: a sentence for each thing that happens.
#[must_use]
pub fn forming(plan: &Plan, thread: Option<&Thread>) -> Vec<String> {
    let channel = plan.channel.map_or_else(
        || String::from("on a channel the radio chooses"),
        |channel| format!("on channel {channel}"),
    );
    let mut out = vec![
        format!(
            "Form the new Thread network {} {channel}, kept here as {}?",
            quoted(Some(&plan.network_name)),
            quoted(Some(&plan.name))
        ),
        String::from(
            "It is a network of its own with a new key. Networks that are there already are not \
             changed, and their devices do not move to it.",
        ),
    ];
    out.push(match thread.and_then(|thread| thread.default.as_deref()) {
        Some(name) => format!(
            "It becomes the default network: {} is no longer the default, and new Thread \
             devices are given the new network from then on.",
            quoted(Some(name))
        ),
        None => String::from(
            "It becomes the default network: new Thread devices are given it from then on.",
        ),
    });
    out
}

/// That a network was formed.
#[must_use]
pub fn formed(network: &ThreadNetwork) -> String {
    format!(
        "The Thread network {} was formed and is the default network now.",
        quoted(network.name.as_deref())
    )
}

/// That the radio joined a network.
#[must_use]
pub fn joined(change: &RadioChange) -> String {
    let name = quoted(change.name.as_deref());
    if change.joined == Some(false) {
        format!("The radio is on the Thread network {name} already.")
    } else {
        format!("The radio joined the Thread network {name}.")
    }
}

/// What the page asks before the radio leaves its network: a sentence for each thing that is
/// lost.
#[must_use]
pub fn leaving(network: Option<&RadioNetwork>) -> Vec<String> {
    let known = network.and_then(|network| network.known_as.as_deref());
    let which = match (network, known) {
        (_, Some(name)) => format!("the Thread network {}", quoted(Some(name))),
        (Some(network), None) => format!("its Thread network, {}", network_name(network)),
        (None, None) => String::from("its Thread network"),
    };
    vec![
        format!("Let the radio of this machine leave {which}?"),
        String::from(
            "The devices of the network are no longer reached through this machine. If no other \
             border router is on the network, they cannot be controlled until one is.",
        ),
        String::from(if known.is_some() {
            "The radio forgets the network. This controller keeps it with its key, so the radio \
             can join it again."
        } else {
            "The radio forgets the network with its key, and this controller does not know the \
             network: without a copy of its dataset the radio cannot come back to it, and if \
             this radio was the only one that had the key, its devices have to be reset and \
             added again."
        }),
    ]
}

/// That the radio left its network.
#[must_use]
pub fn left(change: &RadioChange) -> String {
    match change.name.as_deref() {
        Some(name) => format!(
            "The radio left the Thread network {}, which stays known here.",
            quoted(Some(name))
        ),
        None => String::from("The radio left its Thread network."),
    }
}

/// What is said when the radio changed its network between question and answer.
pub const LEAVING_CHANGED: &str = "The network of the radio has changed in the meantime, so \
    what you confirmed is no longer what would happen. Nothing was sent; look at the question \
    again.";

/// What is said when the service found the radio on another network than the confirmed one.
pub const LEFT_NOTHING: &str = "The radio is on another Thread network by now than the one you \
    confirmed. Nothing was changed: look at the network it is on, and let it leave that one if \
    you still want to.";

/// What is said when a radio that is on a network is to form or join another one.
pub const RADIO_IN_USE: &str = "The Thread radio is on a network already, or still holds one. \
    Nothing was changed: let it leave that network first.";

/// What is added when nobody knows whether a network was formed.
pub const PERHAPS_FORMED: &str = "The network may have been formed all the same; the state of \
    the radio shows it.";

/// What is added when nobody knows whether the radio joined.
pub const PERHAPS_JOINED: &str = "The radio may have joined all the same; its state shows it.";

/// What is added when nobody knows whether the radio left.
pub const PERHAPS_LEFT: &str = "The radio may have left all the same; its state shows it.";

/// What is said of a refusal about Bluetooth or Thread that has a sentence of its own.
pub(super) fn refusal(code: &str) -> Option<&'static str> {
    Some(match code {
        "radio_not_enabled" => NOT_LENT,
        "thread_radio_in_use" => RADIO_IN_USE,
        "thread_network_changed" => LEFT_NOTHING,
        "thread_radio_idle" => "The Thread radio is on no network: there is nothing to leave.",
        "unknown_thread_network" => {
            "This controller does not know the Thread network: it was removed in the meantime, \
             or no network is known yet. Nothing was changed."
        }
        "thread_name_taken" => {
            "Another Thread network has this name already. Nothing was changed; choose another \
             name."
        }
        _ => return None,
    })
}

/// What to do about a refusal about Bluetooth or Thread, beside what the service said.
pub(super) fn hint(code: &str) -> &'static str {
    match code {
        "bluetooth_unavailable" => "Nothing was searched over Bluetooth.",
        "invalid_dataset" => {
            "A dataset is the hexadecimal text a border router gives out for its network (its \
             active dataset)."
        }
        "thread_radio_unavailable" => {
            "Devices on other networks are not affected. The log of `matter-rs-otbr` on the \
             machine of the service says more."
        }
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        bluetooth_reason, bluetooth_state, forming, imported, leaving, lent, network_removal,
        no_radio, no_thread, not_lent, not_searched, nothing_found, only_network, radio_network,
        radio_reason, radio_state, usual_network,
    };
    use crate::api::{Failure, Response, parse};
    use crate::controller::{
        Bluetooth, Controller, Discovery, Lent, Over, Plan, RadioOn, Removing, Setup, Thread,
        ThreadNetwork, ThreadRadio, words,
    };
    use crate::text::Tone;

    fn state(body: &Value) -> Controller {
        serde_json::from_value(body.clone()).unwrap()
    }

    fn bluetooth(body: &Value) -> Bluetooth {
        state(&json!({ "bluetooth": body })).bluetooth.unwrap()
    }

    fn thread(body: &Value) -> Thread {
        state(&json!({ "thread": body })).thread.unwrap()
    }

    fn radio(body: &Value) -> ThreadRadio {
        thread(&json!({"enabled": true, "radio": body}))
            .radio
            .unwrap()
    }

    fn removing(name: &str, asked_back: Option<RadioOn>) -> Removing {
        Removing {
            name: name.to_owned(),
            asked_back,
        }
    }

    #[test]
    fn bluetooth_that_is_missing_is_said_with_its_reason() {
        let said = |body: Value| {
            let bluetooth = bluetooth(&body);
            (
                bluetooth_state(Some(&bluetooth)).1,
                bluetooth_reason(Some(&bluetooth)),
            )
        };
        assert_eq!(said(json!({"available": true})), (Tone::Good, None));
        // What was never switched on is no fault; what is broken is one.
        for (reason, tone) in [
            ("not-built", Tone::Neutral),
            ("disabled", Tone::Neutral),
            ("no-adapter", Tone::Warning),
            ("service-unreachable", Tone::Warning),
            ("a-later-reason", Tone::Warning),
        ] {
            let with = said(json!({"available": false, "reason": reason, "message": "do this"}));
            assert_eq!(with, (tone, Some(String::from("Do this."))), "{reason}");
            let without = said(json!({"available": false, "reason": reason}));
            assert!(without.1.unwrap().contains(reason));
        }
        // The service names a command for it; the page has a button.
        let (_, lend) = said(json!({"available": false, "reason": "no-remote-radio",
                                    "message": "`matter-rs nodes radio open`"}));
        assert!(lend.unwrap().contains("below"));
        // Not said is not switched off.
        for absent in [None, Some(Bluetooth::default())] {
            assert_eq!(bluetooth_state(absent.as_ref()), ("unknown", Tone::Neutral));
            assert!(
                bluetooth_reason(absent.as_ref())
                    .unwrap()
                    .contains("does not say")
            );
            assert_eq!(only_network(absent.as_ref()), None);
        }
    }

    #[test]
    fn an_empty_result_names_what_was_searched() {
        let found = |over: Option<&str>, seconds: u64| -> Discovery {
            serde_json::from_value(json!({"window_s": seconds, "over": over, "devices": []}))
                .unwrap()
        };
        let ready = bluetooth(&json!({"available": true}));
        let gone = bluetooth(&json!({"available": false, "reason": "no-adapter",
                                     "message": "plug one in"}));
        let said = nothing_found(&found(Some("network"), 5), None, Some(&ready));
        assert_eq!(
            said,
            "No device in pairing mode answered on this network within 5 seconds."
        );
        let said = nothing_found(&found(Some("both"), 15), None, Some(&ready));
        assert!(said.contains("on this network or over Bluetooth within 15 seconds."));
        let said = nothing_found(
            &found(Some("bluetooth"), 60),
            Some(Over::Bluetooth),
            Some(&ready),
        );
        assert!(said.starts_with("No device in pairing mode answered over Bluetooth within 60"));
        // Both places were asked for, and only one was searched.
        let said = nothing_found(&found(Some("both"), 5), Some(Over::Both), Some(&gone));
        assert_eq!(
            said,
            "No device in pairing mode answered on this network within 5 seconds. Bluetooth was \
             not searched. Plug one in."
        );
        // A service that says what it missed is believed, whatever the state said before or
        // says since.
        let said_by = |over: &str, missed: Value| -> Discovery {
            serde_json::from_value(json!({"window_s": 5, "over": over, "devices": [],
                                          "not_searched": missed}))
            .unwrap()
        };
        let missed = json!({"over": "bluetooth", "reason": "no-adapter",
                            "message": "plug one in"});
        for state in [&ready, &gone] {
            let answer = said_by("network", missed.clone());
            assert_eq!(
                nothing_found(&answer, Some(Over::Both), Some(state)),
                "No device in pairing mode answered on this network within 5 seconds. Bluetooth \
                 was not searched. Plug one in."
            );
            assert_eq!(
                not_searched(&answer).unwrap(),
                "Bluetooth was not searched. Plug one in."
            );
            let answer = said_by("both", Value::Null);
            assert!(
                nothing_found(&answer, Some(Over::Both), Some(state))
                    .contains("on this network or over Bluetooth within")
            );
            assert_eq!(not_searched(&answer), None);
        }
        let lend = json!({"over": "bluetooth", "reason": "no-remote-radio", "message": "run"});
        assert!(
            not_searched(&said_by("network", lend))
                .unwrap()
                .contains("Lend it one below.")
        );
        assert_eq!(not_searched(&found(Some("both"), 5)), None);
        // A service that does not say where it looked: what was chosen, or nothing.
        let said = nothing_found(&found(None, 5), Some(Over::Network), None);
        assert!(said.contains("answered on this network within"));
        let said = nothing_found(&found(None, 5), None, None);
        assert_eq!(said, "No device in pairing mode answered within 5 seconds.");
        let said = nothing_found(&found(Some("a-later-place"), 5), None, Some(&ready));
        assert_eq!(said, "No device in pairing mode answered within 5 seconds.");
    }

    #[test]
    fn the_network_a_device_is_given_unasked_is_named() {
        let wifi = |there: Option<bool>| bluetooth(&json!({ "default_wifi": there }));
        let house = thread(&json!({"enabled": true, "default": "house"}));
        let said = |wifi: &Bluetooth, thread| usual_network(Some(wifi), thread);
        let both = said(&wifi(Some(true)), Some(&house));
        assert!(both.contains("Wi-Fi") && both.contains("“house”"), "{both}");
        assert_eq!(
            said(&wifi(Some(true)), None),
            "The Wi-Fi of the configuration"
        );
        assert_eq!(
            said(&wifi(Some(false)), Some(&house)),
            "The Thread network “house”"
        );
        assert!(said(&wifi(Some(false)), None).starts_with("None"));
        assert_eq!(
            said(&wifi(None), Some(&house)),
            "What the service has for it"
        );
    }

    #[test]
    fn lent_radios_are_counted() {
        let said = |body: Value| {
            let lent_radios: Lent = bluetooth(&json!({ "lent": body })).lent.unwrap();
            lent(&lent_radios)
        };
        assert_eq!(
            said(json!({"open": true, "open_s": 841, "radios": 1, "max_radios": 4})),
            "1 of at most 4 connected, the way in is open for 15 more minutes"
        );
        assert!(said(json!({"open": true, "open_s": 9})).ends_with("1 more minute"));
        assert!(said(json!({"open": false, "radios": 0})).ends_with("the way in is closed"));
        assert!(said(json!({})).ends_with("unknown"));
    }

    #[test]
    fn thread_that_is_missing_is_said_with_its_reason() {
        assert!(no_thread(None, None).unwrap().contains("feature `thread`"));
        let off = no_thread(Some(&thread(&json!({"enabled": false}))), None).unwrap();
        assert!(
            off.contains("`[thread]`") && !off.contains("feature"),
            "{off}"
        );
        let broken = thread(&json!({"enabled": true, "error": "the record is corrupt"}));
        assert!(
            no_thread(Some(&broken), None)
                .unwrap()
                .ends_with("The record is corrupt.")
        );
        assert_eq!(
            no_thread(Some(&thread(&json!({"enabled": true}))), None),
            None
        );
        assert_eq!(no_thread(Some(&thread(&json!({}))), None), None);

        assert!(
            no_radio(None, None)
                .unwrap()
                .contains("feature `thread-radio`")
        );
        let none = no_radio(Some(&radio(&json!({"configured": false}))), None).unwrap();
        assert!(
            none.contains("`[thread.radio]`") && !none.contains("feature"),
            "{none}"
        );
        assert_eq!(
            no_radio(Some(&radio(&json!({"configured": true}))), None),
            None
        );
    }

    #[test]
    fn a_part_that_is_not_built_is_told_from_one_that_is_not_configured() {
        let setup = |word: &str| {
            state(&json!({"setup": {"lent_radios": word, "thread": word, "thread_radio": word}}))
                .setup
                .unwrap()
        };
        let said = |setup: &Setup| {
            [
                String::from(not_lent(Some(setup))),
                no_thread(None, Some(setup)).unwrap(),
                String::from(no_radio(None, Some(setup)).unwrap()),
            ]
        };
        for text in said(&setup("not-built")) {
            assert!(
                text.contains("Cargo feature") && !text.contains("configuration"),
                "{text}"
            );
        }
        for text in said(&setup("not-configured")) {
            assert!(
                text.contains("configuration file") && !text.contains("Cargo feature"),
                "{text}"
            );
        }
        // Nothing is concluded from what is not said: both are named.
        for text in said(&setup("a-later-word"))
            .into_iter()
            .chain(said(&Setup::default()))
            .chain([String::from(not_lent(None))])
        {
            assert!(
                text.contains("Cargo feature") && text.contains("configuration"),
                "{text}"
            );
        }
        // What the service shows of a part is there, whatever its setup says.
        let there = thread(&json!({"enabled": true}));
        assert_eq!(no_thread(Some(&there), Some(&setup("not-built"))), None);
    }

    #[test]
    fn every_state_of_the_radio_has_words() {
        let running = |role: &str| radio(&json!({"state": "running", "role": role}));
        for (role, tone) in [
            ("disabled", Tone::Neutral),
            ("detached", Tone::Warning),
            ("child", Tone::Good),
            ("router", Tone::Good),
            ("leader", Tone::Good),
            ("commissioner", Tone::Neutral),
        ] {
            assert_eq!(radio_state(&running(role)).1, tone, "{role}");
            assert_eq!(radio_reason(&running(role)), None);
        }
        let down = radio(&json!({"state": "down", "reason": "agent-failed",
                                 "message": "it ended", "exit_status": 6}));
        assert_eq!(radio_state(&down).0, "cannot be used");
        let reason = radio_reason(&down).unwrap();
        assert!(reason.starts_with("It ended. The program ended with the status 6."));
        assert_eq!(radio_state(&radio(&json!({}))).0, "unknown");
        assert_eq!(radio_network(None), "none");
    }

    #[test]
    fn the_question_before_a_removal_says_what_is_lost() {
        let said = |default: &str, on: Option<&str>| {
            let thread = thread(&json!({"enabled": true, "default": default,
                "radio": {"network": {"known_as": on}}}));
            network_removal(&removing("house", None), Some(&thread)).join(" ")
        };
        let plain = said("garden", Some("garden"));
        assert!(
            plain.starts_with("Remove the Thread network “house”"),
            "{plain}"
        );
        assert!(plain.contains("with the key is deleted here"), "{plain}");
        assert!(
            !plain.contains("default") && !plain.contains("radio"),
            "{plain}"
        );
        assert!(said("house", None).contains("It is the default network."));
        assert!(said("garden", Some("house")).contains("cannot come back"));
        // The service asked back: the state of the page is older than its answer.
        let on = network_removal(&removing("house", Some(RadioOn::Yes)), None).join(" ");
        assert!(on.contains("is on this network. It stays"), "{on}");
        let perhaps = network_removal(&removing("house", Some(RadioOn::NotKnown)), None).join(" ");
        assert!(perhaps.contains("cannot tell whether"), "{perhaps}");
    }

    #[test]
    fn the_question_before_leaving_says_what_is_lost() {
        let said = |known: Option<&str>| {
            let radio = radio(&json!({"network": {"network_name": "home", "known_as": known}}));
            leaving(radio.network.as_ref()).join(" ")
        };
        let known = said(Some("house"));
        assert!(
            known.contains("leave the Thread network “house”?"),
            "{known}"
        );
        assert!(known.contains("no longer reached through this machine"));
        assert!(known.contains("can join it again"));
        let unknown = said(None);
        assert!(
            unknown.contains("“home”") && unknown.contains("have to be reset"),
            "{unknown}"
        );
        assert!(leaving(None)[0].ends_with("leave its Thread network?"));
    }

    #[test]
    fn the_question_before_forming_names_the_network_and_the_default() {
        let plan = Plan::new("home", "My house", Some(15)).unwrap();
        let said = forming(&plan, Some(&thread(&json!({"default": "garden"})))).join(" ");
        for part in [
            "“home” on channel 15",
            "“My house”",
            "“garden” is no longer the default",
        ] {
            assert!(said.contains(part), "{said}");
        }
        let plan = Plan::new("home", "", None).unwrap();
        let said = forming(&plan, None).join(" ");
        assert!(said.contains("on a channel the radio chooses"), "{said}");
    }

    #[test]
    fn an_import_says_what_became_of_the_network() {
        let said = |body: Value| imported(&serde_json::from_value::<ThreadNetwork>(body).unwrap());
        let (text, tone) = said(json!({"name": "house", "default": true, "has_network_key": true}));
        assert!(text.starts_with("The Thread network “house” was added."));
        assert!(text.contains("the default network") && tone == Tone::Good);
        let (text, tone) = said(json!({"name": "house", "replaced": true,
                                       "has_network_key": false}));
        assert!(
            text.contains("was replaced") && text.contains("has no key"),
            "{text}"
        );
        assert_eq!(tone, Tone::Warning);
    }

    #[test]
    fn a_hostile_name_cannot_change_a_question() {
        let name = "x\u{202e}”? No.";
        let thread =
            thread(&json!({"default": name, "radio": {"network": {"network_name": name}}}));
        let radio = thread.radio.as_ref().unwrap();
        let mut said = network_removal(&removing(name, Some(RadioOn::Yes)), Some(&thread));
        said.extend(leaving(radio.network.as_ref()));
        said.push(radio_network(radio.network.as_ref()));
        said.push(usual_network(
            Some(&bluetooth(&json!({"default_wifi": true}))),
            Some(&thread),
        ));
        for text in said {
            assert!(!text.contains('\u{202e}'), "{text}");
        }
    }

    #[test]
    fn every_refusal_about_bluetooth_and_thread_is_said() {
        let refused = |status: u16, code: &str| {
            let failure: Failure = parse::<ThreadNetwork>(&Response {
                status,
                body: json!({"error": code, "message": "the message"}).to_string(),
            })
            .unwrap_err();
            words::failure(&failure)
        };
        for (status, code, part) in [
            (503, "bluetooth_unavailable", "The message."),
            (409, "radio_not_enabled", "`[bluetooth.proxy]`"),
            (409, "thread_not_enabled", "The message."),
            (409, "thread_name_taken", "choose another name"),
            (404, "unknown_thread_network", "removed in the meantime"),
            (422, "invalid_dataset", "hexadecimal text"),
            (409, "thread_radio_not_enabled", "The message."),
            (409, "thread_radio_in_use", "leave that network first"),
            (409, "thread_radio_idle", "nothing to leave"),
            (409, "thread_network_changed", "Nothing was changed"),
            (503, "thread_radio_unavailable", "`matter-rs-otbr`"),
        ] {
            let said = refused(status, code);
            assert!(said.contains(part), "{code}: {said}");
        }
    }
}
