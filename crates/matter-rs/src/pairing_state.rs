//! What a node that is paired over Bluetooth does about it (`bluetooth.advertise`), for
//! whoever operates the service: whether it advertises, and where it stands with the Wi-Fi
//! of its machine (`bluetooth.host_wifi`). Read from the running node, so the management
//! API and the command line say the same.

use std::time::Duration;

use matter_rs_adapter_api::Supervisor;
use matter_rs_config::{Config, HostWifiBackend};
use matter_rs_engine::{BluetoothAdvertising, HostWifiSetup, WifiFault};
use serde_json::{Value, json};
use tracing::warn;

/// How long the network service is given to say which rights are missing, so that a state
/// is answered while the service is busy joining a network.
const RIGHTS_WITHIN: Duration = Duration::from_secs(2);

/// Reads the state of a node whose configuration makes it advertise.
#[derive(Clone)]
pub(crate) struct Probe {
    supervisor: Supervisor,
    #[cfg_attr(
        not(feature = "host-wifi"),
        allow(dead_code, reason = "read by a build that sets up the Wi-Fi")
    )]
    host_wifi: HostWifiBackend,
}

/// The state, in the engine's stable names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PairingState {
    pub(crate) advertising: &'static str,
    pub(crate) advertising_reason: Option<&'static str>,
    pub(crate) host_wifi: &'static str,
    pub(crate) host_wifi_fault: Option<&'static str>,
    pub(crate) host_wifi_message: Option<&'static str>,
    pub(crate) missing_rights: Vec<String>,
}

impl Probe {
    /// The probe for a service whose configuration makes the node advertise; `None` for
    /// every other one, which says nothing about Bluetooth pairing.
    pub(crate) fn configured(config: &Config, supervisor: &Supervisor) -> Option<Self> {
        let bluetooth = config.bluetooth.as_ref()?;
        (bluetooth.enabled && bluetooth.advertise).then(|| Self {
            supervisor: supervisor.clone(),
            host_wifi: bluetooth.host_wifi,
        })
    }

    /// The state right now; `None` when the node does not answer (it is stopping).
    pub(crate) async fn read(&self) -> Option<PairingState> {
        let bridge = self.supervisor.bridge();
        let advertising = bridge.bluetooth_advertising().await.ok()?;
        let wifi = bridge.host_wifi().await.ok()?;
        let missing_rights = match wifi.fault {
            Some(WifiFault::AccessDenied) if wifi.setup != HostWifiSetup::Off => {
                self.missing_rights().await
            }
            _ => Vec::new(),
        };
        Some(PairingState {
            advertising: advertising.name(),
            advertising_reason: match advertising {
                BluetoothAdvertising::Unavailable(fault) => Some(fault.name()),
                _ => None,
            },
            host_wifi: wifi.setup.name(),
            host_wifi_fault: wifi.fault.map(WifiFault::name),
            host_wifi_message: wifi.fault.map(advice),
            missing_rights,
        })
    }

    /// The rights the service lacks, by the names the system has for them.
    #[cfg(feature = "host-wifi")]
    async fn missing_rights(&self) -> Vec<String> {
        match crate::host_wifi::backend(self.host_wifi) {
            Some(backend) => tokio::time::timeout(RIGHTS_WITHIN, backend.missing_rights())
                .await
                .unwrap_or_default(),
            None => Vec::new(),
        }
    }

    #[cfg(not(feature = "host-wifi"))]
    #[allow(clippy::unused_async, reason = "the same shape as with the feature")]
    async fn missing_rights(&self) -> Vec<String> {
        let _ = RIGHTS_WITHIN;
        Vec::new()
    }

    /// Says once, at the start, when the Wi-Fi of the machine was asked for and cannot be
    /// set up: with the reason, what to do about it and the rights that are missing, by
    /// name. Changes nothing on the machine.
    #[cfg(feature = "host-wifi")]
    pub(crate) fn warn_at_start(&self) {
        let Some(backend) = crate::host_wifi::backend(self.host_wifi) else {
            return;
        };
        let probe = self.clone();
        tokio::spawn(async move {
            let Err(fault) = backend.probe().await else {
                return;
            };
            let rights = if fault == WifiFault::AccessDenied {
                probe.missing_rights().await
            } else {
                Vec::new()
            };
            warn!(
                backend = backend.name(),
                fault = fault.name(),
                missing_rights = %rights.join(", "),
                "the Wi-Fi of this machine cannot be set up (`bluetooth.host_wifi`): {}",
                advice(fault)
            );
        });
    }
}

/// What to tell somebody whose machine's Wi-Fi cannot be set up.
#[cfg(feature = "host-wifi")]
fn advice(fault: WifiFault) -> &'static str {
    crate::host_wifi::advice(fault)
}

#[cfg(not(feature = "host-wifi"))]
fn advice(_fault: WifiFault) -> &'static str {
    let _ = |text: &str| warn!("{text}");
    "setting up the Wi-Fi failed; the log of the service has the details"
}

impl PairingState {
    /// The state as the control socket carries it; the management API has the same keys.
    #[cfg_attr(
        not(feature = "role-controller"),
        allow(dead_code, reason = "read by the control socket")
    )]
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "advertising": self.advertising,
            "advertising_reason": self.advertising_reason,
            "host_wifi": self.host_wifi,
            "host_wifi_fault": self.host_wifi_fault,
            "host_wifi_message": self.host_wifi_message,
            "missing_rights": self.missing_rights,
        })
    }
}
