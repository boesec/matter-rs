//! Bluetooth as the facade names it: why it cannot be used, and what a node that announces
//! itself over it is doing.
//!
//! Bluetooth is optional in every engine. A controller uses it to find and commission devices
//! that are not on the network yet (the feature `controller` has the rest of that). A node
//! uses it to be found while its host has no network: while its commissioning window is
//! open it advertises, and a commissioner in radio range connects, sets up the passcode
//! session over Bluetooth and gives the host a network (see `host_wifi`). A host that has
//! a network is found there, and its node advertises nothing. Whether a node advertises is
//! a setting of the engine, off unless the product turns it on;
//! [`Running::bluetooth_advertising`] says what comes of it.
//!
//! [`Running::bluetooth_advertising`]: crate::Running::bluetooth_advertising

use core::fmt;

/// Why Bluetooth cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BluetoothFault {
    /// The engine has no Bluetooth: it was built without it, or the product gave it no
    /// radio.
    NotSupported,
    /// The machine has no Bluetooth adapter, or not the one that was named.
    NoAdapter,
    /// The Bluetooth service of the system does not answer.
    ServiceUnreachable,
    /// The system does not let this process use Bluetooth.
    AccessDenied,
    /// The radio is on another machine, which lends it over the network, and no such
    /// machine is connected right now.
    NoRemoteRadio,
    /// The adapter is switched off or blocked. The engine does not switch it on: that
    /// setting is not its own.
    AdapterOff,
    /// The adapter cannot do this beside what it does already, or the Bluetooth service
    /// has no room for it: the service refused.
    AdapterBusy,
    /// The only radio is lent by another machine, and a lent radio does not advertise.
    RemoteRadio,
    /// The radio failed for another reason; the engine's log has the details.
    Failed,
}

impl BluetoothFault {
    /// A short, stable name for logs and messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NotSupported => "not-supported",
            Self::NoAdapter => "no-adapter",
            Self::ServiceUnreachable => "service-unreachable",
            Self::AccessDenied => "access-denied",
            Self::NoRemoteRadio => "no-remote-radio",
            Self::AdapterOff => "adapter-off",
            Self::AdapterBusy => "adapter-busy",
            Self::RemoteRadio => "remote-radio",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for BluetoothFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotSupported => "this controller has no Bluetooth",
            Self::NoAdapter => "no Bluetooth adapter was found",
            Self::ServiceUnreachable => "the Bluetooth service of the system does not answer",
            Self::AccessDenied => "the system does not let this process use Bluetooth",
            Self::NoRemoteRadio => "no machine that lends its Bluetooth radio is connected",
            Self::AdapterOff => "the Bluetooth adapter is switched off or blocked",
            Self::AdapterBusy => "the Bluetooth adapter cannot do this beside what it does already",
            Self::RemoteRadio => "a Bluetooth radio lent by another machine does not advertise",
            Self::Failed => "the Bluetooth radio failed",
        })
    }
}

/// What a node does about announcing itself over Bluetooth.
///
/// The node advertises while a commissioning window is open and its host has no network,
/// and never otherwise, whoever opened the window and with whichever passcode. Whatever
/// this says, a node whose host has a network is found and commissioned there as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BluetoothAdvertising {
    /// The node does not advertise over Bluetooth: the product did not ask for it, or the
    /// engine has none.
    Off,
    /// No commissioning window is open, so nothing is advertised.
    Idle,
    /// A commissioning window is open and the host has a network: the node is found
    /// there, and nothing is advertised over Bluetooth.
    NotNeeded,
    /// A commissioning window is open and the node advertises it.
    Advertising,
    /// A commissioner is connected over Bluetooth. Nothing is advertised meanwhile: the
    /// node serves one commissioner over Bluetooth at a time.
    Connected,
    /// The node would advertise and cannot, and why. The engine looks again by itself, with
    /// a pause in between, for as long as a window is open.
    Unavailable(BluetoothFault),
}

impl BluetoothAdvertising {
    /// A short, stable name for logs and messages; a fault adds its own
    /// ([`BluetoothFault::name`]).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Idle => "idle",
            Self::NotNeeded => "not-needed",
            Self::Advertising => "advertising",
            Self::Connected => "connected",
            Self::Unavailable(_) => "unavailable",
        }
    }
}

impl fmt::Display for BluetoothAdvertising {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Off => f.write_str("the node does not advertise over Bluetooth"),
            Self::Idle => f.write_str("no commissioning window is open"),
            Self::NotNeeded => f.write_str("the host has a network; the node is found there"),
            Self::Advertising => f.write_str("the node advertises over Bluetooth"),
            Self::Connected => f.write_str("a commissioner is connected over Bluetooth"),
            Self::Unavailable(fault) => write!(f, "the node cannot advertise: {fault}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use super::{BluetoothAdvertising, BluetoothFault};

    #[test]
    fn faults_have_stable_names_and_say_what_is_wrong() {
        let named = [
            (BluetoothFault::NotSupported, "not-supported"),
            (BluetoothFault::NoAdapter, "no-adapter"),
            (BluetoothFault::ServiceUnreachable, "service-unreachable"),
            (BluetoothFault::AccessDenied, "access-denied"),
            (BluetoothFault::NoRemoteRadio, "no-remote-radio"),
            (BluetoothFault::AdapterOff, "adapter-off"),
            (BluetoothFault::AdapterBusy, "adapter-busy"),
            (BluetoothFault::RemoteRadio, "remote-radio"),
            (BluetoothFault::Failed, "failed"),
        ];
        for (fault, name) in named {
            assert_eq!(fault.name(), name);
            assert!(!fault.to_string().is_empty());
        }
        assert_eq!(
            BluetoothFault::AdapterOff.to_string(),
            "the Bluetooth adapter is switched off or blocked"
        );
        assert_eq!(
            BluetoothFault::RemoteRadio.to_string(),
            "a Bluetooth radio lent by another machine does not advertise"
        );
    }

    #[test]
    fn advertising_states_are_named_and_carry_their_fault() {
        assert_eq!(BluetoothAdvertising::Off.name(), "off");
        assert_eq!(BluetoothAdvertising::Idle.name(), "idle");
        assert_eq!(BluetoothAdvertising::NotNeeded.name(), "not-needed");
        assert_eq!(
            BluetoothAdvertising::NotNeeded.to_string(),
            "the host has a network; the node is found there"
        );
        assert_eq!(BluetoothAdvertising::Advertising.name(), "advertising");
        assert_eq!(BluetoothAdvertising::Connected.name(), "connected");
        let lost = BluetoothAdvertising::Unavailable(BluetoothFault::NoAdapter);
        assert_eq!(lost.name(), "unavailable");
        assert_eq!(
            lost.to_string(),
            "the node cannot advertise: no Bluetooth adapter was found"
        );
    }
}
