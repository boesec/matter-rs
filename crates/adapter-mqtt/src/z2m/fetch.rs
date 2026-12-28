//! Reads the retained device list of a `Zigbee2MQTT` instance from the broker of an adapter
//! instance.
//!
//! The connection uses the adapter's configuration: its broker URL, credentials, keep-alive and
//! TLS settings. It is a second client next to the running bridge, so it has a client id of its
//! own and no Last Will: it must neither take the bridge's session over nor publish the
//! bridge's `connected` state. It publishes nothing at all.
//!
//! The retained bridge information is subscribed to only once the device list has arrived, in
//! a subscription of its own. Both are retained with quality of service 0, and a broker may
//! drop such a message instead of queueing it behind others the client has not read yet.
//! Mosquitto 2 was seen to do exactly that: subscribed right after the device list, the bridge
//! information of a real installation (36 KB behind a list of 439 KB) was never delivered,
//! although the subscription was granted; subscribed after the list had been read, or in the
//! same `SUBSCRIBE` packet, it was. Waiting for the list first leaves the broker nothing
//! unsent for this client when it sends the information.

use core::fmt;
use std::time::Duration;

use rumqttc::{AsyncClient, Event, Incoming, Outgoing, QoS, SubscribeReasonCode};
use tokio::time::{Instant, timeout_at};

use super::info::bridge_info_topic;
use crate::adapter::{check_config, connection_options, tls_config};
use crate::config::Config;

/// The largest device list the import accepts. A device takes a few kilobytes; a few hundred
/// devices stay far below this.
const MAX_LIST_BYTES: usize = 32 * 1024 * 1024;

/// How long the clean disconnect may take once the list is there.
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// The least the retained bridge information may take after the device list. The information
/// of a large installation is tens of kilobytes behind a device list of hundreds; on a slow link
/// it can arrive seconds later. The import waits for it until the configured timeout is over,
/// but never shorter than this after the list.
const INFO_GRACE: Duration = Duration::from_millis(1500);

/// Why the device list could not be read. No message carries a credential.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FetchError {
    /// The adapter's configuration is not usable (the URL, TLS, the CA file).
    Config(String),
    /// The connection to the broker failed or was lost.
    Connection {
        /// The broker's host.
        host: String,
        /// What happened.
        reason: String,
    },
    /// The broker's access rules refused the subscription of the device list.
    Refused {
        /// The topic that was refused.
        topic: String,
    },
    /// The broker delivered no device list in time.
    Timeout {
        /// The topic that was read.
        topic: String,
        /// How long the import waited.
        waited: Duration,
    },
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(message) => write!(f, "the adapter's configuration: {message}"),
            Self::Connection { host, reason } => {
                write!(f, "the connection to the broker {host} failed: {reason}")
            }
            Self::Refused { topic } => write!(
                f,
                "the broker's access rules refuse to subscribe `{topic}`; check that this user \
                 may read the topic"
            ),
            Self::Timeout { topic, waited } => write!(
                f,
                "the broker delivered no retained message on `{topic}` within {} s; check the \
                 base topic of Zigbee2MQTT and that this user may read the topic",
                waited.as_secs_f32()
            ),
        }
    }
}

impl core::error::Error for FetchError {}

/// The topic of the device list below a base topic.
#[must_use]
pub fn devices_topic(base_topic: &str) -> String {
    format!("{base_topic}/bridge/devices")
}

/// What the broker retains of a `Zigbee2MQTT` instance for the import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    /// The payload of `<base>/bridge/devices`.
    pub devices: Vec<u8>,
    /// The payload of `<base>/bridge/info`; `None` when the broker delivered none in time after
    /// the device list. The import does not fail for it.
    pub bridge_info: Option<Vec<u8>>,
}

/// Connects to the broker of the adapter instance `instance` with configuration `config`,
/// reads the message on `<base_topic>/bridge/devices` (`Zigbee2MQTT` retains it) and disconnects.
///
/// `config` is the adapter's configuration as the configuration loader hands it out, with the
/// password resolved.
///
/// # Errors
///
/// [`FetchError`] when the configuration is not usable, the broker cannot be reached or
/// refuses the connection or the subscription, or no device list arrives within `wait`.
pub async fn fetch_device_list(
    config: &Config,
    instance: &str,
    base_topic: &str,
    wait: Duration,
) -> Result<Vec<u8>, FetchError> {
    fetch(config, instance, base_topic, wait, false)
        .await
        .map(|fetched| fetched.devices)
}

/// Like [`fetch_device_list`], and also reads the retained `<base_topic>/bridge/info`, which it
/// subscribes to once the device list is there. The device list is required; once it is there,
/// the information may still take until `wait` is over (at least a short grace time after the
/// list), and its absence is no error. The wait ends as soon as both are there.
///
/// # Errors
///
/// As [`fetch_device_list`].
pub async fn fetch_import_data(
    config: &Config,
    instance: &str,
    base_topic: &str,
    wait: Duration,
) -> Result<Fetched, FetchError> {
    fetch(config, instance, base_topic, wait, true).await
}

async fn fetch(
    config: &Config,
    instance: &str,
    base_topic: &str,
    wait: Duration,
    with_info: bool,
) -> Result<Fetched, FetchError> {
    let url = check_config(config).map_err(|error| FetchError::Config(config_message(&error)))?;
    let tls =
        tls_config(config, &url).map_err(|error| FetchError::Config(config_message(&error)))?;
    let client_id = format!("{}-import", config.client_id(instance));
    let mut options = connection_options(config, client_id, &url, tls);
    options.set_max_packet_size(MAX_LIST_BYTES, 64 * 1024);
    let topic = devices_topic(base_topic);
    let info_topic = bridge_info_topic(base_topic);
    let connection = |reason: String| FetchError::Connection {
        host: url.host.clone(),
        reason,
    };

    let (client, mut eventloop) = AsyncClient::new(options, 8);
    let deadline = Instant::now() + wait;
    let mut devices: Option<Vec<u8>> = None;
    let mut bridge_info: Option<Vec<u8>> = None;
    // Set once the device list is there: how long the information may still take.
    let mut info_deadline: Option<Instant> = None;
    // The packet ids of the two subscriptions, to tell their answers apart.
    let mut list_id: Option<u16> = None;
    let mut info_id: Option<u16> = None;
    loop {
        if devices.is_some() && (bridge_info.is_some() || !with_info) {
            break;
        }
        let until = info_deadline.unwrap_or(deadline);
        let Ok(polled) = timeout_at(until, eventloop.poll()).await else {
            if devices.is_some() {
                break;
            }
            return Err(FetchError::Timeout {
                topic,
                waited: wait,
            });
        };
        match polled {
            Ok(Event::Incoming(Incoming::ConnAck(_))) => {
                client
                    .try_subscribe(topic.as_str(), QoS::AtMostOnce)
                    .map_err(|error| connection(error.to_string()))?;
            }
            Ok(Event::Outgoing(Outgoing::Subscribe(id))) => {
                // The list is subscribed first; the information only once it is there.
                if list_id.is_none() {
                    list_id = Some(id);
                } else {
                    info_id = Some(id);
                }
            }
            Ok(Event::Incoming(Incoming::SubAck(ack)))
                if ack.return_codes.contains(&SubscribeReasonCode::Failure) =>
            {
                if list_id == Some(ack.pkid) && devices.is_none() {
                    return Err(FetchError::Refused { topic });
                }
                if info_id == Some(ack.pkid) {
                    log::warn!(
                        "{instance}: the broker's access rules refuse to subscribe \
                         `{info_topic}`; the import goes on without the bridge information"
                    );
                    break;
                }
            }
            Ok(Event::Incoming(Incoming::Publish(publish)))
                if publish.topic == topic && devices.is_none() =>
            {
                devices = Some(publish.payload.to_vec());
                info_deadline = Some(deadline.max(Instant::now() + INFO_GRACE));
                // Only now, so that the broker has nothing left unsent for this client (see the
                // module documentation).
                if with_info {
                    client
                        .try_subscribe(info_topic.as_str(), QoS::AtMostOnce)
                        .map_err(|error| connection(error.to_string()))?;
                }
            }
            Ok(Event::Incoming(Incoming::Publish(publish)))
                if with_info && publish.topic == info_topic =>
            {
                bridge_info = Some(publish.payload.to_vec());
            }
            Ok(_) => {}
            Err(error) => return Err(connection(error.to_string())),
        }
    }
    let Some(devices) = devices else {
        return Err(FetchError::Timeout {
            topic,
            waited: wait,
        });
    };

    // Leave cleanly, so that the broker does not log a lost client. The list is there; a
    // disconnect that fails changes nothing.
    if client.try_disconnect().is_ok() {
        let deadline = Instant::now() + DISCONNECT_TIMEOUT;
        while let Ok(Ok(event)) = timeout_at(deadline, eventloop.poll()).await {
            if matches!(event, Event::Outgoing(Outgoing::Disconnect)) {
                break;
            }
        }
    }
    Ok(Fetched {
        devices,
        bridge_info,
    })
}

/// The message of a configuration error of the adapter contract, without its wrapper.
fn config_message(error: &matter_rs_adapter_api::Error) -> String {
    match error {
        matter_rs_adapter_api::Error::Config(message) => message.clone(),
        other => other.to_string(),
    }
}
