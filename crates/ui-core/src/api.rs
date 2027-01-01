//! The client side of the management API.
//!
//! A request is plain data ([`Request`]) that the browser application carries to the server
//! with `fetch`, and an answer is plain data too ([`Response`]); the functions of this module
//! build the one and read the other. Nothing here does I/O, so the same code talks to the real
//! router in the native tests.
//!
//! Answers are read tolerantly: a member this version does not know is ignored, and one that
//! is missing reads as absent rather than failing the whole answer.

use core::fmt;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::controller::{JoinNetwork, NewNode, Over, Plan, RadioNetwork};

/// What every page says when the service asks for the management token and none was sent.
pub const TOKEN_MISSING: &str = "This service answers with its management token only. Enter \
    the token (`management.token` in the configuration of the service) at the top right; it \
    is kept for this tab until it is closed.";

/// What every page says when the service refused the token that was sent.
pub const TOKEN_WRONG: &str = "The service refused this management token. Enter the one of \
    this service (`management.token` in its configuration) at the top right.";

/// The path prefix of every route of the management API.
pub const API_PREFIX: &str = "/api/v1";

/// The management token. Its `Debug` output does not show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    /// A token from what the user typed: surrounding white space is dropped. An empty input
    /// is no token, and neither is one with characters outside printable ASCII: the service
    /// accepts no such token, and a header cannot carry it.
    #[must_use]
    pub fn new(text: &str) -> Option<Self> {
        let text = text.trim();
        let sendable = text.chars().all(|c| c == ' ' || c.is_ascii_graphic());
        (!text.is_empty() && sendable).then(|| Self(text.to_owned()))
    }

    /// The token itself, for the `Authorization` header and the session storage.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

/// The pairing code of a device, as the user typed it. Its `Debug` output does not show it.
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceCode(String);

impl DeviceCode {
    /// A code from what the user typed: surrounding white space is dropped, and an empty input
    /// is no code. Whether it is a pairing code is for the service to say.
    #[must_use]
    pub fn new(text: &str) -> Option<Self> {
        let text = text.trim();
        (!text.is_empty()).then(|| Self(text.to_owned()))
    }
}

impl fmt::Debug for DeviceCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DeviceCode(<redacted>)")
    }
}

/// The dataset of a Thread network, as the user pasted it. It holds the key of the network, and
/// its `Debug` output does not show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Dataset(String);

impl Dataset {
    /// A dataset from what the user typed: surrounding white space is dropped, and an empty
    /// input is no dataset. Whether it is one is for the service to say.
    #[must_use]
    pub fn new(text: &str) -> Option<Self> {
        let text = text.trim();
        (!text.is_empty()).then(|| Self(text.to_owned()))
    }
}

impl fmt::Debug for Dataset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Dataset(<redacted>)")
    }
}

/// The HTTP method of a [`Request`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// `GET`.
    Get,
    /// `POST`.
    Post,
    /// `PUT`.
    Put,
    /// `PATCH`.
    Patch,
    /// `DELETE`.
    Delete,
}

impl Method {
    /// The method as HTTP spells it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// A request to the management API. Its `Debug` output does not show the token, nor the body,
/// which may hold a pairing code.
#[derive(Clone, PartialEq, Eq)]
pub struct Request {
    /// The method.
    pub method: Method,
    /// The path on the server, with the API prefix.
    pub path: String,
    /// The entity tag for the `If-Match` header, for a request that replaces a file or changes
    /// the settings of a node.
    pub if_match: Option<String>,
    /// The body: the TOML text of a file, or the JSON of a request to the controller. `None`
    /// for a request without one.
    pub body: Option<String>,
    /// The media type of the body.
    pub content_type: &'static str,
    /// The token for the `Authorization` header.
    pub token: Option<Token>,
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("if_match", &self.if_match)
            .field("body", &self.body.as_ref().map(String::len))
            .field("token", &self.token.is_some())
            .finish()
    }
}

impl Request {
    fn new(method: Method, path: &str) -> Self {
        Self {
            method,
            path: format!("{API_PREFIX}{path}"),
            if_match: None,
            body: None,
            content_type: "application/toml",
            token: None,
        }
    }

    /// The same request with a JSON body.
    fn with_json(mut self, body: &serde_json::Value) -> Self {
        self.body = Some(body.to_string());
        self.content_type = "application/json";
        self
    }

    /// The same request presenting `token`, if there is one.
    #[must_use]
    pub fn with_token(mut self, token: Option<&Token>) -> Self {
        self.token = token.cloned();
        self
    }

    /// Reads the answer to this request, as [`parse`] does. A refusal for want of the right
    /// token is worded for people, by whether this request carried one: [`TOKEN_MISSING`] or
    /// [`TOKEN_WRONG`] in place of the API's message, which is meant for programs.
    ///
    /// # Errors
    ///
    /// The failure of [`parse`].
    pub fn answer<T: DeserializeOwned>(&self, response: &Response) -> Result<T, Failure> {
        parse(response).map_err(|mut failure| {
            if failure.is_unauthorized() {
                let words = if self.token.is_some() {
                    TOKEN_WRONG
                } else {
                    TOKEN_MISSING
                };
                words.clone_into(&mut failure.message);
            }
            failure
        })
    }

    /// The headers of the request, in the order they are sent.
    #[must_use]
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        let mut headers = Vec::new();
        if let Some(token) = &self.token {
            headers.push(("Authorization", format!("Bearer {}", token.expose())));
        }
        if let Some(etag) = &self.if_match {
            headers.push(("If-Match", etag.clone()));
        }
        if self.body.is_some() {
            headers.push(("Content-Type", self.content_type.to_owned()));
        }
        headers
    }

    /// `GET /status`.
    #[must_use]
    pub fn status() -> Self {
        Self::new(Method::Get, "/status")
    }

    /// `GET /devices`.
    #[must_use]
    pub fn devices() -> Self {
        Self::new(Method::Get, "/devices")
    }

    /// `GET /pairing`.
    #[must_use]
    pub fn pairing() -> Self {
        Self::new(Method::Get, "/pairing")
    }

    /// `GET /pairing/code`.
    #[must_use]
    pub fn pairing_code() -> Self {
        Self::new(Method::Get, "/pairing/code")
    }

    /// `POST /pairing/window`: opens the commissioning window of the node itself for
    /// `minutes`. The answer has no code: the window takes the node's own.
    #[must_use]
    pub fn open_own_window(minutes: u64) -> Self {
        Self::new(Method::Post, "/pairing/window").with_json(&json!({ "minutes": minutes }))
    }

    /// `DELETE /pairing/window`: closes the commissioning window of the node itself.
    #[must_use]
    pub fn close_own_window() -> Self {
        Self::new(Method::Delete, "/pairing/window")
    }

    /// `GET /pairing/fabrics`: the ecosystems the bridge is paired with.
    #[must_use]
    pub fn fabrics() -> Self {
        Self::new(Method::Get, "/pairing/fabrics")
    }

    /// `DELETE /pairing/fabrics/{fabric_index}`: takes the bridge out of an ecosystem.
    /// `fabric_id` are hexadecimal digits; [`Ecosystem::removal`] sees to that.
    ///
    /// [`Ecosystem::removal`]: crate::controller::Ecosystem::removal
    pub(crate) fn remove_fabric(fabric_index: u64, vendor_id: u64, fabric_id: &str) -> Self {
        Self::new(
            Method::Delete,
            &format!("/pairing/fabrics/{fabric_index}?vendor_id={vendor_id}&fabric_id={fabric_id}"),
        )
    }

    /// `POST /config/reload`.
    #[must_use]
    pub fn reload() -> Self {
        Self::new(Method::Post, "/config/reload")
    }

    /// `GET /config/schema`.
    #[must_use]
    pub fn schema() -> Self {
        Self::new(Method::Get, "/config/schema")
    }

    /// `GET /controller`.
    #[must_use]
    pub fn controller() -> Self {
        Self::new(Method::Get, "/controller")
    }

    /// `GET /controller/nodes`.
    #[must_use]
    pub fn controller_nodes() -> Self {
        Self::new(Method::Get, "/controller/nodes")
    }

    /// `GET /controller/nodes/{node}`.
    #[must_use]
    pub fn controller_node(node: u64) -> Self {
        Self::new(Method::Get, &format!("/controller/nodes/{node}"))
    }

    /// `PUT /controller/nodes/{node}/label`: names the node as typed, without surrounding
    /// white space; an empty text clears the label.
    #[must_use]
    pub fn label_node(node: u64, label: &str) -> Self {
        Self::new(Method::Put, &format!("/controller/nodes/{node}/label"))
            .with_json(&json!({ "label": typed_label(label) }))
    }

    /// `GET /controller/nodes/{node}/exposure`: how the node is shown to the outside.
    #[must_use]
    pub fn exposure(node: u64) -> Self {
        Self::new(Method::Get, &format!("/controller/nodes/{node}/exposure"))
    }

    /// `PATCH /controller/nodes/{node}/exposure`: changes the settings `change` names, if
    /// they still are the version `etag` names;
    /// [`Outside::read_before_saving`] makes it.
    ///
    /// [`Outside::read_before_saving`]: crate::controller::Outside::read_before_saving
    pub(crate) fn change_exposure(
        node: u64,
        change: &serde_json::Value,
        etag: Option<&str>,
    ) -> Self {
        let mut request = Self::new(Method::Patch, &format!("/controller/nodes/{node}/exposure"))
            .with_json(change);
        request.if_match = etag.map(str::to_owned);
        request
    }

    /// `DELETE /controller/nodes/{node}`: removes the node and waits for the device for as
    /// long as the service does unasked.
    #[must_use]
    pub fn remove_node(node: u64) -> Self {
        Self::new(Method::Delete, &format!("/controller/nodes/{node}"))
    }

    /// `GET /controller/updates`: the firmware of every node.
    #[must_use]
    pub fn updates() -> Self {
        Self::new(Method::Get, "/controller/updates")
    }

    /// `POST /controller/updates/check`: looks for updates now, for `node` or for every node.
    /// The answer is that node, or all of them.
    #[must_use]
    pub fn check_updates(node: Option<u64>) -> Self {
        let body = node.map_or_else(|| json!({}), |node| json!({ "node": node }));
        Self::new(Method::Post, "/controller/updates/check").with_json(&body)
    }

    /// `GET /controller/nodes/{node}/update`: the firmware of a node.
    #[must_use]
    pub fn update(node: u64) -> Self {
        Self::new(Method::Get, &format!("/controller/nodes/{node}/update"))
    }

    /// `POST /controller/nodes/{node}/update`: installs `version`, which the user has
    /// confirmed; [`Firmware::confirmed`] makes it.
    ///
    /// [`Firmware::confirmed`]: crate::controller::Firmware::confirmed
    pub(crate) fn install_update(node: u64, version: u64) -> Self {
        Self::new(Method::Post, &format!("/controller/nodes/{node}/update"))
            .with_json(&json!({ "version": version }))
    }

    /// `DELETE /controller/nodes/{node}/update`: cancels the update in progress.
    #[must_use]
    pub fn cancel_update(node: u64) -> Self {
        Self::new(Method::Delete, &format!("/controller/nodes/{node}/update"))
    }

    /// `GET /self-update`: what the service does about updates of itself.
    #[must_use]
    pub fn own_updates() -> Self {
        Self::new(Method::Get, "/self-update")
    }

    /// `POST /self-update/check`: asks the providers of the ecosystems now.
    #[must_use]
    pub fn check_own_updates() -> Self {
        Self::new(Method::Post, "/self-update/check")
    }

    /// `POST /self-update/allow`: installs what is offered within `minutes`, which the user
    /// has confirmed; [`OwnUpdates::confirmed`] makes it.
    ///
    /// [`OwnUpdates::confirmed`]: crate::controller::OwnUpdates::confirmed
    pub(crate) fn allow_own_update(minutes: u64) -> Self {
        Self::new(Method::Post, "/self-update/allow").with_json(&json!({ "minutes": minutes }))
    }

    /// `POST /self-update/install`: installs the offer of `version`, which the user has
    /// confirmed; [`OwnUpdates::confirmed`] makes it.
    ///
    /// [`OwnUpdates::confirmed`]: crate::controller::OwnUpdates::confirmed
    pub(crate) fn install_own_update(version: u64) -> Self {
        Self::new(Method::Post, "/self-update/install").with_json(&json!({ "version": version }))
    }

    /// `POST /self-update/cancel`: ends what is under way.
    #[must_use]
    pub fn cancel_own_update() -> Self {
        Self::new(Method::Post, "/self-update/cancel")
    }

    /// `POST /controller/nodes/{node}/window`: opens a commissioning window on the device for
    /// `minutes`. The answer carries its code, this once.
    #[must_use]
    pub fn open_window(node: u64, minutes: u64) -> Self {
        Self::new(Method::Post, &format!("/controller/nodes/{node}/window"))
            .with_json(&json!({ "minutes": minutes }))
    }

    /// `DELETE /controller/nodes/{node}/window`: closes the window that is open on the device.
    #[must_use]
    pub fn close_window(node: u64) -> Self {
        Self::new(Method::Delete, &format!("/controller/nodes/{node}/window"))
    }

    /// `GET /controller/nodes/{node}/admins`: the administrators the device has now.
    #[must_use]
    pub fn admins(node: u64) -> Self {
        Self::new(Method::Get, &format!("/controller/nodes/{node}/admins"))
    }

    /// `DELETE /controller/nodes/{node}/admins/{fabric_index}`: takes an administrator off the
    /// device. `fabric_id` are hexadecimal digits; [`Admin::removal`] sees to that.
    ///
    /// [`Admin::removal`]: crate::controller::Admin::removal
    pub(crate) fn remove_admin(
        node: u64,
        fabric_index: u64,
        vendor_id: u64,
        fabric_id: &str,
    ) -> Self {
        Self::new(
            Method::Delete,
            &format!(
                "/controller/nodes/{node}/admins/{fabric_index}?vendor_id={vendor_id}\
                 &fabric_id={fabric_id}"
            ),
        )
    }

    /// `POST /controller/discover`: what announces itself within `seconds`, looked for in the
    /// place `over`. What is not given is not named, and the service then does what is usual
    /// for it: how long it listens depends on where it looks.
    #[must_use]
    pub fn discover(seconds: Option<u32>, over: Option<Over>) -> Self {
        let mut body = json!({});
        if let Some(seconds) = seconds {
            body["window_s"] = json!(seconds);
        }
        if let Some(over) = over {
            body["over"] = json!(over.name());
        }
        Self::new(Method::Post, "/controller/discover").with_json(&body)
    }

    /// `POST /controller/commissioning`: commissions the device with this code, under `label`
    /// as typed; an empty text is no label. `shown` says how it is shown to the outside,
    /// `over` where it is looked for and `network` what it joins when it is found over
    /// Bluetooth; what is not given is not named. The body holds the code, and the password of
    /// a Wi-Fi network.
    #[must_use]
    pub fn commission(
        code: &DeviceCode,
        label: &str,
        shown: NewNode,
        over: Option<Over>,
        network: &JoinNetwork,
    ) -> Self {
        let mut body = json!({
            "code": code.0,
            "label": typed_label(label),
            "exposure": shown.to_json(),
        });
        if let Some(over) = over {
            body["over"] = json!(over.name());
        }
        match network {
            JoinNetwork::Unnamed => {}
            JoinNetwork::Wifi { ssid, password } => {
                body["wifi"] = json!({ "ssid": ssid });
                if !password.is_empty() {
                    body["wifi"]["password"] = json!(password);
                }
            }
            JoinNetwork::Thread(name) => body["thread"] = json!(name),
        }
        Self::new(Method::Post, "/controller/commissioning").with_json(&body)
    }

    /// `POST /controller/bluetooth/proxy`: lets machines in that lend their Bluetooth radio,
    /// for `minutes`. The answer carries the address they connect to, this once.
    #[must_use]
    pub fn open_radio(minutes: u64) -> Self {
        Self::new(Method::Post, "/controller/bluetooth/proxy")
            .with_json(&json!({ "minutes": minutes }))
    }

    /// `DELETE /controller/bluetooth/proxy`: lets nobody in any more and disconnects the
    /// machines that are in.
    #[must_use]
    pub fn close_radio() -> Self {
        Self::new(Method::Delete, "/controller/bluetooth/proxy")
    }

    /// `GET /controller/thread/networks`.
    #[must_use]
    pub fn thread_networks() -> Self {
        Self::new(Method::Get, "/controller/thread/networks")
    }

    /// `POST /controller/thread/networks`: takes the dataset of a network in, under `name` as
    /// typed; an empty text leaves the name to the service. The body holds the dataset.
    #[must_use]
    pub fn import_network(dataset: &Dataset, name: &str, default: bool) -> Self {
        Self::new(Method::Post, "/controller/thread/networks").with_json(&json!({
            "dataset": dataset.0,
            "name": typed_label(name),
            "default": default,
        }))
    }

    /// `DELETE /controller/thread/networks/{name}`: forgets a network, which
    /// [`Networks::confirmed`] has asked the user about. `confirm` says that the user was also
    /// told that the Thread radio is on the network. `None` for a name that is no segment
    /// of an address: a browser takes `.` and `..` for directories, also when they are escaped.
    /// The service gives no network such a name any more; an older one did.
    ///
    /// [`Networks::confirmed`]: crate::controller::Networks::confirmed
    pub(crate) fn forget_network(name: &str, confirm: bool) -> Option<Self> {
        let segment = segment(name)?;
        let query = if confirm { "?confirm=true" } else { "" };
        let path = format!("/controller/thread/networks/{segment}{query}");
        Some(Self::new(Method::Delete, &path))
    }

    /// `PUT /controller/thread/default`: makes a network the default.
    #[must_use]
    pub fn default_network(name: &str) -> Self {
        Self::new(Method::Put, "/controller/thread/default").with_json(&json!({ "name": name }))
    }

    /// `POST /controller/thread/border-routers`: looks for border routers on the local network
    /// for as long as the service does unasked.
    #[must_use]
    pub fn border_routers() -> Self {
        Self::new(Method::Post, "/controller/thread/border-routers")
    }

    /// `POST /controller/thread/radio/survey`: what is around the Thread radio. It changes
    /// nothing.
    #[must_use]
    pub fn survey() -> Self {
        Self::new(Method::Post, "/controller/thread/radio/survey")
    }

    /// `POST /controller/thread/radio/form`: forms the network of a plan the user confirmed;
    /// [`Desk::form`] makes it.
    ///
    /// [`Desk::form`]: crate::controller::Desk::form
    pub(crate) fn form_network(plan: &Plan) -> Self {
        let mut body = json!({
            "confirm": true,
            "name": plan.name,
            "network_name": plan.network_name,
        });
        if let Some(channel) = plan.channel {
            body["channel"] = json!(channel);
        }
        Self::new(Method::Post, "/controller/thread/radio/form").with_json(&body)
    }

    /// `POST /controller/thread/radio/join`: lets the radio join a network that is known.
    #[must_use]
    pub fn join_network(name: &str) -> Self {
        Self::new(Method::Post, "/controller/thread/radio/join").with_json(&json!({ "name": name }))
    }

    /// `POST /controller/thread/radio/leave`: lets the radio leave the network the user
    /// confirmed, and no other one; [`Desk::leaving`] makes it. An older service does not read
    /// which one it was.
    ///
    /// [`Desk::leaving`]: crate::controller::Desk::leaving
    pub(crate) fn leave_network(confirmed: Option<&RadioNetwork>) -> Self {
        let mut body = json!({ "confirm": true });
        if let Some(network) = confirmed {
            if let Some(id) = &network.extended_pan_id {
                body["extended_pan_id"] = json!(id);
            }
            if let Some(name) = &network.known_as {
                body["name"] = json!(name);
            }
        }
        Self::new(Method::Post, "/controller/thread/radio/leave").with_json(&body)
    }

    /// `DELETE /controller/commissioning/{id}`: cancels it.
    #[must_use]
    pub fn cancel_commissioning(id: u64) -> Self {
        Self::new(Method::Delete, &format!("/controller/commissioning/{id}"))
    }

    /// Reads `file`.
    #[must_use]
    pub fn read(file: File) -> Self {
        Self::new(Method::Get, file.path())
    }

    /// Checks `text` as the content of `file`; nothing is written.
    #[must_use]
    pub fn validate(file: File, text: &str) -> Self {
        let mut request = Self::new(Method::Post, &format!("{}/validate", file.path()));
        request.body = Some(text.to_owned());
        request
    }

    /// Replaces `file` by `text`, if the file still is the version `etag` names.
    #[must_use]
    pub fn write(file: File, text: &str, etag: &str) -> Self {
        let mut request = Self::new(Method::Put, file.path());
        request.body = Some(text.to_owned());
        request.if_match = Some(etag.to_owned());
        request
    }
}

/// The label a user typed: without surrounding white space, and none for an empty one.
fn typed_label(text: &str) -> Option<&str> {
    Some(text.trim()).filter(|label| !label.is_empty())
}

/// A name as one segment of a path: everything but letters, digits, `-`, `_`, `.` and `~` is
/// escaped. `None` for a name a browser does not keep as a segment.
fn segment(name: &str) -> Option<String> {
    if matches!(name, "" | "." | "..") {
        return None;
    }
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    Some(out)
}

/// A file the management API reads, checks and writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum File {
    /// The configuration file.
    Config,
    /// The devices file the configuration names with `devices_file`.
    Devices,
}

impl File {
    /// The path of the file's routes, below the API prefix.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::Config => "/config",
            Self::Devices => "/config/devices-file",
        }
    }

    /// What the UI calls the file.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Config => "configuration file",
            Self::Devices => "devices file",
        }
    }
}

/// An answer of the management API, as the browser hands it over. Its `Debug` output does not
/// show the body, which may hold a pairing code.
#[derive(Clone, PartialEq, Eq)]
pub struct Response {
    /// The status code.
    pub status: u16,
    /// The body as text.
    pub body: String,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("body", &self.body.len())
            .finish()
    }
}

/// Why a request did not give what was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The status code; `0` when there was no answer at all.
    pub status: u16,
    /// The stable error code of the API (`unauthorized`, `config_changed`, ...), or one of
    /// this module: `unreachable` when there was no answer, `unexpected` when the answer is
    /// not the API's.
    pub code: String,
    /// The message for people.
    pub message: String,
    /// The diagnostics of a configuration that was refused.
    pub diagnostics: Vec<Diagnostic>,
    /// The node the refusal is about, where the API names one.
    pub node: Option<u64>,
    /// The endpoint the refusal is about, where the API names one.
    pub endpoint: Option<u64>,
    /// Whether the Thread radio is on the network the refusal is about; `None` where the API
    /// does not say, also because it does not know.
    pub in_use: Option<bool>,
}

impl Failure {
    /// A request that got no answer: the service is down or the network is.
    #[must_use]
    pub fn unreachable(detail: &str) -> Self {
        Self {
            status: 0,
            code: String::from("unreachable"),
            message: format!("the service did not answer: {detail}"),
            diagnostics: Vec::new(),
            node: None,
            endpoint: None,
            in_use: None,
        }
    }

    fn unexpected(status: u16) -> Self {
        Self {
            status,
            code: String::from("unexpected"),
            message: format!(
                "the answer (status {status}) is not one of the management API; is something \
                 else listening on this address?"
            ),
            diagnostics: Vec::new(),
            node: None,
            endpoint: None,
            in_use: None,
        }
    }

    /// The token is missing or wrong: the user has to enter it.
    #[must_use]
    pub fn is_unauthorized(&self) -> bool {
        self.status == 401
    }

    /// Nobody knows whether what was asked for was done: there was no answer, or the service
    /// gave up waiting for one.
    #[must_use]
    pub fn is_unanswered(&self) -> bool {
        self.status == 0 || self.code == "timeout"
    }

    /// The service has no token configured, and what was asked for is served with one only.
    #[must_use]
    pub fn is_token_not_configured(&self) -> bool {
        self.status == 403 && self.code == "token_required"
    }

    /// The configuration names no devices file: its devices are in the configuration file
    /// itself.
    #[must_use]
    pub fn is_no_devices_file(&self) -> bool {
        self.status == 404 && self.code == "no_devices_file"
    }

    /// The service runs in bridge mode and has no controller.
    #[must_use]
    pub fn is_not_controller_mode(&self) -> bool {
        self.status == 409 && self.code == "not_controller_mode"
    }

    /// The file changed on the server since it was read.
    #[must_use]
    pub fn is_conflict(&self) -> bool {
        self.status == 412
    }

    /// The configuration is not valid; [`diagnostics`](Self::diagnostics) say why.
    #[must_use]
    pub fn is_invalid(&self) -> bool {
        self.status == 422
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// The body of an error answer.
#[derive(Deserialize)]
struct Problem {
    error: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    diagnostics: Vec<Diagnostic>,
    /// Read as any value: what is no number must not cost the rest of the refusal.
    #[serde(default)]
    node: serde_json::Value,
    #[serde(default)]
    endpoint: serde_json::Value,
    #[serde(default)]
    in_use: serde_json::Value,
}

/// Reads an answer: the value of a successful one, the [`Failure`] of any other.
///
/// # Errors
///
/// The failure the API reported, or `unexpected` for an answer that is not the API's.
pub fn parse<T: DeserializeOwned>(response: &Response) -> Result<T, Failure> {
    if (200..300).contains(&response.status) {
        return serde_json::from_str(&response.body)
            .map_err(|_| Failure::unexpected(response.status));
    }
    match serde_json::from_str::<Problem>(&response.body) {
        Ok(problem) => Err(Failure {
            status: response.status,
            code: problem.error,
            message: problem.message,
            diagnostics: problem.diagnostics,
            node: problem.node.as_u64(),
            endpoint: problem.endpoint.as_u64(),
            in_use: problem.in_use.as_bool(),
        }),
        Err(_) => Err(Failure::unexpected(response.status)),
    }
}

/// `GET /status`: the service, the node and the adapters.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Status {
    /// The version of the service.
    #[serde(default)]
    pub version: String,
    /// The node.
    #[serde(default)]
    pub node: Node,
    /// The adapter instances.
    #[serde(default)]
    pub adapters: Vec<Adapter>,
    /// The last reload of the configuration since the service started.
    #[serde(default)]
    pub reload: Option<ReloadReport>,
    /// `bridge` or `controller`; absent from a service without the controller.
    #[serde(default)]
    pub mode: Option<String>,
}

/// The state of the Matter node. Everything but `running` is unknown while it does not run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct Node {
    /// Whether the node runs.
    #[serde(default)]
    pub running: bool,
    /// Whether a controller commissioned it.
    #[serde(default)]
    pub commissioned: Option<bool>,
    /// Whether its commissioning window is open.
    #[serde(default)]
    pub window_open: Option<bool>,
    /// How many fabrics it is part of.
    #[serde(default)]
    pub fabric_count: Option<u32>,
}

/// One adapter instance.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Adapter {
    /// The instance: the name of its `[adapters.<id>]` table.
    #[serde(default)]
    pub id: String,
    /// The adapter kind.
    #[serde(default)]
    pub kind: String,
    /// Its health.
    #[serde(default)]
    pub health: Health,
}

/// The health of an adapter.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Health {
    /// `starting`, `healthy`, `degraded`, `failed`, `restarting`, `stopped` or a state a later
    /// service adds.
    #[serde(default)]
    pub state: String,
    /// What is wrong, for a degraded or failed adapter.
    #[serde(default)]
    pub detail: Option<String>,
    /// The number of the restart attempt, for a restarting adapter.
    #[serde(default)]
    pub attempt: Option<u32>,
    /// The seconds until that attempt.
    #[serde(default)]
    pub next_in_seconds: Option<f64>,
}

/// What a reload of the configuration did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ReloadReport {
    /// When it ended, in seconds since the Unix epoch.
    #[serde(default)]
    pub time: u64,
    /// What asked for it: `signal` or `api`.
    #[serde(default)]
    pub trigger: String,
    /// `applied`, `partial`, `invalid`, `refused` or `failed`.
    #[serde(default)]
    pub result: String,
    /// The outcome in one sentence.
    #[serde(default)]
    pub message: String,
    /// The keys that wait for a restart.
    #[serde(default)]
    pub restart_required: Vec<String>,
    /// The adapters the reload touched.
    #[serde(default)]
    pub adapters: AdapterChanges,
    /// The devices the reload touched.
    #[serde(default)]
    pub devices: DeviceChanges,
    /// What could not be applied.
    #[serde(default)]
    pub failed: Vec<ReloadFailure>,
    /// What the loader said about the file.
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

/// The adapter instances a reload touched.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct AdapterChanges {
    /// Started.
    #[serde(default)]
    pub added: Vec<String>,
    /// Stopped.
    #[serde(default)]
    pub removed: Vec<String>,
    /// Restarted.
    #[serde(default)]
    pub restarted: Vec<String>,
}

/// The devices a reload touched.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct DeviceChanges {
    /// Added.
    #[serde(default)]
    pub added: Vec<String>,
    /// Removed.
    #[serde(default)]
    pub removed: Vec<String>,
    /// Replaced: their definition changed.
    #[serde(default)]
    pub replaced: Vec<String>,
}

/// One adapter or device a reload could not apply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ReloadFailure {
    /// What failed.
    #[serde(default)]
    pub subject: String,
    /// Why.
    #[serde(default)]
    pub message: String,
}

/// `GET /devices`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Devices {
    /// The bridged devices of the configuration the service runs with.
    #[serde(default)]
    pub devices: Vec<Device>,
}

/// A bridged device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Device {
    /// The id of its `[devices.<id>]` table.
    #[serde(default)]
    pub key: String,
    /// The label controllers show.
    #[serde(default)]
    pub name: String,
    /// Its parts; one for a single device.
    #[serde(default)]
    pub parts: Vec<DevicePart>,
    /// `composed` or `split`; absent from a service that does not say.
    #[serde(default)]
    pub layout: Option<String>,
    /// The adapter instance that feeds it.
    #[serde(default)]
    pub adapter: String,
    /// Whether it is reachable; unknown until its adapter has added it to the node.
    #[serde(default)]
    pub reachable: Option<bool>,
}

/// One part of a device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct DevicePart {
    /// The device kind.
    #[serde(default)]
    pub kind: String,
    /// The label of the part.
    #[serde(default)]
    pub label: Option<String>,
    /// The name controllers show for the part of a split device.
    #[serde(default)]
    pub name: Option<String>,
}

/// `GET /pairing`: what identifies the node to a commissioner.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Pairing {
    /// The discriminator.
    #[serde(default)]
    pub discriminator: u16,
    /// The vendor id.
    #[serde(default)]
    pub vendor_id: u16,
    /// The product id.
    #[serde(default)]
    pub product_id: u16,
    /// Whether a controller commissioned the node; unknown while it does not run.
    #[serde(default)]
    pub commissioned: Option<bool>,
    /// Whether the commissioning window is open; unknown while the node does not run.
    #[serde(default)]
    pub window_open: Option<bool>,
    /// `basic` for a window that takes the node's own code, `enhanced` for one with a code of
    /// its own; absent without a window.
    #[serde(default)]
    pub window_kind: Option<String>,
    /// How many seconds the window has left; absent when the service does not know.
    #[serde(default)]
    pub window_seconds_left: Option<u64>,
    /// How many fabrics the node is part of; unknown while it does not run.
    #[serde(default)]
    pub fabric_count: Option<u64>,
    /// How many it has places for; absent when that is not limited or not known.
    #[serde(default)]
    pub max_fabrics: Option<u64>,
    /// Whether the service has the pairing codes; `false` for a node that was given only the
    /// verifier of its passcode, absent from a service that does not say.
    #[serde(default)]
    pub code_known: Option<bool>,
}

/// `GET /pairing/code`: the codes a commissioner pairs with. Both encode the setup passcode;
/// the `Debug` output shows neither.
#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct PairingCode {
    /// The payload of the QR code (`MT:...`).
    pub qr_payload: String,
    /// The manual pairing code.
    pub manual_code: String,
}

impl fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingCode(<redacted>)")
    }
}

/// A file as the API shows it: its text without the secrets, and the entity tag of the version.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Document {
    /// The path of the file on the server.
    #[serde(default)]
    pub path: String,
    /// The entity tag of this version, for `If-Match` when it is written back.
    pub etag: String,
    /// What stands in place of a secret.
    #[serde(default)]
    pub redacted: String,
    /// The text of the file.
    pub toml: String,
}

/// The answer to a validation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Validation {
    /// Whether the service would start with the text.
    pub valid: bool,
    /// What the loader said: errors, and the warnings of a valid text.
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

/// The answer to a write.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Written {
    /// The entity tag of the file as it is now.
    pub etag: String,
    /// The path of the file on the server.
    #[serde(default)]
    pub path: String,
    /// Where the previous version was kept.
    #[serde(default)]
    pub backup: String,
    /// The warnings of the loader about the written text.
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

/// One error or warning of the loader about a configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Diagnostic {
    /// `error` or `warning`.
    #[serde(default)]
    pub severity: String,
    /// The file it is about, when the service names it.
    #[serde(default)]
    pub file: Option<String>,
    /// The line, counted from 1.
    #[serde(default)]
    pub line: usize,
    /// The column in characters, counted from 1.
    #[serde(default)]
    pub column: usize,
    /// What the problem is.
    #[serde(default)]
    pub message: String,
}

impl Diagnostic {
    /// Whether this is an error (anything that is not a warning counts as one).
    #[must_use]
    pub fn is_error(&self) -> bool {
        self.severity != "warning"
    }

    /// Where the problem is, for a reader who looks at the file `shown`: line and column, and
    /// the name of the file in front when the service says it is about another one.
    #[must_use]
    pub fn place(&self, shown: &str) -> String {
        let position = format!("{}:{}", self.line, self.column);
        match self.file.as_deref() {
            Some(file) if file != shown => {
                let name = file.rsplit(['/', '\\']).next().unwrap_or(file);
                format!("{name}:{position}")
            }
            _ => position,
        }
    }

    /// Whether the problem is in the file `shown`, as far as the service says.
    #[must_use]
    pub fn is_in(&self, shown: &str) -> bool {
        self.file.as_deref().is_none_or(|file| file == shown)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Dataset, DeviceCode, Diagnostic, Document, Failure, File, Method, PairingCode, Request,
        Response, Status, TOKEN_MISSING, TOKEN_WRONG, Token, parse,
    };
    use crate::controller::{JoinNetwork, NewNode, Over};

    const TOKEN: &str = "t0ken-SECRET-0123456789";

    fn response(status: u16, body: &str) -> Response {
        Response {
            status,
            body: body.to_owned(),
        }
    }

    #[test]
    fn a_token_is_trimmed_and_never_empty() {
        assert_eq!(Token::new("  abc \n").unwrap().expose(), "abc");
        assert_eq!(Token::new("   "), None);
        assert_eq!(Token::new(""), None);
        assert_eq!(Token::new("tök"), None);
        assert_eq!(Token::new("a\nb"), None);
    }

    #[test]
    fn debug_output_never_shows_the_token_or_the_codes() {
        let token = Token::new(TOKEN).unwrap();
        let request = Request::write(File::Config, "[node]", "\"tag\"").with_token(Some(&token));
        let code = PairingCode {
            qr_payload: String::from("MT:Y.K9042C00KA0648G00"),
            manual_code: String::from("34970112332"),
        };
        let typed = DeviceCode::new(" 12345678901 ").unwrap();
        let wifi = JoinNetwork::Wifi {
            ssid: String::from("home-SECRET"),
            password: String::from("wifi-password-SECRET"),
        };
        let commission = Request::commission(&typed, "Hall", NewNode::default(), None, &wifi)
            .with_token(Some(&token));
        let dataset = Dataset::new(" 0e08000000000001 ").unwrap();
        let import = Request::import_network(&dataset, "", false);
        let shown = format!(
            "{token:?} {request:?} {code:?} {typed:?} {commission:?} {wifi:?} {dataset:?} \
             {import:?}"
        );
        for secret in [
            "home-SECRET",
            "wifi-password-SECRET",
            "0e08000000000001",
            TOKEN,
            "MT:Y.K9042C00KA0648G00",
            "34970112332",
            "12345678901",
        ] {
            assert!(!shown.contains(secret), "{shown}");
        }
        // The request still says that it carries one.
        assert!(shown.contains("token: true"), "{shown}");
    }

    #[test]
    fn requests_name_method_path_and_headers() {
        let token = Token::new(TOKEN).unwrap();
        let status = Request::status();
        assert_eq!(
            (status.method, status.path.as_str()),
            (Method::Get, "/api/v1/status")
        );
        assert_eq!(status.headers(), []);
        assert_eq!(Request::devices().path, "/api/v1/devices");
        assert_eq!(Request::pairing().path, "/api/v1/pairing");
        assert_eq!(Request::pairing_code().path, "/api/v1/pairing/code");
        assert_eq!(Request::read(File::Config).path, "/api/v1/config");

        let reload = Request::reload().with_token(Some(&token));
        assert_eq!(
            (reload.method.name(), reload.path.as_str()),
            ("POST", "/api/v1/config/reload")
        );
        assert_eq!(
            reload.headers(),
            [("Authorization", format!("Bearer {TOKEN}"))]
        );

        let validate = Request::validate(File::Config, "a = 1");
        assert_eq!(
            (validate.method, validate.path.as_str()),
            (Method::Post, "/api/v1/config/validate")
        );
        assert_eq!(validate.body.as_deref(), Some("a = 1"));

        let write = Request::write(File::Config, "a = 1", "\"tag\"").with_token(Some(&token));
        assert_eq!(
            (write.method, write.path.as_str()),
            (Method::Put, "/api/v1/config")
        );
        assert_eq!(
            write.headers(),
            [
                ("Authorization", format!("Bearer {TOKEN}")),
                ("If-Match", String::from("\"tag\"")),
                ("Content-Type", String::from("application/toml")),
            ]
        );
    }

    #[test]
    fn the_controller_has_its_requests() {
        let shown = |request: Request| {
            (
                format!("{} {}", request.method.name(), request.path),
                request.body.clone(),
            )
        };
        let plain = |line: &str| (String::from(line), None);
        assert_eq!(
            shown(Request::controller()),
            plain("GET /api/v1/controller")
        );
        assert_eq!(
            shown(Request::controller_nodes()),
            plain("GET /api/v1/controller/nodes")
        );
        assert_eq!(
            shown(Request::controller_node(u64::MAX)),
            plain("GET /api/v1/controller/nodes/18446744073709551615")
        );
        assert_eq!(
            shown(Request::remove_node(7)),
            plain("DELETE /api/v1/controller/nodes/7")
        );
        assert_eq!(
            shown(Request::cancel_commissioning(3)),
            plain("DELETE /api/v1/controller/commissioning/3")
        );
        let with = |line: &str, body: &str| (String::from(line), Some(String::from(body)));
        assert_eq!(
            shown(Request::label_node(7, " Hall \"1\" ")),
            with(
                "PUT /api/v1/controller/nodes/7/label",
                r#"{"label":"Hall \"1\""}"#
            )
        );
        assert_eq!(
            shown(Request::label_node(7, "  ")),
            with("PUT /api/v1/controller/nodes/7/label", r#"{"label":null}"#)
        );
        // Without a chosen time the request names none: the default is the service's.
        for (seconds, over, body) in [
            (None, None, "{}"),
            (None, Some(Over::Both), r#"{"over":"both"}"#),
            (Some(15), None, r#"{"window_s":15}"#),
            (
                Some(60),
                Some(Over::Bluetooth),
                r#"{"window_s":60,"over":"bluetooth"}"#,
            ),
        ] {
            assert_eq!(
                shown(Request::discover(seconds, over)),
                with("POST /api/v1/controller/discover", body)
            );
        }

        assert_eq!(
            shown(Request::open_window(7, 15)),
            with(
                "POST /api/v1/controller/nodes/7/window",
                r#"{"minutes":15}"#
            )
        );
        assert_eq!(
            shown(Request::open_own_window(5)),
            with("POST /api/v1/pairing/window", r#"{"minutes":5}"#)
        );
        assert_eq!(
            shown(Request::close_own_window()),
            plain("DELETE /api/v1/pairing/window")
        );
        assert_eq!(
            shown(Request::fabrics()),
            plain("GET /api/v1/pairing/fabrics")
        );
        assert_eq!(
            shown(Request::remove_fabric(3, 24582, "11AA")),
            plain("DELETE /api/v1/pairing/fabrics/3?vendor_id=24582&fabric_id=11AA")
        );
        assert_eq!(
            shown(Request::close_window(7)),
            plain("DELETE /api/v1/controller/nodes/7/window")
        );
        assert_eq!(
            shown(Request::admins(7)),
            plain("GET /api/v1/controller/nodes/7/admins")
        );
        assert_eq!(
            shown(Request::exposure(7)),
            plain("GET /api/v1/controller/nodes/7/exposure")
        );

        // The code goes into the body and nowhere else; without one there is no request.
        assert_eq!(DeviceCode::new(" \n"), None);
        let code = DeviceCode::new(" MT:Y.K9042C00KA0648G00\n").unwrap();
        let request =
            Request::commission(&code, "", NewNode::default(), None, &JoinNetwork::Unnamed);
        assert_eq!(request.path, "/api/v1/controller/commissioning");
        assert_eq!(
            request.headers(),
            [("Content-Type", String::from("application/json"))]
        );
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "code": "MT:Y.K9042C00KA0648G00",
                "label": null,
                "exposure": { "mirrored": true, "set": true, "bridged": "none" },
            })
        );
        let shown = NewNode {
            mirrored: false,
            set: false,
            bridge_all: true,
        };
        let request = Request::commission(&code, "", shown, None, &JoinNetwork::Unnamed);
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body["exposure"],
            serde_json::json!({ "mirrored": false, "set": false, "bridged": "all" })
        );
    }

    #[test]
    fn a_commissioning_names_the_place_and_the_network_that_were_chosen() {
        let code = DeviceCode::new("34970112332").unwrap();
        let body = |over, network: JoinNetwork| -> serde_json::Value {
            let request = Request::commission(&code, "", NewNode::default(), over, &network);
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap()
        };
        let wifi = |password: &str| JoinNetwork::Wifi {
            ssid: String::from(" home "),
            password: String::from(password),
        };
        let sent = body(Some(Over::Both), wifi("pass word "));
        assert_eq!(sent["over"], "both");
        // Both are taken as they were typed: a space can be part of either.
        assert_eq!(
            sent["wifi"],
            serde_json::json!({ "ssid": " home ", "password": "pass word " })
        );
        assert_eq!(sent.get("thread"), None);
        // An open network has no password.
        let sent = body(Some(Over::Bluetooth), wifi(""));
        assert_eq!(sent["wifi"], serde_json::json!({ "ssid": " home " }));
        let sent = body(None, JoinNetwork::Thread(String::from("house")));
        assert_eq!(sent["thread"], "house");
        assert_eq!((sent.get("wifi"), sent.get("over")), (None, None));
    }

    #[test]
    fn the_name_of_a_thread_network_is_one_segment_of_the_address() {
        let path = |name: &str| Request::forget_network(name, false).map(|request| request.path);
        let base = "/api/v1/controller/thread/networks/";
        assert_eq!(path("house").unwrap(), format!("{base}house"));
        assert_eq!(
            path("a/b?c#d e%ü").unwrap(),
            format!("{base}a%2Fb%3Fc%23d%20e%25%C3%BC")
        );
        let confirmed = Request::forget_network("a?b", true).unwrap();
        assert_eq!(confirmed.path, format!("{base}a%3Fb?confirm=true"));
        // A browser would take these for a directory, and the request for another one.
        for name in [".", "..", ""] {
            assert_eq!(path(name), None);
        }
    }

    #[test]
    fn a_status_is_read_tolerantly() {
        let status: Status = parse(&response(
            200,
            r#"{ "version": "1.2.3", "later": [1, 2],
                 "node": { "running": true, "commissioned": false, "window_open": true,
                           "fabric_count": 0 },
                 "adapters": [ { "id": "home", "kind": "mqtt",
                                 "health": { "state": "restarting", "attempt": 2,
                                             "next_in_seconds": 1.5 } },
                               { "id": "odd" } ],
                 "reload": null }"#,
        ))
        .unwrap();
        assert_eq!(status.version, "1.2.3");
        assert!(status.node.running);
        assert_eq!(status.node.fabric_count, Some(0));
        assert_eq!(status.adapters[0].health.attempt, Some(2));
        assert_eq!(status.adapters[1].health.state, "");
        assert_eq!((status.reload, status.mode), (None, None));

        // A node that does not run knows nothing else.
        let stopped: Status = parse(&response(
            200,
            r#"{ "version": "1", "node": { "running": false, "commissioned": null,
                 "window_open": null, "fabric_count": null }, "adapters": [] }"#,
        ))
        .unwrap();
        assert_eq!(stopped.node.commissioned, None);
    }

    #[test]
    fn a_document_needs_its_text_and_tag() {
        let document: Document = parse(&response(
            200,
            r#"{ "path": "/etc/matter-rs/config.toml", "etag": "\"00ab\"",
                 "redacted": "<redacted>", "toml": "[node]\n", "config": { "node": {} } }"#,
        ))
        .unwrap();
        assert_eq!(document.etag, "\"00ab\"");
        assert_eq!(document.toml, "[node]\n");

        let failure = parse::<Document>(&response(200, r#"{ "path": "x" }"#)).unwrap_err();
        assert_eq!(failure.code, "unexpected");
    }

    #[test]
    fn a_missing_and_a_wrong_token_are_said_in_words_of_their_own() {
        let refused = response(
            401,
            r#"{ "error": "unauthorized", "message": "for programs" }"#,
        );
        let token = Token::new(TOKEN).unwrap();
        // Whatever page asks, the words depend only on whether a token went with it.
        for request in [
            Request::status(),
            Request::devices(),
            Request::pairing(),
            Request::pairing_code(),
            Request::controller(),
            Request::read(File::Config),
            Request::reload(),
        ] {
            let missing = request.answer::<Status>(&refused).unwrap_err();
            assert_eq!(missing.message, TOKEN_MISSING);
            assert!(missing.is_unauthorized());
            let wrong = request.with_token(Some(&token));
            let wrong = wrong.answer::<Status>(&refused).unwrap_err();
            assert_eq!(wrong.message, TOKEN_WRONG);
            assert!(wrong.is_unauthorized());
            assert!(!wrong.message.contains(TOKEN));
        }
        assert_ne!(TOKEN_MISSING, TOKEN_WRONG);
        // Every other answer reads as `parse` reads it.
        let closed = response(403, r#"{ "error": "token_required", "message": "m" }"#);
        assert_eq!(
            Request::pairing_code().answer::<Status>(&closed),
            parse::<Status>(&closed)
        );
    }

    #[test]
    fn failures_carry_the_code_the_message_and_the_diagnostics() {
        let failure = parse::<Status>(&response(
            422,
            r#"{ "error": "invalid_config", "message": "not valid",
                 "diagnostics": [ { "severity": "error", "line": 3, "column": 9,
                                    "message": "unknown key" } ] }"#,
        ))
        .unwrap_err();
        assert!(failure.is_invalid());
        assert_eq!(failure.to_string(), "not valid");
        assert_eq!(
            failure.diagnostics,
            [Diagnostic {
                severity: String::from("error"),
                file: None,
                line: 3,
                column: 9,
                message: String::from("unknown key"),
            }]
        );
        assert!(failure.diagnostics[0].is_error());

        let unauthorized = parse::<Status>(&response(
            401,
            r#"{ "error": "unauthorized", "message": "m" }"#,
        ))
        .unwrap_err();
        assert!(unauthorized.is_unauthorized());
        let closed = parse::<Status>(&response(
            403,
            r#"{ "error": "token_required", "message": "m" }"#,
        ))
        .unwrap_err();
        assert!(closed.is_token_not_configured() && !closed.is_unauthorized());
        let other = parse::<Status>(&response(
            403,
            r#"{ "error": "not_local", "message": "m" }"#,
        ))
        .unwrap_err();
        assert!(!other.is_token_not_configured());
        let conflict = parse::<Status>(&response(
            412,
            r#"{ "error": "config_changed", "message": "m" }"#,
        ))
        .unwrap_err();
        assert!(conflict.is_conflict());
    }

    #[test]
    fn the_devices_file_and_the_schema_have_their_routes() {
        assert_eq!(Request::schema().path, "/api/v1/config/schema");
        assert_eq!(
            Request::read(File::Devices).path,
            "/api/v1/config/devices-file"
        );
        assert_eq!(
            Request::validate(File::Devices, "").path,
            "/api/v1/config/devices-file/validate"
        );
        let write = Request::write(File::Devices, "", "\"tag\"");
        assert_eq!(
            (write.method, write.path.as_str()),
            (Method::Put, "/api/v1/config/devices-file")
        );
        let none = parse::<Document>(&response(
            404,
            r#"{"error":"no_devices_file","message":"none"}"#,
        ))
        .unwrap_err();
        assert!(none.is_no_devices_file());
        let other = parse::<Document>(&response(404, r#"{"error":"not_found"}"#)).unwrap_err();
        assert!(!other.is_no_devices_file());
    }

    #[test]
    fn a_diagnostic_names_its_file_only_when_it_is_another_one() {
        let diagnostic = |file: Option<&str>| Diagnostic {
            severity: String::from("error"),
            file: file.map(str::to_owned),
            line: 4,
            column: 17,
            message: String::new(),
        };
        let shown = "/etc/matter-rs/config.toml";
        assert_eq!(diagnostic(None).place(shown), "4:17");
        assert_eq!(diagnostic(Some(shown)).place(shown), "4:17");
        assert!(diagnostic(Some(shown)).is_in(shown) && diagnostic(None).is_in(shown));
        let other = diagnostic(Some("/etc/matter-rs/devices.toml"));
        assert_eq!(other.place(shown), "devices.toml:4:17");
        assert!(!other.is_in(shown));
        assert_eq!(
            diagnostic(Some(r"C:\ProgramData\matter-rs\devices.toml")).place(shown),
            "devices.toml:4:17"
        );
    }

    #[test]
    fn an_answer_that_is_not_the_apis_is_unexpected() {
        for (status, body) in [(200, "<html>"), (502, "Bad Gateway"), (404, "{}")] {
            let failure = parse::<Status>(&response(status, body)).unwrap_err();
            assert_eq!(
                (failure.status, failure.code.as_str()),
                (status, "unexpected")
            );
        }
        let down = Failure::unreachable("connection refused");
        assert_eq!((down.status, down.code.as_str()), (0, "unreachable"));
        assert!(down.message.contains("connection refused"));
    }
}
