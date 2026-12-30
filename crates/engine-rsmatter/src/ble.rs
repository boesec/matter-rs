//! The Bluetooth radio of the node, behind a seam.
//!
//! A device that is not on the network yet is commissioned over Bluetooth LE: it advertises
//! the Matter service, the commissioner connects to it and the two exchange Matter messages
//! over two GATT characteristics of that service (Matter Core Specification, "Bluetooth
//! Transport Protocol"):
//!
//! - **C1**, which the commissioner writes,
//! - **C2**, on which the device indicates.
//!
//! The protocol on top of the two (handshake, segments, acknowledgements) is the engine's
//! and the same for every radio. What differs is how the bytes get to the other side:
//! through the Bluetooth service of this machine ([`BluezRadio`]), through a proxy elsewhere
//! on the network, or through a fake in tests. The node can be on either side, and the seam
//! has a trait for each:
//!
//! - **[`Radio`]**, the commissioner's side (feature `ble-transport`): looking for devices,
//!   connecting to one, writing C1, hearing C2 and disconnecting. An engine is given its
//!   radio with [`RsMatterEngine::with_radio`](crate::RsMatterEngine::with_radio); without
//!   one its controller has no Bluetooth. Two radios are one with [`Both`]: whichever of them
//!   hears a device connects to it.
//! - **[`Beacon`]**, the device's side (feature `ble-advertise`): advertising the Matter
//!   service, hearing what a commissioner writes to C1, indicating on C2 and letting go of a
//!   commissioner. An engine is given it with
//!   [`RsMatterEngine::with_beacon`](crate::RsMatterEngine::with_beacon); its node then
//!   advertises while a commissioning window is open, and only then. Without one the node
//!   is found over the network alone.
//!
//! One [`BluezRadio`] is both: the controller and the node's own advertising share the
//! adapter and the connection to the Bluetooth service.
//!
//! # Rules for a radio
//!
//! - **Nothing stays behind.** A scan that is dropped stops, a link that is dropped
//!   disconnects, and the same holds for a [`Radio::scan`] or [`Radio::connect`] whose
//!   future is dropped before it resolved: no scan and no connection is left. The
//!   engine stops and disconnects in an orderly way wherever it can ([`RadioScan::stop`],
//!   [`RadioLink::disconnect`]); dropping is what happens when a commissioning is cancelled in
//!   the middle of a step or the engine ends.
//! - **Waiting can be given up.** The futures of [`RadioScan::next`] and
//!   [`RadioLink::indication`] may be dropped at any time without losing a sighting or an
//!   indication: the next call gets it.
//! - **One at a time.** The engine never scans while it is connected and never holds two
//!   links, so a radio need not support either. A beacon serves one commissioner at a time
//!   and refuses a second.
//! - **Nothing is changed that the engine did not make.** A beacon registers its own
//!   advertisement and its own service and removes exactly those; it switches no adapter
//!   on, renames none and makes none discoverable. An adapter that is off is named
//!   ([`BluetoothFault::AdapterOff`]) and left off.
//! - **No secrets.** The bytes written and indicated are Matter messages, encrypted but for
//!   the handshake of the passcode session. A radio logs none of them.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use matter_rs_engine::BluetoothFault;

#[cfg(all(any(feature = "ble", feature = "ble-advertise"), target_os = "linux"))]
mod bluez;
#[cfg(feature = "ble-transport")]
mod both;

#[cfg(feature = "ble-transport")]
pub use both::Both;

#[cfg(all(any(feature = "ble", feature = "ble-advertise"), target_os = "linux"))]
pub use bluez::BluezRadio;

/// The 16-bit UUID of the Matter service a commissionable device advertises and serves.
pub const MATTER_SERVICE_UUID16: u16 = 0xFFF6;

/// The UUID of the Matter service in its full form.
pub const MATTER_SERVICE_UUID: &str = "0000fff6-0000-1000-8000-00805f9b34fb";

/// The UUID of the characteristic C1, which the commissioner writes.
pub const C1_UUID: &str = "18ee2ef5-263d-4559-959f-4f9c429f9d11";

/// The UUID of the characteristic C2, on which the device indicates.
pub const C2_UUID: &str = "18ee2ef5-263d-4559-959f-4f9c429f9d12";

/// What a radio answers.
pub type RadioFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, RadioError>> + Send + 'a>>;

/// Why a radio could not do what it was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RadioError {
    /// The radio cannot be used at all.
    Unavailable(BluetoothFault),
    /// The device is not known to the radio, or did not let itself be connected to.
    NotConnected(String),
    /// The device does not serve the Matter service with its two characteristics.
    NoMatterService,
    /// The link to the device is gone.
    Disconnected,
    /// The radio itself went away while it was in use: a radio on another machine whose
    /// connection ended. Everything that ran over it has ended with it.
    RadioLost,
    /// Anything else, in words that carry no secret.
    Failed(String),
}

#[cfg(feature = "ble-transport")]
impl RadioError {
    /// Whether the same device may do better at the next connection: the link dropped, or
    /// something that was asked over it failed. That a write failed is often the first that
    /// is heard of a link that is gone. A radio that is gone or cannot be used, and a
    /// device that is no Matter device, stay what they are.
    pub(crate) fn may_pass(&self) -> bool {
        match self {
            Self::NotConnected(_) | Self::Disconnected | Self::Failed(_) => true,
            Self::Unavailable(_) | Self::NoMatterService | Self::RadioLost => false,
        }
    }
}

impl fmt::Display for RadioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(fault) => write!(f, "Bluetooth is not available: {fault}"),
            Self::NotConnected(reason) => {
                write!(f, "the device could not be connected to: {reason}")
            }
            Self::NoMatterService => f.write_str("the device does not serve the Matter service"),
            Self::Disconnected => f.write_str("the Bluetooth connection to the device was lost"),
            Self::RadioLost => f.write_str(
                "the Bluetooth radio went away: the machine that lent it is no longer connected",
            ),
            Self::Failed(reason) => write!(f, "the Bluetooth radio failed: {reason}"),
        }
    }
}

impl std::error::Error for RadioError {}

/// A Bluetooth LE radio in the central role.
#[cfg(feature = "ble-transport")]
pub trait Radio: Send + Sync {
    /// Whether the radio can be used right now.
    ///
    /// # Errors
    ///
    /// [`RadioError::Unavailable`] saying why not.
    fn probe(&self) -> RadioFuture<'_, ()>;

    /// Starts looking for devices that advertise the Matter service.
    fn scan(&self) -> RadioFuture<'_, Box<dyn RadioScan>>;

    /// Connects to the device a scan of this radio saw as `peripheral` and finds the two
    /// characteristics of its Matter service.
    fn connect(&self, peripheral: &str) -> RadioFuture<'_, Box<dyn RadioLink>>;
}

/// A device a scan saw.
#[cfg(feature = "ble-transport")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sighting {
    /// The radio's name for the device, to connect to it. It means something to the radio
    /// that gave it out only.
    pub peripheral: String,
    /// The service data the device advertises for the Matter service, without the UUID.
    pub service_data: Vec<u8>,
}

/// A scan in progress. Dropping it stops it.
#[cfg(feature = "ble-transport")]
pub trait RadioScan: Send {
    /// The next device that advertises the Matter service. A device may be reported more
    /// than once. The future may be dropped and the call repeated.
    fn next(&mut self) -> RadioFuture<'_, Sighting>;

    /// Stops the scan and waits until it is stopped.
    fn stop(self: Box<Self>) -> RadioFuture<'static, ()>;
}

/// A connection to a device. Dropping it disconnects.
#[cfg(feature = "ble-transport")]
pub trait RadioLink: Send + Sync {
    /// The size of an attribute protocol packet on this link (the ATT MTU), where the radio
    /// knows it.
    fn mtu(&self) -> Option<u16>;

    /// Writes `data` to C1 and waits for the device to confirm it (a write request).
    fn write(&self, data: Vec<u8>) -> RadioFuture<'_, ()>;

    /// Subscribes to the indications of C2. Called once, after the first write: a device
    /// answers the handshake when it is subscribed to.
    fn subscribe(&self) -> RadioFuture<'_, ()>;

    /// Begins the transport: writes `handshake` to C1 and then subscribes to the
    /// indications of C2. The engine calls this once, first, and neither [`RadioLink::write`]
    /// before it nor [`RadioLink::subscribe`] at all.
    ///
    /// It is the two calls in that order unless a radio has a better way: one that is far
    /// from its device does both in one step there, so that the answer to the handshake
    /// cannot arrive between the two.
    fn begin(&self, handshake: Vec<u8>) -> RadioFuture<'_, ()> {
        Box::pin(async move {
            self.write(handshake).await?;
            self.subscribe().await
        })
    }

    /// The next indication of C2. The future may be dropped and the call repeated.
    ///
    /// # Errors
    ///
    /// [`RadioError::Disconnected`] once the link is gone.
    fn indication(&self) -> RadioFuture<'_, Vec<u8>>;

    /// Disconnects and waits until the link is gone.
    fn disconnect(self: Box<Self>) -> RadioFuture<'static, ()>;
}

/// What a commissionable device says in the service data of its advertisement (Matter Core
/// Specification, "Matter BLE Service Data payload format").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Advertisement {
    /// The discriminator, 12 bits.
    pub discriminator: u16,
    /// The vendor id, 0 when the device does not say.
    pub vendor_id: u16,
    /// The product id, 0 when the device does not say.
    pub product_id: u16,
}

/// A Bluetooth LE radio in the peripheral role: the node itself is found and connected to.
#[cfg(feature = "ble-advertise")]
pub trait Beacon: Send + Sync {
    /// Serves the Matter service with its two characteristics and advertises `announced`
    /// until what it returns is stopped or dropped.
    ///
    /// # Errors
    ///
    /// [`RadioError::Unavailable`] saying why the radio cannot advertise right now: no
    /// adapter, one that is switched off, a Bluetooth service that does not answer or
    /// refuses. Nothing is left registered after an error.
    ///
    /// # Giving up
    ///
    /// The future may be dropped at any point, and what it returns may be dropped instead
    /// of stopped: the radio then takes back by itself, in the background, whatever it
    /// had registered by then. Nothing stays on the air or with the Bluetooth service of
    /// the system because nobody waited for it.
    fn advertise(&self, announced: Advertisement) -> RadioFuture<'_, Box<dyn Announced>>;
}

/// What a commissioner does with the node it found.
#[cfg(feature = "ble-advertise")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CentralEvent {
    /// A commissioner wrote `data` to C1.
    Written {
        /// The radio's name for the commissioner.
        central: String,
        /// The size of an attribute protocol packet on the link to it, where the radio
        /// knows it.
        mtu: Option<u16>,
        /// What was written.
        data: Vec<u8>,
    },
    /// A commissioner subscribed to the indications of C2. From now on nothing is
    /// advertised, and what the node indicates goes to this commissioner.
    Subscribed {
        /// The radio's name for the commissioner.
        central: String,
        /// The size of an attribute protocol packet on the link to it, where the radio
        /// knows it.
        mtu: Option<u16>,
    },
    /// The commissioner that was subscribed is gone: it unsubscribed, disconnected or was
    /// let go of. The node is advertised again.
    Unsubscribed {
        /// The radio's name for the commissioner. It may be one the node let go of a while
        /// ago and no longer serves.
        central: String,
    },
}

/// The node on the air: its advertisement and its Matter service, while this exists.
/// Dropping it takes both away.
#[cfg(feature = "ble-advertise")]
pub trait Announced: Send + Sync {
    /// The next thing a commissioner does. The future may be dropped and the call
    /// repeated without losing anything.
    ///
    /// # Errors
    ///
    /// [`RadioError::Unavailable`] or [`RadioError::RadioLost`] once the radio is gone: the
    /// adapter was pulled or switched off, or the Bluetooth service ended. Nothing is on
    /// the air then, and this is of no further use.
    fn next(&self) -> RadioFuture<'_, CentralEvent>;

    /// Indicates `data` on C2 to the commissioner that is subscribed.
    ///
    /// # Errors
    ///
    /// [`RadioError::Disconnected`] when nobody is subscribed.
    fn indicate(&self, data: Vec<u8>) -> RadioFuture<'_, ()>;

    /// Lets go of the commissioner `central`: its connection is ended, where the radio can
    /// end it. [`CentralEvent::Unsubscribed`] follows when it was subscribed.
    fn release(&self, central: &str) -> RadioFuture<'_, ()>;

    /// Whether the Bluetooth service of this machine, by itself, read the battery level of
    /// the commissioner `central`, whose connection ended just now.
    ///
    /// Matter asks for nothing of the kind. A phone that gives its battery level only to
    /// what is paired with it over Bluetooth refuses, the system asks for that pairing, and
    /// ends the connection when it is refused. `false` where the radio cannot tell.
    fn read_battery_of(&self, central: &str) -> RadioFuture<'_, bool> {
        let _ = central;
        Box::pin(async { Ok(false) })
    }

    /// Takes the advertisement and the service away and waits until they are gone. They
    /// are taken away as well when the future is dropped before that.
    fn stop(self: Box<Self>) -> RadioFuture<'static, ()>;
}

impl Advertisement {
    /// The operation code of a commissionable device's advertisement.
    const COMMISSIONABLE: u8 = 0x00;

    /// The service data of the advertisement of a commissionable device: the operation
    /// code, the discriminator with the version of the advertisement (zero) above it, the
    /// vendor id, the product id and a byte of flags, none of which is set (the node has no
    /// additional data to read over Bluetooth).
    #[must_use]
    pub fn service_data(&self) -> Vec<u8> {
        let [low, high] = (self.discriminator & 0x0FFF).to_le_bytes();
        let [vendor_low, vendor_high] = self.vendor_id.to_le_bytes();
        let [product_low, product_high] = self.product_id.to_le_bytes();
        vec![
            Self::COMMISSIONABLE,
            low,
            high,
            vendor_low,
            vendor_high,
            product_low,
            product_high,
            0x00,
        ]
    }

    /// Reads the service data of the Matter service. `None` for anything that is not the
    /// advertisement of a commissionable device.
    #[must_use]
    pub fn parse(service_data: &[u8]) -> Option<Self> {
        // Operation code, version and discriminator, vendor id, product id; a byte of flags
        // follows that this controller has no use for, and that old devices leave out.
        let [
            opcode,
            low,
            high,
            vendor_low,
            vendor_high,
            product_low,
            product_high,
            ..,
        ] = *service_data
        else {
            return None;
        };
        if opcode != Self::COMMISSIONABLE {
            return None;
        }
        // The upper four bits are the version of the advertisement, the lower twelve the
        // discriminator.
        Some(Self {
            discriminator: u16::from_le_bytes([low, high]) & 0x0FFF,
            vendor_id: u16::from_le_bytes([vendor_low, vendor_high]),
            product_id: u16::from_le_bytes([product_low, product_high]),
        })
    }
}

#[cfg(test)]
mod tests {
    use matter_rs_engine::BluetoothFault;

    use super::{Advertisement, RadioError};

    #[test]
    fn service_data_gives_discriminator_vendor_and_product() {
        // Discriminator 3840 (0xF00) with advertisement version 0, vendor 0xFFF1, product
        // 0x8001, no additional data.
        let data = [0x00, 0x00, 0x0F, 0xF1, 0xFF, 0x01, 0x80, 0x00];
        assert_eq!(
            Advertisement::parse(&data),
            Some(Advertisement {
                discriminator: 3840,
                vendor_id: 0xFFF1,
                product_id: 0x8001,
            })
        );
        // The version of the advertisement is no part of the discriminator, and the flags
        // may be missing.
        let versioned = [0x00, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(
            Advertisement::parse(&versioned).map(|seen| seen.discriminator),
            Some(0x234)
        );
    }

    /// What a node advertises is what a commissioner reads: the bytes of the Matter Core
    /// Specification ("Matter BLE Service Data payload format"), which rs-matter's own
    /// peripheral produces too.
    #[test]
    fn what_a_node_advertises_reads_back_and_is_what_rs_matter_advertises() {
        use rs_matter::dm::clusters::basic_info::BasicInfoConfig;
        use rs_matter::transport::network::btp::AdvData;

        let advertised = Advertisement {
            discriminator: 3840,
            vendor_id: 0xFFF1,
            product_id: 0x8001,
        };
        let data = advertised.service_data();
        assert_eq!(data, [0x00, 0x00, 0x0F, 0xF1, 0xFF, 0x01, 0x80, 0x00]);
        assert_eq!(Advertisement::parse(&data), Some(advertised));
        let theirs = AdvData::new(
            &BasicInfoConfig {
                vid: 0xFFF1,
                pid: 0x8001,
                ..BasicInfoConfig::new()
            },
            3840,
        );
        assert_eq!(theirs.service_payload_iter().collect::<Vec<_>>(), data);
        // Only twelve bits of a discriminator are advertised.
        let wide = Advertisement {
            discriminator: 0xFABC,
            ..advertised
        };
        assert_eq!(
            Advertisement::parse(&wide.service_data()).map(|seen| seen.discriminator),
            Some(0x0ABC)
        );
    }

    #[test]
    fn anything_else_is_no_commissionable_device() {
        for data in [
            &[][..],
            &[0x00],
            &[0x00, 0x00, 0x0F, 0xF1, 0xFF, 0x01],
            // Another operation code.
            &[0x01, 0x00, 0x0F, 0xF1, 0xFF, 0x01, 0x80, 0x00],
        ] {
            assert_eq!(Advertisement::parse(data), None, "{data:?}");
        }
    }

    #[test]
    fn radio_errors_say_what_happened() {
        assert_eq!(
            RadioError::Unavailable(BluetoothFault::NoAdapter).to_string(),
            "Bluetooth is not available: no Bluetooth adapter was found"
        );
        assert_eq!(
            RadioError::Disconnected.to_string(),
            "the Bluetooth connection to the device was lost"
        );
        assert_eq!(
            RadioError::RadioLost.to_string(),
            "the Bluetooth radio went away: the machine that lent it is no longer connected"
        );
    }
}
