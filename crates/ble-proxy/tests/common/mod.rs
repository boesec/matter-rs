//! A client of the BLE proxy protocol that a test plays by hand.

#![allow(dead_code, reason = "each test file uses its own part of the client")]

use std::time::Duration;

use matter_rs_ble_proxy::{Frame, Hub, Limits, Remote, Wire};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

/// The service data of a commissionable device: discriminator 3840, vendor 0xFFF1, product
/// 0x8001.
pub const MATTER_DATA: [u8; 8] = [0x00, 0x00, 0x0F, 0xF1, 0xFF, 0x01, 0x80, 0x00];

/// The same as the base64 text a client sends.
pub const MATTER_DATA_BASE64: &str = "AAAP8f8BgAA=";

pub const SERVICE: &str = "0000fff6-0000-1000-8000-00805f9b34fb";
pub const C1: &str = "18ee2ef5-263d-4559-959f-4f9c429f9d11";
pub const C2: &str = "18ee2ef5-263d-4559-959f-4f9c429f9d12";

/// A hub that is open, and its secret.
pub fn open_hub(limits: Limits) -> (Hub, String) {
    let hub = Hub::new(limits);
    let secret = hub
        .open(Duration::from_secs(900))
        .expect("the hub opens")
        .expose()
        .clone();
    (hub, secret)
}

/// One client, played by the test.
pub struct FakeClient {
    remote: Remote,
    session: JoinHandle<()>,
}

impl FakeClient {
    /// Connects without saying hello.
    pub fn connect(hub: &Hub, secret: &str) -> Self {
        let ticket = hub.admit(secret).expect("the client is let in");
        let (wire, remote) = Wire::pair(hub.limits());
        let hub = hub.clone();
        let session = tokio::spawn(async move { hub.serve(ticket, wire).await });
        Self { remote, session }
    }

    /// Connects and gets through the handshake.
    pub async fn join(hub: &Hub, secret: &str) -> Self {
        let mut client = Self::connect(hub, secret);
        client.send(json!({ "type": "hello", "version": 1 })).await;
        let answer = client.text().await;
        assert_eq!(answer, json!({ "type": "hello_response", "version": 1 }));
        client
    }

    pub async fn frame(&mut self, frame: Frame) {
        self.remote
            .to_hub
            .send(frame)
            .await
            .expect("the hub takes the frame");
    }

    pub async fn send(&mut self, message: Value) {
        self.frame(Frame::Text(message.to_string())).await;
    }

    /// The next frame of the hub; `None` once it closed the connection for good.
    pub async fn next(&mut self) -> Option<Frame> {
        self.remote.from_hub.recv().await
    }

    /// The next frame that is no ping.
    pub async fn next_but_ping(&mut self) -> Option<Frame> {
        loop {
            match self.next().await {
                Some(Frame::Ping) => {}
                other => return other,
            }
        }
    }

    /// The next text frame as JSON.
    pub async fn text(&mut self) -> Value {
        match self.next_but_ping().await {
            Some(Frame::Text(text)) => serde_json::from_str(&text).expect("the hub sends JSON"),
            other => panic!("expected a text frame, got {other:?}"),
        }
    }

    /// The next command: its id and its arguments. Fails when it is not `name`.
    pub async fn command(&mut self, name: &str) -> (u64, Value) {
        let message = self.text().await;
        assert_eq!(message["command"], name, "{message}");
        let id = message["id"].as_u64().expect("a command has an id");
        (id, message["args"].clone())
    }

    /// Whether nothing waits to be read.
    pub fn is_quiet(&mut self) -> bool {
        loop {
            match self.remote.from_hub.try_recv() {
                Ok(Frame::Ping) => {}
                Ok(_) => return false,
                Err(_) => return true,
            }
        }
    }

    pub async fn ok(&mut self, id: u64, result: Value) {
        self.send(json!({ "id": id, "success": true, "result": result }))
            .await;
    }

    pub async fn fail(&mut self, id: u64, code: &str) {
        self.send(json!({ "id": id, "success": false, "error": code, "message": "no" }))
            .await;
    }

    /// Reports a commissionable device.
    pub async fn sees(&mut self, address: &str) {
        self.send(json!({
            "event": "device_discovered",
            "data": {
                "address": address,
                "name": null,
                "rssi": -60,
                "connectable": true,
                "service_data": { SERVICE: MATTER_DATA_BASE64 },
                "manufacturer_data": {},
                "service_uuids": [SERVICE],
            },
        }))
        .await;
    }

    /// Answers `start_scan`.
    pub async fn scans(&mut self) {
        let (id, args) = self.command("start_scan").await;
        assert_eq!(args["service_uuids"], json!(["fff6"]));
        self.ok(id, json!({})).await;
    }

    /// Answers `connect` with `handle` and the two discoveries with the Matter service.
    pub async fn connects(&mut self, address: &str, handle: u16) {
        let (id, args) = self.command("connect").await;
        assert_eq!(args["address"], address);
        self.ok(id, json!({ "connection_handle": handle, "mtu": 247 }))
            .await;
        self.lists_services(handle).await;
        self.lists_characteristics(handle).await;
    }

    pub async fn lists_services(&mut self, handle: u16) {
        let (id, args) = self.command("discover_services").await;
        assert_eq!(args["connection_handle"], handle);
        self.ok(
            id,
            json!({ "services": [
                { "uuid": "00001800-0000-1000-8000-00805f9b34fb" },
                { "uuid": SERVICE },
            ] }),
        )
        .await;
    }

    pub async fn lists_characteristics(&mut self, handle: u16) {
        let (id, args) = self.command("discover_characteristics").await;
        assert_eq!(args["connection_handle"], handle);
        assert_eq!(args["service_uuid"], SERVICE);
        self.ok(
            id,
            json!({ "characteristics": [
                { "uuid": C1, "properties": ["write"] },
                { "uuid": C2, "properties": ["indicate"] },
            ] }),
        )
        .await;
    }

    /// A notification of the device on `handle`, as a binary frame.
    pub async fn notifies(&mut self, handle: u16, data: &[u8]) {
        let mut frame = vec![0x02];
        frame.extend_from_slice(&handle.to_be_bytes());
        frame.extend_from_slice(data);
        self.frame(Frame::Binary(frame)).await;
    }

    /// The client is gone without a word: its connection breaks.
    pub async fn vanish(self) {
        let Self { remote, session } = self;
        drop(remote);
        session.await.expect("the session ends");
    }

    /// Waits until the hub has ended the connection, and returns the frames it still sent.
    pub async fn closed(mut self) -> Vec<Frame> {
        let mut frames = Vec::new();
        while let Some(frame) = self.next().await {
            frames.push(frame);
        }
        self.session.await.expect("the session ends");
        frames
    }
}

/// Lets the tasks that can run do so.
pub async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}
