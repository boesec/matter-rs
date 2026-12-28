//! The backend that finds out which network service runs the Wi-Fi of the host.
//!
//! [`AutoWifi`] holds a backend for `NetworkManager` and one for `wpa_supplicant` and
//! works through exactly one of them:
//!
//! - `NetworkManager`, where it is on the bus and manages the Wi-Fi interface. On such a
//!   host `wpa_supplicant` runs too, as the tool of `NetworkManager`; it is never spoken
//!   to.
//! - `wpa_supplicant`, where it has the interface and `NetworkManager` is not there or
//!   leaves the interface alone.
//!
//! The two are asked, by reading only, when the first call needs a backend. Once one of
//! them has the interface the decision stands for as long as the backend lives: a network
//! service that is restarted or late does not make the node change sides, and nothing the
//! node began with one service is ever finished or taken back with the other. While
//! neither has the interface, nothing is decided and nothing is changed: every call ends
//! with the fault that says what is missing, and the next call asks again.

use std::sync::Mutex;

use matter_rs_engine::{
    BoxFuture, HostWifi, JoinedWifi, WifiCredentials, WifiFault, WifiLimits, WifiNetwork,
};

use crate::host_wifi_dbus::lock;
use crate::host_wifi_nm::NetworkManagerWifi;
use crate::host_wifi_wpa::WpaSupplicantWifi;

/// Which of the two runs the Wi-Fi of the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Chosen {
    NetworkManager,
    WpaSupplicant,
}

/// The Wi-Fi of a Linux host, set up through `NetworkManager` where that manages the
/// Wi-Fi interface and through `wpa_supplicant` otherwise. Never through both.
pub struct AutoWifi {
    network_manager: NetworkManagerWifi,
    wpa_supplicant: WpaSupplicantWifi,
    chosen: Mutex<Option<Chosen>>,
}

impl Default for AutoWifi {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoWifi {
    /// The first Wi-Fi interface of the host, on the system bus.
    #[must_use]
    pub fn new() -> Self {
        Self::of(NetworkManagerWifi::new(), WpaSupplicantWifi::new())
    }

    /// Uses the Wi-Fi interface called `name`, such as `wlan1`.
    #[must_use]
    pub fn with_interface(self, name: impl Into<String>) -> Self {
        let name = name.into();
        Self::of(
            self.network_manager.with_interface(name.clone()),
            self.wpa_supplicant.with_interface(name),
        )
    }

    /// The backend over these two.
    pub(crate) fn of(
        network_manager: NetworkManagerWifi,
        wpa_supplicant: WpaSupplicantWifi,
    ) -> Self {
        Self {
            network_manager,
            wpa_supplicant,
            chosen: Mutex::new(None),
        }
    }

    fn backend_of(&self, chosen: Chosen) -> &dyn HostWifi {
        match chosen {
            Chosen::NetworkManager => &self.network_manager,
            Chosen::WpaSupplicant => &self.wpa_supplicant,
        }
    }

    /// The backend that was decided on, if one was.
    fn decided(&self) -> Option<&dyn HostWifi> {
        let chosen = *lock(&self.chosen);
        chosen.map(|chosen| self.backend_of(chosen))
    }

    /// The backend of the service that runs the Wi-Fi interface, or what is missing.
    async fn backend(&self) -> Result<&dyn HostWifi, WifiFault> {
        if let Some(backend) = self.decided() {
            return Ok(backend);
        }
        // Reading only: nothing is begun that would have to be taken back.
        let network_manager = self.network_manager.runs().await;
        let chosen = if network_manager == Ok(true) {
            Chosen::NetworkManager
        } else if self.wpa_supplicant.runs().await == Ok(true) {
            Chosen::WpaSupplicant
        } else {
            return Err(self.missing(network_manager.is_ok()).await);
        };
        // A decision another call made meanwhile stands.
        let chosen = *lock(&self.chosen).get_or_insert(chosen);
        log::info!(
            "the Wi-Fi of this host is set up through {}",
            self.backend_of(chosen).name()
        );
        Ok(self.backend_of(chosen))
    }

    /// Why neither service can set up the Wi-Fi. `network_manager` says whether
    /// `NetworkManager` answered.
    async fn missing(&self, network_manager: bool) -> WifiFault {
        let fault = match self.wpa_supplicant.probe().await {
            Err(fault) => fault,
            // It has the interface now: the next call decides.
            Ok(()) => WifiFault::ServiceUnreachable,
        };
        if network_manager && fault == WifiFault::ServiceUnreachable {
            // `NetworkManager` is the only one there: it says what it lacks.
            return match self.network_manager.probe().await {
                Err(fault) => fault,
                Ok(()) => WifiFault::ServiceUnreachable,
            };
        }
        fault
    }
}

impl HostWifi for AutoWifi {
    fn name(&self) -> &'static str {
        self.decided().map_or("auto", HostWifi::name)
    }

    fn limits(&self) -> WifiLimits {
        self.decided()
            .map_or_else(|| self.wpa_supplicant.limits(), HostWifi::limits)
    }

    fn probe(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(async move { self.backend().await?.probe().await })
    }

    fn missing_rights(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async move {
            match self.backend().await {
                Ok(backend) => backend.missing_rights().await,
                // A `wpa_supplicant` that refuses to be read cannot be decided on.
                Err(WifiFault::AccessDenied) => self.wpa_supplicant.missing_rights().await,
                Err(_) => Vec::new(),
            }
        })
    }

    fn scan(&self, ssid: Option<Vec<u8>>) -> BoxFuture<'_, Result<Vec<WifiNetwork>, WifiFault>> {
        Box::pin(async move { self.backend().await?.scan(ssid).await })
    }

    fn connect(&self, credentials: WifiCredentials) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(async move { self.backend().await?.connect(credentials).await })
    }

    fn commit(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(async move { self.backend().await?.commit().await })
    }

    fn revert(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(async move { self.backend().await?.revert().await })
    }

    fn forget(&self) -> BoxFuture<'_, Result<(), WifiFault>> {
        Box::pin(async move { self.backend().await?.forget().await })
    }

    fn joined(&self) -> BoxFuture<'_, Result<Option<JoinedWifi>, WifiFault>> {
        Box::pin(async move { self.backend().await?.joined().await })
    }
}

#[cfg(test)]
mod tests;
