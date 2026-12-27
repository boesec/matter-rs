//! Bluetooth radios that other machines lend to the controller (Cargo feature `ble-proxy`).
//!
//! A controller without a radio of its own borrows the one of a machine that stands next to
//! the new device and runs a client of the BLE proxy protocol. Three parts of the service
//! meet here and share one [`Hub`](matter_rs_ble_proxy::Hub):
//!
//! - the management API hands the hub every connection of such a machine,
//! - the engine uses the hub as a radio, through [`LentRadios::radio`],
//! - the controller's service opens and closes the way in for the operator
//!   ([`LentRadios::open`], [`LentRadios::close`]) and shows its state.
//!
//! The secret of the way in exists in the answer to the request that opened it and nowhere
//! else: it is not logged, not kept in the state directory, and worth nothing after a
//! restart, because the hub of the new process never gave it out.

use std::sync::Arc;
use std::time::Duration;

use matter_rs_ble_proxy::{Error, Hub, Limits, Link, Scan};
use matter_rs_engine::BluetoothFault;
use matter_rs_engine_rsmatter::ble::{
    Radio, RadioError, RadioFuture, RadioLink, RadioScan, Sighting,
};
use serde_json::{Value, json};
use tracing::info;

use crate::control::protocol::{ErrorCode, Failure};

/// The lent radios of a running service.
#[derive(Debug, Clone)]
pub(crate) struct LentRadios {
    hub: Hub,
    /// The address the lending machines reach the management API at, when the
    /// configuration names it.
    url: Option<String>,
}

impl LentRadios {
    /// The lent radios the configuration accepts: `None` unless the controller runs,
    /// Bluetooth is switched on and `[bluetooth.proxy]` is there.
    pub(crate) fn configured(config: &matter_rs_config::Config) -> Option<Self> {
        if config.mode != matter_rs_config::Mode::Controller {
            return None;
        }
        let bluetooth = config
            .bluetooth
            .as_ref()
            .filter(|section| section.enabled)?;
        let proxy = bluetooth.proxy.as_ref()?;
        Some(Self::new(proxy.url.clone()))
    }

    /// Lent radios nobody is let in to yet.
    pub(crate) fn new(url: Option<String>) -> Self {
        Self {
            hub: Hub::new(Limits::default()),
            url,
        }
    }

    /// The hub, for whoever serves the connections.
    pub(crate) fn hub(&self) -> &Hub {
        &self.hub
    }

    /// The lent radios as the radio of the engine.
    pub(crate) fn radio(&self) -> Arc<dyn Radio> {
        Arc::new(LentRadio(self.hub.clone()))
    }

    /// Lets lending machines in for `minutes` and answers with the address they connect
    /// to. A way in that was open is replaced: its address is worth nothing from now on.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::Stopping`] when the service stops, [`ErrorCode::Internal`] when the
    /// system has no random numbers.
    pub(crate) fn open(&self, minutes: u64) -> Result<Value, Failure> {
        let valid_for = Duration::from_secs(minutes.saturating_mul(60));
        let secret = self.hub.open(valid_for).map_err(|error| match error {
            Error::Stopped => Failure::new(ErrorCode::Stopping, "the service is stopping"),
            other => Failure::new(ErrorCode::Internal, other.to_string()),
        })?;
        // That it was opened is logged; the address never is.
        info!(minutes, "the way in for lent Bluetooth radios is open");
        let path = format!(
            "{}/{}",
            matter_rs_mgmt_api::LENT_RADIO_PATH,
            secret.expose()
        );
        Ok(json!({
            "url": self.url.as_ref().map(|url| format!("{url}{path}")),
            "path": path,
            "minutes": minutes,
            "valid_s": valid_for.as_secs(),
        }))
    }

    /// Lets nobody in any more and ends the connections of the machines that are in.
    pub(crate) fn close(&self) -> Value {
        let before = self.hub.status();
        let was_open = self.hub.close();
        info!(
            was_open,
            radios = before.clients,
            "the way in for lent Bluetooth radios is closed"
        );
        json!({ "closed": true, "was_open": was_open, "disconnected": before.clients })
    }

    /// Ends everything for good, when the service stops.
    pub(crate) fn shut_down(&self) {
        self.hub.shut_down();
    }

    /// What the state of the controller says about the lent radios.
    pub(crate) fn status(&self) -> Value {
        let status = self.hub.status();
        json!({
            "open": status.open_for.is_some(),
            "open_s": status.open_for.map(|left| left.as_secs()),
            "radios": status.clients,
            "links": status.links,
            "max_radios": self.hub.limits().max_clients,
        })
    }
}

/// What a failure of the lent radios is to the engine.
///
/// A machine that went away is named as that, so that a commissioning that ran over its
/// radio says so; that no machine is connected at all is a radio that cannot be used right
/// now, like an adapter that is not plugged in.
fn radio_error(error: Error) -> RadioError {
    let text = error.to_string();
    match error {
        Error::NoClient | Error::Stopped => RadioError::Unavailable(BluetoothFault::NoRemoteRadio),
        Error::ClientLost => RadioError::RadioLost,
        Error::UnknownDevice => {
            RadioError::NotConnected(String::from("no lent radio has seen the device"))
        }
        // The lending machine has no usable adapter of its own.
        Error::Refused { command, code }
            if command == "start_scan" && code == "bluetooth_unavailable" =>
        {
            RadioError::Unavailable(BluetoothFault::NoAdapter)
        }
        Error::Refused { command, .. } | Error::Timeout { command } if command == "connect" => {
            RadioError::NotConnected(text)
        }
        Error::NoMatterService => RadioError::NoMatterService,
        Error::Disconnected => RadioError::Disconnected,
        _ => RadioError::Failed(text),
    }
}

/// The hub behind the radio seam of the engine.
struct LentRadio(Hub);

impl Radio for LentRadio {
    fn probe(&self) -> RadioFuture<'_, ()> {
        Box::pin(async move { self.0.ready().map_err(radio_error) })
    }

    fn scan(&self) -> RadioFuture<'_, Box<dyn RadioScan>> {
        Box::pin(async move {
            let scan = self.0.scan().await.map_err(radio_error)?;
            Ok(Box::new(LentScan(scan)) as Box<dyn RadioScan>)
        })
    }

    fn connect(&self, peripheral: &str) -> RadioFuture<'_, Box<dyn RadioLink>> {
        let peripheral = peripheral.to_owned();
        Box::pin(async move {
            let link = self.0.connect(&peripheral).await.map_err(radio_error)?;
            Ok(Box::new(LentLink(link)) as Box<dyn RadioLink>)
        })
    }
}

struct LentScan(Scan);

impl RadioScan for LentScan {
    fn next(&mut self) -> RadioFuture<'_, Sighting> {
        Box::pin(async move {
            let sighting = self.0.next().await.map_err(radio_error)?;
            Ok(Sighting {
                peripheral: sighting.address,
                service_data: sighting.service_data,
            })
        })
    }

    fn stop(self: Box<Self>) -> RadioFuture<'static, ()> {
        Box::pin(async move {
            self.0.stop().await;
            Ok(())
        })
    }
}

struct LentLink(Link);

impl RadioLink for LentLink {
    fn mtu(&self) -> Option<u16> {
        Some(self.0.mtu())
    }

    fn begin(&self, handshake: Vec<u8>) -> RadioFuture<'_, ()> {
        Box::pin(async move { self.0.begin(&handshake).await.map_err(radio_error) })
    }

    fn write(&self, data: Vec<u8>) -> RadioFuture<'_, ()> {
        Box::pin(async move { self.0.write(&data).await.map_err(radio_error) })
    }

    fn subscribe(&self) -> RadioFuture<'_, ()> {
        Box::pin(async move { self.0.subscribe().await.map_err(radio_error) })
    }

    fn indication(&self) -> RadioFuture<'_, Vec<u8>> {
        Box::pin(async move { self.0.indication().await.map_err(radio_error) })
    }

    fn disconnect(self: Box<Self>) -> RadioFuture<'static, ()> {
        Box::pin(async move {
            self.0.disconnect().await;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use matter_rs_ble_proxy::Error;
    use matter_rs_engine::BluetoothFault;
    use matter_rs_engine_rsmatter::ble::RadioError;

    use super::{LentRadios, radio_error};
    use crate::control::protocol::ErrorCode;

    #[test]
    fn a_lost_machine_and_a_missing_one_are_named_apart() {
        assert_eq!(radio_error(Error::ClientLost), RadioError::RadioLost);
        for none in [Error::NoClient, Error::Stopped] {
            assert_eq!(
                radio_error(none),
                RadioError::Unavailable(BluetoothFault::NoRemoteRadio)
            );
        }
        assert_eq!(
            radio_error(Error::Refused {
                command: "start_scan",
                code: String::from("bluetooth_unavailable"),
            }),
            RadioError::Unavailable(BluetoothFault::NoAdapter)
        );
        for refused in [
            Error::Refused {
                command: "connect",
                code: String::from("connection_failed"),
            },
            Error::Timeout { command: "connect" },
            Error::UnknownDevice,
        ] {
            assert!(
                matches!(radio_error(refused.clone()), RadioError::NotConnected(_)),
                "{refused:?}"
            );
        }
        assert_eq!(
            radio_error(Error::NoMatterService),
            RadioError::NoMatterService
        );
        assert_eq!(radio_error(Error::Disconnected), RadioError::Disconnected);
        assert!(matches!(
            radio_error(Error::Timeout {
                command: "write_characteristic"
            }),
            RadioError::Failed(_)
        ));
    }

    #[test]
    fn opening_gives_the_address_once_and_closing_takes_it_back() {
        let radios = LentRadios::new(Some(String::from("wss://matter.example/lab")));
        assert_eq!(radios.status()["open"], false);
        let opened = radios.open(5).expect("opened");
        let path = opened["path"].as_str().expect("a path").to_owned();
        let secret = path
            .strip_prefix("/api/v1/controller/bluetooth/proxy/")
            .expect("the path of the route");
        // 32 random bytes in the alphabet of a path segment.
        assert_eq!(secret.len(), 43);
        assert!(
            secret
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
        assert_eq!(
            opened["url"],
            format!("wss://matter.example/lab{path}").as_str()
        );
        assert_eq!(
            (&opened["minutes"], &opened["valid_s"]),
            (&5.into(), &300.into())
        );
        // The state says that it is open and never under which address.
        let status = radios.status();
        assert_eq!(status["open"], true);
        assert!(status["open_s"].as_u64().is_some_and(|left| left <= 300));
        assert!(!status.to_string().contains(secret));
        assert!(!format!("{radios:?}").contains(secret));
        drop(radios.hub().admit(secret).expect("the secret lets in"));

        // Opening again makes the first address worthless.
        let again = radios.open(5).expect("opened again");
        assert_ne!(again["path"], opened["path"]);
        assert!(radios.hub().admit(secret).is_err());

        let closed = radios.close();
        assert_eq!(closed["was_open"], true);
        assert_eq!(radios.close()["was_open"], false);
        assert_eq!(radios.status()["open"], false);

        // Without a configured address the path is all there is.
        let plain = LentRadios::new(None);
        assert!(plain.open(1).expect("opened")["url"].is_null());
        plain.shut_down();
        assert_eq!(
            plain.open(1).expect_err("stopped").code,
            ErrorCode::Stopping
        );
    }
}
