//! The Wi-Fi of the host, set up by the commissioner that pairs the node.
//!
//! A node whose host has no network cannot be found on one. With Bluetooth it is found by
//! radio, and the commissioner that pairs it hands over a Wi-Fi network as it would to any
//! device: it asks the node which networks are in range, names one with its password, and
//! tells the node to join. The node passes that on to the network service of its host. This
//! module is the seam between the two: [`HostWifi`] is what the node asks of the host, and
//! [`HostWifiState`] is what a node says about it
//! ([`Running::host_wifi`](crate::Running::host_wifi)).
//!
//! The rules a node keeps are in the [`engine`](crate::engine) module ("The node sets up
//! the Wi-Fi of its host"). The rules every implementation of [`HostWifi`] keeps are these;
//! the suite `contract::host_wifi` (feature `testing`) checks them:
//!
//! - **Its own connection, and no other.** The backend makes one connection of its own on
//!   the host and recognises it by a name of its own. A connection it did not make is never
//!   changed and never removed, whatever is asked.
//! - **On trial until committed.** [`HostWifi::connect`] joins a network on trial: nothing
//!   of it survives a restart of the host. [`HostWifi::commit`] makes the trial the
//!   connection of the host, permanently: it is there again after a restart of the service
//!   and of the host. [`HostWifi::revert`] takes a trial back: the host is on the network it
//!   was on before the trial, or on none, and a connection committed earlier is untouched.
//! - **A failed join leaves the host as it was.** When [`HostWifi::connect`] fails, for a
//!   wrong password, a network out of reach or any other reason, the trial is taken back
//!   before the call returns, and the fault says why.
//! - **Nothing is left halfway.** Each call is seen through or taken back by the backend
//!   itself, whoever stops waiting for it: a `connect` whose future is dropped is taken
//!   back like one that failed; `commit`, `revert` and `forget` run to their end.
//! - **Joined means reachable.** [`HostWifi::connect`] succeeds only when the host has an
//!   address on the network. Getting one is the backend's business.
//! - **A trial nobody committed is found again.** A backend that starts on a host where an
//!   earlier run left a trial takes it back with the first [`HostWifi::revert`].
//! - **The password is a secret.** It is in no log, no fault and no debug output, and
//!   neither is the name of a network in anything logged at the level `info` or above.
//!
//! Calls are not made at the same time: a node makes one after the other.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::time::Duration;

use crate::engine::BoxFuture;
use crate::secret::{REDACTED, Secret};

/// The longest name of a Wi-Fi network (SSID), in bytes.
pub const MAX_SSID_LEN: usize = 32;

/// The longest Wi-Fi password, in bytes: a key of 64 hexadecimal digits.
pub const MAX_WIFI_SECRET_LEN: usize = 64;

/// Why the Wi-Fi of the host could not be set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WifiFault {
    /// The node has nothing to set up Wi-Fi with: the engine was built without it, or the
    /// product gave it no backend.
    NotSupported,
    /// The network service of the host does not answer.
    ServiceUnreachable,
    /// The system does not let this process change the network of the host.
    AccessDenied,
    /// The host has no Wi-Fi interface, or not the one that was named.
    NoInterface,
    /// The Wi-Fi radio is switched off or blocked. The backend does not switch it on: that
    /// setting is not its own.
    RadioOff,
    /// No network of that name is in range.
    NetworkNotFound,
    /// The network refused the password.
    AuthFailed,
    /// The network is secured in a way the backend cannot join.
    UnsupportedSecurity,
    /// The host joined the network and got no address there.
    NoAddress,
    /// Joining took longer than the backend allows.
    TimedOut,
    /// The backend failed for another reason; its log has the details.
    Failed,
}

impl WifiFault {
    /// A short, stable name for logs and messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NotSupported => "not-supported",
            Self::ServiceUnreachable => "service-unreachable",
            Self::AccessDenied => "access-denied",
            Self::NoInterface => "no-interface",
            Self::RadioOff => "radio-off",
            Self::NetworkNotFound => "network-not-found",
            Self::AuthFailed => "auth-failed",
            Self::UnsupportedSecurity => "unsupported-security",
            Self::NoAddress => "no-address",
            Self::TimedOut => "timed-out",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for WifiFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotSupported => "this node cannot set up the Wi-Fi of its host",
            Self::ServiceUnreachable => "the network service of the host does not answer",
            Self::AccessDenied => "the system does not let this process change the network",
            Self::NoInterface => "no Wi-Fi interface was found",
            Self::RadioOff => "the Wi-Fi radio is switched off or blocked",
            Self::NetworkNotFound => "the Wi-Fi network is not in range",
            Self::AuthFailed => "the Wi-Fi network refused the password",
            Self::UnsupportedSecurity => {
                "the Wi-Fi network is secured in a way that is not supported"
            }
            Self::NoAddress => "the host got no address on the Wi-Fi network",
            Self::TimedOut => "joining the Wi-Fi network took too long",
            Self::Failed => "setting up the Wi-Fi failed",
        })
    }
}

/// A frequency band of Wi-Fi.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum WifiBand {
    /// 2.4 GHz.
    Band2G4,
    /// 5 GHz.
    Band5G,
    /// 6 GHz.
    Band6G,
}

/// How a Wi-Fi network is secured. A network may offer several ways at once.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct WifiSecurity {
    /// Open: no password.
    pub open: bool,
    /// WEP.
    pub wep: bool,
    /// WPA with a password (WPA-Personal).
    pub wpa: bool,
    /// WPA2 with a password (WPA2-Personal).
    pub wpa2: bool,
    /// WPA3 with a password (WPA3-Personal).
    pub wpa3: bool,
}

impl WifiSecurity {
    /// An open network.
    #[must_use]
    pub const fn open() -> Self {
        Self {
            open: true,
            wep: false,
            wpa: false,
            wpa2: false,
            wpa3: false,
        }
    }

    /// A network secured with WPA2 and a password.
    #[must_use]
    pub const fn wpa2() -> Self {
        Self {
            open: false,
            wep: false,
            wpa: false,
            wpa2: true,
            wpa3: false,
        }
    }

    /// Whether a password joins the network: any of WPA, WPA2 and WPA3.
    #[must_use]
    pub const fn takes_password(self) -> bool {
        self.wpa || self.wpa2 || self.wpa3
    }
}

/// A Wi-Fi network in range, as a scan found it.
///
/// Its `Debug` output does not show the name.
#[derive(Clone, PartialEq, Eq)]
pub struct WifiNetwork {
    /// The name of the network (SSID), 1 to [`MAX_SSID_LEN`] bytes.
    pub ssid: Vec<u8>,
    /// The address of the access point (BSSID).
    pub bssid: [u8; 6],
    /// How the network is secured.
    pub security: WifiSecurity,
    /// The band the access point is on.
    pub band: WifiBand,
    /// The channel the access point is on; `0` when it is not known.
    pub channel: u16,
    /// The signal strength in dBm.
    pub rssi: i8,
}

impl fmt::Debug for WifiNetwork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WifiNetwork")
            .field("ssid", &REDACTED)
            .field("security", &self.security)
            .field("band", &self.band)
            .field("channel", &self.channel)
            .field("rssi", &self.rssi)
            .finish_non_exhaustive()
    }
}

/// A Wi-Fi network and the password that joins it.
///
/// The password is a secret from the moment it is decoded. The `Debug` output shows
/// neither the password nor the name of the network.
#[derive(Clone, PartialEq, Eq)]
pub struct WifiCredentials {
    /// The name of the network (SSID), 1 to [`MAX_SSID_LEN`] bytes.
    pub ssid: Vec<u8>,
    /// The password, or the key as 64 hexadecimal digits; empty for an open network.
    pub password: Secret<Vec<u8>>,
}

impl WifiCredentials {
    /// Credentials for the network `ssid`.
    #[must_use]
    pub fn new(ssid: impl Into<Vec<u8>>, password: impl Into<Vec<u8>>) -> Self {
        Self {
            ssid: ssid.into(),
            password: Secret::new(password.into()),
        }
    }

    /// Checks the form of the credentials: a name of 1 to [`MAX_SSID_LEN`] bytes, and a
    /// password that is empty, 5 bytes, 8 to 63 bytes, or 64 hexadecimal digits.
    ///
    /// # Errors
    ///
    /// What is wrong, without anything of the credentials.
    pub fn check(&self) -> Result<(), &'static str> {
        if self.ssid.is_empty() || self.ssid.len() > MAX_SSID_LEN {
            return Err("the name of the Wi-Fi network is not 1 to 32 bytes long");
        }
        let password = self.password.expose();
        let valid = match password.len() {
            0 | 5 | 8..=63 => true,
            MAX_WIFI_SECRET_LEN => password.iter().all(u8::is_ascii_hexdigit),
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err("the Wi-Fi password has a length no Wi-Fi security uses")
        }
    }
}

impl fmt::Debug for WifiCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WifiCredentials")
            .field("ssid", &REDACTED)
            .field("password", &self.password)
            .finish()
    }
}

/// What a backend says of itself before it is asked for anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiLimits {
    /// The longest [`HostWifi::connect`] takes, address included. Whole seconds, at most
    /// 255: a commissioner is told this number and waits that long.
    pub connect_time: Duration,
    /// The longest [`HostWifi::scan`] takes. Whole seconds, at most 255.
    pub scan_time: Duration,
    /// The bands the Wi-Fi interface of the host can use.
    pub bands: Vec<WifiBand>,
}

impl Default for WifiLimits {
    /// Half a minute to join, ten seconds to scan, 2.4 GHz.
    fn default() -> Self {
        Self {
            connect_time: Duration::from_secs(30),
            scan_time: Duration::from_secs(10),
            bands: alloc::vec![WifiBand::Band2G4],
        }
    }
}

/// The network of the backend's own connection that the host is on.
///
/// Its `Debug` output does not show the name.
#[derive(Clone, PartialEq, Eq)]
pub struct JoinedWifi {
    /// The name of the network (SSID).
    pub ssid: Vec<u8>,
    /// Whether the connection is on trial: joined and not committed.
    pub trial: bool,
}

impl fmt::Debug for JoinedWifi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinedWifi")
            .field("ssid", &REDACTED)
            .field("trial", &self.trial)
            .finish()
    }
}

/// The network service of the host, as far as a node needs it to set up Wi-Fi.
///
/// The rules every implementation keeps are in the [module documentation](self). An
/// implementation is `Send + Sync`; the futures it returns may be dropped at any time.
pub trait HostWifi: Send + Sync {
    /// A short, stable name of the backend for logs: `network-manager`, `wpa-supplicant`.
    fn name(&self) -> &'static str;

    /// How long joining and scanning take at most, and the bands of the interface.
    fn limits(&self) -> WifiLimits {
        WifiLimits::default()
    }

    /// Whether the backend can do its work right now: the service answers, the process has
    /// the rights it needs, and there is a Wi-Fi interface. Changes nothing on the host.
    fn probe(&self) -> BoxFuture<'_, Result<(), WifiFault>>;

    /// The rights this process lacks to set up Wi-Fi, by the names the system has for them;
    /// empty when none is missing or the backend cannot tell. The default is empty.
    fn missing_rights(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async { Vec::new() })
    }

    /// Looks for the networks in range, the strongest first. With `ssid`, looks for that
    /// network only, which also finds one that hides its name.
    ///
    /// # Errors
    ///
    /// Why the host could not scan.
    fn scan(&self, ssid: Option<Vec<u8>>) -> BoxFuture<'_, Result<Vec<WifiNetwork>, WifiFault>>;

    /// Joins the network on trial. An earlier trial is taken back first.
    ///
    /// # Errors
    ///
    /// Why the host did not join; it is then as it was before the call.
    fn connect(&self, credentials: WifiCredentials) -> BoxFuture<'_, Result<(), WifiFault>>;

    /// Makes the trial the permanent connection of the host, in place of the one committed
    /// before. Without a trial nothing happens.
    ///
    /// # Errors
    ///
    /// Why the trial could not be made permanent; it is a trial as before.
    fn commit(&self) -> BoxFuture<'_, Result<(), WifiFault>>;

    /// Takes the trial back: the host is as it was before it. Without a trial nothing
    /// happens.
    ///
    /// # Errors
    ///
    /// Why the trial could not be taken back.
    fn revert(&self) -> BoxFuture<'_, Result<(), WifiFault>>;

    /// Removes the backend's own connection, the committed one and a trial. A host that was
    /// on it is on no Wi-Fi afterwards, unless its network service joins another one it
    /// knows. Without a connection of its own nothing happens.
    ///
    /// # Errors
    ///
    /// Why the connection could not be removed.
    fn forget(&self) -> BoxFuture<'_, Result<(), WifiFault>>;

    /// The network of the backend's own connection the host is on right now, or `None`
    /// when it is on none of its own.
    ///
    /// # Errors
    ///
    /// Why the host could not be asked.
    fn joined(&self) -> BoxFuture<'_, Result<Option<JoinedWifi>, WifiFault>>;
}

/// Where a node stands with the Wi-Fi of its host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HostWifiSetup {
    /// The node does not set up the Wi-Fi of its host: the product did not ask for it, or
    /// the engine cannot.
    Off,
    /// The host has a network that no commissioner gave it. The node describes itself as a
    /// node on Ethernet and offers no Wi-Fi setup.
    NotNeeded,
    /// The host has no network. The node describes itself as a node on Wi-Fi without a
    /// network, and a commissioner that reaches it over Bluetooth can give it one.
    Offered,
    /// The host joined a network on trial, and the commissioner has not completed the
    /// commissioning yet. An abandoned commissioning takes the network back.
    Trial,
    /// The host is set up with a network a commissioner gave it.
    Joined,
}

impl HostWifiSetup {
    /// A short, stable name for logs and messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::NotNeeded => "not-needed",
            Self::Offered => "offered",
            Self::Trial => "trial",
            Self::Joined => "joined",
        }
    }
}

impl fmt::Display for HostWifiSetup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Off => "the node does not set up the Wi-Fi of its host",
            Self::NotNeeded => "the host has a network already",
            Self::Offered => "the host has no network; a commissioner can give it a Wi-Fi",
            Self::Trial => "the host joined a Wi-Fi on trial",
            Self::Joined => "the host is on the Wi-Fi a commissioner gave it",
        })
    }
}

/// What a node says about the Wi-Fi of its host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HostWifiState {
    /// Where the node stands.
    pub setup: HostWifiSetup,
    /// Why the backend cannot do its work, or why the last attempt to join failed; `None`
    /// when nothing failed since the node started or since the host last joined.
    pub fault: Option<WifiFault>,
}

impl HostWifiState {
    /// The state of a node that does not set up the Wi-Fi of its host.
    pub const OFF: Self = Self {
        setup: HostWifiSetup::Off,
        fault: None,
    };
}

impl fmt::Display for HostWifiState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.fault {
            Some(fault) => write!(f, "{} ({fault})", self.setup),
            None => self.setup.fmt(f),
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::string::ToString;
    use alloc::vec;

    use super::{
        HostWifiSetup, HostWifiState, JoinedWifi, WifiBand, WifiCredentials, WifiFault,
        WifiNetwork, WifiSecurity,
    };
    use crate::secret::REDACTED;

    const NAME: &str = "Attic-Network";
    const PASSWORD: &str = "correct horse battery";

    #[test]
    fn faults_have_stable_names_and_say_what_is_wrong() {
        let named = [
            (WifiFault::NotSupported, "not-supported"),
            (WifiFault::ServiceUnreachable, "service-unreachable"),
            (WifiFault::AccessDenied, "access-denied"),
            (WifiFault::NoInterface, "no-interface"),
            (WifiFault::RadioOff, "radio-off"),
            (WifiFault::NetworkNotFound, "network-not-found"),
            (WifiFault::AuthFailed, "auth-failed"),
            (WifiFault::UnsupportedSecurity, "unsupported-security"),
            (WifiFault::NoAddress, "no-address"),
            (WifiFault::TimedOut, "timed-out"),
            (WifiFault::Failed, "failed"),
        ];
        for (fault, name) in named {
            assert_eq!(fault.name(), name);
            assert!(!fault.to_string().is_empty());
        }
        assert_eq!(
            WifiFault::AuthFailed.to_string(),
            "the Wi-Fi network refused the password"
        );
    }

    #[test]
    fn credentials_show_neither_the_password_nor_the_name() {
        let credentials = WifiCredentials::new(NAME, PASSWORD);
        for output in [format!("{credentials:?}"), format!("{credentials:#?}")] {
            assert!(output.contains(REDACTED), "{output}");
            assert!(!output.contains(NAME), "{output}");
            assert!(!output.contains(PASSWORD), "{output}");
            // Neither as text nor as the bytes a vector prints.
            assert!(!output.contains("99, 111"), "{output}");
            assert!(!output.contains("65, 116"), "{output}");
        }
    }

    #[test]
    fn a_network_and_a_joined_network_do_not_show_their_names() {
        let network = WifiNetwork {
            ssid: NAME.as_bytes().to_vec(),
            bssid: [2, 0, 0, 0, 0, 1],
            security: WifiSecurity::wpa2(),
            band: WifiBand::Band5G,
            channel: 36,
            rssi: -50,
        };
        let joined = JoinedWifi {
            ssid: NAME.as_bytes().to_vec(),
            trial: true,
        };
        for output in [format!("{network:?}"), format!("{joined:?}")] {
            assert!(!output.contains(NAME), "{output}");
            assert!(!output.contains("65, 116"), "{output}");
        }
    }

    #[test]
    fn credentials_are_checked_for_their_form() {
        let good = [
            vec![],
            vec![b'a'; 5],
            vec![b'a'; 8],
            vec![b'a'; 63],
            vec![b'F'; 64],
        ];
        for password in good {
            assert_eq!(WifiCredentials::new("net", password).check(), Ok(()));
        }
        let bad = [vec![b'a'; 4], vec![b'a'; 7], vec![b'z'; 64], vec![b'a'; 65]];
        for password in bad {
            let error = WifiCredentials::new("net", password).check().unwrap_err();
            assert!(error.contains("password"), "{error}");
            assert!(!error.contains("aaaa"), "{error}");
        }
        for ssid in [vec![], vec![b'n'; 33]] {
            let error = WifiCredentials::new(ssid, "password").check().unwrap_err();
            assert!(error.contains("name"), "{error}");
        }
        assert_eq!(
            WifiCredentials::new(vec![b'n'; 32], "password").check(),
            Ok(())
        );
    }

    #[test]
    fn security_knows_what_a_password_joins() {
        assert!(!WifiSecurity::open().takes_password());
        assert!(WifiSecurity::wpa2().takes_password());
        assert!(!WifiSecurity::default().takes_password());
        let wep = WifiSecurity {
            wep: true,
            ..WifiSecurity::default()
        };
        assert!(!wep.takes_password());
    }

    #[test]
    fn states_are_named_and_carry_their_fault() {
        let named = [
            (HostWifiSetup::Off, "off"),
            (HostWifiSetup::NotNeeded, "not-needed"),
            (HostWifiSetup::Offered, "offered"),
            (HostWifiSetup::Trial, "trial"),
            (HostWifiSetup::Joined, "joined"),
        ];
        for (setup, name) in named {
            assert_eq!(setup.name(), name);
        }
        assert_eq!(
            HostWifiState::OFF.to_string(),
            "the node does not set up the Wi-Fi of its host"
        );
        let refused = HostWifiState {
            setup: HostWifiSetup::Offered,
            fault: Some(WifiFault::AuthFailed),
        };
        assert_eq!(
            refused.to_string(),
            "the host has no network; a commissioner can give it a Wi-Fi (the Wi-Fi network \
             refused the password)"
        );
    }
}
