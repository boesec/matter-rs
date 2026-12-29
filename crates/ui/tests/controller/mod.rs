//! A service in controller mode whose controller is a fake with Bluetooth, lent radios, Thread
//! networks and a Thread radio. It reads the arguments of every operation with the reader of
//! the real service, so a request that one would refuse is refused here too.

use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use matter_rs_engine::BoxFuture;
use matter_rs_mgmt_api::{
    ControllerFailure, ControllerSummary, Device, ManagementSource, Pairing, PairingCode,
    ReloadReport, Status, Unavailable,
};
use serde_json::{Map, Value, json};

use crate::common::FakeSource;

/// The reader of the service, included as the file it is: the binary is no library.
#[allow(
    dead_code,
    unexpected_cfgs,
    clippy::pedantic,
    reason = "the tests use the reader of the arguments, not the lines of the socket"
)]
#[path = "../../../matter-rs/src/control/protocol.rs"]
mod protocol;

/// The pairing code of a device, as the user types it.
pub const DEVICE_CODE: &str = "34970112332";
/// The name and the password of a Wi-Fi network.
pub const SSID: &str = "wifi-name-SECRET";
/// See [`SSID`].
pub const WIFI_PASSWORD: &str = "wifi-password-SECRET";
/// A dataset. Whether it is one the fake does not ask.
pub const DATASET: &str = "0e080000000000010000SECRET";
/// The end of the address a lending machine connects to.
pub const LENDING_SECRET: &str = "lending-SECRET";

/// What the fake controller has, and what it was asked for.
pub struct World {
    /// `bluetooth` of its state; `null` leaves it out.
    pub bluetooth: Value,
    /// `thread` of its state without what the lists say; `null` leaves it out.
    pub thread: Value,
    /// `thread.radio` of its state; `null` leaves it out.
    pub radio: Value,
    /// `setup` of its state; `null` leaves it out.
    pub setup: Value,
    /// `not_searched` in the answer to a search over both.
    pub missed: Value,
    /// Whether it is a service from before it said which parts it has and what it did not
    /// search, and before it compared the network of the radio with the confirmed one.
    pub older: bool,
    /// The Thread networks.
    pub networks: Vec<Value>,
    /// The firmware of node 3, the only one there may be, as `update_status` answers it;
    /// `null` for a controller without nodes.
    pub firmware: Value,
    /// The commissioning that ran last.
    pub commissioning: Value,
    /// What the next operation is refused with: its name, the code and the message.
    pub refusal: Option<(&'static str, &'static str, &'static str)>,
    /// Every operation that was asked for, but for the state and the lists.
    pub asked: Vec<(String, Value)>,
}

impl World {
    /// The operations that were asked for since the last call, each with its arguments.
    pub fn take_asked(&mut self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.asked)
    }

    fn default_name(&self) -> Value {
        self.networks
            .iter()
            .find(|network| network["default"] == true)
            .map_or(Value::Null, |network| network["name"].clone())
    }

    fn make_default(&mut self, name: &Value) {
        for network in &mut self.networks {
            network["default"] = json!(network["name"] == *name);
        }
    }

    fn state(&self) -> Value {
        let mut state = json!({
            "mode": "controller", "state": "running", "reason": null, "fabric": null,
            "max_nodes": 128, "nodes": {"count": 0, "by_state": {}},
            "commissioning": self.commissioning,
            "attestation": {"accept": [], "trust": null},
            "storage": {"last_error": null, "unreadable_records": []}, "removals": [],
        });
        if !self.setup.is_null() && !self.older {
            state["setup"] = self.setup.clone();
        }
        if !self.bluetooth.is_null() {
            state["bluetooth"] = self.bluetooth.clone();
        }
        if !self.thread.is_null() {
            state["thread"] = self.thread.clone();
            if self.thread["enabled"] == true {
                state["thread"]["networks"] = json!(self.networks.len());
                state["thread"]["default"] = self.default_name();
            }
            if !self.radio.is_null() {
                state["thread"]["radio"] = self.radio.clone();
            }
        }
        state
    }

    fn nodes(&self) -> Vec<Value> {
        if self.firmware.is_null() {
            return Vec::new();
        }
        vec![
            json!({"node": 3, "label": self.firmware["label"], "state": "subscribed",
                    "freshness": "current", "endpoints": [], "attributes": 12}),
        ]
    }

    fn updates(&self) -> Value {
        let nodes: Vec<&Value> = Some(&self.firmware)
            .filter(|firmware| !firmware.is_null())
            .into_iter()
            .collect();
        json!({"nodes": nodes, "in_progress": null, "ledger": {"check": true},
               "folder": null, "limits": {}})
    }

    /// What the service refuses for the network the radio is on.
    fn refuses(&self, op: &str, arguments: &Map<String, Value>) -> Option<ControllerFailure> {
        if op == "update_install" && self.firmware["found"]["version"] != arguments["version"] {
            return Some(ControllerService::refused(
                "update_not_found",
                "version 2 is not the update found for node 3: that is version 3",
            ));
        }
        if self.older {
            return None;
        }
        let on = &self.radio["network"];
        match op {
            "thread_forget"
                if on["known_as"] == arguments["name"]
                    && arguments.get("confirm") != Some(&json!(true)) =>
            {
                let mut failure = ControllerService::refused("confirmation_missing", "confirm it");
                failure.details.insert(String::from("in_use"), json!(true));
                Some(failure)
            }
            "thread_leave" => ["extended_pan_id", "name"]
                .iter()
                .zip(["extended_pan_id", "known_as"])
                .any(|(named, is)| arguments.get(*named).is_some_and(|named| *named != on[is]))
                .then(|| ControllerService::refused("thread_network_changed", "another one")),
            _ => None,
        }
    }

    fn answer(&mut self, op: &str, arguments: &Map<String, Value>) -> Value {
        let name = arguments.get("name").cloned().unwrap_or_default();
        match op {
            "state" => self.state(),
            "nodes" => json!({ "nodes": self.nodes() }),
            "node" => self.nodes()[0].clone(),
            "exposure" => json!({"node": 3, "name": "Hall lamp", "topic": "hall",
                "mirrored": true, "set": true, "bridged": "none", "parts": [],
                "not_exposed": []}),
            "admins" => json!({"node": 3, "admins": []}),
            "updates" => self.updates(),
            "update_status" => self.firmware.clone(),
            "update_check" => {
                self.firmware["checked"] = json!({"time": 1_798_243_200, "error": null});
                if arguments.contains_key("node") {
                    self.firmware.clone()
                } else {
                    self.updates()
                }
            }
            "update_install" => {
                self.firmware["update"] = json!({"version": arguments["version"],
                    "source": "ledger", "step": "downloading", "started": 1_798_243_200,
                    "cancellable": true, "download": {"done": 0, "size": 5000},
                    "transfer": null, "waiting": null});
                self.firmware.clone()
            }
            "update_cancel" => {
                self.firmware["last"] = json!({"version": self.firmware["update"]["version"],
                    "source": "ledger", "from_version": 1, "started": 1_798_243_200,
                    "ended": 1_798_243_260, "end": "cancelled",
                    "message": "the update was cancelled", "fault": null, "runs": null});
                self.firmware["update"] = Value::Null;
                self.firmware.clone()
            }
            "discover" => {
                let over = arguments.get("over").cloned().unwrap_or(json!("both"));
                let usual = if over == "network" { 5 } else { 15 };
                let window = arguments.get("window_s").cloned().unwrap_or(json!(usual));
                let mut found = json!({"window_s": window, "over": over, "devices": []});
                if !self.older {
                    let missed = if over == "both" {
                        self.missed.clone()
                    } else {
                        Value::Null
                    };
                    if !missed.is_null() {
                        found["over"] = json!("network");
                        found["devices"] = json!([{"instance_name": "0011223344556677",
                            "discriminator": 3840, "medium": "network", "addresses": []}]);
                    }
                    found["not_searched"] = missed;
                }
                found
            }
            "commission" => {
                self.commissioning = json!({"id": 1, "state": "succeeded", "node": 2,
                    "label": null, "steps": ["discovering"], "findings": [], "error": null});
                self.commissioning.clone()
            }
            "radio_open" => {
                self.bluetooth["lent"]["open"] = json!(true);
                self.bluetooth["lent"]["open_s"] = json!(900);
                let path = format!("/api/v1/controller/bluetooth/proxy/{LENDING_SECRET}");
                json!({"url": null, "path": path, "minutes": 15, "valid_s": 900})
            }
            "radio_close" => {
                self.bluetooth["lent"]["open"] = json!(false);
                self.bluetooth["lent"]["open_s"] = Value::Null;
                json!({"closed": true, "was_open": true, "disconnected": 0})
            }
            "thread_networks" => json!({
                "networks": self.networks, "default": self.default_name(),
            }),
            "thread_import" => {
                let name = if name.is_null() {
                    json!("imported")
                } else {
                    name
                };
                self.add(&name, arguments.get("default") == Some(&json!(true)))
            }
            "thread_forget" => {
                self.networks.retain(|network| network["name"] != name);
                if self.default_name().is_null()
                    && let Some(first) = self.networks.first()
                {
                    let name = first["name"].clone();
                    self.make_default(&name);
                }
                json!({"name": name, "forgotten": true, "default": self.default_name()})
            }
            "thread_default" => {
                self.make_default(&name);
                json!({ "default": name })
            }
            "thread_routers" => json!({"window_s": 3, "border_routers": [router()]}),
            "thread_survey" => json!({"radio": self.radio, "window_s": 3,
                "heard": [{"channel": 25, "pan_id": "1a62", "rssi": -71, "lqi": 90,
                           "extended_address": "00124b0000000009"}],
                "border_routers": [router()]}),
            "thread_form" => {
                let mut network = self.add(&name, true);
                self.radio = radio(Some(name.as_str().unwrap_or_default()));
                network["formed"] = json!(true);
                network
            }
            "thread_join" => {
                self.radio = radio(name.as_str());
                json!({"name": name, "joined": true, "radio": self.radio})
            }
            "thread_leave" => {
                let name = self.radio["network"]["known_as"].clone();
                self.radio = radio(None);
                json!({"left": true, "name": name})
            }
            other => panic!("the fake controller has no {other}"),
        }
    }

    /// Adds a network that says its key is there.
    pub fn add(&mut self, name: &Value, default: bool) -> Value {
        let network = json!({"name": name, "default": false, "network_name": "home",
            "channel": 15, "channel_page": 0, "pan_id": "abcd",
            "extended_pan_id": "1122334455667788", "mesh_local_prefix": "fd00::/64",
            "active_timestamp": 1, "has_network_key": true, "has_pskc": true,
            "replaced": false});
        self.networks.push(network);
        if default || self.networks.len() == 1 {
            self.make_default(name);
        }
        self.networks.last().cloned().unwrap_or_default()
    }
}

fn router() -> Value {
    json!({"instance": "Hall speaker", "host": "hall.local", "addresses": ["fd00::2"],
           "vendor": "Example", "model": "Speaker", "network_name": "speaker-net",
           "extended_pan_id": "aabbccddeeff0011", "thread_version": "1.4.0",
           "thread_active": true, "omr_prefix": null, "known_as": null})
}

/// A radio that runs, on the network with this name in the controller or on none.
pub fn radio(known_as: Option<&str>) -> Value {
    let network = known_as.map(|name| {
        json!({"network_name": "home", "channel": 15, "pan_id": "abcd",
               "extended_pan_id": "1122334455667788", "known_as": name})
    });
    json!({"configured": true, "settings": {"device": "/dev/ttyACM0", "interface": "wpan0"},
           "state": "running", "reason": null, "message": null, "exit_status": null,
           "role": if network.is_some() { "leader" } else { "disabled" }, "network": network,
           "neighbours": [], "radio_version": "RCP/1.0", "agent_version": "0.3.0"})
}

/// The fake service of the other tests with the fake controller.
pub struct ControllerService {
    service: FakeSource,
    world: Mutex<World>,
}

impl ControllerService {
    /// A service with everything: Bluetooth is ready, radios can be lent, one Thread network
    /// is known, and the radio of the machine is on none.
    pub fn new(directory: &Path) -> Self {
        let mut world = World {
            bluetooth: json!({"enabled": true, "adapter": null, "available": true,
                "reason": null, "message": null, "default_wifi": false,
                "lent": {"open": false, "open_s": null, "radios": 0, "links": 0,
                         "max_radios": 4}}),
            thread: json!({"enabled": true, "error": null}),
            radio: radio(None),
            setup: json!({"lent_radios": "present", "thread": "present",
                          "thread_radio": "present"}),
            missed: Value::Null,
            older: false,
            networks: Vec::new(),
            firmware: Value::Null,
            commissioning: Value::Null,
            refusal: None,
            asked: Vec::new(),
        };
        world.add(&json!("house"), true);
        Self {
            service: FakeSource::new(directory),
            world: Mutex::new(world),
        }
    }

    pub fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn refused(code: &str, message: &str) -> ControllerFailure {
        ControllerFailure {
            code: code.to_owned(),
            message: message.to_owned(),
            details: Map::new(),
        }
    }
}

impl ManagementSource for ControllerService {
    fn status(&self) -> BoxFuture<'_, Status> {
        self.service.status()
    }

    fn devices(&self) -> BoxFuture<'_, Vec<Device>> {
        self.service.devices()
    }

    fn pairing(&self) -> BoxFuture<'_, Pairing> {
        self.service.pairing()
    }

    fn pairing_code(&self) -> BoxFuture<'_, Result<PairingCode, Unavailable>> {
        self.service.pairing_code()
    }

    fn config_path(&self) -> &Path {
        self.service.config_path()
    }

    fn reload(&self) -> BoxFuture<'_, Result<ReloadReport, Unavailable>> {
        self.service.reload()
    }

    fn controller_summary(&self) -> Option<ControllerSummary> {
        Some(ControllerSummary {
            state: String::from("running"),
            reason: None,
        })
    }

    fn controller(
        &self,
        op: &'static str,
        arguments: Map<String, Value>,
    ) -> BoxFuture<'_, Result<Value, ControllerFailure>> {
        Box::pin(async move {
            protocol::request_from(op, &arguments)
                .map_err(|failure| Self::refused(failure.code.name(), &failure.message))?;
            let mut world = self.world();
            // What a page asks for by itself is not what a user asked for.
            let reads = [
                "state",
                "nodes",
                "node",
                "exposure",
                "admins",
                "updates",
                "update_status",
                "thread_networks",
            ];
            if !reads.contains(&op) {
                world
                    .asked
                    .push((op.to_owned(), Value::Object(arguments.clone())));
            }
            if let Some((_, code, message)) = world.refusal.take_if(|(name, _, _)| *name == op) {
                return Err(Self::refused(code, message));
            }
            if let Some(failure) = world.refuses(op, &arguments) {
                return Err(failure);
            }
            Ok(world.answer(op, &arguments))
        })
    }
}
