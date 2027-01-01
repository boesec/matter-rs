//! Shared helpers of the integration tests: an in-process rumqttd broker, a TCP proxy that can
//! cut the connection, a plain MQTT client that plays the other adapters, a bridge on the fake
//! engine with the adapter under the supervisor, and a log capture.

#![allow(dead_code)]

#[cfg(feature = "role-controller")]
pub mod controlled;

use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use matter_rs_adapter_api::{
    AdapterFactory, AdapterId, DeviceChange, DeviceUpdate, Health, Supervisor, SupervisorOptions,
    TokioTimer,
};
use matter_rs_adapter_mqtt::{Config, DeviceDefinition, MqttAdapter};
use matter_rs_bridge::{Bridge, DeviceKey, DeviceKind, Options};
use matter_rs_engine::testing::FakeEngine;
use matter_rs_engine::{
    Attestation, AttributeId, ClusterId, EndpointId, MemoryStorage, NetworkConfig, NodeIdentity,
    ProductId, Secret, Value, VendorId,
};
use minijinja::{Environment, UndefinedBehavior, value::Serde};
use rumqttc::{AsyncClient, Event, Incoming, MqttOptions, QoS};
use tokio::io::copy_bidirectional;
use tokio::net::TcpStream as TokioTcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub const VENDOR_ID: u16 = 0xFFF1;
pub const PRODUCT_ID: u16 = 0x8001;
pub const ON_OFF: ClusterId = ClusterId::new(0x0006);
pub const LEVEL_CONTROL: ClusterId = ClusterId::new(0x0008);
pub const TEMPERATURE: ClusterId = ClusterId::new(0x0402);
pub const BRIDGED_DEVICE: ClusterId = ClusterId::new(0x0039);
pub const REACHABLE: AttributeId = AttributeId::new(0x0011);
pub const MEASURED: AttributeId = AttributeId::new(0x0000);
pub const WAIT: Duration = Duration::from_secs(10);

/// A TCP port that was free a moment ago. Nothing keeps it free: another test or process may
/// take it before the caller binds it, so whoever binds it must check that it got it.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind an ephemeral port")
        .local_addr()
        .expect("local address")
        .port()
}

/// A loopback port on which nobody listens, for as long as the value lives: the port is bound
/// but not listening, so a connection to it is refused and nobody else can take it meanwhile.
pub struct ClosedPort {
    pub port: u16,
    _socket: tokio::net::TcpSocket,
}

impl ClosedPort {
    pub fn new() -> Self {
        let socket = tokio::net::TcpSocket::new_v4().expect("create a socket");
        socket
            .bind(([127, 0, 0, 1], 0).into())
            .expect("bind an ephemeral port");
        let port = socket.local_addr().expect("local address").port();
        Self {
            port,
            _socket: socket,
        }
    }
}

/// Starts a rumqttd broker on a free port of the loopback interface and waits until it accepts
/// connections. The broker's threads live until the test process ends.
pub fn start_broker() -> u16 {
    start_broker_for_payloads(20_480)
}

/// Like [`start_broker`], for payloads of up to `max_payload_size` bytes.
///
/// rumqttd takes a port, not a listener, so the port is picked first and bound by the broker a
/// moment later. In between another broker or proxy (of a test running in parallel, in this
/// process or another) may take it; rumqttd then stops its listener silently, and a test that
/// only checked that the port answers would share a broker with another test. So the broker is
/// asked through an in-process link whether the connections on the port reach it, and a broker
/// that lost its port is replaced by one on another port.
pub fn start_broker_for_payloads(max_payload_size: usize) -> u16 {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(port) = try_start_broker(free_port(), max_payload_size, deadline) {
            return port;
        }
        assert!(Instant::now() < deadline, "no broker of this test listens");
    }
}

/// Starts a broker on `port` and returns the port once a connection to it provably reaches
/// this broker; `None` when the broker could not bind the port.
pub fn try_start_broker(port: u16, max_payload_size: usize, deadline: Instant) -> Option<u16> {
    static PROBES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let listen: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut v4 = HashMap::new();
    v4.insert(
        String::from("1"),
        rumqttd::ServerSettings {
            name: String::from("v4-1"),
            listen,
            tls: None,
            next_connection_delay_ms: 1,
            connections: rumqttd::ConnectionSettings {
                connection_timeout_ms: 60_000,
                max_payload_size,
                max_inflight_count: 100,
                auth: None,
                external_auth: None,
                dynamic_filters: true,
            },
        },
    );
    let config = rumqttd::Config {
        id: 0,
        router: rumqttd::RouterConfig {
            max_connections: 100,
            max_outgoing_packet_count: 200,
            max_segment_size: 104_857_600,
            max_segment_count: 10,
            ..rumqttd::RouterConfig::default()
        },
        v4: Some(v4),
        ..rumqttd::Config::default()
    };
    let mut broker = rumqttd::Broker::new(config);
    // The probe: a topic only this broker's link listens on, unique among the test processes.
    // A client id must not contain `/`; the link and the probing client need one each.
    let id = format!(
        "harness-probe-{}-{}",
        std::process::id(),
        PROBES.fetch_add(1, Ordering::Relaxed)
    );
    let probe = id.replace('-', "/");
    let (mut link_tx, mut link_rx) = broker.link(&id).expect("link to the broker");
    link_tx
        .subscribe(probe.clone())
        .expect("subscribe the probe");
    // `start` returns only when the listener has stopped, which right after the start means
    // that the port was taken.
    let server = thread::Builder::new()
        .name(format!("rumqttd-{port}"))
        .spawn(move || {
            if let Err(error) = broker.start() {
                eprintln!("rumqttd stopped: {error}");
            }
        })
        .expect("spawn the broker thread");
    loop {
        if server.is_finished() {
            return None;
        }
        assert!(
            Instant::now() < deadline,
            "the broker does not answer the probe"
        );
        if send_probe(listen, &format!("{id}-tcp"), &probe).is_ok() {
            let wait = (Instant::now() + Duration::from_millis(200)).min(deadline);
            while let Ok(Some(notification)) = link_rx.recv_deadline(wait) {
                if matches!(&notification, rumqttd::Notification::Forward(forward)
                    if forward.publish.topic == probe.as_bytes())
                {
                    return Some(port);
                }
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Connects to `address` as a plain MQTT 3.1.1 client `id` and publishes an empty message on
/// `topic`. An error means that nothing (or no MQTT broker) answered.
fn send_probe(address: SocketAddr, id: &str, topic: &str) -> std::io::Result<()> {
    use std::io::{Read, Write};

    fn string(bytes: &mut Vec<u8>, text: &str) {
        let length = u16::try_from(text.len()).expect("a short string");
        bytes.extend_from_slice(&length.to_be_bytes());
        bytes.extend_from_slice(text.as_bytes());
    }
    fn packet(kind: u8, body: &[u8]) -> Vec<u8> {
        let length = u8::try_from(body.len()).expect("a packet under 128 bytes");
        assert!(length < 128, "a packet under 128 bytes");
        let mut bytes = vec![kind, length];
        bytes.extend_from_slice(body);
        bytes
    }

    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(1))?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    // CONNECT: protocol name and level 4, a clean session, a keep-alive of 10 s, the client id.
    let mut connect = Vec::new();
    string(&mut connect, "MQTT");
    connect.extend_from_slice(&[4, 0x02, 0, 10]);
    string(&mut connect, id);
    stream.write_all(&packet(0x10, &connect))?;
    let mut connack = [0_u8; 4];
    stream.read_exact(&mut connack)?;
    if connack != [0x20, 2, 0, 0] {
        return Err(std::io::Error::other("no MQTT broker accepted the probe"));
    }
    // PUBLISH at QoS 0 without payload, then DISCONNECT.
    let mut publish = Vec::new();
    string(&mut publish, topic);
    stream.write_all(&packet(0x30, &publish))?;
    stream.write_all(&[0xE0, 0])?;
    Ok(())
}

/// A TCP proxy in front of the broker: the adapter connects to the proxy, so a test can cut the
/// connection and refuse new ones (`cut`) and let them through again (`restore`).
pub struct Proxy {
    pub port: u16,
    enabled: Arc<AtomicBool>,
    connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept: JoinHandle<()>,
}

impl Proxy {
    pub async fn start(target_port: u16) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the proxy");
        let port = listener.local_addr().expect("proxy address").port();
        let enabled = Arc::new(AtomicBool::new(true));
        let connections: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let accept = tokio::spawn({
            let enabled = Arc::clone(&enabled);
            let connections = Arc::clone(&connections);
            async move {
                loop {
                    let Ok((mut client, _)) = listener.accept().await else {
                        return;
                    };
                    if !enabled.load(Ordering::SeqCst) {
                        drop(client);
                        continue;
                    }
                    let Ok(mut upstream) =
                        TokioTcpStream::connect(("127.0.0.1", target_port)).await
                    else {
                        drop(client);
                        continue;
                    };
                    let task = tokio::spawn(async move {
                        let _ = copy_bidirectional(&mut client, &mut upstream).await;
                    });
                    connections.lock().unwrap().push(task);
                }
            }
        });
        Self {
            port,
            enabled,
            connections,
            accept,
        }
    }

    /// Drops every forwarded connection and refuses new ones.
    pub fn cut(&self) {
        self.enabled.store(false, Ordering::SeqCst);
        for task in self.connections.lock().unwrap().drain(..) {
            task.abort();
        }
    }

    /// Lets connections through again.
    pub fn restore(&self) {
        self.enabled.store(true, Ordering::SeqCst);
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.cut();
        self.accept.abort();
    }
}

/// What a client asked the broker for, as a [`Tap`] saw it on the wire.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Request {
    /// A topic filter of a SUBSCRIBE packet.
    Subscribe(String),
    /// A topic filter of an UNSUBSCRIBE packet.
    Unsubscribe(String),
}

/// A TCP proxy in front of the broker that reads along: it records every topic filter the
/// adapter subscribes and unsubscribes, in the order of the wire. That is how a test sees that
/// a topic was *not* subscribed again.
pub struct Tap {
    pub port: u16,
    requests: Arc<Mutex<Vec<Request>>>,
    accept: JoinHandle<()>,
}

impl Tap {
    pub async fn start(target_port: u16) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the tap");
        let port = listener.local_addr().expect("tap address").port();
        let requests: Arc<Mutex<Vec<Request>>> = Arc::new(Mutex::new(Vec::new()));
        let accept = tokio::spawn({
            let requests = Arc::clone(&requests);
            async move {
                loop {
                    let Ok((client, _)) = listener.accept().await else {
                        return;
                    };
                    let Ok(upstream) = TokioTcpStream::connect(("127.0.0.1", target_port)).await
                    else {
                        continue;
                    };
                    let (mut from_client, mut to_client) = client.into_split();
                    let (mut from_broker, mut to_broker) = upstream.into_split();
                    tokio::spawn(async move {
                        let _ = tokio::io::copy(&mut from_broker, &mut to_client).await;
                    });
                    let requests = Arc::clone(&requests);
                    tokio::spawn(async move {
                        let mut pending = Vec::new();
                        let mut chunk = [0_u8; 4096];
                        loop {
                            let read = match from_client.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(read) => read,
                            };
                            pending.extend_from_slice(&chunk[..read]);
                            // Recorded before it is forwarded: what the broker has answered
                            // is in the list.
                            requests.lock().unwrap().extend(take_requests(&mut pending));
                            if to_broker.write_all(&chunk[..read]).await.is_err() {
                                return;
                            }
                        }
                    });
                }
            }
        });
        Self {
            port,
            requests,
            accept,
        }
    }

    /// Every request so far.
    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    /// The requests after the first `seen`, sorted: the order inside one change is not part of
    /// what the tests pin.
    pub fn requests_after(&self, seen: usize) -> Vec<Request> {
        let mut requests = self.requests()[seen..].to_vec();
        requests.sort();
        requests
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// Takes the complete MQTT 3.1.1 packets off the front of `pending` and returns the topic
/// filters of the SUBSCRIBE and UNSUBSCRIBE packets among them.
fn take_requests(pending: &mut Vec<u8>) -> Vec<Request> {
    let mut requests = Vec::new();
    loop {
        // The fixed header: the packet type and the remaining length, 1 to 4 bytes.
        let Some(&first) = pending.first() else {
            return requests;
        };
        let mut length = 0_usize;
        let mut header = 1;
        loop {
            let Some(&byte) = pending.get(header) else {
                return requests;
            };
            length |= usize::from(byte & 0x7f) << (7 * (header - 1));
            header += 1;
            if byte & 0x80 == 0 {
                break;
            }
            assert!(header <= 4, "a remaining length of more than four bytes");
        }
        if pending.len() < header + length {
            return requests;
        }
        let packet: Vec<u8> = pending.drain(..header + length).collect();
        let kind = first >> 4;
        if kind != 8 && kind != 10 {
            continue;
        }
        // The packet identifier, then the filters; SUBSCRIBE has a QoS byte after each.
        let mut body = &packet[header + 2..];
        while body.len() >= 2 {
            let size = usize::from(u16::from_be_bytes([body[0], body[1]]));
            let filter = String::from_utf8_lossy(&body[2..2 + size]).into_owned();
            if kind == 8 {
                requests.push(Request::Subscribe(filter));
                body = &body[2 + size + 1..];
            } else {
                requests.push(Request::Unsubscribe(filter));
                body = &body[2 + size..];
            }
        }
    }
}

/// A received message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub topic: String,
    pub payload: Vec<u8>,
    pub retain: bool,
}

impl Message {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.payload).into_owned()
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.payload)
            .unwrap_or_else(|error| panic!("{} is not JSON ({error}): {}", self.topic, self.text()))
    }

    /// The `val` of an object-form status, or the plain value.
    pub fn val(&self) -> serde_json::Value {
        let json = self.json();
        json.get("val").cloned().unwrap_or(json)
    }
}

/// An MQTT client that plays the source adapters and watches what the adapter publishes.
pub struct TestClient {
    client: AsyncClient,
    messages: mpsc::UnboundedReceiver<Message>,
    acks: mpsc::UnboundedReceiver<()>,
    task: JoinHandle<()>,
}

impl TestClient {
    pub async fn connect(port: u16, id: &str) -> Self {
        let mut options = MqttOptions::new(id, "127.0.0.1", port);
        options.set_keep_alive(Duration::from_secs(5));
        // Room for a retained device list; the default is 10 KiB in both directions.
        options.set_max_packet_size(1024 * 1024, 1024 * 1024);
        let (client, mut eventloop) = AsyncClient::new(options, 64);
        let (messages_tx, messages) = mpsc::unbounded_channel();
        let (acks_tx, mut acks) = mpsc::unbounded_channel();
        let (connected_tx, connected) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut connected_tx = Some(connected_tx);
            loop {
                match eventloop.poll().await {
                    Ok(Event::Incoming(Incoming::ConnAck(_))) => {
                        if let Some(tx) = connected_tx.take() {
                            let _ = tx.send(());
                        }
                    }
                    Ok(Event::Incoming(Incoming::Publish(publish))) => {
                        let _ = messages_tx.send(Message {
                            topic: publish.topic,
                            payload: publish.payload.to_vec(),
                            retain: publish.retain,
                        });
                    }
                    Ok(Event::Incoming(Incoming::SubAck(_))) => {
                        let _ = acks_tx.send(());
                    }
                    Ok(_) => {}
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        });
        tokio::time::timeout(WAIT, connected)
            .await
            .expect("the test client connects")
            .expect("the client task runs");
        // The acks channel is drained on every subscribe.
        while acks.try_recv().is_ok() {}
        Self {
            client,
            messages,
            acks,
            task,
        }
    }

    pub async fn subscribe(&mut self, filter: &str) {
        self.client
            .subscribe(filter, QoS::AtMostOnce)
            .await
            .expect("subscribe");
        tokio::time::timeout(WAIT, self.acks.recv())
            .await
            .expect("the subscription is acknowledged");
    }

    pub async fn publish(&self, topic: &str, payload: &str, retain: bool) {
        self.client
            .publish(topic, QoS::AtMostOnce, retain, payload)
            .await
            .expect("publish");
    }

    /// The next message on `topic`; messages on other topics are skipped.
    pub async fn expect(&mut self, topic: &str) -> Message {
        self.expect_where(topic, |message| message.topic == topic)
            .await
    }

    /// The next message that satisfies `accept`; others are skipped. `what` names the
    /// expectation in the failure message.
    pub async fn expect_where(&mut self, what: &str, accept: impl Fn(&Message) -> bool) -> Message {
        let deadline = Instant::now() + WAIT;
        let mut skipped = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let Ok(message) = tokio::time::timeout(remaining, self.messages.recv()).await else {
                panic!("no message for {what} within {WAIT:?}; skipped {skipped:#?}");
            };
            let message = message.expect("the client task runs");
            if accept(&message) {
                return message;
            }
            skipped.push(message.topic);
        }
    }

    /// Everything that arrives within `window`.
    pub async fn collect(&mut self, window: Duration) -> Vec<Message> {
        let mut collected = Vec::new();
        let deadline = Instant::now() + window;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, self.messages.recv()).await {
                Ok(Some(message)) => collected.push(message),
                _ => return collected,
            }
        }
    }
}

impl Drop for TestClient {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The bridge on the fake engine with one MQTT adapter under the supervisor.
pub struct Harness {
    pub fake: FakeEngine,
    pub supervisor: Supervisor,
    run: JoinHandle<Result<(), matter_rs_adapter_api::Error>>,
}

pub fn identity() -> NodeIdentity {
    NodeIdentity {
        vendor_id: VendorId::new(VENDOR_ID),
        product_id: ProductId::new(PRODUCT_ID),
        vendor_name: "matter-rs".into(),
        product_name: "Bridge".into(),
        node_label: "Bridge".into(),
        serial_number: None,
        product: Default::default(),
        software_version: 1,
        software_version_string: "0.1.0".into(),
        unique_id: "bridge-1".into(),
        setup: Secret::new(20_202_021).into(),
        discriminator: 3840,
    }
}

/// The adapter section for a broker on `port`, with quick reconnects, plus `extra` keys.
pub fn config(port: u16, extra: &str) -> Config {
    toml::from_str(&format!(
        "url = \"mqtt://127.0.0.1:{port}\"\nreconnect = {{ initial = 0.05, max = 0.2 }}\n{extra}"
    ))
    .expect("the adapter config parses")
}

/// A single-part device definition from a kind and a mapping in TOML.
pub fn device(key: &str, kind: DeviceKind, mapping: &str) -> DeviceDefinition {
    DeviceDefinition {
        layout: matter_rs_bridge::Layout::Composed,
        key: DeviceKey::new(key).expect("a valid key"),
        name: key.to_owned(),
        parts: vec![matter_rs_adapter_mqtt::PartDefinition {
            kind,
            label: None,
            name: None,
        }],
        mapping: std::sync::Arc::new(toml::from_str(mapping).expect("the mapping parses")),
    }
}

/// A dimmable light `lamp` from source `hue/lamp` whose level is a percentage, and a temperature
/// sensor `thermometer` from `hue/thermometer` reporting degrees.
pub fn two_devices() -> Vec<DeviceDefinition> {
    vec![
        device(
            "lamp",
            DeviceKind::DimmableLight,
            "source = \"hue/lamp\"\n[items.level]\nscale = [0, 100]\n",
        ),
        device(
            "thermometer",
            DeviceKind::TemperatureSensor,
            "source = \"hue/thermometer\"\n[items.temperature]\nfactor = 100\n",
        ),
    ]
}

impl Harness {
    /// Starts the bridge and the adapter; the node runs (the instance publishes `connected` 2).
    pub async fn start(config: Config, devices: Vec<DeviceDefinition>) -> Self {
        Self::start_on(FakeEngine::new(), config, devices).await
    }

    /// Like [`start`](Self::start), on an engine the test prepared (for example one with a
    /// limited endpoint capacity).
    pub async fn start_on(
        fake: FakeEngine,
        config: Config,
        devices: Vec<DeviceDefinition>,
    ) -> Self {
        Self::start_stored(fake, Arc::new(MemoryStorage::new()), config, devices).await
    }

    /// Like [`start_on`](Self::start_on), with the storage the bridge keeps its state in: a
    /// second harness on the same storage is the bridge after a restart.
    pub async fn start_stored(
        fake: FakeEngine,
        storage: Arc<MemoryStorage>,
        config: Config,
        devices: Vec<DeviceDefinition>,
    ) -> Self {
        Self::start_full(
            fake,
            storage,
            config,
            devices,
            Options::default().response_timeout,
        )
        .await
    }

    /// Like [`start`](Self::start), with the time the bridge waits for an adapter's answer
    /// or confirmation before it answers `Failure`.
    pub async fn start_with_response_timeout(
        config: Config,
        devices: Vec<DeviceDefinition>,
        response_timeout: Duration,
    ) -> Self {
        Self::start_full(
            FakeEngine::new(),
            Arc::new(MemoryStorage::new()),
            config,
            devices,
            response_timeout,
        )
        .await
    }

    /// Like [`start`](Self::start), in a host that controls devices: the adapter finds them
    /// in its context.
    #[cfg(feature = "role-controller")]
    pub async fn start_controlling(
        config: Config,
        devices: Vec<DeviceDefinition>,
        hub: Arc<matter_rs_adapter_api::controlled::ControlledHub>,
    ) -> Self {
        Self::start_hosted(
            FakeEngine::new(),
            Arc::new(MemoryStorage::new()),
            config,
            devices,
            Options::default().response_timeout,
            move |supervisor| supervisor.set_controlled(hub),
        )
        .await
    }

    /// Like [`start`](Self::start), in a host that tells its adapters of updates of itself.
    pub async fn start_updating(
        config: Config,
        hub: Arc<matter_rs_adapter_api::ServiceUpdateHub>,
    ) -> Self {
        Self::start_hosted(
            FakeEngine::new(),
            Arc::new(MemoryStorage::new()),
            config,
            Vec::new(),
            Options::default().response_timeout,
            move |supervisor| supervisor.set_service_updates(hub),
        )
        .await
    }

    async fn start_full(
        fake: FakeEngine,
        storage: Arc<MemoryStorage>,
        config: Config,
        devices: Vec<DeviceDefinition>,
        response_timeout: Duration,
    ) -> Self {
        Self::start_hosted(fake, storage, config, devices, response_timeout, |_| {}).await
    }

    /// Starts the bridge and the adapter; `prepare` sees the supervisor before any adapter
    /// runs.
    async fn start_hosted(
        fake: FakeEngine,
        storage: Arc<MemoryStorage>,
        config: Config,
        devices: Vec<DeviceDefinition>,
        response_timeout: Duration,
        prepare: impl FnOnce(&Supervisor),
    ) -> Self {
        let bridge = Bridge::start_with(
            Box::new(fake.clone()),
            identity(),
            NetworkConfig::default(),
            Attestation::Test,
            storage,
            Options {
                response_timeout,
                timer: Some(Arc::new(TokioTimer)),
            },
        )
        .await
        .expect("the bridge starts");
        let supervisor = Supervisor::new(bridge, SupervisorOptions::default());
        supervisor.set_node_identity(matter_rs_adapter_api::NodeIdentity {
            vendor_id: VENDOR_ID,
            product_id: PRODUCT_ID,
        });
        prepare(&supervisor);
        let id = AdapterId::new("mqtt", "test");
        let definitions = devices.into_iter().map(Into::into).collect();
        supervisor
            .add_with_devices(id.clone(), definitions, move || {
                MqttAdapter::build(id.clone(), config.clone())
            })
            .expect("the adapter is added");
        let run = tokio::spawn({
            let supervisor = supervisor.clone();
            async move { supervisor.run().await }
        });
        Self {
            fake,
            supervisor,
            run,
        }
    }

    pub fn health(&self) -> Health {
        self.supervisor.health()[0].1.clone()
    }

    /// Hands the adapter a change of its devices, as a reload of the configuration does:
    /// `devices` is the instance's new list, of which `added` and `changed` name the new and
    /// the different ones; `removed` are the keys that are gone. Returns how the supervisor
    /// brought the change to the adapter.
    pub async fn change_devices(
        &self,
        devices: &[DeviceDefinition],
        added: &[&str],
        changed: &[&str],
        removed: &[&str],
    ) -> DeviceUpdate {
        let pick = |keys: &[&str]| {
            keys.iter()
                .map(|key| {
                    devices
                        .iter()
                        .find(|device| device.key.as_str() == *key)
                        .unwrap_or_else(|| panic!("device `{key}` is in the new list"))
                        .clone()
                        .into()
                })
                .collect()
        };
        let change = DeviceChange {
            added: pick(added),
            changed: pick(changed),
            removed: removed
                .iter()
                .map(|key| DeviceKey::new(*key).expect("a valid key"))
                .collect(),
        };
        let definitions = devices.iter().cloned().map(Into::into).collect();
        self.supervisor
            .update_devices(&AdapterId::new("mqtt", "test"), definitions, change)
            .await
            .expect("the supervisor takes the change")
    }

    /// What the engine holds for one endpoint: its description and every attribute change
    /// and event it has seen for it. Two equal traces mean that nothing touched the endpoint
    /// in between.
    pub fn trace(&self, endpoint: u16) -> String {
        let endpoint = EndpointId::new(endpoint);
        let description: Vec<_> = self
            .fake
            .endpoints()
            .into_iter()
            .filter(|description| description.id == endpoint)
            .collect();
        assert_eq!(description.len(), 1, "endpoint {endpoint:?} exists");
        let attributes: Vec<_> = self
            .fake
            .attribute_log()
            .into_iter()
            .filter(|change| change.endpoint == endpoint)
            .collect();
        let events: Vec<_> = self
            .fake
            .event_log()
            .into_iter()
            .filter(|event| event.endpoint == endpoint)
            .collect();
        format!("{description:?}\n{attributes:?}\n{events:?}")
    }

    /// Whether the engine has the endpoint.
    pub fn has_endpoint(&self, endpoint: u16) -> bool {
        self.fake
            .endpoints()
            .iter()
            .any(|description| description.id == EndpointId::new(endpoint))
    }

    /// Waits until the adapter reports `health`.
    pub async fn wait_health(&self, wanted: &Health) {
        self.wait_for(|| &self.health() == wanted).await;
        assert_eq!(&self.health(), wanted);
    }

    /// Waits until the adapter is degraded (for any reason).
    pub async fn wait_degraded(&self) {
        self.wait_for(|| matches!(self.health(), Health::Degraded(_)))
            .await;
        assert!(
            matches!(self.health(), Health::Degraded(_)),
            "{}",
            self.health()
        );
    }

    /// Polls `condition` until it holds or the wait runs out.
    pub async fn wait_for(&self, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !condition() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits until the engine serves `expected` for an attribute.
    pub async fn wait_value(
        &self,
        endpoint: u16,
        cluster: ClusterId,
        attribute: AttributeId,
        expected: &Value,
    ) {
        let read = || {
            self.fake
                .read(EndpointId::new(endpoint), cluster, attribute)
        };
        self.wait_for(|| read().as_ref() == Some(expected)).await;
        assert_eq!(
            read().as_ref(),
            Some(expected),
            "endpoint {endpoint} {cluster}"
        );
    }

    pub fn reachable(&self, endpoint: u16) -> Option<Value> {
        self.fake
            .read(EndpointId::new(endpoint), BRIDGED_DEVICE, REACHABLE)
    }

    pub async fn shutdown(self) {
        self.supervisor.shutdown();
        tokio::time::timeout(WAIT, self.run)
            .await
            .expect("the supervisor stops in time")
            .expect("the run task did not panic")
            .expect("the supervisor stopped cleanly");
    }
}

/// Captures every log record of the process, so that a test can search the lines.
pub struct LogCapture {
    lines: Mutex<Vec<(Instant, String)>>,
}

static CAPTURE: OnceLock<LogCapture> = OnceLock::new();

impl log::Log for LogCapture {
    fn enabled(&self, _metadata: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        let line = format!("{} {} {}", record.level(), record.target(), record.args());
        // The time is taken under the lock, so the lines are in the order of their times.
        let mut lines = self.lines.lock().unwrap();
        lines.push((Instant::now(), line));
    }

    fn flush(&self) {}
}

impl LogCapture {
    /// Installs the capture (once per process) and returns it.
    pub fn install() -> &'static Self {
        let capture = CAPTURE.get_or_init(|| Self {
            lines: Mutex::new(Vec::new()),
        });
        let _ = log::set_logger(capture);
        log::set_max_level(log::LevelFilter::Trace);
        capture
    }

    pub fn lines(&self) -> Vec<String> {
        self.timed_lines()
            .into_iter()
            .map(|(_, line)| line)
            .collect()
    }

    /// The lines, each with the moment it was logged at.
    pub fn timed_lines(&self) -> Vec<(Instant, String)> {
        self.lines.lock().unwrap().clone()
    }
}

/// A command payload: a struct of tagged fields.
pub fn fields(fields: &[(u64, Value)]) -> Value {
    Value::Struct(fields.to_vec())
}

/// Renders `template` the way Home Assistant does for a message with this payload. There is
/// a `value_json` only when the payload is JSON, which an empty one is not.
pub fn render(template: &str, payload: &str) -> String {
    let mut environment = Environment::new();
    environment.set_undefined_behavior(UndefinedBehavior::Strict);
    environment.add_filter("to_json", |value: minijinja::Value| {
        serde_json::to_string(&value).expect("a value of JSON")
    });
    // `int` with the value for what is no number, which the filter built in does not have.
    environment.add_filter("int", |value: minijinja::Value, default: Option<i64>| {
        let text = value.to_string();
        let whole = text.split('.').next().unwrap_or_default();
        whole.parse::<i64>().ok().or(default).unwrap_or_default()
    });
    let value_json = serde_json::from_str::<serde_json::Value>(payload)
        .map_or(minijinja::Value::UNDEFINED, |json| Serde(json).into());
    environment
        .render_str(
            template,
            minijinja::context! { value => payload, value_json },
        )
        .unwrap_or_else(|error| panic!("{error:#} for {payload:?}"))
}
