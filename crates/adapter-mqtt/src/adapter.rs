//! The adapter: one broker connection, the bridge's own mqtt-smarthome items, and the mapped
//! devices in both directions.
//!
//! The run has two tasks. The network task owns the rumqttc event loop: it connects, hands
//! every event over a channel and, after a lost connection, waits with exponential backoff
//! before the next attempt. The adapter task does everything else: it adds the devices to the
//! bridge, routes incoming messages to attributes, switch events and reachability, turns device
//! commands into `set` messages, publishes the bridge's own state and answers the host's shutdown.
//!
//! The devices can change while the adapter runs: the host hands over what a reload of its
//! configuration added, changed and removed, and the adapter task applies it between two
//! messages. Only the named devices are touched: their routes, their availability watches and
//! the subscriptions nobody else needs. Everything a route points to keeps its index for as
//! long as it lives ([`Slots`]), so a change never moves an unchanged device. A device of which
//! only the name differs is renamed on the node and keeps all of this.
//!
//! A device in confirm mode (`confirm_commands`, of the adapter or the device's mapping) gets
//! its typed commands with a confirmation: the adapter publishes the `set` and confirms the
//! command when a status report of the device shows that it took it ([`echo`]), or gives up
//! when the bridge's response timeout passes. A command the mapping cannot show is confirmed
//! at once.
//!
//! A device whose mapping names a `query` is asked for its state: after every connect and when
//! a change adds it, once its source is available, one message per device and no two closer
//! together than [`QUERY_INTERVAL`]. What the source answers arrives like any other report.
//!
//! Everything the run needs besides its configuration comes from the context: the device
//! definitions with their [`Mapping`] as settings, the node's identity for `info` and its
//! commissioning state for `connected` and `status/commissioning/...`, and the control of the
//! commissioning window for the instance's `set` item (`commissioning_set`); the updates of the
//! service itself for `status/update`, and with `self_update.mqtt_start` for `set/update`.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use matter_rs_adapter_api::{
    Adapter, AdapterContext, AdapterFactory, AdapterId, BoxFuture, DeviceChange, DeviceChanges,
    DeviceDefinition as Definition, DeviceSettings, Error, Health, NodeIdentity, NodeStateWatch,
    PartDefinition as GenericPart, ServiceUpdates,
};
use matter_rs_bridge::{
    Attribute, CommandEvent, Confirmation, DeviceCommand, DeviceHandle, DeviceKey, DeviceOptions,
    InitialValues, PartIndex,
};
use matter_rs_engine::{Status, Value};
use rumqttc::{AsyncClient, Event, EventLoop, Incoming, LastWill, MqttOptions, Outgoing, QoS};
use serde_json::Value as Json;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until};

use crate::attributes;
use crate::availability::Availability;
use crate::commissioning::{self, WindowRequest};
use crate::config::{BrokerUrl, Config, Reconnect, SecretText};
use crate::echo::{self, Echo};
use crate::events;
use crate::instance;
use crate::mapping::{self, DeviceDefinition, Mapping, ResolvedDevice};
use crate::payload;
use crate::service_update;
use crate::stats::{self, Statistics};
use crate::subscriptions::Subscriptions;

/// The kind the configuration selects this adapter with.
pub const KIND: &str = "mqtt";

/// The least time between two state queries (the `query` of a mapping) of one instance, so
/// that the devices of a large network are asked one after the other and not all at once: a
/// query makes the source talk to its device, over a radio network for one.
pub const QUERY_INTERVAL: Duration = Duration::from_millis(100);

/// How long after a state query a lost connection counts as caused by it: a broker that does
/// not let the instance publish a query may close the connection instead of dropping the
/// message.
const QUERY_SETTLE: Duration = Duration::from_secs(5);

/// How many connections in a row have to end that way before the instance stops asking.
const QUERY_STRIKES: u8 = 2;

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
        let device = resolve_device(config, generic)?;
        if resolved
            .iter()
            .any(|other: &ResolvedDevice| other.key() == device.key())
        {
            return Err(Error::Config(format!(
                "device `{}` is defined twice",
                generic.key
            )));
        }
        resolved.push(device);
    }
    Ok(resolved)
}

/// Resolves one device definition of an instance with configuration `config`; the adapter
/// also runs it for every device a change brings while it runs.
fn resolve_device(config: &Config, generic: &Definition) -> Result<ResolvedDevice, Error> {
    let definition = DeviceDefinition {
        layout: generic.layout,
        key: generic.key.clone(),
        name: generic.name.clone(),
        parts: generic
            .parts
            .iter()
            .map(|part| mapping::PartDefinition {
                kind: part.kind,
                label: part.label.clone(),
                name: part.name.clone(),
            })
            .collect(),
        mapping: generic.settings.require_shared::<Mapping>(&generic.key)?,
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
    if let Some(query) = &device.query
        && query.topic.split('/').next() == Some(config.name.as_str())
    {
        return Err(Error::Config(format!(
            "device `{}`: its `query` topic is below the bridge's own instance name `{}`",
            definition.key, config.name
        )));
    }
    Ok(device)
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
                    name: part.name,
                })
                .collect(),
            layout: definition.layout,
            settings: DeviceSettings::shared(definition.mapping),
        }
    }
}

impl Adapter for MqttAdapter {
    fn run(self: Box<Self>, ctx: AdapterContext) -> BoxFuture<'static, Result<(), Error>> {
        Box::pin(async move {
            // Asking for the changes says that the adapter applies them itself; the host
            // restarts an instance that does not.
            let (definitions, changes) = ctx.devices().watch_definitions();
            let devices = resolve_devices(&self.config, &definitions)?;
            let mut runner = Runner::start(*self, devices, ctx).await?;
            runner.serve(changes).await
        })
    }
}

#[cfg(feature = "role-controller")]
use crate::mirror::Mirror;

/// The mirror of the devices a controller commissioned, in a build without the controller:
/// there is none, and nothing of it is built.
#[cfg(not(feature = "role-controller"))]
enum Mirror {}

#[cfg(not(feature = "role-controller"))]
impl Mirror {
    const fn start(
        _ctx: &AdapterContext,
        _config: &Config,
        _service_updates: bool,
    ) -> Option<Self> {
        None
    }

    async fn changed(_mirror: &mut Option<Self>) {
        core::future::pending::<()>().await;
    }

    const fn on_connected(&mut self) {
        match *self {}
    }

    const fn on_lost(&mut self) {
        match *self {}
    }

    const fn pump(
        &mut self,
        _client: &AsyncClient,
        _subscribe: &mut Vec<String>,
        _unsubscribe: &mut VecDeque<String>,
    ) {
        match *self {}
    }

    const fn deadline(&self) -> Option<Instant> {
        match *self {}
    }

    const fn on_message(&mut self, _topic: &str, _bytes: &[u8], _retained: bool) -> bool {
        match *self {}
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
        /// The subscription requests the client sent without having reported it yet; the
        /// reports follow after the reconnect.
        unreported_subscriptions: usize,
        /// The subscription requests the client had not sent and drops.
        discarded_subscriptions: usize,
    },
}

/// Where a subscribed topic leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// The `connected` item of a source adapter.
    Connected,
    /// An availability topic of a source adapter or a device: the slot of its watch.
    Availability(usize),
    /// The online item of a device: the slot of the device.
    Online(usize),
    /// An attribute of a device: the slot of the device and the index of its item.
    Status(usize, usize),
    /// The action value of a switch part: the slot of the device and the index of its switch.
    Action(usize, usize),
    /// The instance's own `set` item for the node's commissioning window.
    CommissioningSet,
    /// The instance's own `set` item for the update of the service.
    UpdateSet,
}

/// What routes point to: devices and availability watches. An entry keeps its index from
/// [`insert`](Self::insert) to [`remove`](Self::remove), whatever is added or removed around
/// it, and a freed index is used again. Whoever removes an entry removes the routes that name
/// it in the same step, so indexing never meets an empty slot.
struct Slots<T> {
    entries: Vec<Option<T>>,
}

impl<T> Slots<T> {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Slots with room for exactly `capacity` entries, for a number that is known up front.
    fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
        }
    }

    fn insert(&mut self, entry: T) -> usize {
        if let Some(free) = self.entries.iter().position(Option::is_none) {
            self.entries[free] = Some(entry);
            return free;
        }
        self.entries.push(Some(entry));
        self.entries.len() - 1
    }

    fn remove(&mut self, index: usize) -> Option<T> {
        self.entries.get_mut(index).and_then(Option::take)
    }

    fn iter(&self) -> impl Iterator<Item = (usize, &T)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| entry.as_ref().map(|entry| (index, entry)))
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.entries.iter_mut().filter_map(Option::as_mut)
    }

    /// The indices in use, for loops that change the entries.
    fn indices(&self) -> Vec<usize> {
        self.iter().map(|(index, _)| index).collect()
    }

    fn len(&self) -> usize {
        self.iter().count()
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<T> core::ops::Index<usize> for Slots<T> {
    type Output = T;

    fn index(&self, index: usize) -> &T {
        self.entries[index]
            .as_ref()
            .expect("a route names a slot in use")
    }
}

impl<T> core::ops::IndexMut<usize> for Slots<T> {
    fn index_mut(&mut self, index: usize) -> &mut T {
        self.entries[index]
            .as_mut()
            .expect("a route names a slot in use")
    }
}

/// An availability topic while the adapter runs. Devices that name the same topic with the
/// same payload map share one watch.
struct Watch {
    spec: Availability,
    /// What the topic said last; `None` before its first readable message and after the broker
    /// connection was lost.
    state: Option<bool>,
    /// How many devices read the watch, as their own or as their source's; the watch goes
    /// with the last of them.
    users: usize,
}

/// The `connected` item of a source adapter while the adapter runs.
struct Source {
    /// The level the item said last; `None` before its first readable message and after the
    /// broker connection was lost.
    level: Option<u8>,
    /// How many devices have this source; the item is followed until the last of them goes.
    users: usize,
}

/// What says whether the source adapter of a device is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceCheck {
    /// The mqtt-smarthome `connected` item of the source, the default.
    Connected,
    /// The availability topic the mapping names instead: the slot of its watch.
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
    /// Per item: whether the device waits for its value. That is so for a required attribute
    /// that cannot be null and has no value yet: no fixed one, none the source reported in
    /// this run, none the bridge remembers from an earlier one.
    awaited: Vec<bool>,
    /// The online item's last value, when the mapping has one.
    online: Option<bool>,
    reachable: bool,
    /// Per switch: whether its button is held (a long press without its release yet).
    held: Vec<bool>,
    /// The action values that were logged as not in any events table of the device, so that
    /// each is logged once. Bounded: see [`MAX_UNKNOWN_ACTIONS`].
    unknown_actions: Vec<String>,
}

/// How many unknown action values a device remembers as logged. Past that, further unknown
/// values are not logged at all: what a source sends must not grow the adapter.
const MAX_UNKNOWN_ACTIONS: usize = 32;

/// A command of a device in confirm mode that waits for the device's echo.
struct Waiting {
    /// The slot of the device.
    device: usize,
    echo: Echo,
    confirmation: Confirmation,
    /// When the adapter gives up: the bridge's response timeout after the command arrived.
    deadline: Instant,
}

impl DeviceState {
    /// Whether the device should be reachable: its source adapter is there (`source_available`),
    /// its own availability topic (when configured) says so (`device_available`), its online
    /// item (when configured) says so, and no value is awaited. A required attribute that may
    /// be null is not awaited: it is served as null until its first value arrives.
    fn wants_reachable(&self, source_available: bool, device_available: bool) -> bool {
        wants_reachable(
            source_available,
            device_available,
            self.resolved.online_topic.as_ref().map(|_| self.online),
            &self.awaited,
        )
    }
}

/// The rule of [`DeviceState::wants_reachable`]. `online` is the online item's last value when
/// the mapping has one; `awaited` says per item whether the device waits for its value.
fn wants_reachable(
    source_available: bool,
    device_available: bool,
    online: Option<Option<bool>>,
    awaited: &[bool],
) -> bool {
    source_available
        && device_available
        && online.is_none_or(|online| online == Some(true))
        && !awaited.contains(&true)
}

/// Waits for something new about updates of the service; never returns without them.
async fn updates_changed(updates: &mut Option<ServiceUpdates>) {
    match updates {
        Some(updates) => {
            updates.changed().await;
        }
        None => core::future::pending().await,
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
    devices: Slots<DeviceState>,
    /// The keys of the configured devices that could not be added (the engine refused them, or
    /// a change brought a mapping the adapter cannot serve); the adapter runs without them.
    refused: Vec<String>,
    /// Where the messages of every subscribed topic go. A topic is subscribed exactly as long
    /// as it has an entry here. The key is the string the device's item holds, not a copy.
    routes: HashMap<Arc<str>, Vec<Route>>,
    /// The `connected` item of every source adapter, by its topic; the devices of a source
    /// hold the key's string.
    sources: HashMap<Arc<str>, Source>,
    /// The availability topics the mappings name, each once.
    watches: Slots<Watch>,
    /// Per topic the routes that wait for the broker's retained message, after a device
    /// change subscribed the topic while the adapter runs. The retained message goes to them
    /// only: whoever followed the topic before has its value, or a newer one. An empty list
    /// says that a live message came first, so the retained one is older and goes nowhere.
    replay: HashMap<String, Vec<Route>>,
    /// Topics still to subscribe and to unsubscribe at the broker: what a device change
    /// asked for, and at a connect every topic. Whatever the client's request queue does not
    /// take stays here and is tried again with the next network event.
    to_subscribe: Vec<String>,
    to_unsubscribe: VecDeque<String>,
    /// The subscription requests the broker has not answered yet.
    subscriptions: Subscriptions,
    /// The last value and `lc` of every status item the instance published.
    published: HashMap<String, (Json, u64)>,
    /// The devices still to ask for their state, by slot, in the order they are asked.
    queries: VecDeque<usize>,
    /// The earliest moment of the next state query.
    query_at: Instant,
    /// When the last state query of this connection was sent.
    last_query: Option<Instant>,
    /// How many state queries were sent since the queue was last empty, for the log.
    asked: usize,
    /// How many connections in a row were lost right after a state query.
    query_strikes: u8,
    /// Whether the instance has stopped asking, see [`QUERY_STRIKES`].
    queries_off: bool,
    connected: bool,
    losses: u32,
    started: SystemTime,
    /// The commands of devices in confirm mode that wait for the device's echo.
    confirming: Vec<Waiting>,
    /// The devices the controller commissioned, as topics of the instance; `None` in a
    /// bridge.
    mirror: Option<Mirror>,
    /// The statistics of the service; `None` when the configuration switches them off.
    statistics: Option<Statistics>,
    /// Whether the statistics an earlier run may have left on the broker are deleted, which
    /// an instance without statistics does once.
    statistics_deleted: bool,
    /// The updates of the service itself; `None` when it says nothing about them.
    updates: Option<ServiceUpdates>,
    /// Whether the broker does not have what there is to say about them.
    updates_due: bool,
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

        let configured = devices.len();
        // Room in the request queue for a burst: every device's `set` messages and its
        // reachable item, and the topics it brings.
        let topics: usize = devices
            .iter()
            .map(|device| device.items.len() + device.switches.len() + 3)
            .sum();
        let capacity = 128 + 4 * configured + topics;
        let options = mqtt_options(&config, &instance, &url, tls);
        // Nothing connects before the network task polls the event loop.
        let (client, eventloop) = AsyncClient::new(options, capacity);
        let (events_tx, events) = mpsc::channel(256);
        let (stop_network, stop) = watch::channel(false);
        let client_id = config.client_id(&instance);
        let reconnect = config.reconnect.clone();
        let updates = ctx.service_updates();
        let mirror = Mirror::start(&ctx, &config, updates.is_some());
        let statistics = Statistics::start(config.stats_interval);
        let mut runner = Self {
            ctx,
            config,
            url,
            identity,
            node_state,
            client,
            events,
            stop_network,
            network: None,
            devices: Slots::with_capacity(configured),
            refused: Vec::new(),
            routes: HashMap::new(),
            sources: HashMap::new(),
            watches: Slots::new(),
            replay: HashMap::new(),
            to_subscribe: Vec::new(),
            to_unsubscribe: VecDeque::new(),
            subscriptions: Subscriptions::default(),
            published: HashMap::new(),
            queries: VecDeque::new(),
            query_at: Instant::now(),
            last_query: None,
            asked: 0,
            query_strikes: 0,
            queries_off: false,
            connected: false,
            losses: 0,
            started: SystemTime::now(),
            confirming: Vec::new(),
            mirror,
            statistics,
            statistics_deleted: false,
            updates,
            updates_due: false,
        };
        if runner.config.commissioning_set {
            // A `set` item of the instance itself; subscribed only when it is asked for.
            let topic: Arc<str> = Arc::from(runner.topic(commissioning::SET_TOPIC_SUFFIX));
            add_route(&mut runner.routes, &topic, Route::CommissioningSet);
        }
        if runner
            .updates
            .as_ref()
            .is_some_and(ServiceUpdates::start_allowed)
        {
            let topic: Arc<str> = Arc::from(runner.topic(service_update::SET_TOPIC_SUFFIX));
            add_route(&mut runner.routes, &topic, Route::UpdateSet);
        }
        for resolved in devices {
            // One device the engine refuses (capacity, a duplicate key, a spec it cannot
            // serve) is reported and left out; the others are still bridged.
            runner.add_device(resolved).await;
        }
        runner.ctx.devices().all_added();
        if configured > 0 && runner.devices.is_empty() {
            // Nothing to bridge: a running adapter that serves no device would only look
            // healthy. The error is not retried, because the same devices fail again.
            return Err(Error::Config(format!(
                "none of the {configured} configured devices could be added ({})",
                runner.refused.join(", ")
            )));
        }
        runner.network = Some(tokio::spawn(network_task(
            eventloop, events_tx, stop, reconnect,
        )));
        log::info!(
            "{}: connecting to {} as `{client_id}`, instance name `{}`",
            runner.ctx.instance(),
            runner.url,
            runner.config.name
        );
        Ok(runner)
    }

    /// Adds a device to the bridge, unreachable, and routes its topics to it. A value the
    /// mapping does not fix is not known yet: the bridge serves null for it where the attribute
    /// allows that, else what the source reported in an earlier run, else a placeholder, for
    /// which the device then waits. Returns the device's slot, or `None` when the engine
    /// refused it: that is logged, the key is kept for the health report, and nothing is
    /// routed.
    async fn add_device(&mut self, mut resolved: ResolvedDevice) -> Option<usize> {
        let mut initial = InitialValues::new().reachable(false);
        for item in &resolved.items {
            let Some(attribute) = item.attribute.attribute else {
                // An item that carries commands has no value.
                continue;
            };
            initial = match &item.constant {
                Some(value) => initial.with(item.part, attribute, value.clone()),
                None if item.required => initial.unknown(
                    item.part,
                    attribute,
                    attributes::placeholder(item.attribute),
                ),
                None => initial.with(
                    item.part,
                    attribute,
                    attributes::placeholder(item.attribute),
                ),
            };
        }
        for switch in resolved
            .switches
            .iter()
            .filter(|switch| switch.counts_presses())
        {
            // The largest press count the events table names; the bridge's default is the
            // cluster's minimum. A button that counts no presses has no `MultiPressMax`.
            initial = initial.with(
                switch.part,
                Attribute::MultiPressMax,
                Value::U8(switch.multi_press_max()),
            );
        }
        // The bridge keeps the specification the adapter resolved, not a copy of it.
        let spec = Arc::clone(&resolved.spec);
        let options = DeviceOptions::new().with_confirm_commands(
            resolved
                .confirm_commands
                .unwrap_or(self.config.confirm_commands),
        );
        let handle = match self.ctx.devices().add_with(spec, initial, options).await {
            Ok(handle) => handle,
            Err(error) => {
                log::warn!(
                    "{}: device {} not added: {error}; the other devices are bridged",
                    self.ctx.instance(),
                    resolved.key()
                );
                self.refused.push(resolved.key().to_string());
                return None;
            }
        };
        let availability = resolved.availability.as_ref().map(|spec| self.watch(spec));
        let source = match &resolved.source_availability {
            Some(spec) => SourceCheck::Availability(self.watch(spec)),
            None => {
                // The mqtt-smarthome default: the source's `connected` item.
                let known = self
                    .sources
                    .get_key_value(&resolved.connected_topic)
                    .map(|(topic, _)| Arc::clone(topic));
                if let Some(topic) = known {
                    // Every device of a source names the same topic: they share its string.
                    resolved.connected_topic = topic;
                    if let Some(source) = self.sources.get_mut(&resolved.connected_topic) {
                        source.users += 1;
                    }
                } else {
                    let topic = Arc::clone(&resolved.connected_topic);
                    self.sources.insert(
                        Arc::clone(&topic),
                        Source {
                            level: None,
                            users: 1,
                        },
                    );
                    self.route(&topic, Route::Connected);
                }
                SourceCheck::Connected
            }
        };
        log::info!(
            "{}: device {} ({} part(s)) added from {}",
            self.ctx.instance(),
            resolved.key(),
            resolved.spec.parts.len(),
            resolved.source
        );
        let held = vec![false; resolved.switches.len()];
        // What the bridge has no value for: neither null nor remembered.
        let waiting = handle.awaited();
        let awaited: Vec<bool> = resolved
            .items
            .iter()
            .map(|item| {
                item.attribute
                    .attribute
                    .is_some_and(|attribute| waiting.contains(&(item.part, attribute)))
            })
            .collect();
        let index = self.devices.insert(DeviceState {
            resolved,
            handle,
            source,
            availability,
            awaited,
            online: None,
            reachable: false,
            held,
            unknown_actions: Vec::new(),
        });
        let resolved = &self.devices[index].resolved;
        let mut routes: Vec<(Arc<str>, Route)> = resolved
            .items
            .iter()
            .enumerate()
            .filter_map(|(item, resolved)| {
                let topic = resolved.status_topic.clone()?;
                Some((topic, Route::Status(index, item)))
            })
            .collect();
        routes.extend(
            resolved
                .switches
                .iter()
                .enumerate()
                .map(|(switch, resolved)| (resolved.topic.clone(), Route::Action(index, switch))),
        );
        if let Some(topic) = &resolved.online_topic {
            routes.push((topic.clone(), Route::Online(index)));
        }
        for (topic, route) in routes {
            self.route(&topic, route);
        }
        Some(index)
    }

    /// The watch of an availability topic for one more device: the one other devices read
    /// already, or a new one.
    fn watch(&mut self, spec: &Availability) -> usize {
        let known = self
            .watches
            .iter()
            .find(|(_, watch)| watch.spec == *spec)
            .map(|(slot, _)| slot);
        if let Some(known) = known {
            self.watches[known].users += 1;
            return known;
        }
        let added = self.watches.insert(Watch {
            spec: spec.clone(),
            state: None,
            users: 1,
        });
        self.route(&Arc::from(spec.topic.as_str()), Route::Availability(added));
        added
    }

    /// Gives up one device's use of a watch; the watch goes with its last user.
    fn release_watch(&mut self, watch: usize) {
        self.watches[watch].users -= 1;
        if self.watches[watch].users > 0 {
            return;
        }
        if let Some(gone) = self.watches.remove(watch) {
            self.unroute(&gone.spec.topic, Route::Availability(watch));
        }
    }

    /// Lets the messages of `topic` reach `route`. While the adapter is connected the topic is
    /// subscribed with the next flush, also when it is subscribed already: only a subscription
    /// makes the broker send the retained message, and that one is for the new route alone.
    /// A topic that waits to be unsubscribed (its last route went in the same change, as for
    /// a device that is replaced) is still unsubscribed first, so that the subscription is a
    /// new one for every broker. Without a connection there is nothing to do: the next connect
    /// subscribes every topic.
    ///
    /// The route map shares the string of `topic` with whoever passes it, and most topics have
    /// one route, so a new entry reserves room for one.
    fn route(&mut self, topic: &Arc<str>, route: Route) {
        add_route(&mut self.routes, topic, route);
        if !self.connected {
            return;
        }
        let topic: &str = topic;
        self.replay.entry(topic.to_owned()).or_default().push(route);
        if !self.to_subscribe.iter().any(|pending| pending == topic) {
            self.to_subscribe.push(topic.to_owned());
        }
    }

    /// Takes `route` off `topic`. A topic without routes is unsubscribed with the next flush;
    /// one that others still read stays as it is.
    fn unroute(&mut self, topic: &str, route: Route) {
        if let Some(waiting) = self.replay.get_mut(topic) {
            waiting.retain(|other| *other != route);
        }
        let Some(routes) = self.routes.get_mut(topic) else {
            return;
        };
        routes.retain(|other| *other != route);
        if !routes.is_empty() {
            return;
        }
        self.routes.remove(topic);
        self.replay.remove(topic);
        self.to_subscribe.retain(|pending| pending != topic);
        if self.connected && !self.to_unsubscribe.iter().any(|pending| pending == topic) {
            self.to_unsubscribe.push_back(topic.to_owned());
        }
    }

    /// Drops what the adapter keeps for the device in `slot`: its routes, its use of the
    /// availability watches and of its source's `connected` item. The device on the bridge is
    /// not touched.
    fn remove_device(&mut self, slot: usize) {
        let Some(state) = self.devices.remove(slot) else {
            return;
        };
        // The slot may be another device's soon. A command that waits for the device's echo
        // is dropped, which the bridge answers `Failure`.
        self.queries.retain(|queued| *queued != slot);
        self.confirming.retain(|waiting| waiting.device != slot);
        for (item, resolved) in state.resolved.items.iter().enumerate() {
            if let Some(topic) = &resolved.status_topic {
                self.unroute(topic, Route::Status(slot, item));
            }
        }
        for (switch, resolved) in state.resolved.switches.iter().enumerate() {
            self.unroute(&resolved.topic, Route::Action(slot, switch));
        }
        if let Some(topic) = &state.resolved.online_topic {
            self.unroute(topic, Route::Online(slot));
        }
        if let Some(watch) = state.availability {
            self.release_watch(watch);
        }
        match state.source {
            SourceCheck::Availability(watch) => self.release_watch(watch),
            SourceCheck::Connected => {
                let topic: &str = &state.resolved.connected_topic;
                if let Some(source) = self.sources.get_mut(topic) {
                    source.users -= 1;
                    if source.users == 0 {
                        self.sources.remove(topic);
                        self.unroute(topic, Route::Connected);
                    }
                }
            }
        }
    }

    /// The slot of the device `key`, when the adapter serves it.
    fn slot_of(&self, key: &DeviceKey) -> Option<usize> {
        self.devices
            .iter()
            .find(|(_, device)| device.resolved.key() == key)
            .map(|(slot, _)| slot)
    }

    /// Applies a change of the instance's device definitions. Removed devices go first, so
    /// that what they free is there for the others. A changed device of which only the name
    /// differs is [renamed](Self::rename_device) where it is. Any other changed device is
    /// replaced: what the adapter keeps for it is dropped and the device is added again with
    /// its new definition (the bridge gives it its endpoint numbers back). A device that cannot
    /// be added is reported like one the engine refused at the start, and does not stop the
    /// others. Devices the change does not name are not touched.
    async fn on_change(&mut self, change: DeviceChange) {
        let DeviceChange {
            added,
            changed,
            removed,
        } = change;
        log::info!(
            "{}: the device definitions changed: {} added, {} changed, {} removed",
            self.ctx.instance(),
            added.len(),
            changed.len(),
            removed.len()
        );
        for key in &removed {
            // The host has forgotten the device already; only the adapter's side is left.
            let served = self.forget_device(key);
            let topic = self.topic(&format!("status/devices/{key}/reachable"));
            if served && self.published.remove(&topic).is_some() {
                // The retained item of a device that is gone is deleted, not left behind
                // with its last value.
                self.publish(&topic, String::new(), true);
            }
            log::info!("{}: device {key} removed", self.ctx.instance());
        }
        for definition in changed.iter().chain(&added) {
            let key = &definition.key;
            let resolved = resolve_device(&self.config, definition);
            if let Ok(resolved) = &resolved
                && self.rename_device(resolved).await
            {
                continue;
            }
            self.forget_device(key);
            let slot = match resolved {
                Ok(resolved) => self.add_device(resolved).await,
                Err(error) => {
                    log::warn!(
                        "{}: device {key} not added: {error}; the other devices are bridged",
                        self.ctx.instance()
                    );
                    self.refused.push(key.to_string());
                    None
                }
            };
            let Some(slot) = slot else {
                // Nothing follows the old definition any more: the device must not stay on
                // the node with values nobody updates.
                if self.ctx.devices().get(key).is_some()
                    && let Err(error) = self.ctx.devices().remove(key).await
                {
                    log::warn!(
                        "{}: device {key} could not be taken off the node: {error}",
                        self.ctx.instance()
                    );
                }
                continue;
            };
            if self.connected {
                self.publish_reachable(slot);
                self.queue_query(slot);
            }
            // What is known already counts for the new device as well: a source that is
            // connected, an availability topic another device reads too.
            self.update_reachable(slot).await;
        }
        self.flush_subscriptions();
        if self.connected {
            self.report_health();
        }
    }

    /// Gives a served device the name of `new` while it stays on the node, when the name is
    /// all in which `new` differs from what the adapter serves: its topics, subscriptions,
    /// values and reachability stay as they are. Returns whether that was done; `false` leaves
    /// the device to be replaced, also when the bridge refuses the name.
    async fn rename_device(&mut self, new: &ResolvedDevice) -> bool {
        let Some(slot) = self.slot_of(new.key()) else {
            return false;
        };
        let state = &self.devices[slot];
        if !only_renamed(&state.resolved, new) {
            return false;
        }
        let handle = state.handle.clone();
        let renamed = match handle.set_name(new.spec.name.clone()).await {
            // The bridge's specification carries the new name: share that one again.
            Ok(()) => handle.spec(),
            Err(error) => Err(error),
        };
        match renamed {
            Ok(spec) => {
                self.devices[slot].resolved.spec = spec;
                log::info!(
                    "{}: device {} renamed to {}",
                    self.ctx.instance(),
                    new.key(),
                    new.spec.name
                );
                true
            }
            Err(error) => {
                log::warn!(
                    "{}: device {} not renamed in place: {error}; it is replaced",
                    self.ctx.instance(),
                    new.key()
                );
                false
            }
        }
    }

    /// Drops the adapter's side of the device `key`, served or refused. Returns whether the
    /// adapter served it.
    fn forget_device(&mut self, key: &DeviceKey) -> bool {
        self.refused.retain(|refused| refused != key.as_str());
        match self.slot_of(key) {
            Some(slot) => {
                self.remove_device(slot);
                true
            }
            None => false,
        }
    }

    /// Healthy, or degraded with the devices that could not be added. Only said while the
    /// broker connection stands; without it the lost connection is what the health names.
    fn report_health(&self) {
        self.ctx.set_health(if self.refused.is_empty() {
            Health::Healthy
        } else {
            Health::Degraded(format!("devices not added: {}", self.refused.join(", ")))
        });
    }

    /// Sends the unsubscriptions and subscriptions that are due, as far as the client's
    /// request queue takes them; the rest waits for the next network event.
    fn flush_subscriptions(&mut self) {
        if !self.connected {
            // A new connection starts without subscriptions and subscribes every topic.
            self.to_subscribe.clear();
            self.to_unsubscribe.clear();
            return;
        }
        // Unsubscriptions first: a topic in both lists is subscribed anew.
        while let Some(topic) = self.to_unsubscribe.front() {
            if let Err(error) = self.client.try_unsubscribe(topic.clone()) {
                log::debug!(
                    "{}: cannot queue the unsubscription of {topic} yet: {error}",
                    self.ctx.instance()
                );
                return;
            }
            log::debug!("{}: unsubscribed from {topic}", self.ctx.instance());
            self.to_unsubscribe.pop_front();
        }
        if !self.to_subscribe.is_empty() {
            let filters: Vec<rumqttc::SubscribeFilter> = self
                .to_subscribe
                .iter()
                .map(|topic| rumqttc::SubscribeFilter::new(topic.clone(), QoS::AtMostOnce))
                .collect();
            let count = filters.len();
            if let Err(error) = self.client.try_subscribe_many(filters) {
                log::debug!(
                    "{}: cannot queue {count} subscriptions yet: {error}",
                    self.ctx.instance()
                );
                return;
            }
            self.subscriptions
                .queued(std::mem::take(&mut self.to_subscribe));
        }
    }

    /// Says what the broker granted, and warns about what it refused. The adapter goes on
    /// with what it was granted; it asks again at the next connection only.
    fn on_suback(&mut self, ack: &rumqttc::SubAck) {
        let Some(answer) = self.subscriptions.answered(ack.pkid, &ack.return_codes) else {
            log::debug!(
                "{}: an answer to a subscription that is not waited for",
                self.ctx.instance()
            );
            return;
        };
        if answer.unanswered > 0 {
            log::warn!(
                "{}: the broker's answer says nothing about {} of the topics",
                self.ctx.instance(),
                answer.unanswered
            );
        }
        if answer.refused == 0 {
            log::info!(
                "{}: subscribed to {} topics",
                self.ctx.instance(),
                answer.granted
            );
        } else {
            log::info!(
                "{}: subscribed to {} topics, {} refused",
                self.ctx.instance(),
                answer.granted,
                answer.refused
            );
        }
        let warning = self.subscriptions.warning();
        self.warn_refused(warning);
    }

    fn warn_refused(&self, topics: Option<String>) {
        if let Some(topics) = topics {
            log::warn!(
                "{}: the broker's access rules refuse to subscribe: {topics}; what arrives \
                 on these topics does not reach the adapter",
                self.ctx.instance()
            );
        }
    }

    async fn serve(&mut self, mut changes: DeviceChanges) -> Result<(), Error> {
        let mut shutdown = self.ctx.shutdown();
        let mut commands = self.ctx.commands();
        loop {
            let echo_deadline = self.confirming.iter().map(|waiting| waiting.deadline).min();
            let mirror_deadline = self.mirror.as_ref().and_then(Mirror::deadline);
            // Nothing is due without a connection: the next connect publishes at once.
            let statistics_due = self
                .statistics
                .as_ref()
                .filter(|_| self.connected)
                .map(Statistics::next);
            tokio::select! {
                () = &mut shutdown => {
                    self.stop().await;
                    return Ok(());
                }
                // A change is applied as a whole between two messages: no message meets a
                // half-built route.
                change = changes.next() => match change {
                    None => {
                        self.stop().await;
                        return Ok(());
                    }
                    Some(change) => self.on_change(change).await,
                },
                net = self.events.recv() => match net {
                    None => {
                        return Err(Error::Internal(String::from("the MQTT network task ended")));
                    }
                    Some(Net::Event(event)) => self.on_event(event).await,
                    Some(Net::Lost {
                        reason,
                        retry_in,
                        tls,
                        unreported_subscriptions,
                        discarded_subscriptions,
                    }) => {
                        let warning = self
                            .subscriptions
                            .lost(unreported_subscriptions, discarded_subscriptions);
                        self.warn_refused(warning);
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
                () = sleep_until(self.query_at), if self.next_query().is_some() => {
                    self.send_query();
                }
                () = sleep_until(echo_deadline.unwrap_or(self.query_at)),
                    if echo_deadline.is_some() =>
                {
                    self.give_up_echoes();
                }
                () = Mirror::changed(&mut self.mirror) => self.pump_mirror(),
                () = updates_changed(&mut self.updates) => {
                    self.updates_due = true;
                    self.publish_updates();
                }
                () = sleep_until(mirror_deadline.unwrap_or(self.query_at)),
                    if mirror_deadline.is_some() =>
                {
                    self.pump_mirror();
                }
                () = sleep_until(statistics_due.unwrap_or(self.query_at)),
                    if statistics_due.is_some() =>
                {
                    self.publish_statistics();
                }
            }
        }
    }

    /// Lets the mirror of the controlled devices send what is due, and passes its
    /// subscriptions on.
    fn pump_mirror(&mut self) {
        if let Some(mirror) = &mut self.mirror {
            mirror.pump(
                &self.client,
                &mut self.to_subscribe,
                &mut self.to_unsubscribe,
            );
        }
        if !self.to_subscribe.is_empty() || !self.to_unsubscribe.is_empty() {
            self.flush_subscriptions();
        }
    }

    /// The instance's own topic below `<name>/`.
    fn topic(&self, suffix: &str) -> String {
        format!("{}/{suffix}", self.config.name)
    }

    /// Publishes with `QoS` 0, if connected. A full request queue drops the message with a log
    /// line; the next connect republishes every retained item anyway.
    fn publish(&self, topic: &str, payload: String, retain: bool) -> bool {
        if !self.connected {
            log::debug!(
                "{}: not connected, dropped mqtt > {topic} {payload}",
                self.ctx.instance()
            );
            return false;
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
            return false;
        }
        true
    }

    /// Publishes a retained status item of the instance in the configured form, with `lc` kept
    /// from the last publish when the value did not change.
    fn publish_status(&mut self, topic: String, value: Json) -> bool {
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
        self.publish(&topic, text, true)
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
            self.statistics.is_some(),
        );
        self.publish(&self.topic("info"), info, true);
    }

    /// Publishes the statistics of the service, retained, and with that puts the next ones off
    /// by a whole interval. An instance without statistics deletes the ones an earlier run
    /// left on the broker instead.
    fn publish_statistics(&mut self) {
        let topic = self.topic(stats::TOPIC_SUFFIX);
        if let Some(statistics) = &mut self.statistics {
            let object = statistics.take(self.ctx.statistics().as_ref());
            self.publish(&topic, object, true);
        } else if !self.statistics_deleted {
            self.statistics_deleted = self.publish(&topic, String::new(), true);
        }
    }

    /// Brings what the broker has about updates of the service in line with what there is to
    /// say. The status goes before the discovery message, which says what the button of Home
    /// Assistant installs: nobody is to press it while the version before is shown. Whatever
    /// the client's request queue does not take is tried again with the next network event.
    ///
    /// Without anything to say, what an earlier run left is deleted. The discovery message is
    /// touched only by an instance that announces things or takes updates: one that does
    /// neither may not be allowed to write there.
    fn publish_updates(&mut self) {
        if !self.updates_due || !self.connected {
            return;
        }
        let status = self.topic(service_update::STATUS_TOPIC_SUFFIX);
        let discovery = service_update::config_topic(&self.config.ha_prefix, &self.config.name);
        let sent = match &self.updates {
            None => {
                // The mirror cleans up among the discovery messages where there is one.
                let announces = self.config.ha_discovery && self.mirror.is_none();
                self.publish(&status, String::new(), true)
                    && (!announces || self.publish(&discovery, String::new(), true))
            }
            Some(updates) => {
                // While the service starts it says nothing; what the broker has is from a
                // moment ago and replaced in a moment.
                let Some(state) = updates.current() else {
                    return;
                };
                let document = if self.config.ha_discovery {
                    service_update::document(
                        &self.config.name,
                        self.config.json_payloads,
                        updates.start_allowed(),
                        &state,
                    )
                    .to_string()
                } else {
                    String::new()
                };
                self.publish_status(status, service_update::json_of(&state))
                    && self.publish(&discovery, document, true)
            }
        };
        self.updates_due = !sent;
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
                self.on_message(&publish.topic, &publish.payload, publish.retain)
                    .await;
            }
            Event::Outgoing(Outgoing::Subscribe(pkid)) => self.subscriptions.sent(pkid),
            Event::Incoming(Incoming::SubAck(ack)) => self.on_suback(&ack),
            Event::Incoming(Incoming::Disconnect) => {
                log::info!("{}: the broker closed the connection", self.ctx.instance());
            }
            Event::Incoming(_) | Event::Outgoing(_) => {}
        }
        self.pump_mirror();
        self.publish_updates();
    }

    fn on_connected(&mut self) {
        self.connected = true;
        self.losses = 0;
        self.published.clear();
        log::info!("{}: connected to {}", self.ctx.instance(), self.url);
        self.report_health();
        self.publish_connected();
        self.publish_info();
        self.publish_node_state();
        for device in self.devices.indices() {
            self.publish_reachable(device);
        }
        self.publish_statistics();
        self.updates_due = true;
        self.publish_updates();
        // A clean session: the broker knows no subscription of the instance, and every
        // retained message it sends now is for every route of its topic.
        self.replay.clear();
        self.to_unsubscribe.clear();
        self.subscriptions.connected();
        self.to_subscribe = self.routes.keys().map(|topic| topic.to_string()).collect();
        self.flush_subscriptions();
        if let Some(mirror) = &mut self.mirror {
            mirror.on_connected();
        }
        // Every device with a query is asked for its state, behind the subscriptions that
        // bring the answers.
        self.queries.clear();
        self.last_query = None;
        self.asked = 0;
        for device in self.devices.indices() {
            self.queue_query(device);
        }
    }

    /// Puts the device in `slot` in the line of those to ask for their state, when its
    /// mapping names a query.
    fn queue_query(&mut self, slot: usize) {
        if self.devices[slot].resolved.query.is_some() && !self.queries.contains(&slot) {
            self.queries.push_back(slot);
        }
    }

    /// Where in the line the device is that can be asked now: the first whose source is
    /// available, because nobody else would hear the question. Nothing is asked without a
    /// connection, and nothing before every topic is subscribed: the answer must not arrive
    /// before somebody listens.
    fn next_query(&self) -> Option<usize> {
        if !self.connected || self.queries_off || !self.to_subscribe.is_empty() {
            return None;
        }
        self.queries
            .iter()
            .position(|slot| self.source_available(&self.devices[*slot]))
    }

    /// Asks the next device for its state and holds the one after it back for
    /// [`QUERY_INTERVAL`].
    fn send_query(&mut self) {
        let Some(slot) = self
            .next_query()
            .and_then(|position| self.queries.remove(position))
        else {
            return;
        };
        if let Some(query) = &self.devices[slot].resolved.query {
            self.publish(&query.topic, query.payload.clone(), false);
            self.asked += 1;
        }
        let now = Instant::now();
        self.last_query = Some(now);
        self.query_at = now + QUERY_INTERVAL;
        if self.queries.is_empty() {
            log::info!(
                "{}: asked {} device(s) for their state",
                self.ctx.instance(),
                self.asked
            );
            self.asked = 0;
        }
    }

    /// Whether the source adapter of a device is there.
    fn source_available(&self, state: &DeviceState) -> bool {
        match state.source {
            SourceCheck::Connected => self
                .sources
                .get(&*state.resolved.connected_topic)
                .and_then(|source| source.level)
                .is_some_and(|level| level >= 2),
            SourceCheck::Availability(watch) => self.watches[watch].state == Some(true),
        }
    }

    /// A connection that ended right after a state query may have ended because of it: a
    /// broker whose access rules do not let the instance publish the query can close the
    /// connection (others drop the message silently, which nobody can see). When that happens
    /// [`QUERY_STRIKES`] times in a row, the instance stops asking until it is started again,
    /// so that it does not lose its connection over and over, and says so once.
    fn judge_queries(&mut self) {
        let suspect = self
            .last_query
            .is_some_and(|sent| sent.elapsed() < QUERY_SETTLE);
        self.last_query = None;
        self.queries.clear();
        if !suspect {
            self.query_strikes = 0;
            return;
        }
        self.query_strikes = self.query_strikes.saturating_add(1);
        if self.query_strikes >= QUERY_STRIKES && !self.queries_off {
            self.queries_off = true;
            log::warn!(
                "{}: the connection to {} was lost {QUERY_STRIKES} times in a row right after \
                 a state query; the broker seems to refuse them (may the instance publish the \
                 `query` topics of its devices?). No device is asked for its state any more \
                 until the instance is started again; the devices are bridged as before",
                self.ctx.instance(),
                self.url
            );
        }
    }

    /// A failed or lost connection. A TLS failure (unknown CA, wrong name, expired
    /// certificate) is logged at every attempt with the broker's host, because it does not
    /// heal without a change on one side; other failures are logged once and then at debug
    /// level. The messages never carry credentials: the URL's display has none.
    ///
    /// Without the broker nothing is known about a source any more: the `connected` levels and
    /// the availability topics are forgotten, and every device is unreachable until what
    /// decides its reachability has spoken again after the reconnect.
    async fn on_lost(&mut self, reason: &str, retry_in: Duration, tls: bool) {
        if self.connected {
            self.judge_queries();
        }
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
        for watch in self.watches.iter_mut() {
            watch.state = None;
        }
        for source in self.sources.values_mut() {
            source.level = None;
        }
        self.replay.clear();
        self.to_subscribe.clear();
        self.to_unsubscribe.clear();
        if let Some(mirror) = &mut self.mirror {
            mirror.on_lost();
        }
        for device in self.devices.indices() {
            self.update_reachable(device).await;
        }
    }

    /// A message of the broker. `retained` marks the broker's answer to a subscription: the
    /// last retained message of the topic, not something that was published just now.
    async fn on_message(&mut self, topic: &str, bytes: &[u8], retained: bool) {
        log::debug!(
            "{}: mqtt < {topic}{} {}",
            self.ctx.instance(),
            if retained { " (retained)" } else { "" },
            payload_excerpt(bytes)
        );
        if self
            .mirror
            .as_mut()
            .is_some_and(|mirror| mirror.on_message(topic, bytes, retained))
        {
            return;
        }
        let Some(routes) = recipients(&self.routes, &mut self.replay, topic, retained) else {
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
                    if let Some(source) = self.sources.get_mut(topic) {
                        source.level = level;
                    }
                    let affected: Vec<usize> = self
                        .devices
                        .iter()
                        .filter(|(_, device)| {
                            device.source == SourceCheck::Connected
                                && &*device.resolved.connected_topic == topic
                        })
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
                    // Only an item with an attribute has a status topic to be routed from.
                    let Some(attribute) = item.attribute.attribute else {
                        continue;
                    };
                    match item.transform().inbound(ty, parsed.clone()) {
                        Ok(value) => {
                            let part = item.part;
                            // What the mapping read, whatever the length of the payload.
                            log::debug!(
                                "{}: {}: part {part} {} = {value:?} from {topic}",
                                self.ctx.instance(),
                                state.resolved.key(),
                                item.attribute.name
                            );
                            let reported = value.clone();
                            if let Err(error) = state.handle.set(part, attribute, value).await {
                                // A device the host has just removed is still routed until
                                // its change is taken, a moment later: nothing to warn about.
                                let level = match error {
                                    matter_rs_bridge::Error::UnknownDevice(_) => log::Level::Debug,
                                    _ => log::Level::Warn,
                                };
                                log::log!(
                                    level,
                                    "{}: {}: value from {topic} refused by the bridge: {error}",
                                    self.ctx.instance(),
                                    state.resolved.key()
                                );
                                continue;
                            }
                            self.devices[device].awaited[item_index] = false;
                            self.update_reachable(device).await;
                            self.take_echo(device, part, attribute, &reported).await;
                        }
                        Err(rejected) => log::debug!(
                            "{}: {}: payload on {topic} ignored: {rejected}",
                            self.ctx.instance(),
                            state.resolved.key()
                        ),
                    }
                }
                Route::Action(device, switch) => {
                    self.on_action(device, switch, topic, bytes, retained).await;
                }
                Route::CommissioningSet => {
                    self.on_commissioning_set(topic, bytes, retained).await;
                }
                Route::UpdateSet => self.on_update_set(topic, bytes, retained),
            }
        }
    }

    /// A message on the instance's `set` item for the commissioning window: the request goes
    /// to the host, and the status item follows the node's state like after any other change.
    ///
    /// A retained message is refused: a `set` is a request of the moment it is sent, and a
    /// retained one would open the window again at every connect.
    async fn on_commissioning_set(&mut self, topic: &str, bytes: &[u8], retained: bool) {
        // A refused or failed request is logged with its topic and payload (specification
        // section 3.3).
        if retained {
            log::warn!(
                "{}: retained message on {topic} ignored (payload {}); a `set` message must \
                 not be retained, clear it with an empty retained message",
                self.ctx.instance(),
                payload_excerpt(bytes)
            );
            return;
        }
        let request = match commissioning::parse(bytes) {
            Ok(request) => request,
            Err(refused) => {
                log::warn!(
                    "{}: message on {topic} refused (payload {}): {refused}",
                    self.ctx.instance(),
                    payload_excerpt(bytes)
                );
                return;
            }
        };
        let control = self.ctx.commissioning();
        let result = match request {
            WindowRequest::Open(duration) => control.open(duration).await,
            WindowRequest::Close => control.close().await,
        };
        match result {
            Ok(()) => log::debug!(
                "{}: {request:?} from {topic} passed on",
                self.ctx.instance()
            ),
            Err(error) => {
                let reason = match &error {
                    Error::Bridge(inner) => inner.to_string(),
                    Error::Engine(inner) => inner.to_string(),
                    other => other.to_string(),
                };
                log::warn!(
                    "{}: message on {topic} failed (payload {}): {reason}",
                    self.ctx.instance(),
                    payload_excerpt(bytes)
                );
            }
        }
    }

    /// A message on the instance's `set` item for the update of the service: the version goes
    /// to the host, which installs it if it is the one offered now. How it goes on shows in
    /// the status.
    fn on_update_set(&self, topic: &str, bytes: &[u8], retained: bool) {
        let label = self.ctx.instance();
        if retained {
            log::warn!(
                "{label}: ignored the retained set on {topic}; a `set` message must not be \
                 retained, clear it with an empty retained message"
            );
            return;
        }
        let version = match service_update::version_of(bytes) {
            Ok(version) => version,
            Err(reason) => {
                log::warn!("{label}: the set on {topic} was not carried out: {reason}");
                return;
            }
        };
        let Some(updates) = &self.updates else {
            return;
        };
        // The answer is awaited beside the adapter, which serves everything else meanwhile.
        let answer = updates.install(version);
        let (label, topic) = (label.to_string(), topic.to_owned());
        tokio::spawn(async move {
            match answer.await {
                Ok(()) => log::info!(
                    "{label}: the installation of version {version} was started by {topic}"
                ),
                Err(refused) => {
                    log::warn!("{label}: the set on {topic} was not carried out: {refused}");
                }
            }
        });
    }

    /// A message on the action topic of a switch part. Only a live message with an action
    /// value the part's events table lists is an event:
    ///
    /// - the broker's retained message is a press from before the subscription and is not
    ///   replayed;
    /// - a message without an action value (the source cleared it, or reports something else
    ///   on the same topic) says nothing;
    /// - a value no events table of the device lists is logged once and ignored. The buttons
    ///   of a remote share one topic, so a value of another button is not unknown.
    async fn on_action(
        &mut self,
        device: usize,
        index: usize,
        topic: &str,
        bytes: &[u8],
        retained: bool,
    ) {
        let instance = self.ctx.instance();
        let state = &mut self.devices[device];
        let switch = &state.resolved.switches[index];
        let Some(action) = switch.action(bytes) else {
            return;
        };
        let Some(event) = switch.event(&action) else {
            let elsewhere = state.resolved.switches.iter().any(|other| {
                other.topic == switch.topic
                    && other.path == switch.path
                    && other.event(&action).is_some()
            });
            let logged = state
                .unknown_actions
                .iter()
                .any(|known| known.eq_ignore_ascii_case(&action));
            if !elsewhere && !logged && state.unknown_actions.len() < MAX_UNKNOWN_ACTIONS {
                log::debug!(
                    "{instance}: {}: action `{}` on {topic} is in no events table of the \
                     device and is ignored",
                    state.resolved.key(),
                    events::loggable(&action)
                );
                state.unknown_actions.push(action);
            }
            return;
        };
        if retained {
            log::debug!(
                "{instance}: {}: retained action `{}` on {topic} happened before the \
                 subscription and is no event",
                state.resolved.key(),
                events::loggable(&action)
            );
            return;
        }
        let part = switch.part;
        let counts_presses = switch.counts_presses();
        for reported in events::sequence(event, counts_presses, &mut state.held[index]) {
            if let Err(error) = state.handle.emit(part, reported).await {
                // A device the host has just removed is still routed until its change is
                // taken, a moment later: nothing to warn about.
                let level = match error {
                    matter_rs_bridge::Error::UnknownDevice(_) => log::Level::Debug,
                    _ => log::Level::Warn,
                };
                log::log!(
                    level,
                    "{instance}: {}: event `{}` from {topic} refused by the bridge: {error}",
                    state.resolved.key(),
                    event.name()
                );
                return;
            }
        }
    }

    async fn update_reachable(&mut self, device: usize) {
        let state = &self.devices[device];
        let available = |watch: usize| self.watches[watch].state == Some(true);
        let source_available = self.source_available(state);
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
        let CommandEvent {
            key,
            part,
            command,
            confirmation,
        } = command;
        let Some(device) = self.slot_of(&key) else {
            // A confirmation dropped here is answered `Failure` by the bridge.
            log::debug!(
                "{}: command for unknown device {key} dropped",
                self.ctx.instance()
            );
            return;
        };
        // A rename that names a part comes from a device in the split layout: the part is a
        // device of its own for controllers, but not for the source, whose `name` names the
        // whole device.
        let part_renamed = part.is_some() && matches!(command, DeviceCommand::Rename(_));
        let part = part.unwrap_or(0);
        // What the device must report, from what it reported last: in confirm mode the bridge
        // sets nothing before the confirmation.
        let echo = confirmation.as_ref().and_then(|_| {
            let state = &self.devices[device];
            let handle = &state.handle;
            echo::expect(&state.resolved, part, &command, &|part, attribute| {
                handle.value(part, attribute)
            })
        });
        let has_echo = echo.is_some();
        let published = match command {
            DeviceCommand::SetOnOff { on } => {
                self.set_item(device, part, "on-off", Value::Bool(on))
            }
            DeviceCommand::SetLevel { level, on_off, .. } => {
                let level = self.set_item(device, part, "level", Value::U8(level));
                let on_off =
                    on_off.is_none_or(|on| self.set_item(device, part, "on-off", Value::Bool(on)));
                level && on_off
            }
            DeviceCommand::SetColorTemperature { mireds, .. } => {
                self.set_item(device, part, "color-temperature", Value::U16(mireds))
            }
            DeviceCommand::SetHue { hue, .. } => self.set_item(device, part, "hue", Value::U8(hue)),
            DeviceCommand::SetSaturation { saturation, .. } => {
                self.set_item(device, part, "saturation", Value::U8(saturation))
            }
            DeviceCommand::SetHueAndSaturation {
                hue, saturation, ..
            } => {
                let hue = self.set_item(device, part, "hue", Value::U8(hue));
                let saturation = self.set_item(device, part, "saturation", Value::U8(saturation));
                hue && saturation
            }
            DeviceCommand::SetColorXy { x, y, .. } => {
                let x = self.set_item(device, part, "color-x", Value::U16(x));
                let y = self.set_item(device, part, "color-y", Value::U16(y));
                x && y
            }
            DeviceCommand::OpenCovering => {
                self.set_item(device, part, "command", Value::U8(attributes::COMMAND_OPEN))
            }
            DeviceCommand::CloseCovering => self.set_item(
                device,
                part,
                "command",
                Value::U8(attributes::COMMAND_CLOSE),
            ),
            DeviceCommand::StopCovering => {
                self.set_item(device, part, "command", Value::U8(attributes::COMMAND_STOP))
            }
            DeviceCommand::SetLiftPosition { percent100ths } => {
                self.set_item(device, part, "position", Value::U16(percent100ths))
            }
            DeviceCommand::SetTiltPosition { percent100ths } => {
                self.set_item(device, part, "tilt", Value::U16(percent100ths))
            }
            DeviceCommand::SetHeatingSetpoint { temperature } => {
                self.set_item(device, part, "heating-setpoint", Value::I16(temperature))
            }
            DeviceCommand::SetCoolingSetpoint { temperature } => {
                self.set_item(device, part, "cooling-setpoint", Value::I16(temperature))
            }
            DeviceCommand::SetSystemMode { mode } => self.set_item(
                device,
                part,
                attributes::SYSTEM_MODE,
                Value::U8(mode.value()),
            ),
            DeviceCommand::Rename(label) if part_renamed => {
                log::debug!(
                    "{}: part {part} of {} renamed to {label}; the source names only the whole \
                     device, so the bridge keeps the name",
                    self.ctx.instance(),
                    self.devices[device].resolved.key()
                );
                true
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
                        self.publish(&topic, text, false)
                    }
                    None => {
                        log::debug!(
                            "{}: {} renamed to {label}; the mapping names no topic for `name`",
                            self.ctx.instance(),
                            state.resolved.key()
                        );
                        true
                    }
                }
            }
            DeviceCommand::Written { attribute, value } => {
                self.set_attribute(device, part, attribute, value);
                true
            }
            DeviceCommand::Identify { .. } | DeviceCommand::TriggerEffect { .. } => {
                log::debug!(
                    "{}: {}: identify is not mapped to MQTT",
                    self.ctx.instance(),
                    self.devices[device].resolved.key()
                );
                true
            }
            DeviceCommand::Raw { response, .. } => {
                let _ = response.fail(Status::UnsupportedCommand).await;
                true
            }
            DeviceCommand::Write { response, .. } => {
                let _ = response.fail(Status::UnsupportedWrite).await;
                true
            }
            _ => true,
        };
        if let Some(confirmation) = confirmation {
            if !has_echo {
                log::debug!(
                    "{}: {key}: the mapping of source {} has no status item that shows the \
                     command; it is answered without waiting for an echo",
                    self.ctx.instance(),
                    self.devices[device].resolved.source
                );
            }
            self.await_echo(device, echo, published, confirmation).await;
        }
    }

    /// Confirms a command of a device in confirm mode at once, fails it, or keeps it until
    /// the device's echo or the deadline: at once when the mapping shows nothing of it
    /// (`echo` is `None`) or the device meets it already; `Failure` when the `set` did not go
    /// out.
    async fn await_echo(
        &mut self,
        device: usize,
        echo: Option<Echo>,
        published: bool,
        confirmation: Confirmation,
    ) {
        let Some(echo) = echo else {
            let _ = confirmation.confirm().await;
            return;
        };
        if !published || !self.connected {
            log::info!(
                "{}: {}: command not confirmed: {}; answered Failure",
                self.ctx.instance(),
                self.devices[device].resolved.key(),
                if self.connected {
                    "its `set` could not be published"
                } else {
                    "the broker is not connected"
                }
            );
            let _ = confirmation.fail(Status::Failure).await;
            return;
        }
        if echo.is_met() {
            let _ = confirmation.confirm().await;
            return;
        }
        let deadline = Instant::now() + confirmation.timeout();
        self.confirming.push(Waiting {
            device,
            echo,
            confirmation,
            deadline,
        });
    }

    /// Takes a report of a device for the commands that wait for its echo: a command whose
    /// echo is complete is confirmed.
    async fn take_echo(
        &mut self,
        device: usize,
        part: PartIndex,
        attribute: Attribute,
        value: &Value,
    ) {
        let mut done = Vec::new();
        let mut index = 0;
        while index < self.confirming.len() {
            let waiting = &mut self.confirming[index];
            if waiting.device == device
                && waiting.echo.report(part, attribute, value)
                && waiting.echo.is_met()
            {
                done.push(self.confirming.swap_remove(index));
            } else {
                index += 1;
            }
        }
        for waiting in done {
            let key = self.devices[waiting.device].resolved.key();
            match waiting.confirmation.confirm().await {
                Ok(Some(status)) if !status.is_success() => log::info!(
                    "{}: {key}: command confirmed by the device, but the bridge could not set \
                     its values; answered {status:?}",
                    self.ctx.instance()
                ),
                Ok(_) => log::debug!("{}: {key}: command confirmed", self.ctx.instance()),
                Err(_) => log::info!(
                    "{}: {key}: the device confirmed a command after it was answered Failure",
                    self.ctx.instance()
                ),
            }
        }
    }

    /// Gives up the commands whose echo did not come within the bridge's response timeout;
    /// the bridge answers them `Failure`.
    fn give_up_echoes(&mut self) {
        let now = Instant::now();
        let mut index = 0;
        while index < self.confirming.len() {
            if self.confirming[index].deadline > now {
                index += 1;
                continue;
            }
            let waiting = self.confirming.swap_remove(index);
            log::info!(
                "{}: {}: no echo of the command within {:?}; answered Failure",
                self.ctx.instance(),
                self.devices[waiting.device].resolved.key(),
                waiting.confirmation.timeout()
            );
            // Dropped unconfirmed: the bridge answers `Failure`, unless its own timeout did.
            drop(waiting);
        }
    }

    /// Publishes a `set` for the attribute `name` of a part; whether it went out.
    fn set_item(&self, device: usize, part: PartIndex, name: &str, value: Value) -> bool {
        let state = &self.devices[device];
        let Some(item) = state.resolved.item(part, name) else {
            log::debug!(
                "{}: {}: part {part} has no `{name}` item",
                self.ctx.instance(),
                state.resolved.key()
            );
            return false;
        };
        self.publish_set(device, item, &value)
    }

    /// Publishes a `set` for a written attribute, when the mapping has an item for it.
    fn set_attribute(&self, device: usize, part: PartIndex, attribute: Attribute, value: Value) {
        let state = &self.devices[device];
        match state
            .resolved
            .items
            .iter()
            .find(|item| item.part == part && item.attribute.attribute == Some(attribute))
        {
            Some(item) => {
                self.publish_set(device, item, &value);
            }
            None => log::debug!(
                "{}: {}: written attribute {attribute} is not mapped",
                self.ctx.instance(),
                state.resolved.key()
            ),
        }
    }

    /// Publishes a `set` of an item; whether it went out.
    fn publish_set(&self, device: usize, item: &mapping::ResolvedItem, value: &Value) -> bool {
        let key = self.devices[device].resolved.key();
        let Some(topic) = &item.set_topic else {
            log::debug!(
                "{}: {key}: `{}` has a fixed value, nothing to set",
                self.ctx.instance(),
                item.attribute.name
            );
            return false;
        };
        let Some(wire) = item.transform().outbound(item.attribute.value_type, value) else {
            log::warn!(
                "{}: {key}: `{}` has no representation for {value:?} under its mapping",
                self.ctx.instance(),
                item.attribute.name
            );
            return false;
        };
        let text = if self.config.set_json {
            payload::encode_val(wire)
        } else {
            payload::encode_plain(&wire)
        };
        self.publish(topic, text, false)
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

/// Whether `new` is the device `old` under another name, and nothing else differs.
fn only_renamed(old: &ResolvedDevice, new: &ResolvedDevice) -> bool {
    if old.spec.name == new.spec.name {
        return false;
    }
    let mut under_the_old_name = new.clone();
    Arc::make_mut(&mut under_the_old_name.spec)
        .name
        .clone_from(&old.spec.name);
    under_the_old_name == *old
}

/// The routes a message on `topic` goes to; `None` when the topic has none.
///
/// A live message goes to every route of its topic. A retained message is the broker's answer
/// to a subscription. After a device change subscribed the topic (`replay` has an entry for
/// it), it is for the routes the change added: the others have followed the topic all along
/// and have its value, or a newer one. When a live message came first, the retained one is
/// older than what everybody has and goes nowhere.
fn recipients(
    routes: &HashMap<Arc<str>, Vec<Route>>,
    replay: &mut HashMap<String, Vec<Route>>,
    topic: &str,
    retained: bool,
) -> Option<Vec<Route>> {
    let all = routes.get(topic)?;
    if retained {
        return Some(replay.remove(topic).unwrap_or_else(|| all.clone()));
    }
    if let Some(waiting) = replay.get_mut(topic) {
        waiting.clear();
    }
    Some(all.clone())
}

/// Adds `route` to the routes of `topic`. A new entry takes the caller's string as its key
/// instead of a copy and reserves room for one route, which is what most topics have.
fn add_route(routes: &mut HashMap<Arc<str>, Vec<Route>>, topic: &Arc<str>, route: Route) {
    if let Some(known) = routes.get_mut(&**topic) {
        known.push(route);
    } else {
        routes.insert(Arc::clone(topic), vec![route]);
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
    // Whether the current connection stands: only then does a failure cost requests.
    let mut connected = false;
    loop {
        let polled = tokio::select! {
            _ = stop.changed() => return,
            polled = eventloop.poll() => polled,
        };
        match polled {
            Ok(event) => {
                if matches!(event, Event::Incoming(Incoming::ConnAck(_))) {
                    attempt = 0;
                    connected = true;
                }
                if events.send(Net::Event(event)).await.is_err() {
                    return;
                }
            }
            Err(error) => {
                let retry_in = backoff(attempt, &reconnect);
                attempt = attempt.saturating_add(1);
                // The event loop has just moved the queued requests to `pending`, which it
                // clears at the next connection (a clean session).
                let (unreported, discarded) = if std::mem::take(&mut connected) {
                    let unreported = eventloop
                        .state
                        .events
                        .iter()
                        .filter(|event| matches!(event, Event::Outgoing(Outgoing::Subscribe(_))))
                        .count();
                    let discarded = eventloop
                        .pending
                        .iter()
                        .filter(|request| matches!(request, rumqttc::Request::Subscribe(_)))
                        .count();
                    (unreported, discarded)
                } else {
                    (0, 0)
                };
                let lost = Net::Lost {
                    reason: error.to_string(),
                    retry_in,
                    tls: is_tls_failure(&error),
                    unreported_subscriptions: unreported,
                    discarded_subscriptions: discarded,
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

/// The longest part of a payload the `debug` log shows, in bytes. A state message of
/// `Zigbee2MQTT` carries every value of the device in one object and is often longer than a
/// few hundred bytes; the values the mappings read are logged on their own besides.
const MAX_LOGGED_PAYLOAD: usize = 2048;

/// A payload as the `debug` log shows it: as text, cut after [`MAX_LOGGED_PAYLOAD`] bytes at
/// a character boundary, with the full length named when it is cut.
fn payload_excerpt(bytes: &[u8]) -> String {
    if bytes.len() <= MAX_LOGGED_PAYLOAD {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut text = String::from_utf8_lossy(&bytes[..MAX_LOGGED_PAYLOAD]).into_owned();
    // A character cut in half becomes the replacement character; drop it.
    if text.ends_with(char::REPLACEMENT_CHARACTER) {
        text.pop();
    }
    format!("{text}... ({} bytes)", bytes.len())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use matter_rs_adapter_api::{AdapterFactory, AdapterId, DeviceSettings, Error};
    use matter_rs_bridge::{DeviceKey, DeviceKind};

    use std::collections::HashMap;
    use std::sync::Arc;

    use super::{
        Definition, MAX_LOGGED_PAYLOAD, MqttAdapter, Route, Slots, add_route, backoff,
        payload_excerpt, recipients, resolve_devices,
    };
    use crate::config::{Config, Reconnect};
    use crate::mapping::{DeviceDefinition, Mapping, PartDefinition};

    fn config(text: &str) -> Config {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn a_payload_is_logged_whole_up_to_the_cap() {
        let state = format!(
            r#"{{"position":77,"motor_state":"closing","x":"{}"}}"#,
            "y".repeat(300)
        );
        assert_eq!(payload_excerpt(state.as_bytes()), state);
        let long = "a".repeat(MAX_LOGGED_PAYLOAD + 10);
        assert_eq!(
            payload_excerpt(long.as_bytes()),
            format!("{}... ({} bytes)", &long[..MAX_LOGGED_PAYLOAD], long.len())
        );
        // Cut in the middle of a two-byte character: no half character is shown.
        let umlauts = format!("{}{}", "a".repeat(MAX_LOGGED_PAYLOAD - 1), "ä".repeat(4));
        let excerpt = payload_excerpt(umlauts.as_bytes());
        assert_eq!(
            excerpt,
            format!(
                "{}... ({} bytes)",
                "a".repeat(MAX_LOGGED_PAYLOAD - 1),
                umlauts.len()
            )
        );
        assert_eq!(payload_excerpt(&[0xff, b'x']), "\u{fffd}x");
    }

    #[test]
    fn slots_keep_their_index_and_reuse_free_ones() {
        let mut slots = Slots::new();
        assert!(slots.is_empty());
        let (a, b, c) = (slots.insert("a"), slots.insert("b"), slots.insert("c"));
        assert_eq!((a, b, c), (0, 1, 2));
        assert_eq!(slots.remove(b), Some("b"));
        assert_eq!(slots.remove(b), None);
        assert_eq!(slots.remove(7), None);
        // The others stay where they are; the free slot is taken first.
        assert_eq!((slots[a], slots[c]), ("a", "c"));
        assert_eq!(slots.indices(), [0, 2]);
        assert_eq!(slots.insert("d"), 1);
        assert_eq!(slots.insert("e"), 3);
        slots[a] = "A";
        for entry in slots.iter_mut() {
            assert!(!entry.is_empty());
        }
        let entries: Vec<(usize, &str)> = slots.iter().map(|(i, e)| (i, *e)).collect();
        assert_eq!(entries, [(0, "A"), (1, "d"), (2, "c"), (3, "e")]);
        assert_eq!(slots.len(), 4);
    }

    #[test]
    fn slots_reserve_exactly_what_is_asked_for() {
        let mut slots: Slots<u64> = Slots::with_capacity(3);
        assert_eq!(slots.entries.capacity(), 3);
        for value in 0..3 {
            slots.insert(value);
        }
        assert_eq!(slots.entries.capacity(), 3);
        assert_eq!(slots.len(), 3);
    }

    #[test]
    fn a_route_shares_the_topic_string_of_its_item() {
        let config = config("url = \"mqtt://broker\"");
        let resolved = resolve_devices(&config, &[lamp("hue/lamp").into()]).unwrap();
        let topic = resolved[0].items[0].status_topic.as_ref().unwrap();

        let mut routes = HashMap::new();
        add_route(&mut routes, topic, Route::Status(0, 0));
        let (key, to) = routes.get_key_value("hue/status/lamp/on_off").unwrap();
        // The key is the item's string, not a copy of it.
        assert!(Arc::ptr_eq(key, topic));
        assert_eq!(to, &vec![Route::Status(0, 0)]);
        assert_eq!(to.capacity(), 1);

        // A second route of the topic, under a string of its own, joins the entry.
        add_route(
            &mut routes,
            &Arc::from("hue/status/lamp/on_off"),
            Route::Status(1, 0),
        );
        assert_eq!(routes.len(), 1);
        let (key, to) = routes.get_key_value("hue/status/lamp/on_off").unwrap();
        assert!(Arc::ptr_eq(key, topic));
        assert_eq!(to, &vec![Route::Status(0, 0), Route::Status(1, 0)]);
    }

    #[test]
    fn a_retained_message_after_a_change_is_for_the_new_routes_only() {
        let (old, new) = (Route::Status(0, 0), Route::Status(1, 0));
        let routes: HashMap<Arc<str>, Vec<Route>> =
            HashMap::from([(Arc::from("hue/status/lamp/on_off"), vec![old, new])]);
        let topic = "hue/status/lamp/on_off";
        let waiting = || HashMap::from([(topic.to_owned(), vec![new])]);

        // No route, no recipient.
        let mut replay = waiting();
        assert_eq!(recipients(&routes, &mut replay, "hue/other", true), None);
        assert_eq!(recipients(&routes, &mut replay, "hue/other", false), None);
        assert_eq!(replay.len(), 1);

        // Without a change every message is for every route: a start, a reconnect.
        let mut replay = HashMap::new();
        for retained in [true, false] {
            let to = recipients(&routes, &mut replay, topic, retained);
            assert_eq!(to, Some(vec![old, new]));
        }
        assert!(replay.is_empty());

        // The retained message a change asked for goes to the route the change added, once.
        let mut replay = waiting();
        assert_eq!(
            recipients(&routes, &mut replay, topic, true),
            Some(vec![new])
        );
        assert!(replay.is_empty());
        assert_eq!(
            recipients(&routes, &mut replay, topic, false),
            Some(vec![old, new])
        );

        // A live message first: it is for everybody, and the retained one that follows is
        // older than what everybody has.
        let mut replay = waiting();
        assert_eq!(
            recipients(&routes, &mut replay, topic, false),
            Some(vec![old, new])
        );
        assert_eq!(recipients(&routes, &mut replay, topic, true), Some(vec![]));
        assert!(replay.is_empty());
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
    #[test]
    fn a_device_is_reachable_when_its_source_is_there_and_nothing_is_awaited() {
        use super::wants_reachable;
        // Nothing awaited: a sensor whose required value may be null, a device whose values
        // have all arrived or are remembered.
        assert!(wants_reachable(true, true, None, &[]));
        assert!(wants_reachable(true, true, None, &[false, false]));
        // One required value that cannot be null has never been seen.
        assert!(!wants_reachable(true, true, None, &[false, true]));
        // The source, the device's availability topic and its online item still decide.
        assert!(!wants_reachable(false, true, None, &[false]));
        assert!(!wants_reachable(true, false, None, &[false]));
        assert!(!wants_reachable(true, true, Some(None), &[false]));
        assert!(!wants_reachable(true, true, Some(Some(false)), &[false]));
        assert!(wants_reachable(true, true, Some(Some(true)), &[false]));
    }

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
            layout: matter_rs_bridge::Layout::Composed,
            key: DeviceKey::new("lamp").unwrap(),
            name: "Lamp".into(),
            parts: vec![PartDefinition {
                kind: DeviceKind::OnOffLight,
                label: None,
                name: None,
            }],
            mapping: Arc::new(toml::from_str(&format!("source = \"{source}\"")).unwrap()),
        }
    }

    #[test]
    fn definitions_carry_the_mapping_as_settings() {
        let definition = lamp("hue/lamp");
        let generic = Definition::from(definition.clone());
        assert_eq!(generic.key, definition.key);
        assert_eq!(generic.name, "Lamp");
        assert_eq!(generic.parts[0].kind, DeviceKind::OnOffLight);
        assert_eq!(
            generic.settings.get::<Mapping>(),
            Some(&*definition.mapping)
        );
        // The settings carry the definition's mapping itself, not a copy.
        assert!(Arc::ptr_eq(
            &generic.settings.get_shared::<Mapping>().unwrap(),
            &definition.mapping
        ));

        let config = config("url = \"mqtt://broker\"");
        let resolved = resolve_devices(&config, &[generic]).expect("the mapping resolves");
        assert_eq!(resolved[0].source, "hue/lamp");
        assert_eq!(&*resolved[0].connected_topic, "hue/connected");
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

        // A query must not go to the instance's own items, its `set` item among them.
        let mut asks_itself = lamp("hue/lamp");
        asks_itself.mapping = Arc::new(
            toml::from_str(
                "source = \"hue/lamp\"\nquery = { topic = \"matter/set/commissioning/window\" }",
            )
            .unwrap(),
        );
        let own_query = resolve(&[asks_itself.into()]);
        assert!(own_query.contains("`query` topic"), "{own_query}");

        let mut foreign: Definition = lamp("hue/lamp").into();
        foreign.settings = DeviceSettings::new(String::from("hue/lamp"));
        let wrong = resolve(&[foreign.clone()]);
        assert!(wrong.contains("Mapping"), "{wrong}");
        foreign.settings = DeviceSettings::none();
        let missing = resolve(&[foreign]);
        assert!(missing.contains("no settings"), "{missing}");
    }
}
