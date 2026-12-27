//! A Bluetooth radio on another machine: the server side of the BLE proxy protocol.
//!
//! A controller that runs where there is no Bluetooth (a container, a server in the
//! basement) borrows the radio of a machine that has one and stands next to the device: a
//! laptop, a Raspberry Pi. That machine runs a small client which connects to the service
//! over a WebSocket and does what it is told: scan, connect, write a characteristic, pass
//! on its indications. The protocol is the one of matterjs-server, version 1
//! (<https://github.com/matter-js/matterjs-server/blob/main/docs/ble-proxy-protocol.md>),
//! so the clients that exist for it work unchanged, among them `matter-ble-proxy` from
//! `PyPI`. This crate is written from that document; it is the server the document describes
//! and nothing of a client.
//!
//! Layer 2, role support: the crate knows the facade's [`Secret`](matter_rs_engine::Secret)
//! and nothing else of the workspace. It names no HTTP stack and starts no task:
//!
//! - [`protocol`] reads what a client sends and writes what the server sends.
//! - [`Hub`] holds the clients and is the radio they make together: [`Hub::scan`],
//!   [`Hub::connect`], and on a [`Link`] the write to C1 and the indications of C2, which
//!   is all the Bluetooth transport of Matter needs. Whoever serves the WebSocket hands
//!   each connection to [`Hub::serve`] as a pair of channels ([`Wire`]); the engine side
//!   wraps the hub in its radio seam.
//!
//! # What a client can do
//!
//! A client is not trusted. It carries the messages of a commissioning, which are encrypted
//! end to end from the passcode session on, so it reads neither the Wi-Fi password nor a
//! Thread dataset; it can delay, drop or refuse them, and report devices that are not there,
//! which ends a commissioning and nothing else. What it sends is bounded ([`Limits`]) and
//! parsed without a panic; a message that is none ends that client's connection and leaves
//! the others alone.
//!
//! # Deviations from the protocol document
//!
//! - **Admission.** The document has no authentication and binds the route to trusted
//!   networks. Here the route exists for a limited time and under a secret
//!   ([`Hub::open`], [`Hub::admit`]); the protocol on it is unchanged.
//! - **Writes to C1** go as `write_characteristic` with a write request, not as binary
//!   `WRITE_DATA` frames: a JSON command is answered, so a write the device did not take is
//!   known at once and the next segment waits for the one before. Indications arrive as
//!   binary frames or as `characteristic_notification` events, whichever the client sends.
//! - **Nothing is read.** The server never sends `read_characteristic`, `request_mtu` or
//!   `unsubscribe_characteristic`, and does not repeat a handshake with a smaller segment.

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

mod error;
mod hub;
pub mod protocol;

pub use error::Error;
pub use hub::{
    COMMAND_TIMEOUT, CONNECT_TIMEOUT_MS, Close, Frame, HANDSHAKE_TIMEOUT, Hub, Limits, Link,
    OWNERSHIP_TIME, PING_INTERVAL, Refusal, Remote, SILENCE_LIMIT, Scan, Sighting, Status, Ticket,
    Wire,
};
