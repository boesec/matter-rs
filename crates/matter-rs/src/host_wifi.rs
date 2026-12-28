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
/// `"auto"` works through `NetworkManager` where that manages the Wi-Fi interface and
/// through `wpa_supplicant` otherwise, never through both; a machine whose Wi-Fi neither
/// can set up is named by the backend when it is asked.
pub(crate) fn backend(configured: HostWifiBackend) -> Option<Arc<dyn HostWifi>> {
    static BACKEND: OnceLock<Option<Arc<dyn HostWifi>>> = OnceLock::new();
    BACKEND.get_or_init(|| on_this_system(configured)).clone()
}

#[cfg(target_os = "linux")]
fn on_this_system(configured: HostWifiBackend) -> Option<Arc<dyn HostWifi>> {
    use matter_rs_engine_rsmatter::{AutoWifi, NetworkManagerWifi, WpaSupplicantWifi};
    match configured {
        HostWifiBackend::Off => None,
        HostWifiBackend::Auto => Some(Arc::new(AutoWifi::new())),
        HostWifiBackend::NetworkManager => Some(Arc::new(NetworkManagerWifi::new())),
        HostWifiBackend::WpaSupplicant => Some(Arc::new(WpaSupplicantWifi::new())),
    }
}

/// No other system has a network service this build can talk to.
#[cfg(not(target_os = "linux"))]
fn on_this_system(_configured: HostWifiBackend) -> Option<Arc<dyn HostWifi>> {
    None
}

/// What to tell somebody whose machine's Wi-Fi cannot be set up, for each reason.
pub(crate) fn advice(fault: WifiFault) -> &'static str {
    match fault {
        WifiFault::NotSupported => {
            "the Wi-Fi of this machine is run in a way the service cannot set up (iwd, \
             ConnMan, or a wpa_supplicant without its D-Bus interface, without a \
             configuration file or without update_config=1; with \
             host_wifi = \"network-manager\" also a wpa_supplicant without NetworkManager): \
             give the machine its network yourself, or see the guide to pairing over \
             Bluetooth for what is supported"
        }
        WifiFault::ServiceUnreachable => {
            "neither NetworkManager nor wpa_supplicant answers on the system bus (of the \
             two, the one `bluetooth.host_wifi` names): not installed or not running; it is \
             asked again while the machine has no network"
        }
        WifiFault::AccessDenied => {
            "the system does not let the service set up the Wi-Fi: what the package brings \
             for it is missing or does not name its user, the polkit rule \
             49-matter-rs-wifi.rules for NetworkManager or the D-Bus policy \
             matter-rs-wifi.conf for wpa_supplicant"
        }
        WifiFault::NoInterface => {
            "the machine has no Wi-Fi interface that NetworkManager manages or \
             wpa_supplicant runs"
        }
        WifiFault::RadioOff => {
            "the Wi-Fi of the machine is switched off (`nmcli radio wifi on` or `rfkill \
             unblock wifi`)"
        }
        WifiFault::NetworkNotFound => "the network the commissioner named was not in range",
        WifiFault::AuthFailed => "the network refused the password the commissioner gave",
        WifiFault::UnsupportedSecurity => {
            "the network is secured in a way the service does not set up (WEP, enterprise \
             logins, or a password for an open network)"
        }
        WifiFault::NoAddress => {
            "the machine joined the network and was given no address; where wpa_supplicant \
             runs the Wi-Fi alone, a DHCP client has to serve the interface"
        }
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
