//! Feeds arbitrary frames to the server side of the BLE proxy protocol: what a client on
//! another machine could send over its WebSocket.
//!
//! Every input is first given to the parsers as it is, as a text frame and as a binary
//! frame. Nothing may panic, and what a parser takes is within the bounds the protocol
//! module names. Then the input is played to a hub as the frames of one client, split at
//! line feeds, while a scan runs and a connection is asked for, so that the answers and
//! events a client can make up meet something that waits for them. However the client
//! behaves, the hub stays within its limits, and nothing of the client is left when its
//! connection is gone.
//!
//! Run with `cargo fuzz run proxy_frame` from `crates/ble-proxy` (nightly toolchain, Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use matter_rs_ble_proxy::protocol::{
    self, ClientMessage, MAX_ADDRESS_BYTES, MAX_CODE_BYTES, MAX_LISTED, MAX_MTU,
    MAX_SERVICE_DATA_BYTES, MAX_VALUE_BYTES, MIN_MTU, Outcome,
};
use matter_rs_ble_proxy::{Error, Frame, Hub, Limits, Wire};

/// What the parsers take is bounded.
fn parsers(data: &[u8]) {
    let _ = protocol::parse_binary(data);
    let Ok(text) = core::str::from_utf8(data) else {
        return;
    };
    let _ = protocol::Uuid::parse(text);
    match protocol::parse_text(text) {
        Ok(ClientMessage::Discovered(discovery)) => {
            assert!(!discovery.address.is_empty());
            assert!(discovery.address.len() <= MAX_ADDRESS_BYTES);
            assert!(!discovery.address.chars().any(char::is_control));
            assert!(
                discovery
                    .matter_data
                    .is_none_or(|data| data.len() <= MAX_SERVICE_DATA_BYTES)
            );
        }
        Ok(ClientMessage::Notification { value, .. }) => {
            assert!(value.len() <= MAX_VALUE_BYTES);
        }
        Ok(ClientMessage::Response {
            outcome: Outcome::Failure(code),
            ..
        }) => {
            assert!(!code.is_empty() && code.len() <= MAX_CODE_BYTES);
            assert!(
                code.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            );
        }
        Ok(ClientMessage::Response {
            outcome: Outcome::Success(result),
            ..
        }) => {
            if let Some((_, mtu)) = protocol::connected(&result) {
                assert!((MIN_MTU..=MAX_MTU).contains(&mtu));
            }
            assert!(protocol::services(&result).len() <= MAX_LISTED);
            assert!(protocol::characteristics(&result).len() <= MAX_LISTED);
        }
        Ok(_) => {}
        Err(malformed) => {
            // The reason is a fixed text of this crate, never a part of the input.
            assert!(malformed.0.len() < 100);
        }
    }
}

const LIMITS: Limits = Limits {
    max_clients: 2,
    max_devices: 8,
    max_links: 2,
    max_text_bytes: 4096,
    max_binary_bytes: 256,
    max_pending: 4,
    outgoing_queue: 256,
    indication_queue: 4,
    sighting_queue: 4,
};

/// Plays the input to a hub as one client's frames.
async fn play(data: &[u8]) {
    let hub = Hub::new(LIMITS);
    let secret = hub.open(Duration::from_secs(60)).expect("the hub opens");
    let ticket = hub.admit(secret.expose()).expect("the client is let in");
    let (wire, mut remote) = Wire::pair(&LIMITS);
    let session = tokio::spawn({
        let hub = hub.clone();
        async move { hub.serve(ticket, wire).await }
    });
    let hello = Frame::Text(String::from(r#"{"type":"hello","version":1}"#));
    let _ = remote.to_hub.send(hello).await;
    // Something that waits for the client: a scan, and a connection to whatever it reports.
    let user = tokio::spawn({
        let hub = hub.clone();
        async move {
            let Ok(mut scan) = hub.scan().await else {
                return;
            };
            let mut links = Vec::new();
            while let Ok(sighting) = scan.next().await {
                assert!(sighting.address.len() <= MAX_ADDRESS_BYTES);
                assert!(sighting.service_data.len() <= MAX_SERVICE_DATA_BYTES);
                // Connecting waits for answers the input may hold, in a task of its own.
                let hub = hub.clone();
                links.push(tokio::spawn(async move {
                    let link = hub.connect(&sighting.address).await?;
                    link.begin(&[1, 2, 3]).await?;
                    link.write(&[4, 5, 6]).await?;
                    while link.indication().await.is_ok() {}
                    Ok::<(), Error>(())
                }));
                if links.len() >= 4 {
                    break;
                }
            }
            scan.stop().await;
            for link in links {
                let _ = link.await;
            }
        }
    });
    for frame in data.split(|byte| *byte == b'\n').take(64) {
        let frame = match frame.split_first() {
            Some((0, binary)) => Frame::Binary(binary.to_vec()),
            _ => Frame::Text(String::from_utf8_lossy(frame).into_owned()),
        };
        if remote.to_hub.send(frame).await.is_err() {
            break;
        }
        tokio::task::yield_now().await;
        let status = hub.status();
        assert!(status.clients <= LIMITS.max_clients);
        assert!(status.links <= LIMITS.max_links);
    }
    // The connection breaks: everything that waited ends, and nothing is left.
    drop(remote);
    session.await.expect("the session does not panic");
    user.await.expect("the user of the radio does not panic");
    let status = hub.status();
    assert_eq!((status.clients, status.links), (0, 0));
    assert_eq!(hub.ready(), Err(Error::NoClient));
}

fuzz_target!(|data: &[u8]| {
    parsers(data);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("a runtime");
    runtime.block_on(play(data));
});
