//! Bluetooth and the Wi-Fi network a device is given over it: what the service has, what the
//! page offers for it, and a radio that another machine lends.
//!
//! - [`Bluetooth`] is what the state of the controller says. A service that says nothing of it
//!   is not one that has it switched off.
//! - [`Over`] and [`JoinNetwork`] are the choices of a search and a commissioning, offered by
//!   what the service can use ([`Bluetooth::places`]).
//! - [`Lending`] holds the address a lending machine connects to for as long as it may be
//!   shown. It ends in a secret: it is dropped when its time is up, when the way in is closed
//!   and when the page drops it, and nothing brings it back.

use core::fmt;
use core::time::Duration;

use serde_json::Value;

use super::{Read, member, words};
use crate::api::Failure;
use crate::text::Tone;

/// Where devices are looked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Over {
    /// On the local network and over Bluetooth.
    Both,
    /// On the local network only.
    Network,
    /// Over Bluetooth only.
    Bluetooth,
}

impl Over {
    /// Every place, the usual one first.
    pub const ALL: [Self; 3] = [Self::Both, Self::Network, Self::Bluetooth];

    /// The name the API has for it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::Network => "network",
            Self::Bluetooth => "bluetooth",
        }
    }

    /// The place with this name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|over| over.name() == name)
    }
}

/// `bluetooth` in the state of the controller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bluetooth {
    /// Whether the configuration switches it on.
    pub enabled: Option<bool>,
    /// Whether it can be used right now.
    pub available: Option<bool>,
    /// The stable name of the reason why not.
    pub reason: Option<String>,
    /// What to do about it, for people.
    pub message: Option<String>,
    /// Whether the configuration names a Wi-Fi network for new devices.
    pub default_wifi: Option<bool>,
    /// The radios other machines lend; absent where none are accepted.
    pub lent: Option<Lent>,
}

impl Read for Bluetooth {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            enabled: member(json, "enabled"),
            available: member(json, "available"),
            reason: member(json, "reason"),
            message: member(json, "message"),
            default_wifi: member(json, "default_wifi"),
            lent: member(json, "lent"),
        })
    }
}

impl Bluetooth {
    /// The places a user can choose from: every one while Bluetooth can be used, and none
    /// otherwise, because the network is then all there is.
    #[must_use]
    pub fn places(&self) -> &'static [Over] {
        if self.available == Some(true) {
            &Over::ALL
        } else {
            &[]
        }
    }
}

/// `bluetooth.lent`: the radios other machines lend.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lent {
    /// Whether further machines are let in.
    pub open: Option<bool>,
    /// For how many seconds they still are.
    pub open_s: Option<u64>,
    /// How many are connected.
    pub radios: Option<u64>,
    /// How many may be.
    pub max_radios: Option<u64>,
}

impl Read for Lent {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            open: member(json, "open"),
            open_s: member(json, "open_s"),
            radios: member(json, "radios"),
            max_radios: member(json, "max_radios"),
        })
    }
}

impl Lent {
    /// Whether there is something to close: the way in, or a connection.
    #[must_use]
    pub fn can_close(&self) -> bool {
        self.open == Some(true) || self.radios.is_some_and(|radios| radios > 0)
    }
}

/// The network a device that is reached over Bluetooth is to join. `Debug` shows neither the
/// name nor the password of a Wi-Fi network.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum JoinNetwork {
    /// What the service has for it: the request names nothing.
    #[default]
    Unnamed,
    /// A Wi-Fi network.
    Wifi {
        /// Its name.
        ssid: String,
        /// Its password; empty for an open network.
        password: String,
    },
    /// A Thread network the controller knows, by its name there.
    Thread(String),
}

impl fmt::Debug for JoinNetwork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unnamed => f.write_str("Unnamed"),
            Self::Wifi { .. } => f.write_str("Wifi(<redacted>)"),
            Self::Thread(name) => f.debug_tuple("Thread").field(name).finish(),
        }
    }
}

/// How long the way in for lent radios may be open, in minutes.
pub const LENDING_MINUTES: [u64; 4] = [5, 15, 30, 60];

/// How long it is open unless the user chooses otherwise.
pub const DEFAULT_LENDING_MINUTES: u64 = 15;

/// `POST /controller/bluetooth/proxy`: where a lending machine connects. `Debug` does not show
/// the address, which ends in a secret.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct OpenedRadio {
    url: Option<String>,
    path: Option<String>,
    valid_s: Option<u64>,
}

impl fmt::Debug for OpenedRadio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OpenedRadio(<redacted>)")
    }
}

impl Read for OpenedRadio {
    fn read(json: &Value) -> Option<Self> {
        json.is_object().then(|| Self {
            url: member(json, "url"),
            path: member(json, "path"),
            valid_s: member(json, "valid_s"),
        })
    }
}

/// How the browser reaches the service, as far as the address of the page says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageAddress {
    /// `http:` or `https:`.
    pub protocol: String,
    /// The host with its port.
    pub host: String,
    /// The path of the page.
    pub path: String,
}

impl PageAddress {
    /// The start of the address of the service for a WebSocket client on another machine.
    /// `None` for a page that was opened by a name that means the machine itself: it leads
    /// nowhere from another one.
    fn socket_base(&self) -> Option<String> {
        let name = match self.host.rsplit_once(':') {
            Some((name, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => name,
            _ => self.host.as_str(),
        };
        let own = name.is_empty()
            || name == "localhost"
            || name.ends_with(".localhost")
            || name.starts_with("127.")
            || name == "[::1]";
        if own {
            return None;
        }
        let scheme = if self.protocol == "https:" {
            "wss"
        } else {
            "ws"
        };
        // The requests of the page are relative to its address, and so is this one: a proxy
        // may serve the service below a path.
        let directory = self.path.rsplit_once('/').map_or("", |(start, _)| start);
        Some(format!("{scheme}://{}{directory}", self.host))
    }
}

/// The command for the lending machine, and what the page says beside it. `Debug` does not
/// show the command.
#[derive(Clone, PartialEq, Eq)]
pub struct LendingCommand {
    /// The command with the address and its secret.
    pub command: String,
    /// What has to be changed or checked before it works, if anything.
    pub note: Option<&'static str>,
}

impl fmt::Debug for LendingCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LendingCommand(<redacted>)")
    }
}

fn command(opened: &OpenedRadio, page: &PageAddress) -> Option<LendingCommand> {
    let (address, note) = match (&opened.url, &opened.path) {
        (Some(url), _) => (url.clone(), None),
        (None, Some(path)) => match page.socket_base() {
            Some(base) => (format!("{base}{path}"), Some(words::ADDRESS_OF_THE_PAGE)),
            None => (
                format!("ws://<address of this service>{path}"),
                Some(words::ADDRESS_TO_FILL_IN),
            ),
        },
        (None, None) => return None,
    };
    Some(LendingCommand {
        command: crate::text::visible(&format!("matter-ble-proxy --server {address}")),
        note,
    })
}

/// The way in for lent radios as the page knows it: the command, once, while it is of use.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lending {
    shown: Option<Shown>,
    notice: Option<(String, Tone)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Shown {
    command: LendingCommand,
    left: Duration,
    /// The clock when `left` was right.
    seen: Duration,
    /// The last question for the state that was asked before the command was known: what its
    /// answer says of the way in may be older than the opening.
    asked: u64,
}

impl Lending {
    /// Something is asked of the service: what it said before is no longer said.
    pub fn asking(&mut self) {
        self.notice = None;
    }

    /// Takes the answer to the request to open the way in for `minutes`, sent at `sent`; the
    /// clock says `now`, `page` is the address of the page, and `asked` the number of the last
    /// question for the state ([`Board::asked`](super::Board::asked)). Whatever was shown
    /// before is worth nothing any more.
    pub fn opened(
        &mut self,
        minutes: u64,
        (sent, now): (Duration, Duration),
        page: &PageAddress,
        asked: u64,
        answer: Result<OpenedRadio, Failure>,
    ) {
        match answer {
            Ok(opened) => {
                let seconds = opened.valid_s.unwrap_or(minutes.saturating_mul(60));
                self.shown = command(&opened, page).map(|command| Shown {
                    command,
                    left: Duration::from_secs(seconds),
                    seen: sent,
                    asked,
                });
                self.notice = self
                    .shown
                    .is_none()
                    .then(|| (String::from(words::LENDING_WITHOUT_ADDRESS), Tone::Bad));
                self.tick(now);
            }
            Err(failure) => {
                let mut text = words::failure(&failure);
                if failure.is_unanswered() {
                    // It may have been opened, which ends an earlier address.
                    self.shown = None;
                    text.push(' ');
                    text.push_str(words::LENDING_PERHAPS_OPEN);
                }
                self.notice = Some((text, Tone::Bad));
            }
        }
    }

    /// Takes the answer to the request to close the way in.
    pub fn closed<T>(&mut self, answer: Result<T, Failure>) {
        self.notice = Some(match answer {
            Ok(_) => {
                self.shown = None;
                (String::from(words::LENDING_CLOSED), Tone::Good)
            }
            Err(failure) => (words::failure(&failure), Tone::Bad),
        });
    }

    /// Takes what the state of the controller, the answer to the question `number`, says of
    /// the lent radios: when the way in was closed elsewhere the command is dropped.
    pub fn seen(&mut self, number: u64, lent: Option<&Lent>) {
        let closed = lent.is_some_and(|lent| lent.open == Some(false));
        if closed
            && self
                .shown
                .as_ref()
                .is_some_and(|shown| number > shown.asked)
        {
            self.shown = None;
            self.notice = Some((String::from(words::LENDING_ENDED), Tone::Neutral));
        }
    }

    /// The clock says `now`: the time left runs, and at its end the command is dropped. A
    /// clock that was set back does not lengthen the time.
    pub fn tick(&mut self, now: Duration) {
        let Some(shown) = &mut self.shown else {
            return;
        };
        shown.left = shown.left.saturating_sub(now.saturating_sub(shown.seen));
        shown.seen = now;
        if shown.left.is_zero() {
            self.shown = None;
            self.notice = Some((String::from(words::LENDING_ENDED), Tone::Neutral));
        }
    }

    /// Drops everything, the command first of all.
    pub fn forget(&mut self) {
        *self = Self::default();
    }

    /// The command, while it is of use.
    #[must_use]
    pub fn command(&self) -> Option<&LendingCommand> {
        self.shown.as_ref().map(|shown| &shown.command)
    }

    /// The whole seconds that are left, a begun one included; `None` without a command.
    #[must_use]
    pub fn seconds_left(&self) -> Option<u64> {
        let left = self.shown.as_ref()?.left;
        Some(left.as_secs() + u64::from(left.subsec_nanos() > 0))
    }

    /// What came of the last request, or that the way in is closed.
    #[must_use]
    pub const fn notice(&self) -> Option<&(String, Tone)> {
        self.notice.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use serde_json::json;

    use super::{Bluetooth, Lending, Lent, OpenedRadio, Over, PageAddress};
    use crate::api::{Failure, Response, parse};
    use crate::controller::{Board, Controller, words};

    const SECRET: &str = "S3CRET-of-the-opening";
    const START: Duration = Duration::from_secs(1_798_243_200);

    fn answer<T: serde::de::DeserializeOwned>(
        status: u16,
        body: &serde_json::Value,
    ) -> Result<T, Failure> {
        parse(&Response {
            status,
            body: body.to_string(),
        })
    }

    fn opened(url: Option<&str>) -> Result<OpenedRadio, Failure> {
        let path = format!("/api/v1/controller/bluetooth/proxy/{SECRET}");
        answer(
            200,
            &json!({"url": url.map(|url| format!("{url}{path}")), "path": path,
                    "minutes": 15, "valid_s": 900}),
        )
    }

    fn page(protocol: &str, host: &str, path: &str) -> PageAddress {
        PageAddress {
            protocol: protocol.to_owned(),
            host: host.to_owned(),
            path: path.to_owned(),
        }
    }

    fn lending() -> Lending {
        let mut lending = Lending::default();
        lending.opened(15, (START, START), &PageAddress::default(), 4, opened(None));
        assert!(lending.command().is_some());
        lending
    }

    fn bluetooth(state: serde_json::Value) -> Option<Bluetooth> {
        answer::<Controller>(200, &json!({ "bluetooth": state }))
            .unwrap()
            .bluetooth
    }

    #[test]
    fn places_are_offered_only_while_bluetooth_can_be_used() {
        assert_eq!(
            bluetooth(json!({"available": true})).unwrap().places(),
            Over::ALL
        );
        for state in [
            json!({"available": false, "reason": "not-built"}),
            json!({"available": false, "reason": "no-adapter"}),
            json!({}),
        ] {
            assert!(bluetooth(state).unwrap().places().is_empty());
        }
        // A service that says nothing is not one that has it switched off.
        assert_eq!(
            answer::<Controller>(200, &json!({})).unwrap().bluetooth,
            None
        );
        assert_eq!(bluetooth(json!("on")), None);
        for over in Over::ALL {
            assert_eq!(Over::from_name(over.name()), Some(over));
        }
        assert_eq!(Over::from_name("carrier-pigeon"), None);
    }

    #[test]
    fn the_command_has_the_address_the_other_computer_can_reach() {
        let command = |url: Option<&str>, page: &PageAddress| {
            let mut lending = Lending::default();
            lending.opened(15, (START, START), page, 0, opened(url));
            lending.command().cloned().unwrap()
        };
        let end = format!("/api/v1/controller/bluetooth/proxy/{SECRET}");
        // What the configuration says comes first.
        let said = command(
            Some("wss://matter.example"),
            &page("http:", "10.0.0.5:8080", "/"),
        );
        assert_eq!(
            said.command,
            format!("matter-ble-proxy --server wss://matter.example{end}")
        );
        assert_eq!(said.note, None);
        // Then the address the browser reached the service with, below the path of a proxy.
        for (page, base) in [
            (page("http:", "10.0.0.5:8080", "/"), "ws://10.0.0.5:8080"),
            (
                page("https:", "matter.example", "/bridge/"),
                "wss://matter.example/bridge",
            ),
            (
                page("http:", "[fd00::5]:8080", "/index.html"),
                "ws://[fd00::5]:8080",
            ),
        ] {
            let said = command(None, &page);
            assert_eq!(
                said.command,
                format!("matter-ble-proxy --server {base}{end}")
            );
            assert_eq!(said.note, Some(words::ADDRESS_OF_THE_PAGE));
        }
        // A name of the machine itself leads nowhere from another one.
        for host in [
            "localhost:8080",
            "127.0.0.1:8080",
            "[::1]:8080",
            "localhost",
            "",
        ] {
            let said = command(None, &page("http:", host, "/"));
            assert!(
                said.command.contains("ws://<address of this service>/api"),
                "{host}"
            );
            assert_eq!(said.note, Some(words::ADDRESS_TO_FILL_IN));
        }
    }

    #[test]
    fn the_command_is_gone_when_its_time_is_up() {
        let mut lending = lending();
        assert_eq!(lending.seconds_left(), Some(900));
        lending.tick(START + Duration::from_secs(899));
        assert_eq!(lending.seconds_left(), Some(1));
        // A clock that is set back does not lengthen the time.
        lending.tick(START);
        assert_eq!(lending.seconds_left(), Some(1));
        lending.tick(START + Duration::from_secs(1));
        assert_eq!(lending.command(), None);
        assert_eq!(lending.notice().unwrap().0, words::LENDING_ENDED);
    }

    #[test]
    fn the_command_is_gone_when_the_way_in_is_closed_or_the_page_forgets_it() {
        let mut closed = lending();
        closed.closed(answer::<serde_json::Value>(200, &json!({"closed": true})));
        assert_eq!((closed.command(), closed.seconds_left()), (None, None));
        // A closing that failed changes nothing.
        let mut kept = lending();
        kept.closed(answer::<serde_json::Value>(
            503,
            &json!({"error": "stopping"}),
        ));
        assert!(kept.command().is_some());
        kept.forget();
        assert_eq!(kept, Lending::default());
    }

    #[test]
    fn a_way_in_that_was_closed_elsewhere_ends_the_command() {
        let closed = Lent {
            open: Some(false),
            ..Lent::default()
        };
        let mut board = Board::default();
        for _ in 0..4 {
            board.ask();
        }
        // An answer that may be older than the opening says nothing about it.
        let mut lending = lending();
        lending.seen(board.asked(), Some(&closed));
        assert!(lending.command().is_some());
        let number = board.ask();
        lending.seen(number, None);
        lending.seen(number, Some(&Lent::default()));
        assert!(lending.command().is_some());
        lending.seen(number, Some(&closed));
        assert_eq!(lending.command(), None);
        assert_eq!(lending.notice().unwrap().0, words::LENDING_ENDED);
    }

    #[test]
    fn a_refusal_keeps_the_command_and_no_answer_drops_it() {
        let open = |lending: &mut Lending, answer| {
            lending.opened(15, (START, START), &PageAddress::default(), 9, answer);
        };
        let mut lending = lending();
        open(
            &mut lending,
            answer(409, &json!({"error": "radio_not_enabled"})),
        );
        assert!(lending.command().is_some());
        assert_eq!(lending.notice().unwrap().0, words::NOT_LENT);
        // It may have been opened again, and the address that is shown is then worth nothing.
        open(&mut lending, Err(Failure::unreachable("down")));
        assert_eq!(lending.command(), None);
        assert!(
            lending
                .notice()
                .unwrap()
                .0
                .ends_with(words::LENDING_PERHAPS_OPEN)
        );
        open(&mut lending, answer(200, &json!({"minutes": 15})));
        assert_eq!(lending.notice().unwrap().0, words::LENDING_WITHOUT_ADDRESS);
    }

    #[test]
    fn debug_output_never_shows_the_address() {
        let answer = opened(None).unwrap();
        let lending = lending();
        let shown = format!("{answer:?} {lending:?} {:?}", lending.command());
        assert!(!shown.contains(SECRET), "{shown}");
    }

    #[test]
    fn closing_is_offered_while_there_is_something_to_close() {
        let lent = |open, radios| Lent {
            open,
            radios,
            ..Lent::default()
        };
        assert!(lent(Some(true), Some(0)).can_close());
        assert!(lent(Some(false), Some(1)).can_close());
        assert!(!lent(Some(false), Some(0)).can_close());
        assert!(!lent(None, None).can_close());
    }
}
