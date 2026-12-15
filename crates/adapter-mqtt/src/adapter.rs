//! The adapter: one broker connection, the bridge's own mqtt-smarthome items, and the mapped
//! devices in both directions.
//!
//! The run has two tasks. The network task owns the rumqttc event loop: it connects, hands
//! every event over a channel and, after a lost connection, waits with exponential backoff
//! before the next attempt. The adapter task does everything else: it adds the devices to the
//! bridge, routes incoming messages to attributes and reachability, turns device commands into
//! `set` messages, publishes the bridge's own state and answers the host's shutdown.
//!
//! Everything the run needs besides its configuration comes from the context: the device
//! definitions with their [`Mapping`] as settings, the node's identity for `info` and its
//! commissioning state for `connected` and `status/commissioning/...`.

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use matter_rs_adapter_api::{
    Adapter, AdapterContext, AdapterFactory, AdapterId, BoxFuture, DeviceDefinition as Definition,
    DeviceSettings, Error, Health, NodeIdentity, NodeStateWatch, PartDefinition as GenericPart,
};
use matter_rs_bridge::{
    Attribute, CommandEvent, DeviceCommand, DeviceHandle, InitialValues, PartIndex,
};
use matter_rs_engine::{Status, Value};
use rumqttc::{AsyncClient, Event, EventLoop, Incoming, LastWill, MqttOptions, Outgoing, QoS};
use serde_json::Value as Json;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;

use crate::attributes;
use crate::availability::Availability;
use crate::config::{BrokerUrl, Config, Reconnect, SecretText};
use crate::instance;
use crate::mapping::{self, DeviceDefinition, Mapping, ResolvedDevice};
use crate::payload;

/// The kind the configuration selects this adapter with.
pub const KIND: &str = "mqtt";

/// The adapter instance before it runs; also its factory.
///
/// [`build`](AdapterFactory::build) takes the instance's configuration only. The devices come
/// with the context when the instance runs: each [`DeviceDefinition`](Definition) of the
/// context carries the device's [`Mapping`] as its settings (see the conversion from the
/// configuration's [`mapping::DeviceDefinition`]).
pub struct MqttAdapter {
    instance: String,
    config: Config,
    url: BrokerUrl,
    /// The TLS client configuration for `mqtts://`, built when the instance is built.
    tls: Option<Tls>,
}

/// The TLS client configuration of an `mqtts://` instance.
#[cfg(feature = "tls")]
pub(crate) type Tls = std::sync::Arc<rustls::ClientConfig>;
/// A build without TLS never has a TLS configuration: its checks refuse `mqtts://`.
#[cfg(not(feature = "tls"))]
pub(crate) type Tls = core::convert::Infallible;

impl core::fmt::Debug for MqttAdapter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MqttAdapter")
            .field("instance", &self.instance)
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl AdapterFactory for MqttAdapter {
    const KIND: &'static str = KIND;
    type Config = Config;

    /// Builds an instance. Nothing connects before [`Adapter::run`]; for `mqtts://` the build
    /// reads the CA file `tls_ca` (or the system's root certificates), so that every start and
    /// every restart of the instance uses the file as it is then.
    ///
    /// # Errors
    ///
    /// [`Error::Config`] when the configuration is not usable: a bad URL, TLS in a build without
    /// it, an unusable CA file or no system root certificates, or an unresolved password.
    fn build(id: AdapterId, config: Config) -> Result<Box<dyn Adapter>, Error> {
        let url = check_config(&config)?;
        let tls = tls_config(&config, &url)?;
        Ok(Box::new(Self {
            instance: id.instance,
            config,
            url,
            tls,
        }))
    }
}

/// Checks the instance's configuration and returns its broker URL.
pub(crate) fn check_config(config: &Config) -> Result<BrokerUrl, Error> {
    let issues = config.check();
    if let Some(issue) = issues.first() {
        return Err(Error::Config(issue.to_string()));
    }
    let url = BrokerUrl::parse(&config.url).map_err(|error| Error::Config(error.to_string()))?;
    if matches!(
        config.password,
        Some(SecretText::Env(_) | SecretText::File(_))
    ) {
        return Err(Error::Config(String::from(
            "`password` must be resolved before the adapter is built; the configuration \
             loader resolves the `env` and `file` forms",
        )));
    }
    Ok(url)
}

/// The TLS client configuration of an `mqtts://` URL; `None` for `mqtt://`.
#[cfg(feature = "tls")]
pub(crate) fn tls_config(config: &Config, url: &BrokerUrl) -> Result<Option<Tls>, Error> {
    if !url.tls {
        return Ok(None);
    }
    crate::tls::client_config(config.tls_ca.as_deref())
        .map(Some)
        .map_err(Error::Config)
}

/// A build without TLS: [`Config::check`] has refused `mqtts://` already.
#[cfg(not(feature = "tls"))]
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn tls_config(_config: &Config, url: &BrokerUrl) -> Result<Option<Tls>, Error> {
    debug_assert!(!url.tls, "the checks refuse `mqtts://` without TLS");
    Ok(None)
}

/// The client options of an instance: those of [`connection_options`] with the instance's
/// client id, plus the packet size limit and the will.
fn mqtt_options(config: &Config, instance: &str, url: &BrokerUrl, tls: Option<Tls>) -> MqttOptions {
    let mut options = connection_options(config, config.client_id(instance), url, tls);
    options.set_max_packet_size(256 * 1024, 256 * 1024);
    options.set_last_will(LastWill::new(
        format!("{}/connected", config.name),
        "0",
        QoS::AtMostOnce,
        true,
    ));
    options
}

/// What every connection to the instance's broker shares: the broker address, the keep-alive,
/// a clean session, the credentials and, for `mqtts://`, the TLS transport. rumqttc checks the
/// broker's certificate against the broker address, so the URL's host is the server name.
pub(crate) fn connection_options(
    config: &Config,
    client_id: String,
    url: &BrokerUrl,
    tls: Option<Tls>,
) -> MqttOptions {
    let mut options = MqttOptions::new(client_id, url.host.clone(), url.port);
    options.set_keep_alive(Duration::from_secs(u64::from(config.keep_alive)));
    options.set_clean_session(true);
    let username = config.username.clone().or_else(|| url.username.clone());
    let password = config
        .password
        .as_ref()
        .and_then(SecretText::plain)
        .or(url.password.as_ref());
    if let Some(username) = username {
        options.set_credentials(
            username,
            password
                .map(|secret| secret.expose().clone())
                .unwrap_or_default(),
        );
    }
    #[cfg(feature = "tls")]
    if let Some(tls) = tls {
        options.set_transport(rumqttc::Transport::tls_with_config(
            rumqttc::TlsConfiguration::Rustls(tls),
        ));
    }
    #[cfg(not(feature = "tls"))]
    if let Some(never) = tls {
        match never {}
    }
    options
}

/// Resolves the device definitions of an instance with configuration `config` into what the
/// adapter serves. The adapter runs it at every start; the service runs it before the node
/// starts, so that an unusable mapping is a start-up error.
///
/// # Errors
///
/// [`Error::Config`] when a definition carries no [`Mapping`] as its settings, a mapping does
/// not fit its device, two devices have one key, or a device's source is the bridge's own
/// instance name.
pub fn resolve_devices(
    config: &Config,
    definitions: &[Definition],
) -> Result<Vec<ResolvedDevice>, Error> {
    let mut resolved = Vec::with_capacity(definitions.len());
    for generic in definitions {
        let definition = DeviceDefinition {
            key: generic.key.clone(),
            name: generic.name.clone(),
            parts: generic
                .parts
                .iter()
                .map(|part| mapping::PartDefinition {
                    kind: part.kind,
                    label: part.label.clone(),
                })
                .collect(),
            mapping: generic.settings.require::<Mapping>(&generic.key)?.clone(),
        };
        let device = mapping::resolve(&definition).map_err(|errors| {
            let texts: Vec<String> = errors.iter().map(ToString::to_string).collect();
            Error::Config(format!("device `{}`: {}", definition.key, texts.join("; ")))
        })?;
        if device.source.split('/').next() == Some(config.name.as_str()) {
            return Err(Error::Config(format!(
                "device `{}`: its source is the bridge's own instance name `{}`",
                definition.key, config.name
            )));
        }
        if resolved
            .iter()
            .any(|other: &ResolvedDevice| other.key() == device.key())
        {
            return Err(Error::Config(format!(
                "device `{}` is defined twice",
                definition.key
            )));
        }
        resolved.push(device);
    }
    Ok(resolved)
}

/// A device of the configuration as the adapter contract carries it: the mapping becomes the
/// definition's settings.
impl From<DeviceDefinition> for Definition {
    fn from(definition: DeviceDefinition) -> Self {
        Self {
            key: definition.key,
            name: definition.name,
            parts: definition
                .parts
                .into_iter()
                .map(|part| GenericPart {
                    kind: part.kind,
                    label: part.label,
                })
                .collect(),
            settings: DeviceSettings::new(definition.mapping),
        }
    }
}

impl Adapter for MqttAdapter {
    fn run(self: Box<Self>, ctx: AdapterContext) -> BoxFuture<'static, Result<(), Error>> {
        Box::pin(async move {
            let devices = resolve_devices(&self.config, &ctx.devices().definitions())?;
            let mut runner = Runner::start(*self, devices, ctx).await?;
            runner.serve().await
        })
    }
}

/// What the network task reports.
enum Net {
    /// An event of the MQTT event loop.
    Event(Event),
    /// The connection failed or was lost; the task retries after `retry_in`. `tls` marks a
    /// failure of the TLS layer (handshake, certificate), which is logged at every attempt.
    Lost {
        reason: String,
        retry_in: Duration,
        tls: bool,
    },
}

/// Where a subscribed topic leads.
#[derive(Debug, Clone, Copy)]
enum Route {
    /// The `connected` item of a source adapter.
    Connected,
    /// An availability topic of a source adapter or a device: the index of its watch.
    Availability(usize),
    /// The online item of a device.
    Online(usize),
    /// An attribute of a device: the device and the index of its item.
    Status(usize, usize),
}

/// An availability topic while the adapter runs. Devices that name the same topic with the
/// same payload map share one watch.
struct Watch {
    spec: Availability,
    /// What the topic said last; `None` before its first readable message and after the broker
    /// connection was lost.
    state: Option<bool>,
}

/// What says whether the source adapter of a device is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceCheck {
    /// The mqtt-smarthome `connected` item of the source, the default.
    Connected,
    /// The availability topic the mapping names instead: the index of its watch.
    Availability(usize),
}

/// One device while the adapter runs.
struct DeviceState {
    resolved: ResolvedDevice,
    handle: DeviceHandle,
    /// What says whether the device's source adapter is there.
    source: SourceCheck,
    /// The watch of the device's own availability topic, when the mapping has one.
    availability: Option<usize>,
    /// Per item: whether a value has arrived (fixed values count as arrived).
    seen: Vec<bool>,
    /// The online item's last value, when the mapping has one.
    online: Option<bool>,
    reachable: bool,
}

impl DeviceState {
    /// Whether the device should be reachable: its source adapter is there (`source_available`),
    /// its own availability topic (when configured) says so (`device_available`), its online
    /// item (when configured) says so, and every required attribute has a value.
    fn wants_reachable(&self, source_available: bool, device_available: bool) -> bool {
        source_available
            && device_available
            && (self.resolved.online_topic.is_none() || self.online == Some(true))
            && self
                .resolved
                .items
                .iter()
                .zip(&self.seen)
                .all(|(item, seen)| *seen || !item.required)
    }
}

struct Runner {
    ctx: AdapterContext,
    config: Config,
    url: BrokerUrl,
    identity: Option<NodeIdentity>,
    node_state: NodeStateWatch,
    client: AsyncClient,
    events: mpsc::Receiver<Net>,
    stop_network: watch::Sender<bool>,
    network: Option<JoinHandle<()>>,
    devices: Vec<DeviceState>,
    /// The keys of the configured devices the engine refused; the adapter runs without them.
    refused: Vec<String>,
    routes: HashMap<String, Vec<Route>>,
    /// The `connected` level of every source adapter, by its `connected` topic.
    sources: HashMap<String, Option<u8>>,
    /// The availability topics the mappings name, each once.
    watches: Vec<Watch>,
    /// The last value and `lc` of every status item the instance published.
    published: HashMap<String, (Json, u64)>,
    connected: bool,
    losses: u32,
    started: SystemTime,
}

impl Runner {
    async fn start(
        adapter: MqttAdapter,
        devices: Vec<ResolvedDevice>,
        ctx: AdapterContext,
    ) -> Result<Self, Error> {
        let MqttAdapter {
            instance,
            config,
            url,
            tls,
        } = adapter;
        let identity = ctx.node().identity();
        let node_state = ctx.node().state();

        let mut states = Vec::with_capacity(devices.len());
        let mut routes: HashMap<String, Vec<Route>> = HashMap::new();
        let mut sources = HashMap::new();
        let mut watches: Vec<Watch> = Vec::new();
        let configured = devices.len();
        let mut refused: Vec<String> = Vec::new();
        for resolved in devices {
            let mut initial = InitialValues::new().reachable(false);
            let mut seen = Vec::with_capacity(resolved.items.len());
            for item in &resolved.items {
                let value = item
                    .constant
                    .clone()
                    .unwrap_or_else(|| attributes::placeholder(item.attribute));
                initial = initial.with(item.part, item.attribute.attribute, value);
                seen.push(item.constant.is_some());
            }
            // One device the engine refuses (capacity, a duplicate key, a spec it cannot
            // serve) is reported and left out; the others are still bridged.
            let handle = match ctx.devices().add(resolved.spec.clone(), initial).await {
                Ok(handle) => handle,
                Err(error) => {
                    log::warn!(
                        "{}: device {} not added: {error}; the other devices are bridged",
                        ctx.instance(),
                        resolved.key()
                    );
                    refused.push(resolved.key().to_string());
                    continue;
                }
            };
            // The routes name the device by its position among the bridged ones.
            let index = states.len();
            for (item_index, item) in resolved.items.iter().enumerate() {
                if let Some(topic) = &item.status_topic {
                    routes
                        .entry(topic.clone())
                        .or_default()
                        .push(Route::Status(index, item_index));
                }
            }
            let mut watch = |spec: &Availability| {
                if let Some(known) = watches.iter().position(|watch| watch.spec == *spec) {
                    return known;
                }
                watches.push(Watch {
                    spec: spec.clone(),
                    state: None,
                });
                let added = watches.len() - 1;
                routes
                    .entry(spec.topic.clone())
                    .or_default()
                    .push(Route::Availability(added));
                added
            };
            let availability = resolved.availability.as_ref().map(&mut watch);
            let source = match &resolved.source_availability {
                Some(spec) => SourceCheck::Availability(watch(spec)),
                None => {
                    // The mqtt-smarthome default: the source's `connected` item.
                    routes
                        .entry(resolved.connected_topic.clone())
                        .or_default()
                        .push(Route::Connected);
                    sources.insert(resolved.connected_topic.clone(), None);
                    SourceCheck::Connected
                }
            };
            if let Some(topic) = &resolved.online_topic {
                routes
                    .entry(topic.clone())
                    .or_default()
                    .push(Route::Online(index));
            }
            log::info!(
                "{}: device {} ({} part(s)) added from {}",
                ctx.instance(),
                resolved.key(),
                resolved.spec.parts.len(),
                resolved.source
            );
            states.push(DeviceState {
                resolved,
                handle,
                source,
                availability,
                seen,
                online: None,
                reachable: false,
            });
        }
        if configured > 0 && states.is_empty() {
            // Nothing to bridge: a running adapter that serves no device would only look
            // healthy. The error is not retried, because the same devices fail again.
            return Err(Error::Config(format!(
                "none of the {configured} configured devices could be added ({})",
                refused.join(", ")
            )));
        }

        let options = mqtt_options(&config, &instance, &url, tls);
        let capacity = 128 + 4 * states.len() + routes.len();
        let (client, eventloop) = AsyncClient::new(options, capacity);
        let (events_tx, events) = mpsc::channel(256);
        let (stop_network, stop) = watch::channel(false);
        let network = tokio::spawn(network_task(
            eventloop,
            events_tx,
            stop,
            config.reconnect.clone(),
        ));
        log::info!(
            "{}: connecting to {url} as `{}`, instance name `{}`",
            ctx.instance(),
            config.client_id(&instance),
            config.name
        );
        Ok(Self {
            ctx,
            config,
            url,
            identity,
            node_state,
            client,
            events,
            stop_network,
            network: Some(network),
            devices: states,
            refused,
            routes,
            sources,
            watches,
            published: HashMap::new(),
            connected: false,
            losses: 0,
            started: SystemTime::now(),
        })
    }

    async fn serve(&mut self) -> Result<(), Error> {
        let mut shutdown = self.ctx.shutdown();
        let mut commands = self.ctx.commands();
        loop {
            tokio::select! {
                () = &mut shutdown => {
                    self.stop().await;
                    return Ok(());
                }
                net = self.events.recv() => match net {
                    None => {
                        return Err(Error::Internal(String::from("the MQTT network task ended")));
                    }
                    Some(Net::Event(event)) => self.on_event(event).await,
                    Some(Net::Lost { reason, retry_in, tls }) => {
                        self.on_lost(&reason, retry_in, tls).await;
                    }
                },
                command = commands.next() => match command {
                    None => {
                        self.stop().await;
                        return Ok(());
                    }
                    Some(command) => self.on_command(command).await,
                },
                _ = self.node_state.changed() => {
                    self.publish_node_state();
                    self.publish_connected();
                }
            }
        }
    }

    /// The instance's own topic below `<name>/`.
    fn topic(&self, suffix: &str) -> String {
        format!("{}/{suffix}", self.config.name)
    }

    /// Publishes with `QoS` 0, if connected. A full request queue drops the message with a log
    /// line; the next connect republishes every retained item anyway.
    fn publish(&self, topic: &str, payload: String, retain: bool) {
        if !self.connected {
            log::debug!(
                "{}: not connected, dropped mqtt > {topic} {payload}",
                self.ctx.instance()
            );
            return;
        }
        log::debug!("{}: mqtt > {topic} {payload}", self.ctx.instance());
        if let Err(error) = self
            .client
            .try_publish(topic, QoS::AtMostOnce, retain, payload)
        {
            log::warn!(
                "{}: cannot queue a publish to {topic}: {error}",
                self.ctx.instance()
            );
        }
    }

    /// Publishes a retained status item of the instance in the configured form, with `lc` kept
    /// from the last publish when the value did not change.
    fn publish_status(&mut self, topic: String, value: Json) {
        let now = instance::now_millis();
        let lc = match self.published.get(&topic) {
            Some((previous, lc)) if *previous == value => *lc,
            _ => now,
        };
        let text = if self.config.json_payloads {
            payload::encode_status(value.clone(), now, lc)
        } else {
            payload::encode_plain(&value)
        };
        self.published.insert(topic.clone(), (value, lc));
        self.publish(&topic, text, true);
    }

    fn publish_connected(&self) {
        let level = if self.node_state.current().is_some() {
            "2"
        } else {
            "1"
        };
        self.publish(&self.topic("connected"), String::from(level), true);
    }

    fn publish_info(&self) {
        let info = instance::info_document(
            env!("CARGO_PKG_VERSION"),
            instance::host_name().as_deref(),
            std::process::id(),
            self.started,
            self.identity,
        );
        self.publish(&self.topic("info"), info, true);
    }

    fn publish_node_state(&mut self) {
        let state = self.node_state.current().unwrap_or_default();
        self.publish_status(
            self.topic("status/commissioning/commissioned"),
            Json::Bool(state.commissioned),
        );
        self.publish_status(
            self.topic("status/commissioning/window_open"),
            Json::Bool(state.window_open),
        );
        self.publish_status(
            self.topic("status/commissioning/fabric_count"),
            Json::from(state.fabric_count),
        );
    }

    fn publish_reachable(&mut self, device: usize) {
        let key = self.devices[device].resolved.key().to_string();
        let reachable = self.devices[device].reachable;
        self.publish_status(
            self.topic(&format!("status/devices/{key}/reachable")),
            Json::Bool(reachable),
        );
    }

    async fn on_event(&mut self, event: Event) {
        match event {
            Event::Incoming(Incoming::ConnAck(_)) => self.on_connected(),
            Event::Incoming(Incoming::Publish(publish)) => {
                self.on_message(&publish.topic, &publish.payload).await;
            }
            Event::Incoming(Incoming::Disconnect) => {
                log::info!("{}: the broker closed the connection", self.ctx.instance());
            }
            Event::Incoming(_) | Event::Outgoing(_) => {}
        }
    }

    fn on_connected(&mut self) {
        self.connected = true;
        self.losses = 0;
        self.published.clear();
        log::info!("{}: connected to {}", self.ctx.instance(), self.url);
        self.ctx.set_health(if self.refused.is_empty() {
            Health::Healthy
        } else {
            Health::Degraded(format!("devices not added: {}", self.refused.join(", ")))
        });
        self.publish_connected();
        self.publish_info();
        self.publish_node_state();
        for device in 0..self.devices.len() {
            self.publish_reachable(device);
        }
        let topics: Vec<rumqttc::SubscribeFilter> = self
            .routes
            .keys()
            .map(|topic| rumqttc::SubscribeFilter::new(topic.clone(), QoS::AtMostOnce))
            .collect();
        if topics.is_empty() {
            return;
        }
        let count = topics.len();
        match self.client.try_subscribe_many(topics) {
            Ok(()) => log::info!("{}: subscribed to {count} topics", self.ctx.instance()),
            Err(error) => log::warn!(
                "{}: cannot queue the subscriptions: {error}",
                self.ctx.instance()
            ),
        }
    }

    /// A failed or lost connection. A TLS failure (unknown CA, wrong name, expired
    /// certificate) is logged at every attempt with the broker's host, because it does not
    /// heal without a change on one side; other failures are logged once and then at debug
    /// level. The messages never carry credentials: the URL's display has none.
    ///
    /// Without the broker nothing is known about an availability topic any more: its state is
    /// forgotten, and the devices that depend on one are unreachable until the topic has
    /// spoken again after the reconnect. Devices on the `connected` default keep their
    /// reachability, as they always did.
    async fn on_lost(&mut self, reason: &str, retry_in: Duration, tls: bool) {
        self.connected = false;
        self.losses += 1;
        let message = format!(
            "{}: connection to {} failed: {reason}; next attempt in {retry_in:?}",
            self.ctx.instance(),
            self.url
        );
        if tls || self.losses == 1 {
            log::warn!("{message}");
        } else {
            log::debug!("{message}");
        }
        let health = if tls {
            format!(
                "TLS connection to broker {} failed: {reason}",
                self.url.host
            )
        } else {
            format!("broker connection lost: {reason}")
        };
        self.ctx.set_health(Health::Degraded(health));
        if self.watches.iter().any(|watch| watch.state.is_some()) {
            for watch in &mut self.watches {
                watch.state = None;
            }
            for device in 0..self.devices.len() {
                self.update_reachable(device).await;
            }
        }
    }

    async fn on_message(&mut self, topic: &str, bytes: &[u8]) {
        log::debug!(
            "{}: mqtt < {topic} {}",
            self.ctx.instance(),
            String::from_utf8_lossy(&bytes[..bytes.len().min(200)])
        );
        let Some(routes) = self.routes.get(topic).cloned() else {
            log::debug!("{}: no route for topic {topic}", self.ctx.instance());
            return;
        };
        let parsed = payload::parse(bytes);
        for route in routes {
            match route {
                Route::Connected => {
                    let level = parsed
                        .as_ref()
                        .cloned()
                        .map(payload::unwrap_val)
                        .as_ref()
                        .and_then(payload::to_f64)
                        .filter(|level| (0.0..=2.0).contains(level))
                        .map(|level| level.round().clamp(0.0, 2.0));
                    // Within 0..=2 after the clamp above.
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let level = level.map(|level| level as u8);
                    self.sources.insert(topic.to_owned(), level);
                    let affected: Vec<usize> = self
                        .devices
                        .iter()
                        .enumerate()
                        .filter(|(_, device)| device.resolved.connected_topic == topic)
                        .map(|(index, _)| index)
                        .collect();
                    for device in affected {
                        self.update_reachable(device).await;
                    }
                }
                Route::Availability(watch) => {
                    let Some(available) = self.watches[watch].spec.read(bytes) else {
                        log::debug!(
                            "{}: payload on {topic} is not in the availability map; the state \
                             stays as it is",
                            self.ctx.instance()
                        );
                        continue;
                    };
                    if self.watches[watch].state == Some(available) {
                        continue;
                    }
                    self.watches[watch].state = Some(available);
                    let affected: Vec<usize> = self
                        .devices
                        .iter()
                        .enumerate()
                        .filter(|(_, device)| {
                            device.source == SourceCheck::Availability(watch)
                                || device.availability == Some(watch)
                        })
                        .map(|(index, _)| index)
                        .collect();
                    for device in affected {
                        self.update_reachable(device).await;
                    }
                }
                Route::Online(device) => {
                    let online = parsed
                        .as_ref()
                        .cloned()
                        .map(payload::unwrap_val)
                        .as_ref()
                        .and_then(payload::to_bool);
                    self.devices[device].online = online;
                    self.update_reachable(device).await;
                }
                Route::Status(device, item_index) => {
                    let state = &self.devices[device];
                    let item = &state.resolved.items[item_index];
                    let ty = item.attribute.value_type;
                    match item.transform.inbound(ty, parsed.clone()) {
                        Ok(value) => {
                            let (part, attribute) = (item.part, item.attribute.attribute);
                            if let Err(error) = state.handle.set(part, attribute, value).await {
                                log::warn!(
                                    "{}: {}: value from {topic} refused by the bridge: {error}",
                                    self.ctx.instance(),
                                    state.resolved.key()
                                );
                                continue;
                            }
                            self.devices[device].seen[item_index] = true;
                            self.update_reachable(device).await;
                        }
                        Err(rejected) => log::debug!(
                            "{}: {}: payload on {topic} ignored: {rejected}",
                            self.ctx.instance(),
                            state.resolved.key()
                        ),
                    }
                }
            }
        }
    }

    async fn update_reachable(&mut self, device: usize) {
        let state = &self.devices[device];
        let available = |watch: usize| self.watches[watch].state == Some(true);
        let source_available = match state.source {
            SourceCheck::Connected => self
                .sources
                .get(&state.resolved.connected_topic)
                .copied()
                .flatten()
                .is_some_and(|level| level >= 2),
            SourceCheck::Availability(watch) => available(watch),
        };
        let device_available = state.availability.is_none_or(available);
        let wanted = state.wants_reachable(source_available, device_available);
        if wanted == state.reachable {
            return;
        }
        if let Err(error) = state.handle.set_reachable(wanted).await {
            log::warn!(
                "{}: {}: cannot set reachable: {error}",
                self.ctx.instance(),
                state.resolved.key()
            );
            return;
        }
        log::info!(
            "{}: device {} is {}",
            self.ctx.instance(),
            state.resolved.key(),
            if wanted { "reachable" } else { "unreachable" }
        );
        self.devices[device].reachable = wanted;
        self.publish_reachable(device);
    }

    async fn on_command(&mut self, command: CommandEvent) {
        let Some(device) = self
            .devices
            .iter()
            .position(|device| device.resolved.key() == &command.key)
        else {
            log::debug!(
                "{}: command for unknown device {} dropped",
                self.ctx.instance(),
                command.key
            );
            return;
        };
        let part = command.part.unwrap_or(0);
        match command.command {
            DeviceCommand::SetOnOff { on } => {
                self.set_item(device, part, "on-off", Value::Bool(on));
            }
            DeviceCommand::SetLevel { level, on_off, .. } => {
                self.set_item(device, part, "level", Value::U8(level));
                if let Some(on) = on_off {
                    self.set_item(device, part, "on-off", Value::Bool(on));
                }
            }
            DeviceCommand::SetColorTemperature { mireds, .. } => {
                self.set_item(device, part, "color-temperature", Value::U16(mireds));
            }
            DeviceCommand::SetHue { hue, .. } => self.set_item(device, part, "hue", Value::U8(hue)),
            DeviceCommand::SetSaturation { saturation, .. } => {
                self.set_item(device, part, "saturation", Value::U8(saturation));
            }
            DeviceCommand::SetHueAndSaturation {
                hue, saturation, ..
            } => {
                self.set_item(device, part, "hue", Value::U8(hue));
                self.set_item(device, part, "saturation", Value::U8(saturation));
            }
            DeviceCommand::SetColorXy { x, y, .. } => {
                self.set_item(device, part, "color-x", Value::U16(x));
                self.set_item(device, part, "color-y", Value::U16(y));
            }
            DeviceCommand::Rename(label) => {
                let state = &self.devices[device];
                match state.resolved.rename_topic.clone() {
                    Some(topic) => {
                        let text = if self.config.set_json {
                            payload::encode_val(Json::String(label))
                        } else {
                            label
                        };
                        self.publish(&topic, text, false);
                    }
                    None => log::debug!(
                        "{}: {} renamed to {label}; the mapping names no topic for `name`",
                        self.ctx.instance(),
                        state.resolved.key()
                    ),
                }
            }
            DeviceCommand::Written { attribute, value } => {
                self.set_attribute(device, part, attribute, value);
            }
            DeviceCommand::Identify { .. } | DeviceCommand::TriggerEffect { .. } => {
                log::debug!(
                    "{}: {}: identify is not mapped to MQTT",
                    self.ctx.instance(),
                    self.devices[device].resolved.key()
                );
            }
            DeviceCommand::Raw { response, .. } => {
                let _ = response.fail(Status::UnsupportedCommand).await;
            }
            DeviceCommand::Write { response, .. } => {
                let _ = response.fail(Status::UnsupportedWrite).await;
            }
            _ => {}
        }
    }

    /// Publishes a `set` for the attribute `name` of a part.
    fn set_item(&self, device: usize, part: PartIndex, name: &str, value: Value) {
        let state = &self.devices[device];
        let Some(item) = state.resolved.item(part, name) else {
            log::debug!(
                "{}: {}: part {part} has no `{name}` item",
                self.ctx.instance(),
                state.resolved.key()
            );
            return;
        };
        self.publish_set(device, item, &value);
    }

    /// Publishes a `set` for a written attribute, when the mapping has an item for it.
    fn set_attribute(&self, device: usize, part: PartIndex, attribute: Attribute, value: Value) {
        let state = &self.devices[device];
        match state
            .resolved
            .items
            .iter()
            .find(|item| item.part == part && item.attribute.attribute == attribute)
        {
            Some(item) => self.publish_set(device, item, &value),
            None => log::debug!(
                "{}: {}: written attribute {attribute} is not mapped",
                self.ctx.instance(),
                state.resolved.key()
            ),
        }
    }

    fn publish_set(&self, device: usize, item: &mapping::ResolvedItem, value: &Value) {
        let key = self.devices[device].resolved.key();
        let Some(topic) = &item.set_topic else {
            log::debug!(
                "{}: {key}: `{}` has a fixed value, nothing to set",
                self.ctx.instance(),
                item.attribute.name
            );
            return;
        };
        let Some(wire) = item.transform.outbound(item.attribute.value_type, value) else {
            log::warn!(
                "{}: {key}: `{}` has no representation for {value:?} under its mapping",
                self.ctx.instance(),
                item.attribute.name
            );
            return;
        };
        let text = if self.config.set_json {
            payload::encode_val(wire)
        } else {
            payload::encode_plain(&wire)
        };
        self.publish(topic, text, false);
    }

    /// Says goodbye (`connected` = `0`), disconnects and stops the network task.
    async fn stop(&mut self) {
        log::info!("{}: stopping", self.ctx.instance());
        if self.connected {
            self.publish(&self.topic("connected"), String::from("0"), true);
            let _ = self.client.try_disconnect();
            let flushed = async {
                while let Some(net) = self.events.recv().await {
                    if matches!(net, Net::Event(Event::Outgoing(Outgoing::Disconnect)))
                        || matches!(net, Net::Lost { .. })
                    {
                        break;
                    }
                }
            };
            let _ = tokio::time::timeout(Duration::from_secs(2), flushed).await;
        }
        let _ = self.stop_network.send(true);
        if let Some(mut network) = self.network.take()
            && tokio::time::timeout(Duration::from_secs(1), &mut network)
                .await
                .is_err()
        {
            network.abort();
        }
        self.connected = false;
    }
}

/// Drives the MQTT event loop: every event goes to the adapter task; a failed or lost
/// connection is reported and retried with exponential backoff.
async fn network_task(
    mut eventloop: EventLoop,
    events: mpsc::Sender<Net>,
    mut stop: watch::Receiver<bool>,
    reconnect: Reconnect,
) {
    let mut attempt: u32 = 0;
    loop {
        let polled = tokio::select! {
            _ = stop.changed() => return,
            polled = eventloop.poll() => polled,
        };
        match polled {
            Ok(event) => {
                if matches!(event, Event::Incoming(Incoming::ConnAck(_))) {
                    attempt = 0;
                }
                if events.send(Net::Event(event)).await.is_err() {
                    return;
                }
            }
            Err(error) => {
                let retry_in = backoff(attempt, &reconnect);
                attempt = attempt.saturating_add(1);
                let lost = Net::Lost {
                    reason: error.to_string(),
                    retry_in,
                    tls: is_tls_failure(&error),
                };
                if events.send(lost).await.is_err() {
                    return;
                }
                tokio::select! {
                    _ = stop.changed() => return,
                    () = sleep(retry_in) => {}
                }
            }
        }
    }
}

/// Whether a connection error comes from the TLS layer.
#[cfg(feature = "tls")]
fn is_tls_failure(error: &rumqttc::ConnectionError) -> bool {
    matches!(error, rumqttc::ConnectionError::Tls(_))
}

/// A build without TLS has no TLS layer.
#[cfg(not(feature = "tls"))]
fn is_tls_failure(_error: &rumqttc::ConnectionError) -> bool {
    false
}

/// The delay before reconnect attempt `attempt` (0 for the first): `initial` doubled per attempt,
/// capped at `max`.
fn backoff(attempt: u32, reconnect: &Reconnect) -> Duration {
    let factor = 2_f64.powi(i32::try_from(attempt.min(60)).unwrap_or(60));
    let seconds = (reconnect.initial * factor).min(reconnect.max);
    Duration::from_secs_f64(seconds.max(0.0))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use matter_rs_adapter_api::{AdapterFactory, AdapterId, DeviceSettings, Error};
    use matter_rs_bridge::{DeviceKey, DeviceKind};

    use super::{Definition, MqttAdapter, backoff, resolve_devices};
    use crate::config::{Config, Reconnect};
    use crate::mapping::{DeviceDefinition, Mapping, PartDefinition};

    fn config(text: &str) -> Config {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn backoff_doubles_from_initial_to_max() {
        let reconnect = Reconnect {
            initial: 1.0,
            max: 60.0,
        };
        assert_eq!(backoff(0, &reconnect), Duration::from_secs(1));
        assert_eq!(backoff(1, &reconnect), Duration::from_secs(2));
        assert_eq!(backoff(5, &reconnect), Duration::from_secs(32));
        assert_eq!(backoff(6, &reconnect), Duration::from_secs(60));
        assert_eq!(backoff(u32::MAX, &reconnect), Duration::from_secs(60));
        let quick = Reconnect {
            initial: 0.05,
            max: 0.2,
        };
        assert_eq!(backoff(0, &quick), Duration::from_millis(50));
        assert_eq!(backoff(3, &quick), Duration::from_millis(200));
    }

    /// The error of a refused build; a build that succeeds is a test failure.
    fn refused(text: &str) -> Error {
        match MqttAdapter::build(AdapterId::new(MqttAdapter::KIND, "home"), config(text)) {
            Ok(_) => panic!("the configuration was accepted: {text}"),
            Err(error) => error,
        }
    }

    #[test]
    fn factory_builds_and_refuses_bad_configurations() {
        let id = AdapterId::new(MqttAdapter::KIND, "home");
        assert_eq!(MqttAdapter::KIND, "mqtt");
        assert!(MqttAdapter::build(id, config("url = \"mqtt://broker\"")).is_ok());
        let error = refused("url = \"broker\"");
        assert!(
            matches!(error, Error::Config(ref m) if m.contains("`url`")),
            "{error}"
        );
        let error = refused(
            "url = \"mqtt://b\"
password = { env = \"P\" }",
        );
        assert!(
            matches!(error, Error::Config(ref m) if m.contains("resolved")),
            "{error}"
        );
    }

    #[cfg(not(feature = "tls"))]
    #[test]
    fn factory_refuses_tls_without_the_feature() {
        for text in ["url = \"mqtts://b\"", "url = \"ssl://b\""] {
            let error = refused(text);
            assert!(
                matches!(error, Error::Config(ref m) if m.contains("TLS") && m.contains("`mqtt-tls`")),
                "{error}"
            );
        }
    }

    /// The path of a test CA certificate of the crate.
    #[cfg(feature = "tls")]
    fn fixture(name: &str) -> String {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
            .display()
            .to_string()
            .replace('\\', "/")
    }

    #[cfg(feature = "tls")]
    #[test]
    fn factory_builds_tls_from_the_ca_file() {
        let id = AdapterId::new(MqttAdapter::KIND, "home");
        let ca = fixture("ca-a.pem");
        let text = format!(
            "url = \"mqtts://broker\"
tls_ca = \"{ca}\""
        );
        assert!(MqttAdapter::build(id, config(&text)).is_ok());

        let missing = fixture("missing.pem");
        let error = refused(&format!(
            "url = \"mqtts://broker\"
tls_ca = \"{missing}\""
        ));
        assert!(
            matches!(error, Error::Config(ref m) if m.contains("missing.pem") && m.contains("cannot be read")),
            "{error}"
        );
        let error = refused(
            "url = \"mqtts://broker\"
tls_ca = \"relative.pem\"",
        );
        assert!(
            matches!(error, Error::Config(ref m) if m.contains("absolute")),
            "{error}"
        );
    }

    #[test]
    fn options_carry_the_url_host_port_and_transport() {
        let config = config("url = \"mqtt://user:pw@broker.example:1884\"");
        let url = super::BrokerUrl::parse(&config.url).unwrap();
        let options = super::mqtt_options(&config, "home", &url, None);
        assert_eq!(
            options.broker_address(),
            (String::from("broker.example"), 1884)
        );
        assert!(matches!(options.transport(), rumqttc::Transport::Tcp));
        assert_eq!(options.client_id(), "matter-rs-home");
    }

    /// rumqttc takes the server name of the TLS handshake from the broker address: the URL's
    /// host, here a DNS name and an IP address, with the TLS transport this build made.
    #[cfg(feature = "tls")]
    #[test]
    fn the_url_host_is_the_tls_server_name() {
        for (text, host, port) in [
            ("mqtts://broker.example", "broker.example", 8883),
            ("ssl://10.0.0.5:8884", "10.0.0.5", 8884),
        ] {
            let config = config(&format!(
                "url = \"{text}\"
tls_ca = \"{}\"",
                fixture("ca-a.pem")
            ));
            let url = super::BrokerUrl::parse(&config.url).unwrap();
            let tls = super::tls_config(&config, &url).unwrap();
            assert!(tls.is_some());
            let options = super::mqtt_options(&config, "home", &url, tls);
            assert_eq!(options.broker_address(), (String::from(host), port));
            assert!(
                matches!(
                    options.transport(),
                    rumqttc::Transport::Tls(rumqttc::TlsConfiguration::Rustls(_))
                ),
                "{text}"
            );
            assert!(
                rustls_pki_types::ServerName::try_from(host).is_ok(),
                "{host}"
            );
        }
        // A plain URL never gets TLS, even next to a TLS build.
        let config = config("url = \"mqtt://broker\"");
        let url = super::BrokerUrl::parse(&config.url).unwrap();
        assert!(super::tls_config(&config, &url).unwrap().is_none());
    }
    fn lamp(source: &str) -> DeviceDefinition {
        DeviceDefinition {
            key: DeviceKey::new("lamp").unwrap(),
            name: "Lamp".into(),
            parts: vec![PartDefinition {
                kind: DeviceKind::OnOffLight,
                label: None,
            }],
            mapping: toml::from_str(&format!("source = \"{source}\"")).unwrap(),
        }
    }

    #[test]
    fn definitions_carry_the_mapping_as_settings() {
        let definition = lamp("hue/lamp");
        let generic = Definition::from(definition.clone());
        assert_eq!(generic.key, definition.key);
        assert_eq!(generic.name, "Lamp");
        assert_eq!(generic.parts[0].kind, DeviceKind::OnOffLight);
        assert_eq!(generic.settings.get::<Mapping>(), Some(&definition.mapping));

        let config = config("url = \"mqtt://broker\"");
        let resolved = resolve_devices(&config, &[generic]).expect("the mapping resolves");
        assert_eq!(resolved[0].source, "hue/lamp");
        assert_eq!(resolved[0].connected_topic, "hue/connected");
    }

    #[test]
    fn unusable_definitions_are_configuration_errors() {
        let config = config("url = \"mqtt://broker\"");
        let resolve = |definitions: &[Definition]| match resolve_devices(&config, definitions) {
            Ok(_) => panic!("the definitions were accepted"),
            Err(Error::Config(message)) => message,
            Err(other) => panic!("not a configuration error: {other}"),
        };

        let own = resolve(&[lamp("matter/lamp").into()]);
        assert!(own.contains("own instance name"), "{own}");

        let twice = resolve(&[lamp("hue/lamp").into(), lamp("hue/other").into()]);
        assert!(twice.contains("defined twice"), "{twice}");

        let bad = resolve(&[lamp("hue").into()]);
        assert!(bad.contains("device `lamp`: `mapping.source`"), "{bad}");

        let mut foreign: Definition = lamp("hue/lamp").into();
        foreign.settings = DeviceSettings::new(String::from("hue/lamp"));
        let wrong = resolve(&[foreign.clone()]);
        assert!(wrong.contains("Mapping"), "{wrong}");
        foreign.settings = DeviceSettings::none();
        let missing = resolve(&[foreign]);
        assert!(missing.contains("no settings"), "{missing}");
    }
}
