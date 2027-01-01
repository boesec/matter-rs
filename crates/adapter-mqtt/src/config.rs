//! The `[adapters.<id>]` section of kind `mqtt`, the broker URL and the broker password.

use core::fmt;
use core::net::IpAddr;
use std::path::PathBuf;

use matter_rs_engine::Secret;
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::Deserialize;

use crate::error::Error;
use crate::instance::discovery_id;

/// The default instance name: the topic prefix of the bridge's own items on the broker.
pub const DEFAULT_NAME: &str = "matter";
/// The default discovery prefix of Home Assistant.
pub const DEFAULT_HA_PREFIX: &str = "homeassistant";
/// The default keep-alive interval in seconds.
pub const DEFAULT_KEEP_ALIVE: u16 = 30;
/// The default first reconnect delay in seconds.
pub const DEFAULT_RECONNECT_INITIAL: f64 = 1.0;
/// The default longest reconnect delay in seconds.
pub const DEFAULT_RECONNECT_MAX: f64 = 60.0;
/// The default interval of the statistics in seconds.
pub const DEFAULT_STATS_INTERVAL: u32 = 60;
/// The port of `mqtt://` when the URL names none.
pub const DEFAULT_PORT: u16 = 1883;
/// The port of `mqtts://` when the URL names none.
pub const DEFAULT_TLS_PORT: u16 = 8883;
/// Whether this build connects over TLS (`mqtts://`, `tls_ca`): the crate's feature `tls`,
/// selected by the binary's feature `mqtt-tls`.
pub const TLS_BUILT: bool = cfg!(feature = "tls");

/// The keys of an `[adapters.<id>]` table with `kind = "mqtt"`.
///
/// Everything beyond the schema (a usable URL, a valid instance name, consistent reconnect
/// delays) is checked by [`Config::check`], which the configuration loader calls to report the
/// problems with their location, and again by the adapter's factory.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(
    description = "An MQTT broker: the bridge publishes its own state on it as an mqtt-smarthome \
                   instance and reads and controls the devices of `[devices]` that name this \
                   adapter."
)]
pub struct Config {
    /// Broker URL: `mqtt://host[:port]` (port 1883 when absent), or `mqtts://host[:port]` for
    /// TLS (port 8883 when absent; needs a build with the Cargo feature `mqtt-tls`, which the
    /// default build has). With TLS the broker's certificate must be issued for the URL's host.
    /// The URL may carry `user:password@`, but the `username` and `password` keys are the
    /// recommended place for credentials and win over the URL.
    #[schemars(length(min = 1))]
    pub url: String,
    /// User name for the broker.
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub username: Option<String>,
    /// Password for the broker. A secret: write it here, or read it with `{ env = "NAME" }` or
    /// `{ file = "PATH" }`.
    #[serde(default)]
    pub password: Option<SecretText>,
    /// MQTT client id. Default `matter-rs-<id>` with the id of this adapter table.
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub client_id: Option<String>,
    /// The instance name of the bridge on this broker: the first topic level of its own items,
    /// `<name>/connected`, `<name>/info`, `<name>/status/...`. Must not contain `/`, `+` or `#`.
    #[serde(default = "default_name")]
    #[schemars(length(min = 1))]
    pub name: String,
    /// CA certificate file for `mqtts://`: an absolute path to a PEM file with one or more
    /// `CERTIFICATE` blocks and nothing else. `mqtts://` then trusts these certificates only;
    /// without the key it trusts the system's root certificates. Read when the adapter starts,
    /// so a renewed CA takes effect at the next start.
    #[serde(default)]
    pub tls_ca: Option<PathBuf>,
    /// Publish the bridge's status items as `{ "val": ..., "ts": ..., "lc": ... }` objects
    /// (the mqtt-smarthome default). `false` publishes plain values.
    #[serde(default = "default_true")]
    pub json_payloads: bool,
    /// Publish `set` messages for the devices as `{ "val": ... }` objects instead of plain
    /// values.
    #[serde(default)]
    pub set_json: bool,
    /// Let MQTT clients open and close the commissioning window of the node: with `true` the
    /// bridge subscribes to `<name>/set/commissioning/window_open` and takes `true` or `1`
    /// (open for 900 seconds), a number of seconds from 180 to 900 (open for that long) and
    /// `false` or `0` (close). Off by default: everybody who may publish on the broker can
    /// then make the node commissionable. A controller still needs the setup code to join,
    /// which is never published.
    #[serde(default)]
    pub commissioning_set: bool,
    /// Answer a controller's command for a device only once the device confirmed it: the
    /// bridge waits until the device's source reports the commanded value (or, for a level, a
    /// colour or a window covering, that the device is on its way there) on its status topic,
    /// and answers `Failure` without changing anything when that does not happen within the
    /// bridge's response timeout of 3 seconds, or at once when the device is unreachable. Off
    /// by default: the bridge answers at once and sends the command afterwards. On, a
    /// controller learns when a command did not reach the device, and every command takes as
    /// long as the device needs to report. `confirm_commands` in a device's `mapping` overrides
    /// this for the device. What counts as the confirmation is listed in `doc/mqtt.md`.
    #[serde(default)]
    pub confirm_commands: bool,
    /// In controller mode: show the devices the controller commissioned ("nodes") on the
    /// broker, below `<name>/status/nodes/` and `<name>/set/nodes/`. A node is shown unless
    /// its own settings switch that off. With `false` no node is shown and what an earlier
    /// run left on the broker is deleted. Without effect in bridge mode.
    #[serde(default = "default_true")]
    pub mirror_nodes: bool,
    /// Announce the nodes that are shown on the broker to Home Assistant: one retained
    /// discovery message per node on `<ha_prefix>/device/<id>/config`, and one for matter-rs
    /// itself where it takes updates of itself (`[self_update] enabled = true`). Off by
    /// default; with `false` the messages of an earlier run are deleted. The ids carry `name`
    /// with every character other than letters, digits, `-` and `_` turned into `_`: two
    /// adapters on one broker with one `ha_prefix` whose names give the same id are refused
    /// when at least one of them has this on.
    #[serde(default)]
    pub ha_discovery: bool,
    /// The discovery prefix of Home Assistant. Must not be empty, begin or end with `/`, or
    /// contain `+` or `#`.
    #[serde(default = "default_ha_prefix")]
    #[schemars(length(min = 1))]
    pub ha_prefix: String,
    /// Seconds between keep-alive pings when nothing else is sent; `0` switches them off.
    #[serde(default = "default_keep_alive")]
    pub keep_alive: u16,
    /// Seconds between two messages with the statistics of the service (memory, processor use,
    /// uptime, counts of fabrics, endpoints, nodes and adapters), one retained JSON object on
    /// `<name>/maintenance/stats`. `0` switches them off and deletes the message of an earlier
    /// run. The fields are listed in `doc/mqtt.md`.
    #[serde(default = "default_stats_interval")]
    pub stats_interval: u32,
    /// How the adapter reconnects after the broker connection was lost.
    #[serde(default)]
    pub reconnect: Reconnect,
}

/// Reconnect delays after a lost broker connection: the delay starts at `initial`, doubles with
/// every failed attempt and never exceeds `max`. A successful connection resets it.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Reconnect {
    /// The delay before the first reconnect attempt, in seconds.
    #[serde(default = "default_reconnect_initial")]
    #[schemars(range(min = 0.01))]
    pub initial: f64,
    /// The longest delay between two attempts, in seconds.
    #[serde(default = "default_reconnect_max")]
    #[schemars(range(min = 0.01))]
    pub max: f64,
}

impl Default for Reconnect {
    fn default() -> Self {
        Self {
            initial: DEFAULT_RECONNECT_INITIAL,
            max: DEFAULT_RECONNECT_MAX,
        }
    }
}

impl Eq for Reconnect {}

fn default_name() -> String {
    String::from(DEFAULT_NAME)
}

fn default_ha_prefix() -> String {
    String::from(DEFAULT_HA_PREFIX)
}

const fn default_true() -> bool {
    true
}

const fn default_keep_alive() -> u16 {
    DEFAULT_KEEP_ALIVE
}

const fn default_stats_interval() -> u32 {
    DEFAULT_STATS_INTERVAL
}

const fn default_reconnect_initial() -> f64 {
    DEFAULT_RECONNECT_INITIAL
}

const fn default_reconnect_max() -> f64 {
    DEFAULT_RECONNECT_MAX
}

/// A text secret as the configuration file writes it: the text itself, or where to read it.
///
/// The configuration loader resolves the `env` and `file` forms into [`SecretText::Plain`]
/// before the adapter sees the configuration; the adapter's factory refuses a configuration
/// whose password is still unresolved. The `Debug` output never shows the text.
#[derive(Clone, PartialEq, Eq)]
pub enum SecretText {
    /// The text itself.
    Plain(Secret<String>),
    /// The name of an environment variable that holds the text.
    Env(String),
    /// The path of a file that holds the text; surrounding whitespace is ignored.
    File(PathBuf),
}

impl SecretText {
    /// The resolved text, or `None` for a source that the loader has not resolved yet.
    #[must_use]
    pub fn plain(&self) -> Option<&Secret<String>> {
        match self {
            Self::Plain(secret) => Some(secret),
            Self::Env(_) | Self::File(_) => None,
        }
    }
}

impl fmt::Debug for SecretText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plain(secret) => f.debug_tuple("Plain").field(secret).finish(),
            Self::Env(name) => f.debug_tuple("Env").field(name).finish(),
            Self::File(path) => f.debug_tuple("File").field(path).finish(),
        }
    }
}

/// The three forms of a secret in the file.
#[derive(Deserialize)]
#[serde(untagged)]
enum SecretForm {
    Plain(String),
    Env(EnvSource),
    File(FileSource),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvSource {
    env: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileSource {
    file: PathBuf,
}

impl<'de> Deserialize<'de> for SecretText {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match SecretForm::deserialize(deserializer)? {
            SecretForm::Plain(text) => Self::Plain(Secret::new(text)),
            SecretForm::Env(EnvSource { env }) => Self::Env(env),
            SecretForm::File(FileSource { file }) => Self::File(file),
        })
    }
}

impl JsonSchema for SecretText {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SecretText".into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "A secret text: the text itself, `{ env = \"NAME\" }` to read it from \
                            an environment variable, or `{ file = \"PATH\" }` to read it from a \
                            file (surrounding whitespace is ignored).",
            "anyOf": [
                { "type": "string" },
                {
                    "type": "object",
                    "properties": {
                        "env": {
                            "type": "string",
                            "description": "Name of the environment variable that holds the secret."
                        }
                    },
                    "required": ["env"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {
                        "file": {
                            "type": "string",
                            "description": "Path of the file that holds the secret. A relative \
                                            path is relative to the directory of the \
                                            configuration file."
                        }
                    },
                    "required": ["file"],
                    "additionalProperties": false
                }
            ]
        })
    }
}

/// A problem with a configuration that parsed: the key it concerns (as spelled in the file) and
/// what is wrong. The message never repeats a value from the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigIssue {
    /// The key of the `[adapters.<id>]` table, for example `url`.
    pub key: &'static str,
    /// What is wrong.
    pub message: String,
}

impl fmt::Display for ConfigIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}`: {}", self.key, self.message)
    }
}

impl Config {
    /// The checks the schema cannot express. Empty when the configuration is usable.
    #[must_use]
    pub fn check(&self) -> Vec<ConfigIssue> {
        let mut issues = Vec::new();
        let issue = |key, message: String| ConfigIssue { key, message };
        let tls = match BrokerUrl::parse(&self.url) {
            Ok(url) => Some(url.tls),
            Err(error) => {
                issues.push(issue("url", error.to_string()));
                None
            }
        };
        self.check_tls(tls, TLS_BUILT, &mut issues);
        if let Err(reason) = check_topic_level(&self.name) {
            issues.push(issue("name", format!("the instance name {reason}")));
        }
        if let Err(reason) = check_topic_prefix(&self.ha_prefix) {
            issues.push(issue("ha_prefix", String::from(reason)));
        }
        if self.client_id.as_deref().is_some_and(str::is_empty) {
            issues.push(issue("client_id", String::from("must not be empty")));
        }
        if self.username.as_deref().is_some_and(str::is_empty) {
            issues.push(issue("username", String::from("must not be empty")));
        }
        if !(self.reconnect.initial > 0.0 && self.reconnect.initial.is_finite()) {
            issues.push(issue(
                "reconnect",
                String::from("`initial` must be a positive number of seconds"),
            ));
        }
        if !(self.reconnect.max > 0.0 && self.reconnect.max.is_finite()) {
            issues.push(issue(
                "reconnect",
                String::from("`max` must be a positive number of seconds"),
            ));
        } else if self.reconnect.initial > self.reconnect.max {
            issues.push(issue(
                "reconnect",
                String::from("`initial` must not exceed `max`"),
            ));
        }
        issues
    }

    /// The TLS checks: `url_tls` is whether the URL asks for TLS (`None` for an unusable URL),
    /// `built` whether this build has TLS. Without TLS, `mqtts://` and `tls_ca` are refused with
    /// the feature's name, never served over plain MQTT; with it, `tls_ca` needs `mqtts://` and
    /// an absolute path.
    fn check_tls(&self, url_tls: Option<bool>, built: bool, issues: &mut Vec<ConfigIssue>) {
        let issue = |key, message: &str| ConfigIssue {
            key,
            message: String::from(message),
        };
        if !built {
            if url_tls == Some(true) {
                issues.push(issue(
                    "url",
                    "`mqtts://` needs TLS, which this build does not include (Cargo feature \
                     `mqtt-tls`); use `mqtt://`",
                ));
            }
            if self.tls_ca.is_some() {
                issues.push(issue(
                    "tls_ca",
                    "TLS is not included in this build (Cargo feature `mqtt-tls`); remove the \
                     key",
                ));
            }
            return;
        }
        let Some(path) = &self.tls_ca else {
            return;
        };
        if url_tls == Some(false) {
            issues.push(issue(
                "tls_ca",
                "is only used with TLS; write the broker URL as `mqtts://` or remove the key",
            ));
        }
        if path.as_os_str().is_empty() {
            issues.push(issue("tls_ca", "must not be empty"));
        } else if !path.is_absolute() {
            issues.push(issue(
                "tls_ca",
                "must be an absolute path to the CA certificate file",
            ));
        }
    }

    /// Whether this instance and `other` would use the same Home Assistant discovery ids on
    /// the same broker and prefix while at least one of them announces: two that announce
    /// overwrite each other's messages, and one that does not still deletes the retained
    /// messages that carry its ids, so it removes the other's. The broker is the URL's host
    /// and port as written: two names for one host are not seen. Never `true` for an unusable
    /// URL.
    #[must_use]
    pub fn discovery_collides(&self, other: &Self) -> bool {
        let broker = |config: &Self| {
            BrokerUrl::parse(&config.url).ok().map(|url| {
                let host = url.host.parse::<IpAddr>().map_or_else(
                    |_| url.host.trim_end_matches('.').to_ascii_lowercase(),
                    |address| address.to_string(),
                );
                (host, url.port)
            })
        };
        // The id of any node stands for all of them: only the instance name varies.
        let id = |config: &Self| discovery_id(&config.name, 0);
        (self.ha_discovery || other.ha_discovery)
            && self.ha_prefix == other.ha_prefix
            && id(self) == id(other)
            && broker(self).is_some_and(|own| broker(other) == Some(own))
    }

    /// The client id: the configured one, or `matter-rs-<instance>`.
    #[must_use]
    pub fn client_id(&self, instance: &str) -> String {
        self.client_id
            .clone()
            .unwrap_or_else(|| format!("matter-rs-{instance}"))
    }
}

/// Checks that `text` is usable as one topic level (and so as an instance or item name).
pub(crate) fn check_topic_level(text: &str) -> Result<(), &'static str> {
    if text.is_empty() {
        return Err("must not be empty");
    }
    if text.contains(['/', '+', '#']) {
        return Err("must not contain `/`, `+` or `#`");
    }
    if text.contains('\0') {
        return Err("must not contain a NUL character");
    }
    Ok(())
}

/// Checks a topic prefix of one or more levels.
fn check_topic_prefix(text: &str) -> Result<(), &'static str> {
    if text.is_empty() {
        return Err("must not be empty");
    }
    if text.starts_with('/') || text.ends_with('/') {
        return Err("must not begin or end with `/`");
    }
    if text.contains(['+', '#']) {
        return Err("must not contain `+` or `#`");
    }
    if text.contains('\0') {
        return Err("must not contain a NUL character");
    }
    Ok(())
}

/// A broker URL, parsed. Its [`Display`](fmt::Display) output carries no credentials, so it can
/// be logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerUrl {
    /// Whether the URL asks for TLS (`mqtts://`).
    pub tls: bool,
    /// The host name or address, without brackets around an IPv6 address.
    pub host: String,
    /// The port.
    pub port: u16,
    /// The user name from the URL's `user:password@` part.
    pub username: Option<String>,
    /// The password from the URL's `user:password@` part.
    pub password: Option<Secret<String>>,
}

/// Why a broker URL is not usable; carried by [`Error::Url`]. The texts never repeat the URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UrlProblem {
    /// The URL has no `mqtt://` or `mqtts://` scheme.
    Scheme,
    /// The URL has no host.
    Host,
    /// The port is not a number from 1 to 65535.
    Port,
    /// The URL carries a path or a query.
    Path,
    /// The `user:password@` part is not valid percent-encoded text.
    Credentials,
}

impl fmt::Display for UrlProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Scheme => "must start with `mqtt://` or `mqtts://`",
            Self::Host => "has no host",
            Self::Port => "has an invalid port; use a number from 1 to 65535",
            Self::Path => "must not carry a path or a query",
            Self::Credentials => "has invalid percent-encoding in its `user:password@` part",
        })
    }
}

impl BrokerUrl {
    /// Parses `mqtt://[user[:password]@]host[:port]` and the `mqtts://` form.
    ///
    /// # Errors
    ///
    /// [`Error::Url`] for anything else; it names the part, never the text.
    pub fn parse(text: &str) -> Result<Self, Error> {
        Self::parse_inner(text).map_err(Error::Url)
    }

    fn parse_inner(text: &str) -> Result<Self, UrlProblem> {
        let text = text.trim();
        let (scheme, rest) = text.split_once("://").ok_or(UrlProblem::Scheme)?;
        let tls = match scheme.to_ascii_lowercase().as_str() {
            "mqtt" | "tcp" => false,
            "mqtts" | "ssl" => true,
            _ => return Err(UrlProblem::Scheme),
        };
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(authority_end);
        if !(tail.is_empty() || tail == "/") {
            return Err(UrlProblem::Path);
        }
        let (credentials, host_port) = match authority.rfind('@') {
            Some(at) => (Some(&authority[..at]), &authority[at + 1..]),
            None => (None, authority),
        };
        let (username, password) = match credentials {
            None => (None, None),
            Some(credentials) => {
                let (user, password) = match credentials.split_once(':') {
                    Some((user, password)) => (user, Some(password)),
                    None => (credentials, None),
                };
                let user = percent_decode(user).ok_or(UrlProblem::Credentials)?;
                let password = password
                    .map(|password| percent_decode(password).ok_or(UrlProblem::Credentials))
                    .transpose()?;
                (
                    (!user.is_empty()).then_some(user),
                    password.map(Secret::new),
                )
            }
        };
        let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
            let (host, after) = rest.split_once(']').ok_or(UrlProblem::Host)?;
            let port = match after {
                "" => None,
                port => Some(port.strip_prefix(':').ok_or(UrlProblem::Port)?),
            };
            (host, port)
        } else {
            match host_port.rsplit_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (host_port, None),
            }
        };
        if host.is_empty() {
            return Err(UrlProblem::Host);
        }
        let port = match port {
            None => {
                if tls {
                    DEFAULT_TLS_PORT
                } else {
                    DEFAULT_PORT
                }
            }
            Some(port) => port
                .parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or(UrlProblem::Port)?,
        };
        Ok(Self {
            tls,
            host: host.to_owned(),
            port,
            username,
            password,
        })
    }
}

impl fmt::Display for BrokerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scheme = if self.tls { "mqtts" } else { "mqtt" };
        if self.host.contains(':') {
            write!(f, "{scheme}://[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{scheme}://{}:{}", self.host, self.port)
        }
    }
}

/// Decodes `%XX` escapes; `None` for a malformed escape or invalid UTF-8.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            let hex = core::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use matter_rs_engine::{REDACTED, Secret};

    use super::{BrokerUrl, Config, ConfigIssue, SecretText, UrlProblem, check_topic_level};
    use crate::error::Error;

    fn config(text: &str) -> Config {
        toml::from_str(text).expect("the section parses")
    }

    #[test]
    fn defaults_are_the_decided_ones() {
        let config = config("url = \"mqtt://broker.local\"\n");
        assert_eq!(config.name, "matter");
        assert_eq!(config.keep_alive, 30);
        assert!(config.json_payloads);
        assert!(!config.set_json);
        assert_eq!(config.reconnect.initial, 1.0);
        assert_eq!(config.reconnect.max, 60.0);
        assert_eq!(config.client_id("home"), "matter-rs-home");
        assert!(config.check().is_empty(), "{:?}", config.check());
    }

    #[test]
    fn the_statistics_interval_is_a_minute_unless_set() {
        assert_eq!(config("url = \"mqtt://b\"\n").stats_interval, 60);
        for seconds in [0, 1, 3600] {
            let set = config(&format!("url = \"mqtt://b\"\nstats_interval = {seconds}\n"));
            assert_eq!(set.stats_interval, seconds);
            assert!(set.check().is_empty(), "{:?}", set.check());
        }
        for bad in ["-1", "1.5", "\"60\"", "4294967296"] {
            let text = format!("url = \"mqtt://b\"\nstats_interval = {bad}\n");
            assert!(toml::from_str::<Config>(&text).is_err(), "{bad}");
        }
    }

    #[test]
    fn discovery_collides_only_with_the_same_ids_broker_and_prefix() {
        let announcing = |url: &str, name: &str, rest: &str| {
            config(&format!(
                "url = \"{url}\"\nname = \"{name}\"\nha_discovery = true\n{rest}"
            ))
        };
        let first = announcing("mqtt://broker.local", "a.b", "");
        for same in [
            announcing("mqtt://broker.local", "a_b", ""),
            announcing("mqtt://broker.local", "a.b", ""),
            announcing("mqtt://user:secret@Broker.Local.:1883/", "a b", ""),
            announcing(
                "tcp://broker.local",
                "a_b",
                "ha_prefix = \"homeassistant\"\n",
            ),
        ] {
            assert!(first.discovery_collides(&same), "{same:?}");
            assert!(same.discovery_collides(&first), "{same:?}");
        }
        for other in [
            announcing("mqtt://broker.local", "a-b", ""),
            announcing("mqtt://broker.local", "A_b", ""),
            announcing("mqtt://other.local", "a_b", ""),
            announcing("mqtt://broker.local:1884", "a_b", ""),
            announcing("mqtt://broker.local", "a_b", "ha_prefix = \"ha\"\n"),
            announcing("http://broker.local", "a_b", ""),
        ] {
            assert!(!first.discovery_collides(&other), "{other:?}");
            assert!(!other.discovery_collides(&first), "{other:?}");
        }
        // One side that announces is enough; two that do not have nothing to lose.
        let silent = config("url = \"mqtt://broker.local\"\nname = \"a_b\"\n");
        assert!(first.discovery_collides(&silent));
        assert!(silent.discovery_collides(&first));
        let also_silent = config("url = \"mqtt://broker.local\"\nname = \"a.b\"\n");
        assert!(!silent.discovery_collides(&also_silent));
        let written = announcing("mqtt://[::1]", "a_b", "");
        assert!(written.discovery_collides(&announcing("mqtt://[0:0:0:0:0:0:0:1]", "a_b", "")));
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let error = toml::from_str::<Config>("url = \"mqtt://b\"\nqos = 1\n").unwrap_err();
        assert!(error.to_string().contains("qos"), "{error}");
    }

    #[test]
    fn password_forms_parse_and_never_print() {
        let plain = config("url = \"mqtt://b\"\npassword = \"hunter2\"\n");
        let text = format!("{plain:?}");
        assert!(text.contains(REDACTED), "{text}");
        assert!(!text.contains("hunter2"), "{text}");
        assert_eq!(
            plain.password.as_ref().and_then(SecretText::plain),
            Some(&Secret::new(String::from("hunter2")))
        );

        let env = config("url = \"mqtt://b\"\npassword = { env = \"MQTT_PASSWORD\" }\n");
        assert_eq!(env.password, Some(SecretText::Env("MQTT_PASSWORD".into())));
        assert!(env.password.as_ref().unwrap().plain().is_none());

        let file = config("url = \"mqtt://b\"\npassword = { file = \"/run/secret\" }\n");
        assert_eq!(file.password, Some(SecretText::File("/run/secret".into())));

        let error = toml::from_str::<Config>("url = \"mqtt://b\"\npassword = { envv = \"X\" }\n");
        assert!(error.is_err());
    }

    #[test]
    fn checks_report_url_name_tls_and_reconnect() {
        let config = config(
            "url = \"ftp://b\"\nname = \"a/b\"\ntls_ca = \"ca.pem\"\nreconnect = { initial = 5, max = 1 }\n",
        );
        let keys: Vec<&str> = config.check().iter().map(|issue| issue.key).collect();
        // Both builds report the relative `tls_ca`: one because TLS is missing, the other
        // because the path is relative.
        assert_eq!(keys, ["url", "tls_ca", "name", "reconnect"]);
    }

    #[test]
    fn nodes_are_mirrored_and_not_announced_unless_the_configuration_says_so() {
        let plain = config("url = \"mqtt://b\"\n");
        assert!(plain.mirror_nodes);
        assert!(!plain.ha_discovery);
        assert_eq!(plain.ha_prefix, "homeassistant");

        let set = config(
            "url = \"mqtt://b\"\nmirror_nodes = false\nha_discovery = true\nha_prefix = \"ha/main\"\n",
        );
        assert!(!set.mirror_nodes);
        assert!(set.ha_discovery);
        assert!(set.check().is_empty(), "{:?}", set.check());

        for prefix in ["", "/ha", "ha/", "ha/+", "#"] {
            let bad = config(&format!("url = \"mqtt://b\"\nha_prefix = \"{prefix}\"\n"));
            let keys: Vec<&str> = bad.check().iter().map(|issue| issue.key).collect();
            assert_eq!(keys, ["ha_prefix"], "{prefix}");
        }
    }

    /// The TLS checks of `config` as a build with or without TLS makes them.
    fn tls_issues(config: &Config, built: bool) -> Vec<ConfigIssue> {
        let url_tls = BrokerUrl::parse(&config.url).ok().map(|url| url.tls);
        let mut issues = Vec::new();
        config.check_tls(url_tls, built, &mut issues);
        issues
    }

    #[test]
    fn this_build_checks_tls_as_its_feature_says() {
        assert_eq!(super::TLS_BUILT, cfg!(feature = "tls"));
        let tls = config("url = \"mqtts://b\"\n");
        assert_eq!(
            tls.check().is_empty(),
            super::TLS_BUILT,
            "{:?}",
            tls.check()
        );
    }

    #[test]
    fn plain_urls_pass_the_checks() {
        for url in [
            "mqtt://broker.local",
            "tcp://broker.local:1884",
            "MQTT://10.0.0.5",
            "mqtt://me:secret@[fd00::1]:1883/",
        ] {
            let config = config(&format!("url = \"{url}\"\n"));
            assert!(config.check().is_empty(), "{url}: {:?}", config.check());
        }
    }

    #[test]
    fn tls_is_refused_by_a_build_without_tls() {
        for url in ["mqtts://broker.local", "ssl://broker.local:8883"] {
            let issues = tls_issues(&config(&format!("url = \"{url}\"\n")), false);
            assert_eq!(issues.len(), 1, "{url}: {issues:?}");
            assert_eq!(issues[0].key, "url");
            assert!(issues[0].message.contains("TLS"), "{issues:?}");
            assert!(issues[0].message.contains("`mqtt-tls`"), "{issues:?}");
        }
        let issues = tls_issues(
            &config("url = \"mqtt://b\"\ntls_ca = \"/etc/ca.pem\"\n"),
            false,
        );
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].key, "tls_ca");
        assert!(issues[0].message.contains("TLS"), "{issues:?}");
        assert!(issues[0].message.contains("`mqtt-tls`"), "{issues:?}");
        // A plain URL is not affected by the missing feature.
        assert!(tls_issues(&config("url = \"mqtt://b\"\n"), false).is_empty());
    }

    #[test]
    fn tls_is_accepted_by_a_build_with_tls() {
        let ca = if cfg!(windows) {
            "C:/ca/broker.pem"
        } else {
            "/etc/ca/broker.pem"
        };
        for text in [
            String::from("url = \"mqtts://broker.local\"\n"),
            String::from("url = \"ssl://broker.local:8884\"\n"),
            format!("url = \"mqtts://broker.local\"\ntls_ca = \"{ca}\"\n"),
        ] {
            let issues = tls_issues(&config(&text), true);
            assert!(issues.is_empty(), "{text}: {issues:?}");
        }
        assert!(tls_issues(&config("url = \"mqtt://b\"\n"), true).is_empty());
    }

    #[test]
    fn tls_ca_needs_mqtts_and_an_absolute_path() {
        let ca = if cfg!(windows) {
            "C:/ca/broker.pem"
        } else {
            "/etc/ca/broker.pem"
        };
        let issues = tls_issues(
            &config(&format!("url = \"mqtt://b\"\ntls_ca = \"{ca}\"\n")),
            true,
        );
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].key, "tls_ca");
        assert!(issues[0].message.contains("`mqtts://`"), "{issues:?}");

        let issues = tls_issues(&config("url = \"mqtts://b\"\ntls_ca = \"ca.pem\"\n"), true);
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].message.contains("absolute"), "{issues:?}");
        let issues = tls_issues(&config("url = \"mqtts://b\"\ntls_ca = \"\"\n"), true);
        assert!(issues[0].message.contains("empty"), "{issues:?}");
    }

    #[test]
    fn urls_parse_with_defaults_credentials_and_ipv6() {
        let url = BrokerUrl::parse("mqtt://broker.local").unwrap();
        assert_eq!(
            (url.host.as_str(), url.port, url.tls),
            ("broker.local", 1883, false)
        );
        assert_eq!(url.to_string(), "mqtt://broker.local:1883");

        let url = BrokerUrl::parse("mqtts://broker.local/").unwrap();
        assert_eq!((url.port, url.tls), (8883, true));

        let url = BrokerUrl::parse("mqtt://me:p%40ss@10.0.0.5:1884").unwrap();
        assert_eq!(url.username.as_deref(), Some("me"));
        assert_eq!(url.password, Some(Secret::new(String::from("p@ss"))));
        assert_eq!(url.to_string(), "mqtt://10.0.0.5:1884");
        assert!(!format!("{url:?}").contains("p@ss"));

        let url = BrokerUrl::parse("mqtt://[fd00::1]:1883").unwrap();
        assert_eq!(url.host, "fd00::1");
        assert_eq!(url.to_string(), "mqtt://[fd00::1]:1883");
        let url = BrokerUrl::parse("tcp://[fd00::1]").unwrap();
        assert_eq!(url.port, 1883);
    }

    #[test]
    fn bad_urls_name_the_part() {
        assert_eq!(
            BrokerUrl::parse("broker.local"),
            Err(Error::Url(UrlProblem::Scheme))
        );
        assert_eq!(
            BrokerUrl::parse("http://broker"),
            Err(Error::Url(UrlProblem::Scheme))
        );
        assert_eq!(
            BrokerUrl::parse("mqtt://"),
            Err(Error::Url(UrlProblem::Host))
        );
        assert_eq!(
            BrokerUrl::parse("mqtt://user@"),
            Err(Error::Url(UrlProblem::Host))
        );
        assert_eq!(
            BrokerUrl::parse("mqtt://b:0"),
            Err(Error::Url(UrlProblem::Port))
        );
        assert_eq!(
            BrokerUrl::parse("mqtt://b:99999"),
            Err(Error::Url(UrlProblem::Port))
        );
        assert_eq!(
            BrokerUrl::parse("mqtt://b:x"),
            Err(Error::Url(UrlProblem::Port))
        );
        assert_eq!(
            BrokerUrl::parse("mqtt://b/topic"),
            Err(Error::Url(UrlProblem::Path))
        );
        assert_eq!(
            BrokerUrl::parse("mqtt://b?x=1"),
            Err(Error::Url(UrlProblem::Path))
        );
        assert_eq!(
            BrokerUrl::parse("mqtt://u:p%zz@b"),
            Err(Error::Url(UrlProblem::Credentials))
        );
        assert_eq!(
            BrokerUrl::parse("mqtt://[fd00::1"),
            Err(Error::Url(UrlProblem::Host))
        );
        assert_eq!(
            BrokerUrl::parse("mqtt://[fd00::1]x"),
            Err(Error::Url(UrlProblem::Port))
        );
    }

    #[test]
    fn topic_levels_are_checked() {
        assert!(check_topic_level("matter").is_ok());
        assert!(check_topic_level("").is_err());
        assert!(check_topic_level("a/b").is_err());
        assert!(check_topic_level("a+").is_err());
        assert!(check_topic_level("#").is_err());
    }

    #[test]
    fn garbage_urls_never_panic() {
        for text in [
            "",
            "://",
            "mqtt:/",
            "mqtt://@",
            "mqtt://:@",
            "mqtt://[",
            "mqtt://]",
            "mqtt://[]",
            "mqtt://a:b:c",
            "mqtt://%",
            "mqtt://%2@h",
            "mqtt://\u{0}",
            "MQTT://H:1",
        ] {
            let _ = BrokerUrl::parse(text);
        }
    }
}
