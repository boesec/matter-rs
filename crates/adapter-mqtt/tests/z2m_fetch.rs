//! The read of a `Zigbee2MQTT` installation of realistic size from a broker: a device list of
//! hundreds of kilobytes and a bridge information of about 36 KB, both retained with quality of
//! service 0.
//!
//! The payloads are synthetic. The device list repeats the devices of the fixtures
//! `fixtures/z2m/devices.json` and `fixtures/z2m/covers.json` under invented addresses and
//! names; the bridge information has the shape `Zigbee2MQTT` 2 publishes (the availability
//! setting as an object, the options of every device under `config.devices`, a large
//! `config_schema`), with invented values and without any network parameter.
//!
//! Besides a real broker (rumqttd), the read is tested against a broker that drops a retained
//! message of quality of service 0 instead of sending it behind messages the client has not
//! read yet, as Mosquitto 2 was seen to do with these sizes.

#![cfg(feature = "z2m-import")]

mod support;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use matter_rs_adapter_mqtt::z2m::{
    AvailabilitySetting, fetch_import_data, parse_bridge_info, parse_device_list,
    read_device_options,
};
use serde_json::{Value as Json, json};

use support::{TestClient, WAIT, config, start_broker_for_payloads};

const DEVICES: &str = include_str!("fixtures/z2m/devices.json");
const COVERS: &str = include_str!("fixtures/z2m/covers.json");
const DEVICES_TOPIC: &str = "zigbee/bridge/devices";
const INFO_TOPIC: &str = "zigbee/bridge/info";

/// A synthetic installation: the two payloads, and what the information says about the
/// direction of each cover (by address).
struct Installation {
    devices: String,
    info: String,
    covers: BTreeMap<String, bool>,
}

fn is_cover(device: &Json) -> bool {
    device["definition"]["exposes"]
        .as_array()
        .is_some_and(|exposes| exposes.iter().any(|expose| expose["type"] == "cover"))
}

/// Builds the installation: the fixture devices repeated under new addresses until the list
/// has `list_bytes`, and an information of about `info_bytes`.
fn installation(list_bytes: usize, info_bytes: usize) -> Installation {
    let mut templates: Vec<Json> = Vec::new();
    for text in [DEVICES, COVERS] {
        let list: Vec<Json> = serde_json::from_str(text).expect("a fixture list");
        templates.extend(
            list.into_iter()
                .filter(|device| device["type"] != "Coordinator"),
        );
    }
    let mut devices = vec![json!({
        "ieee_address": "0x00000000000c0000",
        "type": "Coordinator",
        "network_address": 0,
        "friendly_name": "Coordinator",
        "supported": true,
        "interview_completed": true,
        "disabled": false,
        "definition": null,
    })];
    let mut options = serde_json::Map::new();
    let mut covers = BTreeMap::new();
    let mut size = 0;
    let mut number = 0_usize;
    while size < list_bytes {
        let mut device = templates[number % templates.len()].clone();
        number += 1;
        let address = format!("0x00000000000c{number:04x}");
        let name = format!("Synthetic device {number}");
        device["ieee_address"] = json!(address);
        device["friendly_name"] = json!(name);
        device["network_address"] = json!(number);
        size += device.to_string().len();
        let mut entry = json!({ "friendly_name": name, "icon": "device_icons/invented.png" });
        if is_cover(&device) {
            // Every third cover has no option (the default, not inverted); the others alternate.
            let inverted = match covers.len() % 3 {
                0 => None,
                1 => Some(true),
                _ => Some(false),
            };
            if let Some(inverted) = inverted {
                entry["invert_cover"] = json!(inverted);
            }
            covers.insert(address.clone(), inverted.unwrap_or(false));
        }
        options.insert(address, entry);
        devices.push(device);
    }
    let mut info = json!({
        "version": "9.9.9-invented",
        "commit": "0000000",
        "zigbee_herdsman": { "version": "9.9.9" },
        "zigbee_herdsman_converters": { "version": "9.9.9" },
        "coordinator": { "type": "InventedCoordinator", "meta": { "revision": 1 } },
        "log_level": "info",
        "permit_join": false,
        "restart_required": false,
        "os": {
            "version": "Invented OS",
            "node_version": "v0.0.0",
            "cpus": "Invented CPU",
            "memory_mb": 1024,
        },
        "mqtt": { "server": "mqtt://broker.invalid", "version": 4 },
        "config": {
            "version": 4,
            "homeassistant": { "enabled": false },
            "mqtt": { "base_topic": "zigbee", "server": "mqtt://broker.invalid" },
            "serial": { "adapter": "invented" },
            "frontend": { "enabled": true, "port": 8080 },
            "availability": {
                "enabled": true,
                "active": {
                    "backoff": true,
                    "max_jitter": 30000,
                    "pause_on_backoff_gt": 0,
                    "timeout": 10,
                },
                "passive": { "timeout": 1500 },
            },
            "advanced": {
                "cache_state": true,
                "last_seen": "ISO_8601",
                "log_level": "info",
                "output": "json",
            },
            "device_options": {},
            "devices": options,
            "groups": {},
            "blocklist": [],
            "passlist": [],
        },
        "config_schema": { "type": "object", "required": [], "definitions": {}, "properties": {} },
    });
    // The schema of the configuration is most of the information's size.
    let mut option = 0;
    while info.to_string().len() < info_bytes {
        option += 1;
        info["config_schema"]["properties"][format!("invented_option_{option}")] = json!({
            "type": "object",
            "title": format!("Invented option {option}"),
            "description": "An invented section of the configuration schema, here for its size.",
            "properties": {
                "enabled": { "type": "boolean", "title": "Enabled", "default": false },
                "timeout": { "type": "number", "title": "Timeout", "minimum": 0 },
            },
        });
    }
    Installation {
        devices: Json::Array(devices).to_string(),
        info: info.to_string(),
        covers,
    }
}

/// The real sizes: a list of 439 KB and an information of 36 KB.
fn real_sized() -> Installation {
    let installation = installation(430_000, 36_000);
    assert!((400_000..500_000).contains(&installation.devices.len()));
    assert!((35_000..40_000).contains(&installation.info.len()));
    assert!(
        installation.covers.len() >= 20,
        "{}",
        installation.covers.len()
    );
    installation
}

/// Checks what the import takes from the fetched payloads: availability on, and the cover
/// directions of the information.
fn assert_read(installation: &Installation, devices: &[u8], info: Option<&[u8]>) {
    assert_eq!(devices, installation.devices.as_bytes());
    let info = info.expect("the bridge information is read");
    assert_eq!(info, installation.info.as_bytes());
    assert_eq!(parse_bridge_info(info), AvailabilitySetting::Enabled);
    let mut parsed = parse_device_list(devices).expect("a device list");
    read_device_options(&mut parsed, info);
    let read: BTreeMap<String, bool> = parsed
        .iter()
        .filter_map(|device| Some((device.ieee_address.clone()?, device.invert_cover?)))
        .filter(|(address, _)| installation.covers.contains_key(address))
        .collect();
    assert_eq!(read, installation.covers);
    assert!(read.values().any(|inverted| *inverted));
}

#[test]
fn the_synthetic_payloads_are_anonymous_by_construction() {
    let installation = real_sized();
    for text in [&installation.devices, &installation.info] {
        for word in ["pan_id", "network_key", "ext_pan_id", "password", "user"] {
            assert!(!text.contains(word), "{word}");
        }
    }
}

/// Waits until the broker holds the message of `topic` as retained. A publish with quality of
/// service 0 is not acknowledged: a subscription that reaches the broker before the message
/// gets it live, without the retain flag, so each look is a new subscription.
async fn until_retained(port: u16, topic: &str) {
    static LOOKS: AtomicUsize = AtomicUsize::new(0);
    let deadline = Instant::now() + WAIT;
    loop {
        let look = LOOKS.fetch_add(1, Ordering::Relaxed);
        let mut watcher = TestClient::connect(port, &format!("watcher-{look}")).await;
        watcher.subscribe(topic).await;
        if watcher.expect(topic).await.retain {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the broker does not retain {topic}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_sized_payloads_are_read_from_a_real_broker() {
    let installation = real_sized();
    let port = start_broker_for_payloads(1024 * 1024);
    let zigbee = TestClient::connect(port, "zigbee2mqtt").await;
    zigbee
        .publish(DEVICES_TOPIC, &installation.devices, true)
        .await;
    zigbee.publish(INFO_TOPIC, &installation.info, true).await;
    // The broker retains both before the import connects.
    for topic in [DEVICES_TOPIC, INFO_TOPIC] {
        until_retained(port, topic).await;
    }

    let fetched = fetch_import_data(&config(port, ""), "home", "zigbee", Duration::from_secs(10))
        .await
        .expect("the data is read");
    assert_read(
        &installation,
        &fetched.devices,
        fetched.bridge_info.as_deref(),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_bridge_information_is_read_from_a_broker_that_drops_behind_a_backlog() {
    let installation = real_sized();
    let broker = BacklogBroker::start(vec![
        (DEVICES_TOPIC.to_owned(), installation.devices.clone()),
        (INFO_TOPIC.to_owned(), installation.info.clone()),
    ]);
    let fetched = fetch_import_data(
        &config(broker.port, ""),
        "home",
        "zigbee",
        Duration::from_secs(10),
    )
    .await
    .expect("the data is read");
    assert!(
        fetched.bridge_info.is_some(),
        "the information was dropped: {:?}",
        broker.subscriptions()
    );
    assert_read(
        &installation,
        &fetched.devices,
        fetched.bridge_info.as_deref(),
    );
    // The import subscribed to each topic once, and the information was not dropped.
    assert_eq!(
        broker.subscriptions(),
        vec![
            (DEVICES_TOPIC.to_owned(), Delivery::Sent),
            (INFO_TOPIC.to_owned(), Delivery::Sent),
        ]
    );
}

// --- A broker that drops QoS 0 messages behind a backlog ----------------------------------------

/// What became of the retained message of a subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    Sent,
    /// Dropped: the client had not read everything sent to it before.
    Dropped,
    /// Nothing retained on the topic.
    None,
}

/// A minimal MQTT 3.1.1 broker with retained messages only. It sends a large message in paced
/// chunks, like a link that needs a while for it, and drops the retained message (quality of
/// service 0) of a subscription that arrives while a message sent before is not completely
/// out. That is the behaviour Mosquitto 2 showed in a real installation, where the
/// information subscribed right behind the device list was never delivered.
struct BacklogBroker {
    port: u16,
    subscriptions: Arc<Mutex<Vec<(String, Delivery)>>>,
}

/// The pieces a large message is sent in, and the pause between them.
const CHUNK: usize = 16 * 1024;
const PACE: Duration = Duration::from_millis(8);

impl BacklogBroker {
    fn start(retained: Vec<(String, String)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a port");
        let port = listener.local_addr().expect("local address").port();
        let subscriptions = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&subscriptions);
        let retained: BTreeMap<String, String> = retained.into_iter().collect();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let retained = retained.clone();
                let log = Arc::clone(&log);
                thread::spawn(move || serve(stream, &retained, &log));
            }
        });
        Self {
            port,
            subscriptions,
        }
    }

    fn subscriptions(&self) -> Vec<(String, Delivery)> {
        self.subscriptions.lock().expect("the log").clone()
    }
}

fn packet(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = vec![kind];
    let mut length = body.len();
    loop {
        let mut byte = u8::try_from(length % 128).expect("below 128");
        length /= 128;
        if length > 0 {
            byte |= 0x80;
        }
        bytes.push(byte);
        if length == 0 {
            break;
        }
    }
    bytes.extend_from_slice(body);
    bytes
}

fn read_packet(stream: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
    let mut byte = [0_u8; 1];
    stream.read_exact(&mut byte).ok()?;
    let kind = byte[0];
    let mut length = 0_usize;
    let mut shift = 0;
    loop {
        stream.read_exact(&mut byte).ok()?;
        length |= usize::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 21 {
            return None;
        }
    }
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body).ok()?;
    Some((kind, body))
}

/// Serves one connection: a reader that answers the client's packets, and a writer that sends
/// what the reader queues. `unsent` counts the queued messages that are not completely out; it
/// drops to zero before the last piece of the last message is written, so a client that has
/// read everything always finds it at zero.
fn serve(
    mut stream: TcpStream,
    retained: &BTreeMap<String, String>,
    log: &Mutex<Vec<(String, Delivery)>>,
) {
    let unsent = Arc::new(AtomicUsize::new(0));
    let (queue, outgoing) = mpsc::channel::<Vec<u8>>();
    let mut writer = stream.try_clone().expect("clone the stream");
    let writer_unsent = Arc::clone(&unsent);
    let writer_thread = thread::spawn(move || {
        for message in outgoing {
            let mut pieces = message.chunks(CHUNK).peekable();
            while let Some(piece) = pieces.next() {
                if pieces.peek().is_none() {
                    writer_unsent.fetch_sub(1, Ordering::SeqCst);
                } else {
                    thread::sleep(PACE);
                }
                if writer.write_all(piece).is_err() {
                    return;
                }
            }
        }
    });
    let send = |bytes: Vec<u8>| {
        unsent.fetch_add(1, Ordering::SeqCst);
        let _ = queue.send(bytes);
    };
    while let Some((kind, body)) = read_packet(&mut stream) {
        match kind >> 4 {
            // CONNECT: accepted.
            1 => send(packet(0x20, &[0, 0])),
            // SUBSCRIBE: granted with QoS 0, then the retained messages, unless something sent
            // before is not out yet.
            8 => {
                let backlog = unsent.load(Ordering::SeqCst) > 0;
                let mut filters = Vec::new();
                let mut at = 2;
                while at + 2 <= body.len() {
                    let length = usize::from(u16::from_be_bytes([body[at], body[at + 1]]));
                    let filter = String::from_utf8_lossy(&body[at + 2..at + 2 + length]);
                    filters.push(filter.into_owned());
                    at += 2 + length + 1;
                }
                let mut ack = body[..2].to_vec();
                ack.extend(filters.iter().map(|_| 0_u8));
                send(packet(0x90, &ack));
                for filter in filters {
                    let delivery = match retained.get(&filter) {
                        None => Delivery::None,
                        Some(_) if backlog => Delivery::Dropped,
                        Some(payload) => {
                            let mut publish = Vec::new();
                            let length = u16::try_from(filter.len()).expect("a short topic");
                            publish.extend_from_slice(&length.to_be_bytes());
                            publish.extend_from_slice(filter.as_bytes());
                            publish.extend_from_slice(payload.as_bytes());
                            // PUBLISH, QoS 0, retained.
                            send(packet(0x31, &publish));
                            Delivery::Sent
                        }
                    };
                    log.lock().expect("the log").push((filter, delivery));
                }
            }
            // PINGREQ.
            12 => send(packet(0xd0, &[])),
            // DISCONNECT, or anything this broker does not know.
            _ => break,
        }
    }
    drop(queue);
    let _ = writer_thread.join();
    let _ = stream.shutdown(Shutdown::Both);
}
