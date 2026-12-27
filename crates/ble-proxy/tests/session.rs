//! One client's connection: handshake, signs of life, and what happens to a client that
//! sends something that is no message.

mod common;

use std::time::Duration;

use common::{FakeClient, open_hub, settle};
use matter_rs_ble_proxy::{Close, Error, Frame, Limits};
use serde_json::{Value, json};

#[tokio::test(start_paused = true)]
async fn a_client_is_a_radio_once_it_said_hello() {
    let (hub, secret) = open_hub(Limits::default());
    assert_eq!(hub.ready().unwrap_err(), Error::NoClient);
    let client = FakeClient::connect(&hub, &secret);
    settle().await;
    assert_eq!(hub.ready().unwrap_err(), Error::NoClient);
    assert_eq!(hub.status().clients, 0);
    drop(client);

    let client = FakeClient::join(&hub, &secret).await;
    assert!(hub.ready().is_ok());
    assert_eq!(hub.status().clients, 1);
    client.vanish().await;
    assert_eq!(hub.ready().unwrap_err(), Error::NoClient);
}

#[tokio::test(start_paused = true)]
async fn a_client_without_a_hello_is_closed_after_ten_seconds() {
    let (hub, secret) = open_hub(Limits::default());
    let client = FakeClient::connect(&hub, &secret);
    let started = tokio::time::Instant::now();
    assert_eq!(
        client.closed().await,
        vec![Frame::Close(Close::Protocol)],
        "nothing but the close frame"
    );
    assert_eq!(started.elapsed(), Duration::from_secs(10));
    assert_eq!(hub.status().clients, 0);
}

#[tokio::test(start_paused = true)]
async fn another_version_is_refused_by_name_and_closed() {
    let (hub, secret) = open_hub(Limits::default());
    let mut client = FakeClient::connect(&hub, &secret);
    client.send(json!({ "type": "hello", "version": 2 })).await;
    let answer = client.text().await;
    assert_eq!(answer["type"], "hello_response");
    assert_eq!(answer["version"], 1);
    assert_eq!(answer["error"], "unsupported_version");
    assert_eq!(
        client.closed().await,
        vec![Frame::Close(Close::Unsupported)]
    );
    assert_eq!(hub.ready().unwrap_err(), Error::NoClient);
}

#[tokio::test(start_paused = true)]
async fn anything_but_a_hello_first_is_closed() {
    for first in [
        Frame::Text(json!({ "id": 1, "success": true }).to_string()),
        Frame::Text(json!({ "event": "scan_stopped", "data": {} }).to_string()),
        Frame::Text(String::from("hello")),
        Frame::Binary(vec![0x02, 0x00, 0x01]),
    ] {
        let (hub, secret) = open_hub(Limits::default());
        let mut client = FakeClient::connect(&hub, &secret);
        client.frame(first.clone()).await;
        assert_eq!(
            client.closed().await,
            vec![Frame::Close(Close::Protocol)],
            "{first:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_client_is_pinged_and_dropped_when_it_stays_silent() {
    let (hub, secret) = open_hub(Limits::default());
    let mut client = FakeClient::join(&hub, &secret).await;
    let started = tokio::time::Instant::now();
    // Three pings, fifteen seconds apart; with the fourth the silence is too long.
    for ping in 1..=3 {
        assert_eq!(client.next().await, Some(Frame::Ping));
        assert_eq!(started.elapsed(), Duration::from_secs(15 * ping));
    }
    assert_eq!(
        client.closed().await,
        vec![Frame::Close(Close::Unresponsive)]
    );
    assert_eq!(started.elapsed(), Duration::from_secs(60));
    assert_eq!(hub.status().clients, 0);
}

#[tokio::test(start_paused = true)]
async fn a_pong_or_a_message_is_a_sign_of_life() {
    let (hub, secret) = open_hub(Limits::default());
    let mut client = FakeClient::join(&hub, &secret).await;
    for round in 0..12 {
        assert_eq!(client.next().await, Some(Frame::Ping));
        if round % 2 == 0 {
            client.frame(Frame::Pong).await;
        } else {
            client
                .send(json!({ "event": "something_new", "data": {} }))
                .await;
        }
    }
    assert_eq!(hub.status().clients, 1, "three minutes later");
}

/// What a client must not send, and the close code each is answered with.
fn offences(limits: &Limits) -> Vec<(Frame, Close)> {
    let text = |value: Value| Frame::Text(value.to_string());
    vec![
        (Frame::Text(String::new()), Close::Protocol),
        (Frame::Text(String::from("not json")), Close::Protocol),
        (Frame::Text(String::from("[1,2,3]")), Close::Protocol),
        (Frame::Text(String::from("{}")), Close::Protocol),
        (
            text(json!({ "type": "hello", "version": 1 })),
            Close::Protocol,
        ),
        (
            text(json!({ "id": "one", "success": true })),
            Close::Protocol,
        ),
        (text(json!({ "id": 1 })), Close::Protocol),
        (
            text(json!({ "event": "device_discovered", "data": { "address": "" } })),
            Close::Protocol,
        ),
        (
            text(json!({ "event": "disconnected", "data": { "connection_handle": 70000 } })),
            Close::Protocol,
        ),
        (Frame::Binary(vec![]), Close::Protocol),
        (Frame::Binary(vec![0x02, 0x00]), Close::Protocol),
        (Frame::Binary(vec![0x01, 0x00, 0x01, 0xFF]), Close::Protocol),
        (Frame::Binary(vec![0x7F, 0x00, 0x01]), Close::Protocol),
        (
            Frame::Text(" ".repeat(limits.max_text_bytes + 1)),
            Close::TooBig,
        ),
        (
            Frame::Binary(vec![0x02; limits.max_binary_bytes + 1]),
            Close::TooBig,
        ),
    ]
}

#[tokio::test(start_paused = true)]
async fn a_malformed_message_ends_that_client_and_no_other() {
    let limits = Limits {
        max_clients: 64,
        ..Limits::default()
    };
    let (hub, secret) = open_hub(limits);
    // A bystander with a link of its own, which must go on working through all of it.
    let mut bystander = FakeClient::join(&hub, &secret).await;
    let scanning = tokio::spawn({
        let hub = hub.clone();
        async move { hub.scan().await }
    });
    bystander.scans().await;
    let mut scan = scanning.await.expect("no panic").expect("the scan runs");
    bystander.sees("AA:AA:AA:AA:AA:AA").await;
    scan.next().await.expect("the device is seen");
    let stopping = tokio::spawn(scan.stop());
    let (id, _) = bystander.command("stop_scan").await;
    bystander.ok(id, json!({})).await;
    stopping.await.expect("no panic");
    let connecting = tokio::spawn({
        let hub = hub.clone();
        async move { hub.connect("AA:AA:AA:AA:AA:AA").await }
    });
    bystander.connects("AA:AA:AA:AA:AA:AA", 1).await;
    let link = connecting.await.expect("no panic").expect("the link");

    for (frame, close) in offences(&limits) {
        let mut offender = FakeClient::join(&hub, &secret).await;
        assert_eq!(hub.status().clients, 2);
        offender.frame(frame.clone()).await;
        assert_eq!(
            offender.closed().await,
            vec![Frame::Close(close)],
            "{frame:?}"
        );
        assert_eq!(hub.status().clients, 1, "{frame:?}");
        // The bystander's link carries data as before.
        bystander.notifies(1, &[1, 2, 3]).await;
        assert_eq!(link.indication().await, Ok(vec![1, 2, 3]), "{frame:?}");
    }
    assert!(bystander.is_quiet(), "the bystander was told nothing");
    assert_eq!(hub.status().links, 1);
}

#[tokio::test(start_paused = true)]
async fn what_the_protocol_may_grow_is_passed_over() {
    let (hub, secret) = open_hub(Limits::default());
    let mut client = FakeClient::join(&hub, &secret).await;
    for message in [
        json!({ "type": "status", "battery": 80 }),
        json!({ "event": "adapter_changed", "data": { "name": "hci1" } }),
        json!({ "event": "adapter_changed" }),
        // An answer to a command nobody waits for.
        json!({ "id": 999, "success": true, "result": {} }),
        json!({ "id": 998, "success": false, "error": "internal_error" }),
        // Events about connections and scans that are none.
        json!({ "event": "disconnected", "data": { "connection_handle": 9 } }),
        json!({ "event": "scan_stopped", "data": { "reason": "adapter_off" } }),
        json!({
            "event": "device_discovered",
            "data": { "address": "AA:BB:CC:DD:EE:FF", "connectable": true },
        }),
    ] {
        client.send(message).await;
    }
    client.frame(Frame::Binary(vec![0x02, 0x00, 0x09, 1])).await;
    client.frame(Frame::Binary(vec![0x03, 0x00, 0x09, 1])).await;
    client.frame(Frame::Ping).await;
    settle().await;
    assert_eq!(hub.status().clients, 1);
    assert!(client.is_quiet());
    // Nobody scans, so the device that was reported is not known either.
    assert_eq!(
        hub.connect("AA:BB:CC:DD:EE:FF").await.unwrap_err(),
        Error::UnknownDevice
    );
}

#[tokio::test(start_paused = true)]
async fn a_client_that_does_not_take_what_it_is_sent_is_dropped() {
    let limits = Limits {
        outgoing_queue: 4,
        ..Limits::default()
    };
    let (hub, secret) = open_hub(limits);
    // The client never reads: the hello response and three pings fill its queue.
    let mut client = FakeClient::connect(&hub, &secret);
    client.send(json!({ "type": "hello", "version": 1 })).await;
    for _ in 0..4 {
        client.frame(Frame::Pong).await;
        tokio::time::sleep(Duration::from_secs(15)).await;
    }
    settle().await;
    assert_eq!(hub.status().clients, 0);
    assert_eq!(hub.ready().unwrap_err(), Error::NoClient);
}
