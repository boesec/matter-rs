//! How a node is shown to the outside: its topic name, whether it is mirrored on MQTT and
//! takes `set` messages there, and which of its parts are bridged on.
//!
//! [`Outside`] is the form of these settings on the page of a node. It keeps apart what the
//! service said last and what the user changed since: a setting the user did not touch always
//! shows what the service says, and is never sent. Before a change is sent the settings are
//! read once more ([`Outside::save`], [`Outside::read_before_saving`]), so that a change that
//! was made elsewhere meanwhile is part of what is sent, and what the user is asked is about
//! the settings as they are. The change names the version of the settings it was made for;
//! when they are changed elsewhere even after that, the service refuses it, and the page says
//! so and shows the settings as they are then.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::{Read, list, member, words};
use crate::api::{Failure, Request};
use crate::text::Tone;

/// The longest topic name of a node, in bytes.
pub const MAX_TOPIC_BYTES: usize = 64;

/// Which parts of a node are bridged on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bridged {
    /// All of them, also those the device gets later.
    All,
    /// The parts on these endpoints; none when it is empty.
    Endpoints(BTreeSet<u64>),
}

impl Read for Bridged {
    fn read(json: &Value) -> Option<Self> {
        match json {
            Value::String(all) if all == "all" => Some(Self::All),
            Value::String(none) if none == "none" => Some(Self::Endpoints(BTreeSet::new())),
            // One that cannot be read spoils the list: it is written back as a whole.
            Value::Array(endpoints) => endpoints
                .iter()
                .map(Value::as_u64)
                .collect::<Option<_>>()
                .map(Self::Endpoints),
            _ => None,
        }
    }
}

impl Bridged {
    /// Whether the part on `endpoint` is bridged on.
    #[must_use]
    pub fn contains(&self, endpoint: u64) -> bool {
        match self {
            Self::All => true,
            Self::Endpoints(endpoints) => endpoints.contains(&endpoint),
        }
    }

    fn to_json(&self) -> Value {
        match self {
            Self::All => json!("all"),
            Self::Endpoints(endpoints) if endpoints.is_empty() => json!("none"),
            Self::Endpoints(endpoints) => json!(endpoints),
        }
    }
}

/// `GET /controller/nodes/{node}/exposure`: how a node is shown to the outside.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exposure {
    /// Its name in MQTT topics.
    pub topic: Option<String>,
    /// Whether it is mirrored on MQTT.
    pub mirrored: Option<bool>,
    /// Whether `set` messages for it are taken.
    pub set: Option<bool>,
    /// Which parts are bridged on.
    pub bridged: Option<Bridged>,
    /// Whether the device is the service's own node, whose parts are never bridged on.
    pub own_node: Option<bool>,
    /// The least `node.max_endpoints` that has room for the parts that found none. Absent when
    /// no part is without room, and from a service that does not say it.
    pub max_endpoints_needed: Option<u64>,
    /// Its parts; absent from an answer that does not list them.
    pub parts: Option<Vec<ExposedPart>>,
    /// The endpoints that are no part.
    pub not_exposed: Vec<NotExposed>,
    /// The entity tag of the settings, for `If-Match` when they are changed.
    pub etag: Option<String>,
}

impl Read for Exposure {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            topic: member(json, "topic"),
            mirrored: member(json, "mirrored"),
            set: member(json, "set"),
            bridged: member(json, "bridged"),
            own_node: member(json, "own_node"),
            max_endpoints_needed: member(json, "max_endpoints_needed"),
            parts: member(json, "parts"),
            not_exposed: list(json, "not_exposed"),
            etag: member(json, "etag"),
        })
    }
}

impl Exposure {
    /// The endpoints of the parts.
    fn part_endpoints(&self) -> BTreeSet<u64> {
        let parts = self.parts.iter().flatten();
        parts.filter_map(|part| part.endpoint).collect()
    }

    /// The endpoints of the parts that found no room on the node of the service.
    #[must_use]
    pub fn without_room(&self) -> Vec<u64> {
        let parts = self.parts.iter().flatten();
        parts
            .filter(|part| part.outcome == Some(Outcome::NoRoom))
            .filter_map(|part| part.endpoint)
            .collect()
    }

    /// The endpoints that are set to be bridged on and are no part of the device now. The
    /// service takes no list that names one of them.
    #[must_use]
    pub fn without_part(&self) -> Vec<u64> {
        match &self.bridged {
            Some(Bridged::Endpoints(endpoints)) => endpoints
                .difference(&self.part_endpoints())
                .copied()
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// A part of a node: an endpoint that is a device kind of the bridge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExposedPart {
    /// Its endpoint.
    pub endpoint: Option<u64>,
    /// Its device kind.
    pub kind: Option<String>,
    /// What the device calls it.
    pub label: Option<String>,
    /// Whether it is to be bridged on.
    pub bridged: Option<bool>,
    /// What became of that; absent for a part that is not to be bridged on.
    pub outcome: Option<Outcome>,
}

impl ExposedPart {
    /// Whether the service says that the part is not there although it is to be bridged on.
    const fn is_left_out(&self) -> bool {
        matches!(self.outcome, Some(Outcome::NoRoom | Outcome::Refused))
    }
}

/// What became of a part that is to be bridged on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// It is bridged on.
    Bridged,
    /// It is not: the node of the service has no endpoint left for it.
    NoRoom,
    /// It is not, for another reason, which the log of the service names.
    Refused,
    /// The service does not know it yet.
    Unknown,
}

impl Read for Outcome {
    fn read(json: &Value) -> Option<Self> {
        match json.as_str()? {
            "bridged" => Some(Self::Bridged),
            "no-room" => Some(Self::NoRoom),
            "refused" => Some(Self::Refused),
            // Also what a later service may say: this page does not know what it means.
            _ => Some(Self::Unknown),
        }
    }
}

impl Read for ExposedPart {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            endpoint: member(json, "endpoint"),
            kind: member(json, "kind"),
            label: member(json, "label"),
            bridged: member(json, "bridged"),
            outcome: member(json, "outcome"),
        })
    }
}

/// An endpoint that is no part.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotExposed {
    /// The endpoint.
    pub endpoint: Option<u64>,
    /// Its device types.
    pub device_types: Vec<u64>,
    /// Why it is no part.
    pub reason: Option<String>,
}

impl Read for NotExposed {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            endpoint: member(json, "endpoint"),
            device_types: list(json, "device_types"),
            reason: member(json, "reason"),
        })
    }
}

/// How a device that is being commissioned is shown to the outside: the choices of the form.
/// The defaults are those of the service and of the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewNode {
    /// Whether it is mirrored on MQTT.
    pub mirrored: bool,
    /// Whether `set` messages for it are taken.
    pub set: bool,
    /// Whether all its parts are bridged on, also later ones; otherwise none is.
    pub bridge_all: bool,
}

impl Default for NewNode {
    fn default() -> Self {
        Self {
            mirrored: true,
            set: true,
            bridge_all: false,
        }
    }
}

impl NewNode {
    /// The choices as the request carries them: all of them, so that the device is shown the
    /// way the form said.
    pub(crate) fn to_json(self) -> Value {
        json!({
            "mirrored": self.mirrored,
            "set": self.set,
            "bridged": if self.bridge_all { "all" } else { "none" },
        })
    }
}

/// The choice above the parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// No part is bridged on.
    Nothing,
    /// All parts, also later ones.
    All,
    /// The parts that are ticked.
    Single,
}

/// A setting that is on or off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    /// Mirrored on MQTT.
    Mirrored,
    /// `set` messages are taken.
    Set,
}

impl Switch {
    const fn of(self, exposure: &Exposure) -> Option<bool> {
        match self {
            Self::Mirrored => exposure.mirrored,
            Self::Set => exposure.set,
        }
    }
}

/// What the user changed since the settings were read or saved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Edits {
    /// The new topic name as typed; empty when it stays.
    topic: String,
    mirrored: Option<bool>,
    set: Option<bool>,
    choice: Option<Choice>,
    parts: BTreeMap<u64, bool>,
}

impl Edits {
    const fn switch(&self, switch: Switch) -> Option<bool> {
        match switch {
            Switch::Mirrored => self.mirrored,
            Switch::Set => self.set,
        }
    }
}

/// What is sent: the settings that differ from what the service has.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Change {
    topic: Option<String>,
    mirrored: Option<bool>,
    set: Option<bool>,
    bridged: Option<Bridged>,
}

impl Change {
    fn to_json(&self) -> Value {
        let mut body = Map::new();
        let mut put = |key: &str, value: Option<Value>| {
            if let Some(value) = value {
                body.insert(String::from(key), value);
            }
        };
        put("topic", self.topic.as_ref().map(|topic| json!(topic)));
        put("mirrored", self.mirrored.map(Value::Bool));
        put("set", self.set.map(Value::Bool));
        put("bridged", self.bridged.as_ref().map(Bridged::to_json));
        Value::Object(body)
    }
}

/// What the user is asked before a change is sent, because something disappears elsewhere.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Question {
    /// The topic name now and the new one.
    pub topic: Option<(Option<String>, String)>,
    /// The parts that are no longer bridged on.
    pub parts: Vec<ExposedPart>,
    /// Whether parts the device gets later were bridged on and are no longer.
    pub later: bool,
}

impl Question {
    fn is_needed(&self) -> bool {
        self.topic.is_some() || !self.parts.is_empty()
    }
}

/// The settings of one node as the page shows and changes them.
///
/// The settings are read every few seconds; like the questions of [`Board`](super::Board),
/// each question has a number, and an answer that is older than what the page has learned
/// since is dropped.
#[derive(Debug, Clone, Default)]
pub struct Outside {
    asked: u64,
    known: u64,
    current: Option<Exposure>,
    failure: Option<Failure>,
    edits: Edits,
    asking: Option<Question>,
    confirmed: Option<Question>,
    notice: Option<(String, Tone)>,
}

impl Outside {
    /// The number of a new question for the settings.
    pub fn ask(&mut self) -> u64 {
        self.asked += 1;
        self.asked
    }

    /// Takes the answer to the question `number`. What the user changed stays.
    pub fn answered(&mut self, number: u64, answer: Result<Exposure, Failure>) {
        if number <= self.known {
            return;
        }
        self.known = number;
        match answer {
            Ok(exposure) => {
                self.current = Some(exposure);
                self.failure = None;
                self.settle();
            }
            Err(failure) => self.failure = Some(failure),
        }
    }

    /// What the service has now, as the user wanted it, is no longer a change of the user's.
    /// The topic name stays in its field, where it may still be typed.
    fn settle(&mut self) {
        let edits = core::mem::take(&mut self.edits);
        let current = self.current.as_ref();
        let differs =
            |switch: Switch, on: &bool| current.and_then(|current| switch.of(current)) != Some(*on);
        let mut kept = Edits {
            topic: edits.topic,
            mirrored: edits.mirrored.filter(|on| differs(Switch::Mirrored, on)),
            set: edits.set.filter(|on| differs(Switch::Set, on)),
            ..Edits::default()
        };
        // Without edits of the parts these are the choice and the parts as the service has them.
        kept.parts = edits.parts;
        kept.parts.retain(|part, on| self.wanted(*part) != *on);
        kept.choice = edits.choice.filter(|choice| self.choice() != Some(*choice));
        self.edits = kept;
    }

    /// The settings the service told last.
    #[must_use]
    pub const fn current(&self) -> Option<&Exposure> {
        self.current.as_ref()
    }

    /// Why the service did not answer the last question; what it told before is still there.
    #[must_use]
    pub const fn failure(&self) -> Option<&Failure> {
        self.failure.as_ref()
    }

    /// What the user is asked before the change is sent.
    #[must_use]
    pub const fn asking(&self) -> Option<&Question> {
        self.asking.as_ref()
    }

    /// What came of the last attempt to save.
    #[must_use]
    pub const fn notice(&self) -> Option<&(String, Tone)> {
        self.notice.as_ref()
    }

    /// The new topic name as it was typed.
    #[must_use]
    pub fn typed_topic(&self) -> &str {
        &self.edits.topic
    }

    /// How `switch` stands on the page; `None` when the service does not say it.
    #[must_use]
    pub fn switch(&self, switch: Switch) -> Option<bool> {
        let current = switch.of(self.current.as_ref()?)?;
        Some(self.edits.switch(switch).unwrap_or(current))
    }

    /// Which choice above the parts stands on the page; `None` when the service does not say
    /// what is bridged on.
    #[must_use]
    pub fn choice(&self) -> Option<Choice> {
        let current = self.current.as_ref()?.bridged.as_ref()?;
        Some(match (self.edits.choice, current) {
            (Some(choice), _) => choice,
            (None, _) if !self.edits.parts.is_empty() => Choice::Single,
            (None, Bridged::All) => Choice::All,
            (None, Bridged::Endpoints(endpoints)) if endpoints.is_empty() => Choice::Nothing,
            (None, Bridged::Endpoints(_)) => Choice::Single,
        })
    }

    /// Whether the part on `endpoint` stands as bridged on on the page.
    #[must_use]
    pub fn is_ticked(&self, endpoint: u64) -> bool {
        match self.choice() {
            None | Some(Choice::Nothing) => false,
            Some(Choice::All) => true,
            Some(Choice::Single) => self.wanted(endpoint),
        }
    }

    /// Whether the part is to be bridged on when the parts are chosen singly: as the user
    /// said, or else as it is.
    fn wanted(&self, endpoint: u64) -> bool {
        self.edits.parts.get(&endpoint).copied().unwrap_or_else(|| {
            let current = self.current.as_ref();
            current
                .and_then(|current| current.bridged.as_ref())
                .is_some_and(|bridged| bridged.contains(endpoint))
        })
    }

    /// A change of the form: what was asked about another change no longer holds.
    fn edited(&mut self) {
        self.asking = None;
        self.notice = None;
    }

    /// The user typed a new topic name; an empty one keeps the name.
    pub fn type_topic(&mut self, text: &str) {
        self.edited();
        text.clone_into(&mut self.edits.topic);
    }

    /// The user turned `switch`. Turned back to what the service has, it is not a change.
    pub fn turn(&mut self, switch: Switch, on: bool) {
        self.edited();
        let current = self.current.as_ref().and_then(|current| switch.of(current));
        let edit = (current != Some(on)).then_some(on);
        match switch {
            Switch::Mirrored => self.edits.mirrored = edit,
            Switch::Set => self.edits.set = edit,
        }
    }

    /// The user made the choice above the parts.
    pub fn choose(&mut self, choice: Choice) {
        self.edited();
        self.edits.parts.clear();
        self.edits.choice = None;
        if self.choice() != Some(choice) {
            self.edits.choice = Some(choice);
        }
    }

    /// The user ticked the part on `endpoint`, or took the tick away.
    pub fn tick(&mut self, endpoint: u64, on: bool) {
        self.edited();
        self.edits.parts.remove(&endpoint);
        if self.wanted(endpoint) != on {
            self.edits.parts.insert(endpoint, on);
        }
    }

    /// The user takes back every change.
    pub fn discard(&mut self) {
        self.edited();
        self.edits = Edits::default();
    }

    /// The user does not want what was asked about; the changes stay in the form.
    pub fn keep(&mut self) {
        self.asking = None;
    }

    /// Whether there is something to save.
    #[must_use]
    pub fn is_changed(&self) -> bool {
        self.change() != Change::default()
    }

    /// The topic name to send, unless it is the one the node has.
    fn new_topic(&self) -> Option<&str> {
        let current = self.current.as_ref()?.topic.as_deref();
        let typed = self.edits.topic.as_str();
        let topic = typed.trim();
        (!topic.is_empty() && current != Some(topic) && current != Some(typed)).then_some(topic)
    }

    /// What the user wants to be different from what the service has.
    fn change(&self) -> Change {
        let Some(current) = &self.current else {
            return Change::default();
        };
        let differs = |switch| {
            self.edits
                .switch(switch)
                .filter(|on| switch.of(current).is_some_and(|current| current != *on))
        };
        Change {
            topic: self.new_topic().map(String::from),
            mirrored: differs(Switch::Mirrored),
            set: differs(Switch::Set),
            bridged: self.new_bridged(current),
        }
    }

    fn new_bridged(&self, current: &Exposure) -> Option<Bridged> {
        let bridged = current.bridged.as_ref()?;
        let none = Bridged::Endpoints(BTreeSet::new());
        let new = match self.edits.choice {
            Some(Choice::All) => Bridged::All,
            Some(Choice::Nothing) => none,
            Some(Choice::Single) | None => {
                let parts = current.part_endpoints();
                let same = parts
                    .iter()
                    .all(|part| self.wanted(*part) == bridged.contains(*part));
                if same && (self.edits.choice.is_none() || *bridged != Bridged::All) {
                    return None;
                }
                Bridged::Endpoints(
                    parts
                        .into_iter()
                        .filter(|part| self.wanted(*part))
                        .collect(),
                )
            }
        };
        (new != *bridged).then_some(new)
    }

    /// What disappears elsewhere with `change`.
    fn question(&self, change: &Change) -> Question {
        let Some(current) = &self.current else {
            return Question::default();
        };
        let was = |endpoint| {
            let bridged = current.bridged.as_ref();
            bridged.is_some_and(|bridged| bridged.contains(endpoint))
        };
        let parts = change.bridged.iter().flat_map(|new| {
            let parts = current.parts.iter().flatten();
            parts.filter(|part| {
                // One the service does not bridge on is nothing an ecosystem could miss.
                part.bridged != Some(false)
                    && !part.is_left_out()
                    && part
                        .endpoint
                        .is_some_and(|endpoint| was(endpoint) && !new.contains(endpoint))
            })
        });
        Question {
            topic: change
                .topic
                .clone()
                .map(|topic| (current.topic.clone(), topic)),
            // What became of a part is not what is asked about: the answer may arrive while
            // the user is reading.
            parts: parts
                .map(|part| ExposedPart {
                    outcome: None,
                    ..part.clone()
                })
                .collect(),
            later: change.bridged.is_some() && current.bridged == Some(Bridged::All),
        }
    }

    /// The user wants to save, or answers yes to what was asked. The number of the question
    /// for the settings that has to be asked first, whose answer
    /// [`read_before_saving`](Self::read_before_saving) takes; `None` when what was typed
    /// cannot be a topic name, which is then said.
    pub fn save(&mut self) -> Option<u64> {
        self.confirmed = self.asking.take();
        self.notice = None;
        if let Some(problem) = self.new_topic().and_then(words::topic_problem) {
            self.notice = Some((String::from(problem), Tone::Bad));
            return None;
        }
        Some(self.ask())
    }

    /// Takes the settings as they are right before the change. The request that changes what
    /// the user changed and nothing else; `None` when there is nothing to change any more,
    /// when the user has to be asked first ([`asking`](Self::asking)), or when the service did
    /// not answer. What was confirmed counts only as long as it is still what would happen.
    pub fn read_before_saving(
        &mut self,
        node: u64,
        number: u64,
        answer: Result<Exposure, Failure>,
    ) -> Option<Request> {
        let confirmed = self.confirmed.take();
        if let Err(failure) = &answer {
            let text = format!("{} {}", words::failure(failure), words::NOTHING_CHANGED);
            self.notice = Some((text, Tone::Bad));
            return None;
        }
        self.answered(number, answer);
        let change = self.change();
        if change == Change::default() {
            self.edits = Edits::default();
            self.notice = Some((String::from(words::EXPOSURE_AS_WANTED), Tone::Neutral));
            return None;
        }
        let question = self.question(&change);
        if question.is_needed() && confirmed.as_ref() != Some(&question) {
            if confirmed.is_some() {
                let changed = String::from(words::QUESTION_CHANGED);
                self.notice = Some((changed, Tone::Warning));
            }
            self.asking = Some(question);
            return None;
        }
        let current = self.current.as_ref();
        let etag = current.and_then(|current| current.etag.as_deref());
        Some(Request::change_exposure(node, &change.to_json(), etag))
    }

    /// Takes the answer to the change: the settings afterwards. What the user changed stays in
    /// the form when it was refused, also when the settings were changed elsewhere; the page
    /// then reads them again. Answers to questions from before are dropped.
    pub fn saved(&mut self, answer: Result<Exposure, Failure>) {
        self.known = self.asked;
        self.notice = Some(match answer {
            Ok(exposure) => {
                self.current = Some(exposure);
                self.failure = None;
                self.edits = Edits::default();
                (String::from(words::EXPOSURE_SAVED), Tone::Good)
            }
            Err(failure) if failure.code == "exposure_changed" => {
                (words::failure(&failure), Tone::Warning)
            }
            Err(failure) => {
                let mut text = words::failure(&failure);
                // Without an answer that can be read the change may have been made.
                if failure.status < 300 || failure.code == "timeout" {
                    text.push(' ');
                    text.push_str(words::EXPOSURE_PERHAPS_SAVED);
                }
                (text, Tone::Bad)
            }
        });
    }
}

#[cfg(test)]
mod tests;
