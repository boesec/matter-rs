//! Import of the devices of a [Zigbee2MQTT](https://www.zigbee2mqtt.io) instance.
//!
//! `Zigbee2MQTT` publishes the list of its devices, retained, on `<base>/bridge/devices`. Each
//! entry says what the device *exposes*: a light with a brightness, a switch, a temperature.
//! The import turns that list into `[devices.<id>]` tables for a devices file:
//!
//! 1. [`fetch_device_list`] reads the list from the broker of an adapter instance.
//!    [`parse_bridge_info`] reads, from `<base>/bridge/info`, whether `Zigbee2MQTT` publishes the
//!    availability of its devices; the import writes the device-level availability topic only
//!    unless that is off.
//! 2. [`parse_device_list`] reads it tolerantly: only a payload that is no JSON array fails.
//!    [`read_device_options`] adds what the bridge information says about each device: which
//!    way its cover counts its position.
//! 3. [`map_device`] maps the exposes of a device to a device kind (or the parts of a composed
//!    device) and a [`Mapping`](crate::Mapping) with the transforms the adapter has. What does
//!    not map is left out and named; nothing is guessed.
//! 4. [`plan_import`] compares the result with the devices file as it is and returns the text
//!    to append and an [`ImportReport`]. It only ever adds tables: the file is edited by hand
//!    and stays the truth.
//!
//! The id of an imported device is [`ID_PREFIX`] followed by its IEEE address, so that a device
//! keeps its id (and with it its place on the bridge) when it is renamed in `Zigbee2MQTT`.
//!
//! The format of the device list is described in the `Zigbee2MQTT` documentation:
//! <https://www.zigbee2mqtt.io/guide/usage/mqtt_topics_and_messages.html#zigbee2mqtt-bridge-devices>
//! and <https://www.zigbee2mqtt.io/guide/usage/exposes.html>.

mod fetch;
mod info;
mod map;
mod merge;
mod parse;
mod render;

pub use fetch::{FetchError, Fetched, devices_topic, fetch_device_list, fetch_import_data};
pub use info::{AvailabilitySetting, bridge_info_topic, parse_bridge_info, read_device_options};
pub use map::{
    ID_PREFIX, ImportOptions, ImportedDevice, ImportedPart, Mapped, NotImported, device_id,
    map_device,
};
pub use merge::{Entry, ImportPlan, ImportReport, MergeError, plan_import};
pub use parse::{Definition, Device, Expose, ListError, parse_device_list};
pub use render::{file_header, render_device};
