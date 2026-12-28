//! Thread networks and the Thread radio of the machine of the service.
//!
//! - [`Thread`] is what the state of the controller says: whether the networks are switched
//!   on, and the radio. A service that says nothing of it is not one that has it switched off.
//! - [`Networks`] is the list of the networks the controller knows, and the one the user is
//!   asked about before it is removed.
//! - [`Desk`] is what the page does with the radio: it looks around before it forms a network,
//!   and forms and leaves one only after the user confirmed what it asked.
//!
//! No answer of the API carries a dataset or a key. The dataset a user imports is a
//! [`Dataset`](crate::api::Dataset) on its way to the service and nothing here keeps it.

use serde_json::Value;

use super::{Read, member, words};
use crate::api::{Failure, Request};
use crate::text::Tone;

/// `thread` in the state of the controller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Thread {
    /// Whether the configuration switches the networks on.
    pub enabled: Option<bool>,
    /// How many networks are known.
    pub networks: Option<u64>,
    /// The name of the default network.
    pub default: Option<String>,
    /// Why the networks are not available.
    pub error: Option<String>,
    /// The radio of the machine; absent from a build without it.
    pub radio: Option<ThreadRadio>,
}

impl Read for Thread {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            enabled: member(json, "enabled"),
            networks: member(json, "networks"),
            default: member(json, "default"),
            error: member(json, "error"),
            radio: member(json, "radio"),
        })
    }
}

/// The Thread radio of the machine of the service.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadRadio {
    /// Whether the configuration names one.
    pub configured: Option<bool>,
    /// The serial device of the radio.
    pub device: Option<String>,
    /// `running` or `down`.
    pub state: Option<String>,
    /// The stable name of the reason why it is down.
    pub reason: Option<String>,
    /// What to do about it, for people.
    pub message: Option<String>,
    /// The exit status of the program that drives it.
    pub exit_status: Option<i64>,
    /// `disabled`, `detached`, `child`, `router`, `leader` or a role a later service adds.
    pub role: Option<String>,
    /// The network it is on.
    pub network: Option<RadioNetwork>,
    /// The devices it hears of its network.
    pub neighbours: Option<Vec<Neighbour>>,
    /// The firmware of the radio.
    pub radio_version: Option<String>,
    /// The program that drives it.
    pub agent_version: Option<String>,
}

impl Read for ThreadRadio {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            configured: member(json, "configured"),
            device: json
                .get("settings")
                .and_then(|settings| member(settings, "device")),
            state: member(json, "state"),
            reason: member(json, "reason"),
            message: member(json, "message"),
            exit_status: member(json, "exit_status"),
            role: member(json, "role"),
            network: member(json, "network"),
            neighbours: member(json, "neighbours"),
            radio_version: member(json, "radio_version"),
            agent_version: member(json, "agent_version"),
        })
    }
}

impl ThreadRadio {
    /// Whether it answers.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.state.as_deref() == Some("running")
    }

    /// Whether it is on no network, as far as it says: it can then form or join one.
    #[must_use]
    pub fn is_free(&self) -> bool {
        self.is_running() && self.role.as_deref() == Some("disabled") && self.network.is_none()
    }
}

/// The network a radio is on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RadioNetwork {
    /// Its network name.
    pub network_name: Option<String>,
    /// Its channel.
    pub channel: Option<u64>,
    /// Its extended PAN id, which tells it from every other.
    pub extended_pan_id: Option<String>,
    /// The name the controller knows it under.
    pub known_as: Option<String>,
}

impl Read for RadioNetwork {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            network_name: member(json, "network_name"),
            channel: member(json, "channel"),
            extended_pan_id: member(json, "extended_pan_id"),
            known_as: member(json, "known_as"),
        })
    }
}

/// A device the radio hears of its network.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Neighbour {
    /// Its address.
    pub extended_address: Option<String>,
    /// Whether it hangs on the radio.
    pub child: Option<bool>,
    /// Its average signal strength, in dBm.
    pub average_rssi: Option<i64>,
    /// The seconds since it was heard.
    pub age_s: Option<u64>,
}

impl Read for Neighbour {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            extended_address: member(json, "extended_address"),
            child: member(json, "child"),
            average_rssi: member(json, "average_rssi"),
            age_s: member(json, "age_s"),
        })
    }
}

/// `GET /controller/thread/networks`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadNetworks {
    /// The networks; absent from an answer that does not list any.
    pub networks: Option<Vec<ThreadNetwork>>,
}

impl Read for ThreadNetworks {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            networks: member(json, "networks"),
        })
    }
}

/// A Thread network the controller knows: nothing of its key but whether it is there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadNetwork {
    /// The name the controller keeps it under.
    pub name: Option<String>,
    /// Whether it is the default.
    pub default: Option<bool>,
    /// Its own network name.
    pub network_name: Option<String>,
    /// Its channel.
    pub channel: Option<u64>,
    /// Its PAN id.
    pub pan_id: Option<String>,
    /// Its extended PAN id.
    pub extended_pan_id: Option<String>,
    /// Whether the controller has its key.
    pub has_network_key: Option<bool>,
    /// Whether an import replaced the dataset of a network that was known.
    pub replaced: Option<bool>,
}

impl Read for ThreadNetwork {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            name: member(json, "name"),
            default: member(json, "default"),
            network_name: member(json, "network_name"),
            channel: member(json, "channel"),
            pan_id: member(json, "pan_id"),
            extended_pan_id: member(json, "extended_pan_id"),
            has_network_key: member(json, "has_network_key"),
            replaced: member(json, "replaced"),
        })
    }
}

/// `POST /controller/thread/border-routers`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BorderRouters {
    /// The border routers that answered; absent from an answer that does not list any.
    pub border_routers: Option<Vec<BorderRouter>>,
}

impl Read for BorderRouters {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            border_routers: member(json, "border_routers"),
        })
    }
}

/// A border router on the local network. What it says of itself is any text it likes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BorderRouter {
    /// The name of its announcement.
    pub instance: Option<String>,
    /// Its vendor.
    pub vendor: Option<String>,
    /// Its model.
    pub model: Option<String>,
    /// The network name of its Thread network.
    pub network_name: Option<String>,
    /// The extended PAN id of its Thread network.
    pub extended_pan_id: Option<String>,
    /// The name the controller knows that network under.
    pub known_as: Option<String>,
}

impl Read for BorderRouter {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            instance: member(json, "instance"),
            vendor: member(json, "vendor"),
            model: member(json, "model"),
            network_name: member(json, "network_name"),
            extended_pan_id: member(json, "extended_pan_id"),
            known_as: member(json, "known_as"),
        })
    }
}

/// A network the radio hears: Thread or Zigbee, which it cannot tell apart.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Heard {
    /// Its channel.
    pub channel: Option<u64>,
    /// Its PAN id.
    pub pan_id: Option<String>,
    /// The signal strength, in dBm.
    pub rssi: Option<i64>,
}

impl Read for Heard {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            channel: member(json, "channel"),
            pan_id: member(json, "pan_id"),
            rssi: member(json, "rssi"),
        })
    }
}

/// `POST /controller/thread/radio/survey`: what is around.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Survey {
    /// The radio that looked.
    pub radio: Option<ThreadRadio>,
    /// What it hears; absent from an answer that does not say.
    pub heard: Option<Vec<Heard>>,
    /// The border routers; absent when the local network could not be searched.
    pub border_routers: Option<Vec<BorderRouter>>,
}

impl Read for Survey {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            radio: member(json, "radio"),
            heard: member(json, "heard"),
            border_routers: member(json, "border_routers"),
        })
    }
}

/// `POST /controller/thread/radio/join` and `.../leave`: the network it was about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RadioChange {
    /// The name the controller knows the network under.
    pub name: Option<String>,
    /// False when the radio was on the network already.
    pub joined: Option<bool>,
}

impl Read for RadioChange {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            name: member(json, "name"),
            joined: member(json, "joined"),
        })
    }
}

/// The network the user is asked about before it is removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removing {
    /// The name the controller keeps it under.
    pub name: String,
    /// What the service answered to a removal that was not confirmed for a radio that is on
    /// the network; `None` before anything was sent.
    pub asked_back: Option<RadioOn>,
}

/// Whether the Thread radio is on a network, as the refusal of its removal says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadioOn {
    /// It is.
    Yes,
    /// The service cannot tell.
    NotKnown,
}

/// The Thread networks of the controller as the page shows them.
///
/// Like the questions of [`Board`](super::Board), each question for the list has a number, and
/// an answer that is older than what the page has learned since is dropped.
#[derive(Debug, Clone, Default)]
pub struct Networks {
    asked: u64,
    known: u64,
    list: Option<Result<ThreadNetworks, Failure>>,
    confirming: Option<Removing>,
    /// The network whose removal was sent and not answered yet.
    removing: Option<String>,
    notice: Option<(String, Tone)>,
}

impl Networks {
    /// The number of a new question for the list.
    pub fn ask(&mut self) -> u64 {
        self.asked += 1;
        self.asked
    }

    /// Takes the answer to the question `number`.
    pub fn answered(&mut self, number: u64, answer: Result<ThreadNetworks, Failure>) {
        if number > self.known {
            self.known = number;
            self.list = Some(answer);
        }
    }

    /// Something is asked of the service: what it said before is no longer said.
    pub fn asking(&mut self) {
        self.notice = None;
    }

    /// Says something about what the user typed.
    pub fn say(&mut self, text: &str) {
        self.notice = Some((text.to_owned(), Tone::Bad));
    }

    /// Asks the user about removing the network `name`.
    pub fn confirm(&mut self, name: &str) {
        self.notice = None;
        self.confirming = Some(Removing {
            name: name.to_owned(),
            asked_back: None,
        });
    }

    /// The user keeps the network.
    pub fn keep(&mut self) {
        self.confirming = None;
    }

    /// The user confirmed: the request for the network that was asked about, which is then no
    /// longer asked about. `thread` is the state the question was put with: the request is
    /// confirmed for the network of the radio when the question said that it is that one.
    /// `None` for a name no address can carry, which is said.
    pub fn confirmed(&mut self, thread: Option<&Thread>) -> Option<Request> {
        let removing = self.confirming.take()?;
        let told = words::removal_names_the_radio(&removing, thread);
        let request = Request::forget_network(&removing.name, told);
        if request.is_none() {
            self.say(words::NAME_WITHOUT_ADDRESS);
        } else {
            self.removing = Some(removing.name);
        }
        request
    }

    /// Takes the answer to an import.
    pub fn imported(&mut self, answer: Result<ThreadNetwork, Failure>) {
        self.changed(answer.map(|network| words::imported(&network)));
    }

    /// Takes the answer to the removal of a network. When the service wants to know that the
    /// user has heard of the radio on the network, the user is asked again and told.
    pub fn removed<T>(&mut self, answer: Result<T, Failure>) {
        let name = self.removing.take();
        if let (Err(failure), Some(name)) = (&answer, name)
            && failure.code == "confirmation_missing"
        {
            self.confirming = Some(Removing {
                name,
                asked_back: Some(if failure.in_use == Some(true) {
                    RadioOn::Yes
                } else {
                    RadioOn::NotKnown
                }),
            });
            return;
        }
        self.changed(answer.map(|_| (String::from(words::NETWORK_REMOVED), Tone::Good)));
    }

    /// Takes the answer to making `name` the default.
    pub fn default_set<T>(&mut self, name: &str, answer: Result<T, Failure>) {
        self.changed(answer.map(|_| (words::default_set(name), Tone::Good)));
    }

    /// The list from before a change no longer holds: an answer that is on its way is dropped,
    /// and the list has to be asked for again. It stays until then.
    fn changed(&mut self, answer: Result<(String, Tone), Failure>) {
        self.known = self.asked;
        self.notice = Some(answer.unwrap_or_else(|failure| (words::failure(&failure), Tone::Bad)));
    }

    /// Drops everything that is known.
    pub fn forget(&mut self) {
        self.known = self.asked;
        self.list = None;
        self.confirming = None;
        self.removing = None;
        self.notice = None;
    }

    /// The list as it was read last, or why it could not be; `None` while it is asked for.
    #[must_use]
    pub const fn list(&self) -> Option<&Result<ThreadNetworks, Failure>> {
        self.list.as_ref()
    }

    /// The names of the networks a device or a radio can join: those with their key.
    #[must_use]
    pub fn joinable(&self) -> Vec<String> {
        let networks = match &self.list {
            Some(Ok(list)) => list.networks.as_deref().unwrap_or_default(),
            _ => &[],
        };
        networks
            .iter()
            .filter(|network| network.has_network_key != Some(false))
            .filter_map(|network| network.name.clone())
            .collect()
    }

    /// The network the user is asked about.
    #[must_use]
    pub const fn confirming(&self) -> Option<&Removing> {
        self.confirming.as_ref()
    }

    /// What came of the last request.
    #[must_use]
    pub const fn notice(&self) -> Option<&(String, Tone)> {
        self.notice.as_ref()
    }
}

/// The channels a Thread network can have.
pub const CHANNELS: core::ops::RangeInclusive<u8> = 11..=26;

/// The network name of a new network unless the user chooses another.
pub const DEFAULT_NETWORK_NAME: &str = "matter-rs";

/// The longest network name, in bytes.
const MAX_NETWORK_NAME: usize = 16;

/// The longest name of a network in the controller, in bytes.
const MAX_NAME: usize = 32;

/// Checks the name a network is to get in the controller: a browser takes `.` and `..` for
/// directories, so the page could never name the network to the service again.
///
/// # Errors
///
/// What is wrong with it, in words.
pub fn check_new_name(name: &str) -> Result<(), &'static str> {
    if matches!(name.trim(), "." | "..") {
        return Err(words::NAME_OF_A_DIRECTORY);
    }
    Ok(())
}

/// A network that is to be formed, as the user described it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// Its network name.
    pub network_name: String,
    /// The name the controller keeps it under.
    pub name: String,
    /// Its channel; the radio chooses without one.
    pub channel: Option<u8>,
}

impl Plan {
    /// The plan from what was typed: surrounding white space is dropped, an empty network name
    /// is the usual one, and an empty name is the network name.
    ///
    /// # Errors
    ///
    /// What is wrong with a name, in words.
    pub fn new(network_name: &str, name: &str, channel: Option<u8>) -> Result<Self, &'static str> {
        let or = |text: &str, otherwise: &str| match text.trim() {
            "" => otherwise.to_owned(),
            text => text.to_owned(),
        };
        let network_name = or(network_name, DEFAULT_NETWORK_NAME);
        let name = or(name, &network_name);
        let bad = |text: &str, longest| text.len() > longest || text.chars().any(char::is_control);
        if bad(&network_name, MAX_NETWORK_NAME) {
            return Err(words::BAD_NETWORK_NAME);
        }
        if bad(&name, MAX_NAME) {
            return Err(words::BAD_NAME);
        }
        check_new_name(&name)?;
        Ok(Self {
            network_name,
            name,
            channel,
        })
    }
}

/// Where the page is with the radio.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Step {
    /// Nothing is asked.
    #[default]
    Idle,
    /// What is around is shown, and what the new network is to be called is asked.
    Around(Survey),
    /// The user is asked whether to form this network; what is around is still shown.
    Forming(Survey, Plan),
    /// The user is asked whether the radio is to leave this network; `None` when the radio
    /// does not name it.
    Leaving(Option<RadioNetwork>),
}

/// What the page does with the Thread radio.
#[derive(Debug, Clone, Default)]
pub struct Desk {
    step: Step,
    in_use: bool,
    notice: Option<(String, Tone)>,
}

impl Desk {
    /// Something is asked of the service: what it said before is no longer said.
    pub fn asking(&mut self) {
        self.notice = None;
    }

    /// Takes the answer to the look around. A network can be formed only by a radio that is on
    /// none, so one that is gets no further.
    pub fn looked(&mut self, answer: Result<Survey, Failure>) {
        match answer {
            Ok(survey) => {
                if survey.radio.as_ref().is_some_and(|radio| !radio.is_free()) {
                    self.in_use = true;
                    self.step = Step::Idle;
                    self.notice = Some((String::from(words::RADIO_IN_USE), Tone::Bad));
                } else {
                    self.step = Step::Around(survey);
                }
            }
            Err(failure) => self.refused(&failure),
        }
    }

    /// The user described the network: asks whether to form it. What is around was shown
    /// before, or there is no question.
    pub fn plan(&mut self, plan: Result<Plan, &'static str>) {
        let (Step::Around(survey) | Step::Forming(survey, _)) = &self.step else {
            return;
        };
        match plan {
            Ok(plan) => {
                self.notice = None;
                self.step = Step::Forming(survey.clone(), plan);
            }
            Err(problem) => self.notice = Some((String::from(problem), Tone::Bad)),
        }
    }

    /// The user goes back from the question to the description of the network.
    pub fn back(&mut self) {
        if let Step::Forming(survey, _) = &self.step {
            self.step = Step::Around(survey.clone());
        }
    }

    /// The user confirmed: the request for exactly the network that was asked about.
    pub fn form(&mut self) -> Option<Request> {
        let Step::Forming(_, plan) = &self.step else {
            return None;
        };
        let request = Request::form_network(plan);
        self.stop();
        Some(request)
    }

    /// Takes the answer to forming a network.
    pub fn formed(&mut self, answer: Result<ThreadNetwork, Failure>) {
        match answer {
            Ok(network) => self.done((words::formed(&network), Tone::Good)),
            Err(failure) => self.unsure(&failure, words::PERHAPS_FORMED),
        }
    }

    /// Takes the answer to joining a network.
    pub fn joined(&mut self, answer: Result<RadioChange, Failure>) {
        match answer {
            Ok(change) => self.done((words::joined(&change), Tone::Good)),
            Err(failure) => self.unsure(&failure, words::PERHAPS_JOINED),
        }
    }

    /// Asks the user whether `radio` is to leave its network.
    pub fn leave(&mut self, radio: Option<&ThreadRadio>) {
        self.notice = None;
        self.step = Step::Leaving(radio.and_then(|radio| radio.network.clone()));
    }

    /// The user confirmed. `radio` is what the radio is now: when it is on another network than
    /// the one that was asked about, nothing is sent and the question is asked again. The
    /// request names the network, so that the service refuses it for one the page has not heard
    /// of yet; an older service does not, and is asked only after this look.
    pub fn leaving(&mut self, radio: Option<&ThreadRadio>) -> Option<Request> {
        let Step::Leaving(asked) = &self.step else {
            return None;
        };
        let now = radio.and_then(|radio| radio.network.as_ref());
        // The id alone tells networks apart; whether the controller knows the network decides
        // what is lost.
        let what =
            |network: &RadioNetwork| (network.extended_pan_id.clone(), network.known_as.is_some());
        if asked.as_ref().map(what) != now.map(what) {
            self.leave(radio);
            self.notice = Some((String::from(words::LEAVING_CHANGED), Tone::Warning));
            return None;
        }
        let request = Request::leave_network(asked.as_ref());
        self.stop();
        Some(request)
    }

    /// Takes the answer to leaving the network.
    pub fn left(&mut self, answer: Result<RadioChange, Failure>) {
        match answer {
            Ok(change) => self.done((words::left(&change), Tone::Good)),
            Err(failure) => self.unsure(&failure, words::PERHAPS_LEFT),
        }
    }

    /// The user goes no further; nothing was changed.
    pub fn stop(&mut self) {
        self.step = Step::Idle;
        self.notice = None;
    }

    /// Drops everything that is known.
    pub fn forget(&mut self) {
        *self = Self::default();
    }

    fn done(&mut self, notice: (String, Tone)) {
        self.in_use = false;
        self.step = Step::Idle;
        self.notice = Some(notice);
    }

    fn refused(&mut self, failure: &Failure) {
        // A radio that is switched off can still hold a network, which only the refusal says.
        self.in_use |= failure.code == "thread_radio_in_use";
        self.in_use &= failure.code != "thread_radio_idle";
        self.step = Step::Idle;
        self.notice = Some((words::failure(failure), Tone::Bad));
    }

    fn unsure(&mut self, failure: &Failure, perhaps: &str) {
        self.refused(failure);
        if failure.is_unanswered()
            && let Some((text, _)) = &mut self.notice
        {
            text.push(' ');
            text.push_str(perhaps);
        }
    }

    /// Where the page is.
    #[must_use]
    pub const fn step(&self) -> &Step {
        &self.step
    }

    /// Whether leaving is offered: the radio is on a network, or the service said that it has
    /// one although it does not show.
    #[must_use]
    pub fn can_leave(&self, radio: &ThreadRadio) -> bool {
        radio.is_running() && (self.in_use || !radio.is_free())
    }

    /// Whether forming and joining are offered.
    #[must_use]
    pub fn can_start(&self, radio: &ThreadRadio) -> bool {
        radio.is_free() && !self.in_use
    }

    /// What came of the last request.
    #[must_use]
    pub const fn notice(&self) -> Option<&(String, Tone)> {
        self.notice.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        BorderRouters, Desk, Networks, Plan, RadioChange, RadioOn, Step, Survey, Thread,
        ThreadNetwork, ThreadNetworks, ThreadRadio, check_new_name,
    };
    use crate::api::{Failure, Request, Response, parse};
    use crate::controller::{Controller, words};
    use crate::text::Tone;

    fn read<T: serde::de::DeserializeOwned>(body: &Value) -> T {
        parse(&Response {
            status: 200,
            body: body.to_string(),
        })
        .expect("an answer of the API")
    }

    fn refused(status: u16, code: &str) -> Failure {
        parse::<Survey>(&Response {
            status,
            body: json!({"error": code, "message": "the message"}).to_string(),
        })
        .unwrap_err()
    }

    fn radio(network: &Value) -> Value {
        json!({"configured": true, "settings": {"device": "/dev/ttyACM0", "interface": "wpan0"},
               "state": "running", "reason": null, "message": null, "exit_status": null,
               "role": if network.is_null() { "disabled" } else { "leader" },
               "network": network, "neighbours": [{"extended_address": "00124b0000000001",
                   "child": true, "average_rssi": -61, "age_s": 4}],
               "radio_version": "SL-OPENTHREAD", "agent_version": "0.3.0"})
    }

    fn thread(radio: &Value) -> Thread {
        read::<Controller>(&json!({"thread": {"enabled": true, "networks": 1,
            "default": "house", "error": null, "radio": radio}}))
        .thread
        .unwrap()
    }

    fn on_network(id: &str, known_as: Option<&str>) -> ThreadRadio {
        let network = json!({"network_name": "home", "channel": 15, "pan_id": "abcd",
                             "extended_pan_id": id, "known_as": known_as});
        thread(&radio(&network)).radio.unwrap()
    }

    fn free() -> ThreadRadio {
        thread(&radio(&Value::Null)).radio.unwrap()
    }

    fn survey(radio_is_free: bool) -> Survey {
        let network = if radio_is_free {
            Value::Null
        } else {
            json!({"network_name": "home", "extended_pan_id": "01"})
        };
        read(&json!({"radio": radio(&network), "window_s": 3,
            "heard": [{"channel": 25, "pan_id": "1a62", "rssi": -70, "lqi": 100}],
            "border_routers": null}))
    }

    #[test]
    fn the_state_is_read_with_what_is_missing_left_unknown() {
        let thread = thread(&radio(&Value::Null));
        assert_eq!((thread.enabled, thread.networks), (Some(true), Some(1)));
        let radio = thread.radio.unwrap();
        assert!(radio.is_free());
        assert_eq!(radio.device.as_deref(), Some("/dev/ttyACM0"));
        assert_eq!(radio.neighbours.unwrap()[0].average_rssi, Some(-61));

        // A build without Thread says nothing, one without the radio says nothing of that.
        assert_eq!(read::<Controller>(&json!({})).thread, None);
        let plain = read::<Controller>(&json!({"thread": {"enabled": false}}));
        assert_eq!(plain.thread.unwrap().radio, None);
        // A radio that does not say its role is not taken for a free one.
        for odd in [
            json!({}),
            json!({"state": "running"}),
            json!({"state": "down"}),
        ] {
            assert!(!thread_radio(&odd).is_free());
        }
    }

    fn thread_radio(body: &Value) -> ThreadRadio {
        thread(body).radio.unwrap()
    }

    #[test]
    fn a_network_is_formed_only_after_a_look_around_and_a_confirmation() {
        let plan = || Plan::new(" garden ", "", Some(20));
        let mut desk = Desk::default();
        // Without the look around there is neither a question nor a request.
        desk.plan(plan());
        assert_eq!((desk.form(), desk.step()), (None, &Step::Idle));

        desk.looked(Ok(survey(true)));
        assert!(matches!(desk.step(), Step::Around(around)
            if around.heard.as_ref().unwrap()[0].rssi == Some(-70)));
        assert_eq!(desk.form(), None);
        desk.plan(Err(words::BAD_NAME));
        assert!(matches!(desk.step(), Step::Around(_)));
        desk.plan(plan());
        assert!(matches!(desk.step(), Step::Forming(..)));
        desk.back();
        desk.plan(plan());
        let request = desk.form().unwrap();
        assert_eq!(request.path, "/api/v1/controller/thread/radio/form");
        let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body,
            json!({"confirm": true, "name": "garden", "network_name": "garden", "channel": 20})
        );
        // It was confirmed once and is sent once.
        assert_eq!((desk.form(), desk.step()), (None, &Step::Idle));
        desk.formed(Ok(read(&json!({"name": "garden", "default": true}))));
        assert!(desk.notice().unwrap().0.contains("“garden” was formed"));

        // Whoever stops has changed nothing.
        desk.looked(Ok(survey(true)));
        desk.plan(plan());
        desk.stop();
        assert_eq!((desk.form(), desk.step()), (None, &Step::Idle));
    }

    #[test]
    fn a_radio_that_is_on_a_network_gets_no_further_than_the_look_around() {
        let mut desk = Desk::default();
        desk.looked(Ok(survey(false)));
        assert_eq!(desk.step(), &Step::Idle);
        assert_eq!(desk.notice().unwrap().0, words::RADIO_IN_USE);

        // A radio that is switched off can hold a network all the same: the service says so
        // when it is asked, and leaving is then offered.
        let radio = free();
        let mut desk = Desk::default();
        assert!(desk.can_start(&radio) && !desk.can_leave(&radio));
        desk.joined(Err(refused(409, "thread_radio_in_use")));
        assert!(!desk.can_start(&radio) && desk.can_leave(&radio));
        desk.leave(Some(&radio));
        assert!(desk.leaving(Some(&radio)).is_some());
        desk.left(Ok(RadioChange::default()));
        assert!(desk.can_start(&radio) && !desk.can_leave(&radio));
        // One that is down offers nothing.
        let down = thread_radio(&json!({"configured": true, "state": "down"}));
        assert!(!desk.can_start(&down) && !desk.can_leave(&down));
    }

    #[test]
    fn leaving_is_confirmed_for_the_network_that_was_named() {
        let mut desk = Desk::default();
        let home = on_network("01", Some("house"));
        assert_eq!(desk.leaving(Some(&home)), None);
        desk.leave(Some(&home));
        let request = desk.leaving(Some(&home)).unwrap();
        assert_eq!(request.path, "/api/v1/controller/thread/radio/leave");
        let body = |request: &Request| -> Value {
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap()
        };
        assert_eq!(
            body(&request),
            json!({"confirm": true, "extended_pan_id": "01", "name": "house"})
        );
        // What the radio does not say is not made up.
        for (radio, sent) in [
            (
                on_network("01", None),
                json!({"confirm": true, "extended_pan_id": "01"}),
            ),
            (free(), json!({"confirm": true})),
        ] {
            let mut desk = Desk::default();
            desk.leave(Some(&radio));
            assert_eq!(body(&desk.leaving(Some(&radio)).unwrap()), sent);
        }
        // The service found the radio on another network: nothing was changed.
        desk.left(Err(refused(409, "thread_network_changed")));
        assert_eq!(desk.step(), &Step::Idle);
        assert_eq!(desk.notice().unwrap().0, words::LEFT_NOTHING);
        desk.left(Ok(read(&json!({"left": true, "name": "house"}))));
        assert_eq!(desk.notice().unwrap().1, Tone::Good);

        // On another network meanwhile, or no longer known here: something else would be lost.
        for other in [
            on_network("02", Some("house")),
            on_network("01", None),
            free(),
        ] {
            desk.leave(Some(&home));
            assert_eq!(desk.leaving(Some(&other)), None);
            assert_eq!(desk.step(), &Step::Leaving(other.network.clone()));
            assert_eq!(desk.notice().unwrap().0, words::LEAVING_CHANGED);
            assert!(desk.leaving(Some(&other)).is_some());
        }
    }

    #[test]
    fn what_may_have_happened_all_the_same_is_said() {
        let mut desk = Desk::default();
        desk.formed(Err(Failure::unreachable("down")));
        assert!(desk.notice().unwrap().0.ends_with(words::PERHAPS_FORMED));
        desk.left(Err(refused(504, "timeout")));
        assert!(desk.notice().unwrap().0.ends_with(words::PERHAPS_LEFT));
        desk.joined(Err(refused(503, "thread_radio_unavailable")));
        assert!(!desk.notice().unwrap().0.contains(words::PERHAPS_JOINED));
    }

    #[test]
    fn a_plan_has_names_the_service_takes() {
        let plan = Plan::new("", " ", None).unwrap();
        assert_eq!(
            (plan.network_name.as_str(), plan.name.as_str()),
            ("matter-rs", "matter-rs")
        );
        assert_eq!(
            Plan::new("home", "My house", None).unwrap().name,
            "My house"
        );
        assert_eq!(
            Plan::new("seventeen bytes..", "", None),
            Err(words::BAD_NETWORK_NAME)
        );
        assert_eq!(Plan::new("a", &"ü".repeat(17), None), Err(words::BAD_NAME));
        assert_eq!(Plan::new("a", "b\u{7}c", None), Err(words::BAD_NAME));
        for (network_name, name) in [("a", "."), ("a", " .. "), (".", ""), ("..", "")] {
            assert_eq!(
                Plan::new(network_name, name, None),
                Err(words::NAME_OF_A_DIRECTORY)
            );
        }
        // On the air the network may be called so.
        assert_eq!(Plan::new(".", "dot", None).unwrap().network_name, ".");
        assert_eq!(check_new_name(""), Ok(()));
        assert_eq!(check_new_name("..."), Ok(()));
    }

    #[test]
    fn a_network_is_removed_after_a_confirmation_only() {
        let mut networks = Networks::default();
        assert_eq!(networks.confirmed(None), None);
        networks.confirm("house");
        networks.keep();
        assert_eq!(networks.confirmed(None), None);
        networks.confirm("my house");
        assert_eq!(networks.confirming().unwrap().name, "my house");
        let request = networks.confirmed(None).unwrap();
        assert_eq!(
            request.path,
            "/api/v1/controller/thread/networks/my%20house"
        );
        assert_eq!(networks.confirming(), None);
        networks.confirm("..");
        assert_eq!(networks.confirmed(None), None);
        assert_eq!(networks.notice().unwrap().0, words::NAME_WITHOUT_ADDRESS);
    }

    #[test]
    fn the_network_of_the_radio_is_removed_only_by_who_was_told() {
        let on = |known_as| {
            thread(&radio(
                &json!({"network_name": "home", "extended_pan_id": "01",
                                  "known_as": known_as}),
            ))
        };
        let path = "/api/v1/controller/thread/networks/house";
        // The question said that the radio is on it.
        let mut networks = Networks::default();
        networks.confirm("house");
        let request = networks.confirmed(Some(&on("house"))).unwrap();
        assert_eq!(request.path, format!("{path}?confirm=true"));
        // It did not, and the service asks back: the user is asked again and told.
        for (answer, asked_back) in [
            (json!({"in_use": true}), RadioOn::Yes),
            (json!({"in_use": null}), RadioOn::NotKnown),
            (json!({}), RadioOn::NotKnown),
        ] {
            let mut body = answer;
            body["error"] = json!("confirmation_missing");
            let failure = parse::<Value>(&Response {
                status: 400,
                body: body.to_string(),
            })
            .unwrap_err();
            networks.confirm("house");
            let request = networks.confirmed(Some(&on("garden"))).unwrap();
            assert_eq!(request.path, path);
            networks.removed(Err::<Value, _>(failure));
            assert_eq!(networks.notice(), None);
            let removing = networks.confirming().unwrap();
            assert_eq!(removing.name, "house");
            assert_eq!(removing.asked_back, Some(asked_back));
            let request = networks.confirmed(Some(&on("garden"))).unwrap();
            assert_eq!(request.path, format!("{path}?confirm=true"));
            networks.removed(Ok(json!({})));
            assert_eq!(networks.confirming(), None);
            assert_eq!(networks.notice().unwrap().0, words::NETWORK_REMOVED);
        }
    }

    #[test]
    fn a_list_from_before_a_change_is_dropped() {
        let list = |name: &str| -> Result<ThreadNetworks, Failure> {
            Ok(read(
                &json!({"networks": [{"name": name}, {"name": "no key",
                "has_network_key": false}, {"has_network_key": true}, 7]}),
            ))
        };
        let mut networks = Networks::default();
        let old = networks.ask();
        networks.imported(Ok(ThreadNetwork::default()));
        networks.answered(old, list("old"));
        assert_eq!(networks.list(), None);
        let new = networks.ask();
        networks.answered(new, list("new"));
        // A network without its key is listed, and nothing can join it.
        assert_eq!(networks.joinable(), ["new"]);
        networks.removed(Err::<Value, _>(refused(404, "unknown_thread_network")));
        assert_eq!(networks.notice().unwrap().1, Tone::Bad);
        networks.forget();
        assert!(networks.list().is_none() && networks.notice().is_none());
    }

    #[test]
    fn border_routers_that_were_not_looked_for_are_not_none() {
        assert_eq!(survey(true).border_routers, None);
        let found: BorderRouters = read(&json!({"window_s": 3, "border_routers": []}));
        assert_eq!(found.border_routers, Some(Vec::new()));
    }
}
