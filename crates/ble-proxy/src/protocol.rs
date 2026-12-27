//! The messages of the BLE proxy protocol, version 1: what a client may send is parsed here,
//! what the server sends is written here.
//!
//! The protocol is the one of matterjs-server
//! (<https://github.com/matter-js/matterjs-server/blob/main/docs/ble-proxy-protocol.md>). Text
//! frames carry one JSON object each: the `hello` of the handshake, the answer to a command
//! (`id`, `success`) or an event (`event`, `data`). Binary frames carry the data of a
//! characteristic behind an operation code and a connection handle.
//!
//! # An untrusted peer
//!
//! A client is another program on another machine. Nothing here panics on any input, and a
//! fuzz target feeds [`parse_text`], [`parse_binary`] and the readers of answers arbitrary
//! bytes. Everything a message carries is bounded: an address by [`MAX_ADDRESS_BYTES`], the
//! data of an advertisement by [`MAX_SERVICE_DATA_BYTES`], the name of an error by
//! [`MAX_CODE_BYTES`], a list by [`MAX_LISTED`]. The frame itself is bounded by the
//! connection before it gets here.
//!
//! Parsing is tolerant where the protocol can grow: unknown members are ignored, an event or
//! a message type this server has no use for is [`ClientMessage::Other`]. A message that
//! names something this server knows and gets it wrong (a `hello` without a version, a
//! handle that is no handle) is [`Malformed`], and the connection that sent it is closed.

use core::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};

/// The version of the protocol this server speaks.
pub const VERSION: u64 = 1;

/// The longest address of a peripheral, in bytes. A MAC address has 17, the identifier macOS
/// gives a peripheral 36.
pub const MAX_ADDRESS_BYTES: usize = 64;

/// The most service data of the Matter service an advertisement carries, in bytes. The
/// payload a commissionable device advertises has 8.
pub const MAX_SERVICE_DATA_BYTES: usize = 64;

/// The longest name of an error a client answers with, in bytes.
pub const MAX_CODE_BYTES: usize = 48;

/// The longest UUID as text, in bytes: the canonical form has 36.
pub const MAX_UUID_BYTES: usize = 36;

/// The most services or characteristics taken from one answer.
pub const MAX_LISTED: usize = 64;

/// The largest value of a characteristic taken from a JSON message, in bytes. The attribute
/// protocol carries at most 512.
pub const MAX_VALUE_BYTES: usize = 512;

/// The operation code of a binary frame that writes to the write characteristic.
pub const OPCODE_WRITE_DATA: u8 = 0x01;
/// The operation code of a binary frame with a notification.
pub const OPCODE_NOTIFICATION: u8 = 0x02;
/// The operation code of a binary frame that answers a read.
pub const OPCODE_READ_RESPONSE: u8 = 0x03;

/// A message a client sent that cannot be used; the text says what is wrong with it and
/// holds nothing of the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Malformed(pub &'static str);

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// A Bluetooth UUID, whichever way it was written.
///
/// The protocol lets a client write a UUID in the 16-bit short form, the 32-bit form, the
/// canonical form with dashes or the same without them, in either case; all of them are the
/// same 128 bits here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Uuid(u128);

impl Uuid {
    /// The Bluetooth base UUID, into which the short forms are set.
    const BASE: u128 = 0x0000_0000_0000_1000_8000_0080_5F9B_34FB;

    /// The Matter service a commissionable device advertises and serves.
    pub const MATTER_SERVICE: Self = Self::short(0xFFF6);
    /// The characteristic C1, which the commissioner writes.
    pub const C1: Self = Self(0x18EE_2EF5_263D_4559_959F_4F9C_429F_9D11);
    /// The characteristic C2, on which the device indicates.
    pub const C2: Self = Self(0x18EE_2EF5_263D_4559_959F_4F9C_429F_9D12);

    /// The UUID of a 16-bit short form.
    #[must_use]
    pub const fn short(short: u16) -> Self {
        Self(Self::BASE | ((short as u128) << 96))
    }

    /// Reads a UUID in any of the forms the protocol allows; `None` for anything else.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() > MAX_UUID_BYTES {
            return None;
        }
        let mut value: u128 = 0;
        let mut digits = 0_u32;
        for (index, byte) in text.bytes().enumerate() {
            if byte == b'-' {
                // Dashes only where the canonical form has them.
                if text.len() != 36 || !matches!(index, 8 | 13 | 18 | 23) {
                    return None;
                }
                continue;
            }
            let digit = char::from(byte).to_digit(16)?;
            digits += 1;
            if digits > 32 {
                return None;
            }
            value = (value << 4) | u128::from(digit);
        }
        match (digits, text.len()) {
            (4 | 8, 4 | 8) => Some(Self(Self::BASE | (value << 96))),
            (32, 32 | 36) => Some(Self(value)),
            _ => None,
        }
    }
}

impl fmt::Display for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let v = self.0;
        write!(
            f,
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            v >> 96,
            (v >> 80) & 0xFFFF,
            (v >> 64) & 0xFFFF,
            (v >> 48) & 0xFFFF,
            v & 0xFFFF_FFFF_FFFF
        )
    }
}

/// A peripheral a client saw while scanning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovery {
    /// The client's address for the peripheral.
    pub address: String,
    /// Whether the peripheral can be connected to.
    pub connectable: bool,
    /// The service data it advertises for the Matter service; `None` when it advertises
    /// none, or more than a Matter device does.
    pub matter_data: Option<Vec<u8>>,
}

/// What a client answered to a command.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// It did what was asked; the members of the result.
    Success(Map<String, Value>),
    /// It could not; the name of the error, in lower-case letters, digits and `_`, or
    /// `unknown` for a name that is none.
    Failure(String),
}

/// A text frame of a client.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientMessage {
    /// The first message of a connection.
    Hello {
        /// The version of the protocol the client speaks.
        version: u64,
    },
    /// The answer to a command.
    Response {
        /// The id of the command.
        id: u64,
        /// How it ended.
        outcome: Outcome,
    },
    /// A peripheral was seen.
    Discovered(Discovery),
    /// A peripheral disconnected by itself.
    Disconnected {
        /// The handle of the connection.
        handle: u16,
    },
    /// The client's scan ended by itself.
    ScanStopped,
    /// A notification as a JSON event.
    Notification {
        /// The handle of the connection.
        handle: u16,
        /// The characteristic that notified.
        characteristic: Uuid,
        /// Its value.
        value: Vec<u8>,
    },
    /// A message or an event this server has no use for.
    Other,
}

/// A binary frame of a client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientFrame<'a> {
    /// The data of a notification of the subscribed characteristic.
    Notification {
        /// The handle of the connection.
        handle: u16,
        /// The data.
        payload: &'a [u8],
    },
    /// The answer to a read. This server reads nothing.
    ReadResponse {
        /// The handle of the connection.
        handle: u16,
    },
}

fn handle_of(object: &Map<String, Value>) -> Result<u16, Malformed> {
    object
        .get("connection_handle")
        .and_then(Value::as_u64)
        .and_then(|handle| u16::try_from(handle).ok())
        .ok_or(Malformed("`connection_handle` is no 16-bit handle"))
}

/// The bytes of a base64 text of at most `max` bytes; `None` for anything else.
fn bytes_of(value: Option<&Value>, max: usize) -> Option<Vec<u8>> {
    let text = value?.as_str()?;
    // Four characters carry three bytes: a text that is too long is not decoded at all.
    if text.len() > max.div_ceil(3) * 4 {
        return None;
    }
    let bytes = STANDARD.decode(text).ok()?;
    (bytes.len() <= max).then_some(bytes)
}

/// Whether `text` can be an address: not empty, bounded, without control characters.
fn is_address(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_ADDRESS_BYTES && !text.chars().any(char::is_control)
}

/// The name of an error as it is kept: what a client sends there is a name of the protocol
/// or nothing this server repeats.
fn code_of(value: Option<&Value>) -> String {
    match value.and_then(Value::as_str) {
        Some(code)
            if !code.is_empty()
                && code.len() <= MAX_CODE_BYTES
                && code
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') =>
        {
            String::from(code)
        }
        _ => String::from("unknown"),
    }
}

fn discovery(data: &Map<String, Value>) -> Result<Discovery, Malformed> {
    let address = data
        .get("address")
        .and_then(Value::as_str)
        .filter(|address| is_address(address))
        .ok_or(Malformed("`address` of a discovered device is no address"))?;
    // The member is required; a client that leaves it out is taken to mean a device that
    // can be connected to, which is what the reference client always says.
    let connectable = match data.get("connectable") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(connectable)) => *connectable,
        Some(_) => return Err(Malformed("`connectable` is no boolean")),
    };
    let matter_data = match data.get("service_data") {
        None | Some(Value::Null) => None,
        Some(Value::Object(services)) => services
            .iter()
            // A map as large as a frame allows is looked through, never copied.
            .find(|(uuid, _)| Uuid::parse(uuid) == Some(Uuid::MATTER_SERVICE))
            .and_then(|(_, data)| bytes_of(Some(data), MAX_SERVICE_DATA_BYTES)),
        Some(_) => return Err(Malformed("`service_data` is no object")),
    };
    Ok(Discovery {
        address: String::from(address),
        connectable,
        matter_data,
    })
}

fn event(name: &str, data: Option<&Value>) -> Result<ClientMessage, Malformed> {
    let object = || {
        data.and_then(Value::as_object)
            .ok_or(Malformed("`data` of an event is no object"))
    };
    match name {
        "device_discovered" => discovery(object()?).map(ClientMessage::Discovered),
        "disconnected" => Ok(ClientMessage::Disconnected {
            handle: handle_of(object()?)?,
        }),
        "scan_stopped" => Ok(ClientMessage::ScanStopped),
        "characteristic_notification" => {
            let data = object()?;
            let characteristic = data
                .get("characteristic_uuid")
                .and_then(Value::as_str)
                .and_then(Uuid::parse)
                .ok_or(Malformed("`characteristic_uuid` is no UUID"))?;
            let value = bytes_of(data.get("value"), MAX_VALUE_BYTES)
                .ok_or(Malformed("`value` of a notification is no base64 value"))?;
            Ok(ClientMessage::Notification {
                handle: handle_of(data)?,
                characteristic,
                value,
            })
        }
        _ => Ok(ClientMessage::Other),
    }
}

/// Reads a text frame of a client.
///
/// # Errors
///
/// [`Malformed`] for a frame that is no JSON object, is none of the three kinds of message
/// or gets a member wrong that this server reads.
pub fn parse_text(text: &str) -> Result<ClientMessage, Malformed> {
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(text) else {
        return Err(Malformed("the message is no JSON object"));
    };
    if let Some(kind) = object.get("type") {
        return match kind.as_str() {
            Some("hello") => object
                .get("version")
                .and_then(Value::as_u64)
                .map(|version| ClientMessage::Hello { version })
                .ok_or(Malformed("`version` of the hello is no version")),
            Some(_) => Ok(ClientMessage::Other),
            None => Err(Malformed("`type` is no text")),
        };
    }
    if let Some(name) = object.get("event") {
        let name = name.as_str().ok_or(Malformed("`event` is no text"))?;
        return event(name, object.get("data"));
    }
    if let Some(id) = object.get("id") {
        let id = id.as_u64().ok_or(Malformed("`id` is no command id"))?;
        let success = object
            .get("success")
            .and_then(Value::as_bool)
            .ok_or(Malformed("`success` of an answer is no boolean"))?;
        let outcome = if success {
            match object.get("result") {
                None | Some(Value::Null) => Outcome::Success(Map::new()),
                Some(Value::Object(result)) => Outcome::Success(result.clone()),
                Some(_) => return Err(Malformed("`result` of an answer is no object")),
            }
        } else {
            Outcome::Failure(code_of(object.get("error")))
        };
        return Ok(ClientMessage::Response { id, outcome });
    }
    Err(Malformed(
        "the message is neither a hello, an answer nor an event",
    ))
}

/// Reads a binary frame of a client.
///
/// # Errors
///
/// [`Malformed`] for a frame that is shorter than its header or has an operation code a
/// client does not send.
pub fn parse_binary(frame: &[u8]) -> Result<ClientFrame<'_>, Malformed> {
    let [opcode, high, low, payload @ ..] = frame else {
        return Err(Malformed("the binary frame is shorter than its header"));
    };
    let handle = u16::from_be_bytes([*high, *low]);
    match *opcode {
        OPCODE_NOTIFICATION => Ok(ClientFrame::Notification { handle, payload }),
        OPCODE_READ_RESPONSE => Ok(ClientFrame::ReadResponse { handle }),
        _ => Err(Malformed(
            "the binary frame has an operation code a client does not send",
        )),
    }
}

/// The handle and the size of an attribute protocol packet of a new connection, from the
/// answer to `connect`. A client that names no size, or one below the smallest there is,
/// means the smallest.
#[must_use]
pub fn connected(result: &Map<String, Value>) -> Option<(u16, u16)> {
    let handle = handle_of(result).ok()?;
    let mtu = result
        .get("mtu")
        .and_then(Value::as_u64)
        .map_or(MIN_MTU, |mtu| {
            u16::try_from(mtu)
                .unwrap_or(MAX_MTU)
                .clamp(MIN_MTU, MAX_MTU)
        });
    Some((handle, mtu))
}

/// The smallest packet of the attribute protocol.
pub const MIN_MTU: u16 = 23;
/// The largest packet of the attribute protocol.
pub const MAX_MTU: u16 = 517;

/// The UUIDs under `list` in an answer, each as the client wrote it and as what it is. A
/// client's own spelling is what it is sent back, so that it finds what it listed.
fn listed(result: &Map<String, Value>, list: &str) -> Vec<(String, Uuid)> {
    result
        .get(list)
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.get("uuid")?.as_str())
                .filter_map(|text| Some((String::from(text), Uuid::parse(text)?)))
                .take(MAX_LISTED)
                .collect()
        })
        .unwrap_or_default()
}

/// The services of the answer to `discover_services`.
#[must_use]
pub fn services(result: &Map<String, Value>) -> Vec<(String, Uuid)> {
    listed(result, "services")
}

/// The characteristics of the answer to `discover_characteristics`.
#[must_use]
pub fn characteristics(result: &Map<String, Value>) -> Vec<(String, Uuid)> {
    listed(result, "characteristics")
}

/// The answer to a client's `hello`. With `error` the version is refused.
#[must_use]
pub fn hello_response(refused: Option<u64>) -> String {
    match refused {
        None => json!({ "type": "hello_response", "version": VERSION }),
        Some(theirs) => json!({
            "type": "hello_response",
            "version": VERSION,
            "error": "unsupported_version",
            "message": format!(
                "Server supports protocol version {VERSION}, client sent version {theirs}"
            ),
        }),
    }
    .to_string()
}

fn command(id: u64, name: &str, args: Option<Value>) -> String {
    match args {
        Some(args) => json!({ "id": id, "command": name, "args": args }),
        None => json!({ "id": id, "command": name }),
    }
    .to_string()
}

/// `start_scan` for devices that advertise the Matter service. A device is reported when
/// what it advertises changes, not with every advertisement.
#[must_use]
pub fn start_scan(id: u64) -> String {
    command(
        id,
        "start_scan",
        Some(json!({ "service_uuids": ["fff6"], "allow_duplicates": false })),
    )
}

/// `stop_scan`.
#[must_use]
pub fn stop_scan(id: u64) -> String {
    command(id, "stop_scan", None)
}

/// `connect` to the peripheral at `address`, given up by the client after `timeout_ms`.
#[must_use]
pub fn connect(id: u64, address: &str, timeout_ms: u64) -> String {
    command(
        id,
        "connect",
        Some(json!({ "address": address, "timeout": timeout_ms })),
    )
}

/// `disconnect` the connection `handle`.
#[must_use]
pub fn disconnect(id: u64, handle: u16) -> String {
    command(
        id,
        "disconnect",
        Some(json!({ "connection_handle": handle })),
    )
}

/// `discover_services` of the connection `handle`.
#[must_use]
pub fn discover_services(id: u64, handle: u16) -> String {
    command(
        id,
        "discover_services",
        Some(json!({ "connection_handle": handle })),
    )
}

/// `discover_characteristics` of the service the client listed as `service`.
#[must_use]
pub fn discover_characteristics(id: u64, handle: u16, service: &str) -> String {
    command(
        id,
        "discover_characteristics",
        Some(json!({ "connection_handle": handle, "service_uuid": service })),
    )
}

/// `write_characteristic` with a write request, which the device confirms.
#[must_use]
pub fn write_characteristic(id: u64, handle: u16, characteristic: &str, value: &[u8]) -> String {
    command(
        id,
        "write_characteristic",
        Some(json!({
            "connection_handle": handle,
            "characteristic_uuid": characteristic,
            "value": STANDARD.encode(value),
            "response": true,
        })),
    )
}

/// `subscribe_characteristic`.
#[must_use]
pub fn subscribe_characteristic(id: u64, handle: u16, characteristic: &str) -> String {
    command(
        id,
        "subscribe_characteristic",
        Some(json!({
            "connection_handle": handle,
            "characteristic_uuid": characteristic,
        })),
    )
}

/// `write_and_subscribe`: a write request to `write` and, once the device confirmed it, the
/// subscription to `subscribe`, in one step of the client.
#[must_use]
pub fn write_and_subscribe(
    id: u64,
    handle: u16,
    write: &str,
    value: &[u8],
    subscribe: &str,
) -> String {
    command(
        id,
        "write_and_subscribe",
        Some(json!({
            "connection_handle": handle,
            "write_uuid": write,
            "write_value": STANDARD.encode(value),
            "write_response": true,
            "subscribe_uuid": subscribe,
        })),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        ClientFrame, ClientMessage, Discovery, MAX_ADDRESS_BYTES, MAX_MTU, MIN_MTU, Malformed,
        Outcome, Uuid, characteristics, connected, hello_response, parse_binary, parse_text,
        services, start_scan, write_and_subscribe,
    };

    fn parse(value: &Value) -> Result<ClientMessage, Malformed> {
        parse_text(&value.to_string())
    }

    fn result_of(value: &Value) -> serde_json::Map<String, Value> {
        value.as_object().cloned().expect("an object")
    }

    #[test]
    fn a_uuid_is_the_same_however_it_is_written() {
        for text in [
            "fff6",
            "FFF6",
            "0000fff6",
            "0000FFF6-0000-1000-8000-00805F9B34FB",
            "0000fff6-0000-1000-8000-00805f9b34fb",
            "0000fff600001000800000805f9b34fb",
        ] {
            assert_eq!(Uuid::parse(text), Some(Uuid::MATTER_SERVICE), "{text}");
        }
        assert_eq!(
            Uuid::parse("18EE2EF5-263D-4559-959F-4F9C429F9D11"),
            Some(Uuid::C1)
        );
        assert_eq!(
            Uuid::parse("18ee2ef5263d4559959f4f9c429f9d12"),
            Some(Uuid::C2)
        );
        assert_eq!(Uuid::C1.to_string(), "18ee2ef5-263d-4559-959f-4f9c429f9d11");
        assert_eq!(
            Uuid::MATTER_SERVICE.to_string(),
            "0000fff6-0000-1000-8000-00805f9b34fb"
        );
    }

    #[test]
    fn what_is_no_uuid_is_none() {
        for text in [
            "",
            "fff",
            "fff6f",
            "ggg6",
            "0000fff6-0000-1000-8000-00805f9b34f",
            "0000fff6-0000-1000-8000-00805f9b34fbb",
            "0000fff6_0000_1000_8000_00805f9b34fb",
            "0000-fff6",
            "-fff",
            "0000fff60000-1000-8000-00805f9b34fb-",
            "0000fff6-0000-1000-8000-00805f9b34fb-0000fff6-0000-1000-8000-00805f9b34fb",
            "ｆｆｆ６",
        ] {
            assert_eq!(Uuid::parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn the_hello_carries_the_version() {
        assert_eq!(
            parse(&json!({ "type": "hello", "version": 1 })),
            Ok(ClientMessage::Hello { version: 1 })
        );
        assert_eq!(
            parse(&json!({ "type": "hello", "version": 2, "more": [1, 2] })),
            Ok(ClientMessage::Hello { version: 2 })
        );
        for bad in [
            json!({ "type": "hello" }),
            json!({ "type": "hello", "version": "1" }),
            json!({ "type": "hello", "version": -1 }),
            json!({ "type": "hello", "version": 1.5 }),
            json!({ "type": 1 }),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
        assert_eq!(
            parse(&json!({ "type": "goodbye" })),
            Ok(ClientMessage::Other)
        );
    }

    #[test]
    fn an_answer_is_a_result_or_the_name_of_an_error() {
        assert_eq!(
            parse(&json!({ "id": 7, "success": true })),
            Ok(ClientMessage::Response {
                id: 7,
                outcome: Outcome::Success(serde_json::Map::new()),
            })
        );
        assert_eq!(
            parse(&json!({ "id": 7, "success": true, "result": { "mtu": 247 } })),
            Ok(ClientMessage::Response {
                id: 7,
                outcome: Outcome::Success(result_of(&json!({ "mtu": 247 }))),
            })
        );
        assert_eq!(
            parse(&json!({
                "id": 8, "success": false, "error": "not_connected", "message": "whatever"
            })),
            Ok(ClientMessage::Response {
                id: 8,
                outcome: Outcome::Failure(String::from("not_connected")),
            })
        );
        // A name that is none is not repeated: it could be anything.
        for error in [
            json!("Not Connected"),
            json!("line\nbreak"),
            json!(""),
            json!(17),
            json!("x".repeat(49)),
            Value::Null,
        ] {
            assert_eq!(
                parse(&json!({ "id": 8, "success": false, "error": error })),
                Ok(ClientMessage::Response {
                    id: 8,
                    outcome: Outcome::Failure(String::from("unknown")),
                }),
                "{error}"
            );
        }
        for bad in [
            json!({ "id": "7", "success": true }),
            json!({ "id": -7, "success": true }),
            json!({ "id": 7 }),
            json!({ "id": 7, "success": "yes" }),
            json!({ "id": 7, "success": true, "result": [1] }),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_discovered_device_has_an_address_and_maybe_matter_data() {
        // Discriminator 3840, vendor 0xFFF1, product 0x8001.
        let data = "AAAP8f8BgAA=";
        let seen = |key: &str| {
            parse(&json!({
                "event": "device_discovered",
                "data": {
                    "address": "AA:BB:CC:DD:EE:FF",
                    "name": null,
                    "rssi": -60,
                    "connectable": true,
                    "service_data": { "180a": "AA==", key: data },
                    "manufacturer_data": {},
                    "service_uuids": ["fff6"],
                },
            }))
        };
        for key in [
            "fff6",
            "FFF6",
            "0000fff6-0000-1000-8000-00805f9b34fb",
            "0000FFF600001000800000805F9B34FB",
        ] {
            assert_eq!(
                seen(key),
                Ok(ClientMessage::Discovered(Discovery {
                    address: String::from("AA:BB:CC:DD:EE:FF"),
                    connectable: true,
                    matter_data: Some(vec![0x00, 0x00, 0x0F, 0xF1, 0xFF, 0x01, 0x80, 0x00]),
                })),
                "{key}"
            );
        }
        // Without the data of the Matter service, with data that is none, or with more of
        // it than a device advertises, there is none.
        for service_data in [
            json!({}),
            json!({ "180a": data }),
            json!({ "fff6": "not base64" }),
            json!({ "fff6": 5 }),
            json!({ "fff6": "A".repeat(4000) }),
            Value::Null,
        ] {
            let seen = parse(&json!({
                "event": "device_discovered",
                "data": { "address": "x", "connectable": false, "service_data": service_data },
            }));
            assert_eq!(
                seen,
                Ok(ClientMessage::Discovered(Discovery {
                    address: String::from("x"),
                    connectable: false,
                    matter_data: None,
                }))
            );
        }
    }

    #[test]
    fn a_discovered_device_without_a_usable_address_is_malformed() {
        for address in [
            json!(""),
            json!(5),
            Value::Null,
            json!("a".repeat(MAX_ADDRESS_BYTES + 1)),
            json!("AA:BB\n"),
        ] {
            let seen = parse(&json!({
                "event": "device_discovered",
                "data": { "address": address, "connectable": true },
            }));
            assert!(seen.is_err(), "{address}");
        }
        for bad in [
            json!({ "event": "device_discovered" }),
            json!({ "event": "device_discovered", "data": [] }),
            json!({ "event": "device_discovered", "data": { "address": "x", "connectable": 1 } }),
            json!({
                "event": "device_discovered",
                "data": { "address": "x", "service_data": [] },
            }),
            json!({ "event": 5 }),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_other_events_are_read_and_unknown_ones_are_passed_over() {
        assert_eq!(
            parse(&json!({ "event": "disconnected", "data": { "connection_handle": 3 } })),
            Ok(ClientMessage::Disconnected { handle: 3 })
        );
        assert_eq!(
            parse(&json!({ "event": "scan_stopped", "data": { "reason": "adapter_off" } })),
            Ok(ClientMessage::ScanStopped)
        );
        assert_eq!(
            parse(&json!({ "event": "scan_stopped" })),
            Ok(ClientMessage::ScanStopped)
        );
        assert_eq!(
            parse(&json!({
                "event": "characteristic_notification",
                "data": {
                    "connection_handle": 3,
                    "characteristic_uuid": "18EE2EF5-263D-4559-959F-4F9C429F9D12",
                    "value": "AQID",
                },
            })),
            Ok(ClientMessage::Notification {
                handle: 3,
                characteristic: Uuid::C2,
                value: vec![1, 2, 3],
            })
        );
        assert_eq!(
            parse(&json!({ "event": "battery_low", "data": 5 })),
            Ok(ClientMessage::Other)
        );
        for bad in [
            json!({ "event": "disconnected", "data": { "connection_handle": 65536 } }),
            json!({ "event": "disconnected", "data": { "connection_handle": -1 } }),
            json!({ "event": "disconnected", "data": {} }),
            json!({
                "event": "characteristic_notification",
                "data": { "connection_handle": 3, "characteristic_uuid": "x", "value": "AQID" },
            }),
            json!({
                "event": "characteristic_notification",
                "data": {
                    "connection_handle": 3,
                    "characteristic_uuid": "fff6",
                    "value": "A".repeat(4000),
                },
            }),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn what_is_no_message_is_malformed() {
        for text in [
            "",
            "hello",
            "[]",
            "5",
            "null",
            "{}",
            "{\"command\":\"start_scan\"}",
            "{\"type\":\"hello\",\"version\":1",
        ] {
            assert!(parse_text(text).is_err(), "{text:?}");
        }
        // Deeply nested input is refused by the JSON reader, not followed.
        let deep = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
        assert!(parse_text(&deep).is_err());
    }

    #[test]
    fn a_binary_frame_has_an_operation_a_handle_and_data() {
        assert_eq!(
            parse_binary(&[0x02, 0x01, 0x02, 9, 8, 7]),
            Ok(ClientFrame::Notification {
                handle: 0x0102,
                payload: &[9, 8, 7],
            })
        );
        assert_eq!(
            parse_binary(&[0x02, 0x00, 0x01]),
            Ok(ClientFrame::Notification {
                handle: 1,
                payload: &[],
            })
        );
        assert_eq!(
            parse_binary(&[0x03, 0x00, 0x01, 5]),
            Ok(ClientFrame::ReadResponse { handle: 1 })
        );
        for bad in [
            &[][..],
            &[0x02],
            &[0x02, 0x00],
            &[0x01, 0, 1, 5],
            &[0xFF, 0, 1],
        ] {
            assert!(parse_binary(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_answer_to_connect_gives_a_handle_and_a_packet_size_in_range() {
        let of = |value: Value| connected(&result_of(&value));
        assert_eq!(
            of(json!({ "connection_handle": 1, "mtu": 247 })),
            Some((1, 247))
        );
        assert_eq!(of(json!({ "connection_handle": 1 })), Some((1, MIN_MTU)));
        assert_eq!(
            of(json!({ "connection_handle": 1, "mtu": 5 })),
            Some((1, MIN_MTU))
        );
        assert_eq!(
            of(json!({ "connection_handle": 1, "mtu": 1_000_000 })),
            Some((1, MAX_MTU))
        );
        assert_eq!(
            of(json!({ "connection_handle": 1, "mtu": "big" })),
            Some((1, MIN_MTU))
        );
        assert_eq!(of(json!({ "mtu": 247 })), None);
        assert_eq!(of(json!({ "connection_handle": 70000 })), None);
    }

    #[test]
    fn listed_services_and_characteristics_keep_the_clients_spelling() {
        let result = result_of(&json!({
            "services": [
                { "uuid": "00001800-0000-1000-8000-00805f9b34fb" },
                { "uuid": "FFF6" },
                { "uuid": "nonsense" },
                { "nothing": 1 },
                5,
            ],
        }));
        assert_eq!(
            services(&result),
            vec![
                (
                    String::from("00001800-0000-1000-8000-00805f9b34fb"),
                    Uuid::short(0x1800)
                ),
                (String::from("FFF6"), Uuid::MATTER_SERVICE),
            ]
        );
        assert!(characteristics(&result).is_empty());
        let many: Vec<Value> = (0..1000).map(|_| json!({ "uuid": "fff6" })).collect();
        assert_eq!(
            characteristics(&result_of(&json!({ "characteristics": many }))).len(),
            super::MAX_LISTED
        );
        assert!(services(&result_of(&json!({ "services": "fff6" }))).is_empty());
    }

    #[test]
    fn what_the_server_sends_is_what_the_protocol_names() {
        let sent: Value = serde_json::from_str(&hello_response(None)).expect("JSON");
        assert_eq!(sent, json!({ "type": "hello_response", "version": 1 }));
        let refused: Value = serde_json::from_str(&hello_response(Some(2))).expect("JSON");
        assert_eq!(refused["error"], "unsupported_version");
        assert_eq!(refused["version"], 1);

        let scan: Value = serde_json::from_str(&start_scan(4)).expect("JSON");
        assert_eq!(
            scan,
            json!({
                "id": 4,
                "command": "start_scan",
                "args": { "service_uuids": ["fff6"], "allow_duplicates": false },
            })
        );
        let handshake: Value =
            serde_json::from_str(&write_and_subscribe(5, 1, "c1", &[1, 2, 3], "c2")).expect("JSON");
        assert_eq!(
            handshake,
            json!({
                "id": 5,
                "command": "write_and_subscribe",
                "args": {
                    "connection_handle": 1,
                    "write_uuid": "c1",
                    "write_value": "AQID",
                    "write_response": true,
                    "subscribe_uuid": "c2",
                },
            })
        );
    }
}
