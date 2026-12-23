//! An in-process MQTT broker (rumqttd) for the tests that run the binary against one.

use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// How long a broker may take to listen.
const WAIT: Duration = Duration::from_secs(10);

/// Starts a rumqttd broker on a free loopback port; its threads live until the test process
/// ends.
///
/// rumqttd takes a port, not a listener, so the port is picked first and bound by the broker a
/// moment later. In between another broker (of a test running in parallel, in this process or
/// another) may take it; rumqttd then stops its listener silently, and a test that only
/// checked that the port answers would share a broker with another test. So the broker is
/// asked through an in-process link whether the connections on the port reach it, and a broker
/// that lost its port is replaced by one on another port.
pub fn start_broker() -> u16 {
    let deadline = Instant::now() + WAIT;
    loop {
        let port = TcpListener::bind("127.0.0.1:0")
            .expect("bind an ephemeral port")
            .local_addr()
            .expect("local address")
            .port();
        if let Some(port) = try_start_broker(port, deadline) {
            return port;
        }
        assert!(Instant::now() < deadline, "no broker of this test listens");
    }
}

/// Starts a broker on `port` and returns the port once a connection to it provably reaches
/// this broker; `None` when the broker could not bind the port.
pub fn try_start_broker(port: u16, deadline: Instant) -> Option<u16> {
    static PROBES: AtomicU64 = AtomicU64::new(0);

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
                max_payload_size: 1024 * 1024,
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
