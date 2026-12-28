//! The Wi-Fi of the machine, for a node that is paired over Bluetooth
//! (`bluetooth.host_wifi`): which network service sets it up, and what the node says about
//! it in words for whoever operates the service.

use std::sync::{Arc, OnceLock};

use matter_rs_config::HostWifiBackend;
use matter_rs_engine::{HostWifi, WifiFault};

/// The backend the configuration asks for; `None` when it asks for none. One for the
/// process: the key is read at the start only, and the engine and whoever reports the state
/// talk to the same one.
///
/// `"auto"` is `NetworkManager` for now, the one network service this build can talk to; a
/// machine whose Wi-Fi another service runs is named by the backend when it is asked.
pub(crate) fn backend(configured: HostWifiBackend) -> Option<Arc<dyn HostWifi>> {
    static BACKEND: OnceLock<Option<Arc<dyn HostWifi>>> = OnceLock::new();
    BACKEND
        .get_or_init(|| match configured {
            HostWifiBackend::Off => None,
            #[cfg(target_os = "linux")]
            HostWifiBackend::Auto | HostWifiBackend::NetworkManager => Some(Arc::new(
                matter_rs_engine_rsmatter::NetworkManagerWifi::new(),
            )
                as Arc<dyn HostWifi>),
            #[cfg(not(target_os = "linux"))]
            HostWifiBackend::Auto | HostWifiBackend::NetworkManager => None,
        })
        .clone()
}

/// What to tell somebody whose machine's Wi-Fi cannot be set up, for each reason.
pub(crate) fn advice(fault: WifiFault) -> &'static str {
    match fault {
        WifiFault::NotSupported => {
            "the Wi-Fi of this machine is not run by NetworkManager (wpa_supplicant alone is \
             not supported): give the machine its network yourself"
        }
        WifiFault::ServiceUnreachable => {
            "NetworkManager does not answer: it is not installed or not running; it is asked \
             again while the machine has no network"
        }
        WifiFault::AccessDenied => {
            "the system does not let the service change network connections: the polkit rule \
             of the package (49-matter-rs-wifi.rules) is missing or does not name its user"
        }
        WifiFault::NoInterface => "the machine has no Wi-Fi interface NetworkManager manages",
        WifiFault::RadioOff => "the Wi-Fi of the machine is switched off (`nmcli radio wifi on`)",
        WifiFault::NetworkNotFound => "the network the commissioner named was not in range",
        WifiFault::AuthFailed => "the network refused the password the commissioner gave",
        WifiFault::UnsupportedSecurity => {
            "the network is secured in a way the service does not set up (WEP, enterprise \
             logins, or a password for an open network)"
        }
        WifiFault::NoAddress => "the machine joined the network and was given no address",
        WifiFault::TimedOut => "joining the network took too long",
        _ => "setting up the Wi-Fi failed; the log of the service has the details",
    }
}

#[cfg(test)]
mod tests {
    use matter_rs_engine::WifiFault;

    use super::advice;

    /// Every fault has a sentence of its own, and none of them is empty.
    #[test]
    fn every_fault_has_its_advice() {
        let faults = [
            WifiFault::NotSupported,
            WifiFault::ServiceUnreachable,
            WifiFault::AccessDenied,
            WifiFault::NoInterface,
            WifiFault::RadioOff,
            WifiFault::NetworkNotFound,
            WifiFault::AuthFailed,
            WifiFault::UnsupportedSecurity,
            WifiFault::NoAddress,
            WifiFault::TimedOut,
            WifiFault::Failed,
        ];
        let mut seen = std::collections::BTreeSet::new();
        for fault in faults {
            assert!(
                seen.insert(advice(fault)),
                "{} shares its advice",
                fault.name()
            );
        }
    }
}
