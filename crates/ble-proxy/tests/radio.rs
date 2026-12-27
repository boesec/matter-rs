//! The radio the clients are together: scanning on all of them, who owns a device, a link
//! to a device, and a client that vanishes in every step of it.

mod common;

use std::time::Duration;

use common::{C1, C2, FakeClient, MATTER_DATA, SERVICE, open_hub, settle};
use matter_rs_ble_proxy::{Error, Frame, Hub, Limits, Link, Scan, Sighting};
use serde_json::json;
use tokio::task::JoinHandle;

const LAMP: &str = "AA:BB:CC:DD:EE:01";
const PLUG: &str = "AA:BB:CC:DD:EE:02";

fn scan_on(hub: &Hub) -> JoinHandle<Result<Scan, Error>> {
    let hub = hub.clone();
    tokio::spawn(async move { hub.scan().await })
}

fn connect_on(hub: &Hub, address: &'static str) -> JoinHandle<Result<Link, Error>> {
    let hub = hub.clone();
    tokio::spawn(async move { hub.connect(address).await })
}

/// Stops `scan` with every client in `clients` answering.
async fn stop(scan: Scan, clients: &mut [&mut FakeClient]) {
    let stopping = tokio::spawn(scan.stop());
    for client in clients {
        let (id, _) = client.command("stop_scan").await;
        client.ok(id, json!({})).await;
    }
    stopping.await.expect("no panic");
}

/// A scan on `client` that saw `address`, stopped again: the client owns the device.
async fn seen(hub: &Hub, client: &mut FakeClient, address: &str) {
    let scanning = scan_on(hub);
    client.scans().await;
    let mut scan = scanning.await.expect("no panic").expect("the scan runs");
    client.sees(address).await;
    assert_eq!(scan.next().await.expect("a device").address, address);
    stop(scan, &mut [client]).await;
}

/// A link to `address` on `client`, which answers with `handle`.
async fn linked(hub: &Hub, client: &mut FakeClient, address: &'static str, handle: u16) -> Link {
    seen(hub, client, address).await;
    let connecting = connect_on(hub, address);
    client.connects(address, handle).await;
    connecting.await.expect("no panic").expect("the link")
}

#[tokio::test(start_paused = true)]
async fn without_a_client_there_is_nothing_to_scan_with() {
    let (hub, secret) = open_hub(Limits::default());
    assert_eq!(hub.scan().await.unwrap_err(), Error::NoClient);
    // A client that has not said hello is none yet.
    let _connected = FakeClient::connect(&hub, &secret);
    settle().await;
    assert_eq!(hub.scan().await.unwrap_err(), Error::NoClient);
}

#[tokio::test(start_paused = true)]
async fn a_scan_runs_on_every_client_and_reports_what_they_see() {
    let (hub, secret) = open_hub(Limits::default());
    let mut first = FakeClient::join(&hub, &secret).await;
    let mut second = FakeClient::join(&hub, &secret).await;

    let scanning = scan_on(&hub);
    let (id, args) = first.command("start_scan").await;
    assert_eq!(
        args,
        json!({ "service_uuids": ["fff6"], "allow_duplicates": false })
    );
    second.command("start_scan").await;
    // One client that scans is enough to begin; the other answers later.
    first.ok(id, json!({})).await;
    let mut scan = scanning.await.expect("no panic").expect("the scan runs");
    assert_eq!(
        hub.scan().await.unwrap_err(),
        Error::Busy("a scan runs already")
    );

    first.sees(LAMP).await;
    assert_eq!(
        scan.next().await,
        Ok(Sighting {
            address: String::from(LAMP),
            service_data: MATTER_DATA.to_vec(),
        })
    );
    // A device is reported again when a client reports it again, and once while it waits.
    second.sees(PLUG).await;
    second.sees(PLUG).await;
    second.sees(LAMP).await;
    assert_eq!(scan.next().await.expect("a device").address, PLUG);
    assert_eq!(scan.next().await.expect("a device").address, LAMP);
    let pending = tokio::time::timeout(Duration::from_secs(5), scan.next()).await;
    assert!(pending.is_err(), "nothing else was seen: {pending:?}");

    stop(scan, &mut [&mut first, &mut second]).await;
    assert!(first.is_quiet() && second.is_quiet());
    // The next scan is a new one.
    let scanning = scan_on(&hub);
    first.scans().await;
    second.scans().await;
    stop(
        scanning.await.expect("no panic").expect("the scan runs"),
        &mut [&mut first, &mut second],
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn what_is_no_commissionable_device_is_not_reported() {
    let (hub, secret) = open_hub(Limits::default());
    let mut client = FakeClient::join(&hub, &secret).await;
    let scanning = scan_on(&hub);
    client.scans().await;
    let mut scan = scanning.await.expect("no panic").expect("the scan runs");
    // No data of the Matter service, and a device that cannot be connected to.
    client
        .send(json!({
            "event": "device_discovered",
            "data": {
                "address": "11:11:11:11:11:11",
                "connectable": true,
                "service_data": { "180a": "AAAA" },
            },
        }))
        .await;
    client
        .send(json!({
            "event": "device_discovered",
            "data": {
                "address": "22:22:22:22:22:22",
                "connectable": false,
                "service_data": { "fff6": "AAAP8f8BgAA=" },
            },
        }))
        .await;
    client.sees(LAMP).await;
    assert_eq!(scan.next().await.expect("a device").address, LAMP);
    drop(scan);
    for address in ["11:11:11:11:11:11", "22:22:22:22:22:22"] {
        assert_eq!(
            hub.connect(address).await.unwrap_err(),
            Error::UnknownDevice
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_client_that_connects_while_a_scan_runs_joins_it() {
    let (hub, secret) = open_hub(Limits::default());
    let mut first = FakeClient::join(&hub, &secret).await;
    let scanning = scan_on(&hub);
    first.scans().await;
    let mut scan = scanning.await.expect("no panic").expect("the scan runs");

    let mut late = FakeClient::join(&hub, &secret).await;
    late.scans().await;
    late.sees(PLUG).await;
    assert_eq!(scan.next().await.expect("a device").address, PLUG);
    stop(scan, &mut [&mut first, &mut late]).await;
}

#[tokio::test(start_paused = true)]
async fn a_client_that_says_it_scans_already_counts_as_scanning() {
    let (hub, secret) = open_hub(Limits::default());
    let mut client = FakeClient::join(&hub, &secret).await;
    let scanning = scan_on(&hub);
    let (id, _) = client.command("start_scan").await;
    client.fail(id, "already_scanning").await;
    let mut scan = scanning.await.expect("no panic").expect("the scan runs");
    client.sees(LAMP).await;
    assert_eq!(scan.next().await.expect("a device").address, LAMP);
    stop(scan, &mut [&mut client]).await;
}

#[tokio::test(start_paused = true)]
async fn a_scan_no_client_can_start_fails_with_what_they_said() {
    let (hub, secret) = open_hub(Limits::default());
    let mut first = FakeClient::join(&hub, &secret).await;
    let mut second = FakeClient::join(&hub, &secret).await;
    let scanning = scan_on(&hub);
    let (id, _) = first.command("start_scan").await;
    first.fail(id, "bluetooth_unavailable").await;
    let (id, _) = second.command("start_scan").await;
    second.fail(id, "bluetooth_unavailable").await;
    assert_eq!(
        scanning.await.expect("no panic").unwrap_err(),
        Error::Refused {
            command: "start_scan",
            code: String::from("bluetooth_unavailable"),
        }
    );
    // Nobody scans, so nobody is told to stop, and the next scan can begin.
    settle().await;
    assert!(first.is_quiet() && second.is_quiet());
    let scanning = scan_on(&hub);
    first.scans().await;
    second.command("start_scan").await;
    drop(scanning.await.expect("no panic").expect("the scan runs"));
}

#[tokio::test(start_paused = true)]
async fn a_client_that_never_answers_start_scan_does_not_hold_the_scan_for_ever() {
    let (hub, secret) = open_hub(Limits::default());
    let mut client = FakeClient::join(&hub, &secret).await;
    let scanning = scan_on(&hub);
    client.command("start_scan").await;
    let started = tokio::time::Instant::now();
    // It goes on answering pings, so it is not dropped as silent.
    let pongs = async {
        loop {
            match client.next().await {
                Some(Frame::Ping) => client.frame(Frame::Pong).await,
                // The scan was given up and the client told to stop.
                Some(Frame::Text(text)) => break text,
                other => panic!("unexpected {other:?}"),
            }
        }
    };
    let (ended, _) = tokio::join!(scanning, pongs);
    assert_eq!(
        ended.expect("no panic").unwrap_err(),
        Error::Timeout {
            command: "start_scan"
        }
    );
    assert_eq!(started.elapsed(), Duration::from_secs(60));
}

#[tokio::test(start_paused = true)]
async fn a_scan_ends_when_the_last_client_stops_scanning() {
    let (hub, secret) = open_hub(Limits::default());
    let mut first = FakeClient::join(&hub, &secret).await;
    let mut second = FakeClient::join(&hub, &secret).await;
    let scanning = scan_on(&hub);
    first.scans().await;
    second.scans().await;
    let mut scan = scanning.await.expect("no panic").expect("the scan runs");

    first
        .send(json!({ "event": "scan_stopped", "data": { "reason": "adapter_off" } }))
        .await;
    // The other one carries on, and what it sees is reported.
    second.sees(LAMP).await;
    assert_eq!(scan.next().await.expect("a device").address, LAMP);
    second
        .send(json!({ "event": "scan_stopped", "data": { "reason": "adapter_off" } }))
        .await;
    assert_eq!(scan.next().await.unwrap_err(), Error::ScanStopped);
    assert_eq!(scan.next().await.unwrap_err(), Error::ScanStopped);
    // Nobody scans any more, so stopping tells nobody.
    scan.stop().await;
    assert!(first.is_quiet() && second.is_quiet());
}

#[tokio::test(start_paused = true)]
async fn a_scan_that_is_dropped_is_stopped_on_every_client() {
    let (hub, secret) = open_hub(Limits::default());
    let mut first = FakeClient::join(&hub, &secret).await;
    let mut second = FakeClient::join(&hub, &secret).await;
    let scanning = scan_on(&hub);
    first.scans().await;
    second.scans().await;
    drop(scanning.await.expect("no panic").expect("the scan runs"));
    first.command("stop_scan").await;
    second.command("stop_scan").await;

    // The same for a scan that is given up while it starts.
    let scanning = scan_on(&hub);
    first.command("start_scan").await;
    second.command("start_scan").await;
    scanning.abort();
    assert!(scanning.await.unwrap_err().is_cancelled());
    first.command("stop_scan").await;
    second.command("stop_scan").await;
    // What they report afterwards is not listened to.
    first.sees(LAMP).await;
    settle().await;
    assert_eq!(hub.connect(LAMP).await.unwrap_err(), Error::UnknownDevice);
}

#[tokio::test(start_paused = true)]
async fn a_device_belongs_to_the_client_that_saw_it_first() {
    let (hub, secret) = open_hub(Limits::default());
    let mut first = FakeClient::join(&hub, &secret).await;
    let mut second = FakeClient::join(&hub, &secret).await;
    let scanning = scan_on(&hub);
    first.scans().await;
    second.scans().await;
    let mut scan = scanning.await.expect("no panic").expect("the scan runs");
    // The second client sees the lamp first and the plug second.
    second.sees(LAMP).await;
    assert_eq!(scan.next().await.expect("a device").address, LAMP);
    first.sees(LAMP).await;
    first.sees(PLUG).await;
    assert_eq!(scan.next().await.expect("a device").address, LAMP);
    assert_eq!(scan.next().await.expect("a device").address, PLUG);
    second.sees(PLUG).await;
    assert_eq!(scan.next().await.expect("a device").address, PLUG);
    stop(scan, &mut [&mut first, &mut second]).await;

    // Each device is connected to through its owner, and only through it.
    let connecting = connect_on(&hub, LAMP);
    second.connects(LAMP, 1).await;
    let lamp = connecting.await.expect("no panic").expect("the link");
    let connecting = connect_on(&hub, PLUG);
    first.connects(PLUG, 1).await;
    let plug = connecting.await.expect("no panic").expect("the link");
    assert!(first.is_quiet() && second.is_quiet());

    // The handles are each client's own: the same number is two connections.
    first.notifies(1, b"plug").await;
    second.notifies(1, b"lamp").await;
    assert_eq!(lamp.indication().await, Ok(b"lamp".to_vec()));
    assert_eq!(plug.indication().await, Ok(b"plug".to_vec()));
    assert_eq!(hub.status().links, 2);
}

#[tokio::test(start_paused = true)]
async fn a_device_goes_to_the_next_client_that_saw_it_when_its_owner_is_gone() {
    let (hub, secret) = open_hub(Limits::default());
    let mut owner = FakeClient::join(&hub, &secret).await;
    let mut other = FakeClient::join(&hub, &secret).await;
    let scanning = scan_on(&hub);
    owner.scans().await;
    other.scans().await;
    let mut scan = scanning.await.expect("no panic").expect("the scan runs");
    owner.sees(LAMP).await;
    scan.next().await.expect("a device");
    other.sees(LAMP).await;
    scan.next().await.expect("a device");
    owner.sees(PLUG).await;
    scan.next().await.expect("a device");
    stop(scan, &mut [&mut owner, &mut other]).await;

    owner.vanish().await;
    // The lamp was seen by the other client too; the plug by nobody else.
    let connecting = connect_on(&hub, LAMP);
    other.connects(LAMP, 7).await;
    connecting.await.expect("no panic").expect("the link");
    assert_eq!(hub.connect(PLUG).await.unwrap_err(), Error::UnknownDevice);

    other.vanish().await;
    assert_eq!(hub.connect(LAMP).await.unwrap_err(), Error::UnknownDevice);
}

/// Lets `half_minutes` half minutes pass with a client that stays alive: it answers the
/// pings it is sent.
async fn idle(client: &mut FakeClient, half_minutes: u32) {
    for _ in 0..half_minutes {
        client.frame(Frame::Pong).await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(client.is_quiet(), "nothing but pings");
    }
    client.frame(Frame::Pong).await;
}

#[tokio::test(start_paused = true)]
async fn a_device_nobody_reported_for_fifteen_minutes_is_forgotten_with_the_next_scan() {
    let (hub, secret) = open_hub(Limits::default());
    let mut client = FakeClient::join(&hub, &secret).await;
    seen(&hub, &mut client, LAMP).await;

    // Counted from the end of the last scan: within the time the device is still known.
    idle(&mut client, 29).await;
    let scanning = scan_on(&hub);
    client.scans().await;
    let scan = scanning.await.expect("no panic").expect("the scan runs");
    stop(scan, &mut [&mut client]).await;
    let connecting = connect_on(&hub, LAMP);
    client.connects(LAMP, 1).await;
    let link = connecting.await.expect("no panic").expect("still known");
    let disconnecting = tokio::spawn(link.disconnect());
    let (id, _) = client.command("disconnect").await;
    client.ok(id, json!({})).await;
    disconnecting.await.expect("no panic");

    // Past the time, the next scan forgets it.
    idle(&mut client, 31).await;
    let scanning = scan_on(&hub);
    client.scans().await;
    let scan = scanning.await.expect("no panic").expect("the scan runs");
    stop(scan, &mut [&mut client]).await;
    assert_eq!(hub.connect(LAMP).await.unwrap_err(), Error::UnknownDevice);
}

/// The program on the other machine reports a device again only when something about it
/// changed. A search that is followed by a commissioning scans twice: the second scan is
/// handed what the first one saw a moment ago, and not what was seen long ago.
#[tokio::test(start_paused = true)]
async fn a_new_scan_is_handed_at_once_what_was_reported_a_moment_ago() {
    let (hub, secret) = open_hub(Limits::default());
    let mut client = FakeClient::join(&hub, &secret).await;
    seen(&hub, &mut client, LAMP).await;

    tokio::time::sleep(Duration::from_secs(10)).await;
    let scanning = scan_on(&hub);
    client.scans().await;
    let mut scan = scanning.await.expect("no panic").expect("the scan runs");
    // The client says nothing, and the device is there with what it advertised.
    let sighting = tokio::time::timeout(Duration::from_secs(1), scan.next())
        .await
        .expect("handed at once")
        .expect("a device");
    assert_eq!(sighting.address, LAMP);
    assert!(!sighting.service_data.is_empty());
    // A new report of it is handed on as well.
    client.sees(LAMP).await;
    assert_eq!(scan.next().await.expect("a device").address, LAMP);
    stop(scan, &mut [&mut client]).await;

    // Later than that only what a client reports during the scan counts.
    idle(&mut client, 2).await;
    let scanning = scan_on(&hub);
    client.scans().await;
    let mut scan = scanning.await.expect("no panic").expect("the scan runs");
    assert!(
        tokio::time::timeout(Duration::from_secs(5), scan.next())
            .await
            .is_err(),
        "a device of long ago is handed to a scan"
    );
    stop(scan, &mut [&mut client]).await;
}

#[tokio::test(start_paused = true)]
async fn a_link_carries_the_handshake_the_writes_and_the_indications() {
    let (hub, secret) = open_hub(Limits::default());
    let mut client = FakeClient::join(&hub, &secret).await;
    seen(&hub, &mut client, LAMP).await;

    let connecting = connect_on(&hub, LAMP);
    let (id, args) = client.command("connect").await;
    assert_eq!(args, json!({ "address": LAMP, "timeout": 30_000 }));
    client
        .ok(id, json!({ "connection_handle": 5, "mtu": 247 }))
        .await;
    // The client is asked for the service and the characteristics in its own spelling.
    let (id, _) = client.command("discover_services").await;
    client
        .ok(
            id,
            json!({ "services": [{ "uuid": "1800" }, { "uuid": "FFF6" }] }),
        )
        .await;
    let (id, args) = client.command("discover_characteristics").await;
    assert_eq!(
        args,
        json!({ "connection_handle": 5, "service_uuid": "FFF6" })
    );
    let c1 = C1.to_uppercase();
    let c2 = C2.replace('-', "");
    client
        .ok(
            id,
            json!({ "characteristics": [
                { "uuid": c2, "properties": ["indicate"] },
                { "uuid": "18ee2ef5-263d-4559-959f-4f9c429f9d13", "properties": ["read"] },
                { "uuid": c1, "properties": ["write"] },
            ] }),
        )
        .await;
    let link = connecting.await.expect("no panic").expect("the link");
    assert_eq!(link.mtu(), 247);
    assert_eq!(hub.status().links, 1);

    // The handshake: one command for the write and the subscription.
    let (beginning, _) = tokio::join!(link.begin(&[0x65, 0x6C, 0x04]), async {
        let (id, args) = client.command("write_and_subscribe").await;
        assert_eq!(
            args,
            json!({
                "connection_handle": 5,
                "write_uuid": c1,
                "write_value": "ZWwE",
                "write_response": true,
                "subscribe_uuid": c2,
            })
        );
        client.ok(id, json!({})).await;
    });
    assert_eq!(beginning, Ok(()));

    // A write is a write request, and is done when the client says so.
    let (written, _) = tokio::join!(link.write(&[1, 2, 3]), async {
        let (id, args) = client.command("write_characteristic").await;
        assert_eq!(
            args,
            json!({
                "connection_handle": 5,
                "characteristic_uuid": c1,
                "value": "AQID",
                "response": true,
            })
        );
        client.ok(id, json!({})).await;
    });
    assert_eq!(written, Ok(()));
    let (refused, _) = tokio::join!(link.write(&[4]), async {
        let (id, _) = client.command("write_characteristic").await;
        client.fail(id, "write_failed").await;
    });
    assert_eq!(
        refused,
        Err(Error::Refused {
            command: "write_characteristic",
            code: String::from("write_failed"),
        })
    );

    // Indications arrive as binary frames or as events, in their order; those of another
    // characteristic or another connection are not this link's.
    client.notifies(5, &[9, 9]).await;
    client
        .send(json!({
            "event": "characteristic_notification",
            "data": { "connection_handle": 5, "characteristic_uuid": C1, "value": "AAAA" },
        }))
        .await;
    client
        .send(json!({
            "event": "characteristic_notification",
            "data": { "connection_handle": 5, "characteristic_uuid": c2, "value": "BwcH" },
        }))
        .await;
    client.notifies(6, &[1]).await;
    client.notifies(5, &[]).await;
    assert_eq!(link.indication().await, Ok(vec![9, 9]));
    assert_eq!(link.indication().await, Ok(vec![7, 7, 7]));
    assert_eq!(link.indication().await, Ok(vec![]));
    // Waiting can be given up without losing what comes next.
    let nothing = tokio::time::timeout(Duration::from_secs(1), link.indication()).await;
    assert!(nothing.is_err());
    client.notifies(5, &[8]).await;
    assert_eq!(link.indication().await, Ok(vec![8]));

    let disconnecting = tokio::spawn(link.disconnect());
    let (id, args) = client.command("disconnect").await;
    assert_eq!(args, json!({ "connection_handle": 5 }));
    client.ok(id, json!({})).await;
    disconnecting.await.expect("no panic");
    assert_eq!(hub.status().links, 0);
    assert!(client.is_quiet());
}

#[tokio::test(start_paused = true)]
async fn a_link_that_is_dropped_is_disconnected() {
    let (hub, secret) = open_hub(Limits::default());
    let mut client = FakeClient::join(&hub, &secret).await;
    let link = linked(&hub, &mut client, LAMP, 3).await;
    drop(link);
    let (_, args) = client.command("disconnect").await;
    assert_eq!(args, json!({ "connection_handle": 3 }));
    assert_eq!(hub.status().links, 0);
}

#[tokio::test(start_paused = true)]
async fn a_device_that_is_not_a_matter_device_is_let_go() {
    for step in ["no service", "no characteristic", "refused"] {
        let (hub, secret) = open_hub(Limits::default());
        let mut client = FakeClient::join(&hub, &secret).await;
        seen(&hub, &mut client, LAMP).await;
        let connecting = connect_on(&hub, LAMP);
        let (id, _) = client.command("connect").await;
        client.ok(id, json!({ "connection_handle": 2 })).await;
        let (id, _) = client.command("discover_services").await;
        let expected = match step {
            "no service" => {
                client
                    .ok(id, json!({ "services": [{ "uuid": "1800" }] }))
                    .await;
                Error::NoMatterService
            }
            "no characteristic" => {
                client
                    .ok(id, json!({ "services": [{ "uuid": SERVICE }] }))
                    .await;
                let (id, _) = client.command("discover_characteristics").await;
                client
                    .ok(id, json!({ "characteristics": [{ "uuid": C1 }] }))
                    .await;
                Error::NoMatterService
            }
            _ => {
                client.fail(id, "discovery_failed").await;
                Error::Refused {
                    command: "discover_services",
                    code: String::from("discovery_failed"),
                }
            }
        };
        assert_eq!(connecting.await.expect("no panic").unwrap_err(), expected);
        // The connection that was made is given back.
        let (_, args) = client.command("disconnect").await;
        assert_eq!(args, json!({ "connection_handle": 2 }), "{step}");
        assert_eq!(hub.status().links, 0, "{step}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_device_the_client_cannot_connect_to_is_named() {
    let (hub, secret) = open_hub(Limits::default());
    let mut client = FakeClient::join(&hub, &secret).await;
    seen(&hub, &mut client, LAMP).await;
    let connecting = connect_on(&hub, LAMP);
    let (id, _) = client.command("connect").await;
    client.fail(id, "connection_failed").await;
    assert_eq!(
        connecting.await.expect("no panic").unwrap_err(),
        Error::Refused {
            command: "connect",
            code: String::from("connection_failed"),
        }
    );
    // An answer that is none is not taken for a connection.
    let connecting = connect_on(&hub, LAMP);
    let (id, _) = client.command("connect").await;
    client.ok(id, json!({ "mtu": 247 })).await;
    assert_eq!(
        connecting.await.expect("no panic").unwrap_err(),
        Error::Protocol { command: "connect" }
    );
    assert!(client.is_quiet());
    assert_eq!(hub.status().links, 0);
}

#[tokio::test(start_paused = true)]
async fn a_device_that_disconnects_ends_its_link_and_what_waits_for_it() {
    let (hub, secret) = open_hub(Limits::default());
    let mut client = FakeClient::join(&hub, &secret).await;
    let link = linked(&hub, &mut client, LAMP, 4).await;
    client.notifies(4, &[1]).await;

    let (written, _) = tokio::join!(link.write(&[1, 2, 3]), async {
        client.command("write_characteristic").await;
        client
            .send(json!({
                "event": "disconnected",
                "data": { "connection_handle": 4, "reason": "gone" },
            }))
            .await;
    });
    assert_eq!(written, Err(Error::Disconnected));
    // What arrived before is still read; then the link says why it is over.
    assert_eq!(link.indication().await, Ok(vec![1]));
    assert_eq!(link.indication().await, Err(Error::Disconnected));
    assert_eq!(link.write(&[4]).await, Err(Error::Disconnected));
    assert_eq!(hub.status().links, 0);
    // The device is gone already: the client is not asked to disconnect it.
    link.disconnect().await;
    assert!(client.is_quiet());
}

#[tokio::test(start_paused = true)]
async fn indications_nobody_takes_end_the_link_instead_of_piling_up() {
    let limits = Limits {
        indication_queue: 4,
        ..Limits::default()
    };
    let (hub, secret) = open_hub(limits);
    let mut client = FakeClient::join(&hub, &secret).await;
    let link = linked(&hub, &mut client, LAMP, 4).await;
    for n in 0..5_u8 {
        client.notifies(4, &[n]).await;
    }
    // The device is given up: the transport on top cannot lose an indication.
    let (_, args) = client.command("disconnect").await;
    assert_eq!(args, json!({ "connection_handle": 4 }));
    for n in 0..4_u8 {
        assert_eq!(link.indication().await, Ok(vec![n]));
    }
    assert_eq!(link.indication().await, Err(Error::Overflow));
    assert_eq!(hub.status().links, 0);
    assert_eq!(hub.status().clients, 1, "the client itself stays");
}

#[tokio::test(start_paused = true)]
async fn the_hub_keeps_to_its_limits() {
    let limits = Limits {
        max_devices: 3,
        max_links: 1,
        sighting_queue: 2,
        max_pending: 2,
        ..Limits::default()
    };
    let (hub, secret) = open_hub(limits);
    let mut client = FakeClient::join(&hub, &secret).await;
    let scanning = scan_on(&hub);
    client.scans().await;
    let mut scan = scanning.await.expect("no panic").expect("the scan runs");

    // Two devices wait to be taken; the third is known and not queued, the fourth and
    // fifth are not even known.
    for n in 1..=5 {
        client.sees(&format!("AA:BB:CC:DD:EE:0{n}")).await;
    }
    assert_eq!(scan.next().await.expect("a device").address, LAMP);
    assert_eq!(scan.next().await.expect("a device").address, PLUG);
    let nothing = tokio::time::timeout(Duration::from_secs(1), scan.next()).await;
    assert!(nothing.is_err(), "{nothing:?}");
    stop(scan, &mut [&mut client]).await;
    assert_eq!(
        hub.connect("AA:BB:CC:DD:EE:04").await.unwrap_err(),
        Error::UnknownDevice
    );

    // One link at a time.
    let connecting = connect_on(&hub, LAMP);
    client.connects(LAMP, 1).await;
    let link = connecting.await.expect("no panic").expect("the link");
    assert_eq!(
        hub.connect(PLUG).await.unwrap_err(),
        Error::Busy("too many devices are connected")
    );

    // Two commands may wait for their answer, not three.
    let first = link.write(&[1]);
    let second = link.write(&[2]);
    let third = link.write(&[3]);
    tokio::pin!(first, second);
    assert!(
        tokio::time::timeout(Duration::from_millis(1), &mut first)
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(1), &mut second)
            .await
            .is_err()
    );
    assert_eq!(
        third.await,
        Err(Error::Busy("too many commands wait for an answer"))
    );
}

#[tokio::test(start_paused = true)]
async fn a_connection_the_client_makes_for_nobody_is_given_back() {
    let (hub, secret) = open_hub(Limits::default());
    let mut client = FakeClient::join(&hub, &secret).await;
    seen(&hub, &mut client, LAMP).await;

    // Whoever asked gave up before the client answered.
    let connecting = connect_on(&hub, LAMP);
    let (id, _) = client.command("connect").await;
    connecting.abort();
    assert!(connecting.await.unwrap_err().is_cancelled());
    client
        .ok(id, json!({ "connection_handle": 8, "mtu": 23 }))
        .await;
    let (_, args) = client.command("disconnect").await;
    assert_eq!(args, json!({ "connection_handle": 8 }));
    assert_eq!(hub.status().links, 0);

    // The client answered after the time it is waited for.
    let connecting = connect_on(&hub, LAMP);
    let (id, _) = client.command("connect").await;
    let pongs = async {
        for _ in 0..4 {
            assert_eq!(client.next().await, Some(Frame::Ping));
            client.frame(Frame::Pong).await;
        }
    };
    let (ended, ()) = tokio::join!(connecting, pongs);
    assert_eq!(
        ended.expect("no panic").unwrap_err(),
        Error::Timeout { command: "connect" }
    );
    client
        .ok(id, json!({ "connection_handle": 9, "mtu": 23 }))
        .await;
    let (_, args) = client.command("disconnect").await;
    assert_eq!(args, json!({ "connection_handle": 9 }));
    assert_eq!(hub.status().links, 0);
}

/// The steps of a commissioning's use of the radio, in their order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    StartingScan,
    Scanning,
    Connecting,
    DiscoveringServices,
    DiscoveringCharacteristics,
    Handshake,
    Writing,
    WaitingForIndication,
    Disconnecting,
}

const STEPS: [Step; 9] = [
    Step::StartingScan,
    Step::Scanning,
    Step::Connecting,
    Step::DiscoveringServices,
    Step::DiscoveringCharacteristics,
    Step::Handshake,
    Step::Writing,
    Step::WaitingForIndication,
    Step::Disconnecting,
];

/// Uses the radio as a commissioning does, with `client` vanishing in `step`, and returns
/// what the radio said in that step. `None` for the last step, in which nothing is left to
/// fail.
async fn vanish_in(hub: &Hub, mut client: FakeClient, step: Step) -> Option<Error> {
    let scanning = scan_on(hub);
    let (id, _) = client.command("start_scan").await;
    if step == Step::StartingScan {
        client.vanish().await;
        return scanning.await.expect("no panic").err();
    }
    client.ok(id, json!({})).await;
    let mut scan = scanning.await.expect("no panic").expect("the scan runs");
    if step == Step::Scanning {
        let (seen, ()) = tokio::join!(scan.next(), client.vanish());
        scan.stop().await;
        return seen.err();
    }
    client.sees(LAMP).await;
    scan.next().await.expect("the lamp");
    stop(scan, &mut [&mut client]).await;

    let connecting = connect_on(hub, LAMP);
    let (id, _) = client.command("connect").await;
    if step == Step::Connecting {
        client.vanish().await;
        return connecting.await.expect("no panic").err();
    }
    client
        .ok(id, json!({ "connection_handle": 1, "mtu": 100 }))
        .await;
    if step == Step::DiscoveringServices {
        client.command("discover_services").await;
        client.vanish().await;
        return connecting.await.expect("no panic").err();
    }
    client.lists_services(1).await;
    if step == Step::DiscoveringCharacteristics {
        client.command("discover_characteristics").await;
        client.vanish().await;
        return connecting.await.expect("no panic").err();
    }
    client.lists_characteristics(1).await;
    let link = connecting.await.expect("no panic").expect("the link");

    if step == Step::Handshake {
        let (begun, ()) = tokio::join!(link.begin(&[1]), async {
            client.command("write_and_subscribe").await;
            client.vanish().await;
        });
        return begun.err();
    }
    let (begun, ()) = tokio::join!(link.begin(&[1]), async {
        let (id, _) = client.command("write_and_subscribe").await;
        client.ok(id, json!({})).await;
    });
    begun.expect("the handshake");
    if step == Step::Writing {
        let (written, ()) = tokio::join!(link.write(&[2]), async {
            client.command("write_characteristic").await;
            client.vanish().await;
        });
        return written.err();
    }
    if step == Step::WaitingForIndication {
        let (indicated, ()) = tokio::join!(link.indication(), client.vanish());
        return indicated.err();
    }
    let (_, ()) = tokio::join!(link.disconnect(), async {
        client.command("disconnect").await;
        client.vanish().await;
    });
    None
}

#[tokio::test(start_paused = true)]
async fn a_client_that_vanishes_in_any_step_is_named_and_leaves_nothing_behind() {
    for step in STEPS {
        let (hub, secret) = open_hub(Limits::default());
        let client = FakeClient::join(&hub, &secret).await;
        let said = vanish_in(&hub, client, step).await;
        if step == Step::Disconnecting {
            assert_eq!(said, None);
        } else {
            assert_eq!(said, Some(Error::ClientLost), "{step:?}");
        }
        let status = hub.status();
        assert_eq!((status.clients, status.links), (0, 0), "{step:?}");
        // Nothing of the client is left: no radio, no scan in the way, no device.
        assert_eq!(hub.ready().unwrap_err(), Error::NoClient, "{step:?}");
        assert_eq!(hub.scan().await.unwrap_err(), Error::NoClient, "{step:?}");
        assert_eq!(
            hub.connect(LAMP).await.unwrap_err(),
            Error::UnknownDevice,
            "{step:?}"
        );
        // The next client finds a hub as good as new.
        let mut next = FakeClient::join(&hub, &secret).await;
        let link = linked(&hub, &mut next, LAMP, 1).await;
        next.notifies(1, &[5]).await;
        assert_eq!(link.indication().await, Ok(vec![5]), "{step:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_client_that_vanishes_ends_only_what_ran_over_it() {
    // Without the step in which only the scan is waited for: the bystander scans on, which
    // the next test shows.
    for step in STEPS.into_iter().filter(|step| *step != Step::Scanning) {
        let limits = Limits {
            max_links: 2,
            ..Limits::default()
        };
        let (hub, secret) = open_hub(limits);
        // The bystander holds a link to the plug before the other client connects.
        let mut bystander = FakeClient::join(&hub, &secret).await;
        let plug = linked(&hub, &mut bystander, PLUG, 1).await;
        let (begun, ()) = tokio::join!(plug.begin(&[1]), async {
            let (id, _) = bystander.command("write_and_subscribe").await;
            bystander.ok(id, json!({})).await;
        });
        begun.expect("the handshake");

        // The bystander answers what the other client's flow asks of everybody.
        let client = FakeClient::join(&hub, &secret).await;
        let flow = vanish_in(&hub, client, step);
        let helper = async {
            // It scans along and is told to stop, as every client is.
            loop {
                let message = bystander.text().await;
                let id = message["id"].as_u64().expect("an id");
                bystander.ok(id, json!({})).await;
                if message["command"] == "stop_scan" {
                    break;
                }
            }
        };
        let (said, ()) = tokio::join!(flow, helper);
        match step {
            // The bystander scans: the scan began without the client that vanished.
            Step::StartingScan | Step::Disconnecting => assert_eq!(said, None, "{step:?}"),
            _ => assert_eq!(said, Some(Error::ClientLost), "{step:?}"),
        }

        // The bystander's link is untouched.
        assert_eq!(hub.status().clients, 1, "{step:?}");
        assert_eq!(hub.status().links, 1, "{step:?}");
        bystander.notifies(1, &[7]).await;
        assert_eq!(plug.indication().await, Ok(vec![7]), "{step:?}");
        let (written, ()) = tokio::join!(plug.write(&[8]), async {
            let (id, _) = bystander.command("write_characteristic").await;
            bystander.ok(id, json!({})).await;
        });
        assert_eq!(written, Ok(()), "{step:?}");
        assert!(bystander.is_quiet(), "{step:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_scan_goes_on_with_the_clients_that_are_left() {
    let (hub, secret) = open_hub(Limits::default());
    let mut stays = FakeClient::join(&hub, &secret).await;
    let mut leaves = FakeClient::join(&hub, &secret).await;
    let scanning = scan_on(&hub);
    stays.scans().await;
    leaves.scans().await;
    let mut scan = scanning.await.expect("no panic").expect("the scan runs");
    leaves.sees(PLUG).await;
    assert_eq!(scan.next().await.expect("a device").address, PLUG);
    leaves.vanish().await;

    stays.sees(LAMP).await;
    assert_eq!(scan.next().await.expect("a device").address, LAMP);
    stop(scan, &mut [&mut stays]).await;
    // What only the client that left had seen is forgotten.
    assert_eq!(hub.connect(PLUG).await.unwrap_err(), Error::UnknownDevice);
    stays.vanish().await;
}

#[tokio::test(start_paused = true)]
async fn closing_the_route_fails_what_runs_with_the_same_error() {
    let (hub, secret) = open_hub(Limits::default());
    let mut client = FakeClient::join(&hub, &secret).await;
    let link = linked(&hub, &mut client, LAMP, 1).await;
    let (written, ()) = tokio::join!(link.write(&[1]), async {
        client.command("write_characteristic").await;
        hub.close();
    });
    assert_eq!(written, Err(Error::ClientLost));
    assert_eq!(link.indication().await, Err(Error::ClientLost));
    let status = hub.status();
    assert_eq!(
        (status.clients, status.links, status.open_for),
        (0, 0, None)
    );
}
