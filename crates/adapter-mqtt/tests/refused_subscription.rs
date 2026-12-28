//! What the adapter logs about the broker's answer to its subscriptions. rumqttd cannot
//! refuse single topics, so a proxy in front of it rewrites the return codes of its `SUBACK`
//! packets, which is what a broker with access rules sends.

#![cfg(feature = "role-bridge")]

mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use matter_rs_adapter_api::Health;
use support::{Harness, LogCapture, Proxy, config, start_broker, two_devices};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const LAMP_TOPIC: &str = "hue/status/lamp/level";
const THERMOMETER_TOPIC: &str = "hue/status/thermometer/temperature";

/// The tests read the one log of the process, so they run one after the other.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A proxy in front of the broker that answers the filters in `refused` with a failure.
struct Refuser {
    port: u16,
    refused: Arc<Mutex<Vec<String>>>,
    /// The filters of every `SUBSCRIBE` packet seen.
    requested: Arc<Mutex<Vec<String>>>,
}

impl Refuser {
    async fn start(target: u16, refused: &[&str]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("address").port();
        let refused = Arc::new(Mutex::new(
            refused.iter().map(|topic| (*topic).to_owned()).collect(),
        ));
        let requested = Arc::new(Mutex::new(Vec::new()));
        let this = Self {
            port,
            refused: Arc::clone(&refused),
            requested: Arc::clone(&requested),
        };
        tokio::spawn(async move {
            loop {
                let Ok((client, _)) = listener.accept().await else {
                    return;
                };
                let Ok(upstream) = TcpStream::connect(("127.0.0.1", target)).await else {
                    continue;
                };
                serve(
                    client,
                    upstream,
                    Arc::clone(&refused),
                    Arc::clone(&requested),
                );
            }
        });
        this
    }

    /// How many distinct filters the adapter asked for.
    fn distinct_filters(&self) -> usize {
        let mut filters = self
            .requested
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        filters.sort();
        filters.dedup();
        filters.len()
    }
}

/// Forwards one connection, keeping the filters per packet id to rewrite the answers.
fn serve(
    client: TcpStream,
    upstream: TcpStream,
    refused: Arc<Mutex<Vec<String>>>,
    requested: Arc<Mutex<Vec<String>>>,
) {
    let asked: Arc<Mutex<HashMap<u16, Vec<String>>>> = Arc::default();
    let (mut from_client, mut to_client) = client.into_split();
    let (mut from_broker, mut to_broker) = upstream.into_split();
    let by_id = Arc::clone(&asked);
    tokio::spawn(async move {
        let mut pending = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let Ok(read @ 1..) = from_client.read(&mut chunk).await else {
                return;
            };
            pending.extend_from_slice(&chunk[..read]);
            while let Some((packet, header)) = take_packet(&mut pending) {
                if packet[0] >> 4 == 8 {
                    let id = u16::from_be_bytes([packet[header], packet[header + 1]]);
                    let mut filters = Vec::new();
                    let mut body = &packet[header + 2..];
                    while body.len() >= 3 {
                        let size = usize::from(u16::from_be_bytes([body[0], body[1]]));
                        filters.push(String::from_utf8_lossy(&body[2..2 + size]).into_owned());
                        body = &body[2 + size + 1..];
                    }
                    requested
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend(filters.clone());
                    by_id
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(id, filters);
                }
                if to_broker.write_all(&packet).await.is_err() {
                    return;
                }
            }
        }
    });
    tokio::spawn(async move {
        let mut pending = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let Ok(read @ 1..) = from_broker.read(&mut chunk).await else {
                return;
            };
            pending.extend_from_slice(&chunk[..read]);
            while let Some((mut packet, header)) = take_packet(&mut pending) {
                if packet[0] >> 4 == 9 {
                    let id = u16::from_be_bytes([packet[header], packet[header + 1]]);
                    let filters = asked
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id)
                        .unwrap_or_default();
                    let refused = refused.lock().unwrap_or_else(PoisonError::into_inner);
                    for (code, filter) in packet[header + 2..].iter_mut().zip(filters) {
                        if refused.contains(&filter) {
                            *code = 0x80;
                        }
                    }
                }
                if to_client.write_all(&packet).await.is_err() {
                    return;
                }
            }
        }
    });
}

/// The next complete MQTT packet off the front of `pending`, with the length of its fixed
/// header.
fn take_packet(pending: &mut Vec<u8>) -> Option<(Vec<u8>, usize)> {
    let mut length = 0_usize;
    let mut header = 1;
    loop {
        let byte = *pending.get(header)?;
        length |= usize::from(byte & 0x7f) << (7 * (header - 1));
        header += 1;
        if byte & 0x80 == 0 {
            break;
        }
    }
    (pending.len() >= header + length).then(|| (pending.drain(..header + length).collect(), header))
}

/// The lines logged since `start` that contain `needle`.
fn lines_with(log: &LogCapture, start: usize, needle: &str) -> Vec<String> {
    log.lines()
        .split_off(start)
        .into_iter()
        .filter(|line| line.contains(needle))
        .collect()
}

async fn wait_lines(
    harness: &Harness,
    log: &LogCapture,
    start: usize,
    needle: &str,
    count: usize,
) -> Vec<String> {
    harness
        .wait_for(|| lines_with(log, start, needle).len() >= count)
        .await;
    let lines = lines_with(log, start, needle);
    assert_eq!(lines.len(), count, "`{needle}`: {:#?}", log.lines());
    lines
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_topic_is_named_and_not_counted() {
    let _serial = SERIAL.lock().await;
    let log = LogCapture::install();
    let start = log.lines().len();
    let refuser = Refuser::start(start_broker(), &[THERMOMETER_TOPIC]).await;
    let harness = Harness::start(config(refuser.port, ""), two_devices()).await;

    let warnings = wait_lines(&harness, log, start, "access rules", 1).await;
    assert!(warnings[0].starts_with("WARN "), "{warnings:?}");
    assert!(warnings[0].contains(THERMOMETER_TOPIC), "{warnings:?}");
    assert!(!warnings[0].contains(LAMP_TOPIC), "{warnings:?}");
    let subscribed = wait_lines(&harness, log, start, "subscribed to", 1).await;
    let granted = refuser.distinct_filters() - 1;
    assert!(
        subscribed[0].ends_with(&format!("subscribed to {granted} topics, 1 refused")),
        "{subscribed:?}"
    );
    // The adapter goes on with what it was granted.
    harness.wait_health(&Health::Healthy).await;
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn granted_topics_are_counted_without_a_warning() {
    let _serial = SERIAL.lock().await;
    let log = LogCapture::install();
    let start = log.lines().len();
    let refuser = Refuser::start(start_broker(), &[]).await;
    let harness = Harness::start(config(refuser.port, ""), two_devices()).await;

    let subscribed = wait_lines(&harness, log, start, "subscribed to", 1).await;
    let granted = refuser.distinct_filters();
    assert!(
        subscribed[0].ends_with(&format!("subscribed to {granted} topics")),
        "{subscribed:?}"
    );
    harness.shutdown().await;
    assert_eq!(lines_with(log, start, "access rules"), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_connection_asks_again_and_reports_its_own_answer() {
    let _serial = SERIAL.lock().await;
    let log = LogCapture::install();
    let start = log.lines().len();
    let refuser = Refuser::start(start_broker(), &[THERMOMETER_TOPIC, LAMP_TOPIC]).await;
    let proxy = Proxy::start(refuser.port).await;
    let harness = Harness::start(config(proxy.port, ""), two_devices()).await;
    wait_lines(&harness, log, start, "access rules", 1).await;
    wait_lines(&harness, log, start, "subscribed to", 1).await;

    // Refused again: warned again.
    proxy.cut();
    harness.wait_degraded().await;
    proxy.restore();
    let warnings = wait_lines(&harness, log, start, "access rules", 2).await;
    assert!(warnings[1].contains(LAMP_TOPIC), "{warnings:?}");
    assert!(warnings[1].contains(THERMOMETER_TOPIC), "{warnings:?}");
    wait_lines(&harness, log, start, "subscribed to", 2).await;

    // The rules are fixed: the next connection is granted everything.
    refuser
        .refused
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
    proxy.cut();
    harness.wait_degraded().await;
    proxy.restore();
    let subscribed = wait_lines(&harness, log, start, "subscribed to", 3).await;
    let granted = refuser.distinct_filters();
    assert!(
        subscribed[2].ends_with(&format!("subscribed to {granted} topics")),
        "{subscribed:?}"
    );
    harness.shutdown().await;
    assert_eq!(lines_with(log, start, "access rules").len(), 2);
}

#[cfg(feature = "z2m-import")]
mod import {
    use std::time::Duration;

    use matter_rs_adapter_mqtt::z2m::{FetchError, fetch_device_list, fetch_import_data};

    use super::{LogCapture, Refuser, SERIAL, config, lines_with, start_broker};
    use crate::support::TestClient;

    const LIST: &str = "zigbee2mqtt/bridge/devices";
    const INFO: &str = "zigbee2mqtt/bridge/info";

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_device_list_fails_at_once() {
        let _serial = SERIAL.lock().await;
        let refuser = Refuser::start(start_broker(), &[LIST]).await;
        let error = fetch_device_list(
            &config(refuser.port, ""),
            "test",
            "zigbee2mqtt",
            Duration::from_secs(60),
        )
        .await
        .expect_err("refused");
        assert_eq!(
            error,
            FetchError::Refused {
                topic: LIST.to_owned()
            }
        );
        assert!(error.to_string().contains("access rules"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refused_bridge_information_is_named_and_not_waited_for() {
        let _serial = SERIAL.lock().await;
        let log = LogCapture::install();
        let start = log.lines().len();
        let broker = start_broker();
        let source = TestClient::connect(broker, "z2m").await;
        source.publish(LIST, "[]", true).await;
        let refuser = Refuser::start(broker, &[INFO]).await;
        let began = std::time::Instant::now();
        let fetched = fetch_import_data(
            &config(refuser.port, ""),
            "test",
            "zigbee2mqtt",
            Duration::from_secs(60),
        )
        .await
        .expect("the list is read");
        assert!(began.elapsed() < Duration::from_secs(30));
        assert_eq!(fetched.devices, b"[]");
        assert_eq!(fetched.bridge_info, None);
        let warnings = lines_with(log, start, "access rules");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(INFO), "{warnings:?}");
    }
}
