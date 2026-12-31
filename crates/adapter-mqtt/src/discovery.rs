//! Home Assistant discovery for the mirrored nodes: the pure part.
//!
//! With `ha_discovery` on, the instance announces every mirrored node to Home Assistant
//! with one retained *device* discovery message
//! (<https://www.home-assistant.io/integrations/mqtt/#device-discovery-payload>) on
//! `<ha_prefix>/device/<id>/config`. [`document`] builds that message from a node and
//! nothing else, so the same node always gives the same message; the adapter's runner
//! publishes and deletes it.
//!
//! | Kind of the part | Component | What it carries |
//! |---|---|---|
//! | the four lights | `light` | on/off; brightness (`level`, 1 to 254) and colour temperature (mireds) where the part has them |
//! | `on-off-plug-in-unit` | `switch` | on/off |
//! | `contact-sensor` | `binary_sensor`, class `opening` | open when the contact is not closed |
//! | `occupancy-sensor` | `binary_sensor`, class `occupancy` | |
//! | `temperature-sensor`, `humidity-sensor` | `sensor` | hundredths become °C and % |
//! | `pressure-sensor` | `sensor` | hPa as reported |
//! | `light-sensor` | `sensor` | lux, from the logarithmic value of the Illuminance Measurement cluster |
//! | `window-covering` | `cover` | open, close, stop; position and tilt in percent, where 100 is open |
//! | `thermostat` | `climate` | modes by what the part does, setpoints and temperature in °C, what it does right now |
//! | `generic-switch` | device triggers | one per action the part can report |
//!
//! An endpoint that measures electricity adds one `sensor` per reading, whether it is a
//! part or not; the entities of a part stay what they are without them.
//!
//! | Reading | Device class | State class | Unit |
//! |---|---|---|---|
//! | `power` | `power` | `measurement` | W, from mW |
//! | `voltage` | `voltage` | `measurement` | V, from mV |
//! | `current` | `current` | `measurement` | A, from mA |
//! | `energy_imported`, `energy_exported` | `energy` | `total_increasing` | kWh, from mWh |
//!
//! The units are converted in templates: the topics keep the units of the items. Hue,
//! saturation and the colour coordinates of a colour light are not announced: Home
//! Assistant takes a colour as one value on one topic, and the items are separate.
//!
//! # The firmware
//!
//! A device that takes updates over Matter has one `update` entity more. It reads the
//! node's `update` item, and shows a version as its text with its number behind it
//! (`2.1.0 (6650)`): vendors reuse and reorder texts, and Home Assistant compares what it is
//! shown, so two versions must never look the same, nor a newer one older.
//!
//! - **The button names the version.** Home Assistant sends a fixed payload when an update
//!   is installed (`payload_install`). It is the number of the version found, so the message
//!   changes with every finding, and a press on an older message asks for the older version,
//!   which the service refuses. Without an update that can be installed, or with `set`
//!   switched off, there is no command topic and so no button.
//! - **"No information" is not "up to date".** Home Assistant says "up to date" when it knows
//!   two equal versions, and has no way to be told that the newest one is not known any
//!   more. So the entity is unavailable while nobody knows whether there is something newer.
//! - **A failed update is told in `release_summary`**, since the entity has no state for it:
//!   the `failure` of the item, or an empty text.
//! - It does not depend on the node's `reachable`: a device is gone for a while when it
//!   applies its update, and what is known of the update is the service's knowledge.
//!
//! Every other entity is available when the instance is connected (`<name>/connected` is not
//! `0`) and the node is reachable (`.../reachable`).

use matter_rs_adapter_api::controlled::{
    ControlledDevice, ControlledPart, FirmwareUpdate, Meter, Reading,
};
use matter_rs_bridge::{DeviceKind, PartFeature};
use matter_rs_engine::{EndpointId, NodeId};
use serde_json::{Map, Value as Json, json};

use crate::instance::discovery_id;
use crate::nodes::{self, ACTION, REACHABLE, UPDATE};

/// What the messages are made for: the instance and its settings.
#[derive(Debug, Clone, Copy)]
pub struct Instance<'a> {
    /// The instance name, the first level of its topics.
    pub name: &'a str,
    /// Whether status items are `{"val": ...}` objects (`json_payloads`).
    pub json_payloads: bool,
    /// The version of the software, for the origin of the message.
    pub version: &'a str,
}

/// The id of a node's device in Home Assistant: stable for as long as the node exists,
/// whatever its topic name and label become.
#[must_use]
pub fn device_id(instance: &str, node: NodeId) -> String {
    discovery_id(instance, node.raw())
}

/// What the ids of this instance's devices begin with.
#[must_use]
pub fn device_id_prefix(instance: &str) -> String {
    let mut id = device_id(instance, NodeId::new(0));
    id.pop();
    id
}

/// The topic of a node's discovery message.
#[must_use]
pub fn config_topic(prefix: &str, instance: &str, node: NodeId) -> String {
    format!("{prefix}/device/{}/config", device_id(instance, node))
}

/// The device id in a discovery topic of this instance below `prefix`; `None` for any
/// other topic.
#[must_use]
pub fn own_device<'a>(prefix: &str, instance: &str, topic: &'a str) -> Option<&'a str> {
    let id = topic
        .strip_prefix(prefix)?
        .strip_prefix("/device/")?
        .strip_suffix("/config")?;
    let own = device_id_prefix(instance);
    let number = id.strip_prefix(own.as_str())?;
    (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())).then_some(id)
}

struct Builder<'a> {
    instance: Instance<'a>,
    device: &'a ControlledDevice,
    id: String,
    components: Map<String, Json>,
}

impl Builder<'_> {
    fn status(&self, part: &ControlledPart, item: &str) -> String {
        self.status_on(part.endpoint, item)
    }

    fn status_on(&self, endpoint: EndpointId, item: &str) -> String {
        format!(
            "{}/status/{}",
            self.instance.name,
            nodes::part_topic(&self.device.topic, endpoint, item)
        )
    }

    fn set(&self, part: &ControlledPart, item: &str) -> String {
        format!(
            "{}/set/{}",
            self.instance.name,
            nodes::part_topic(&self.device.topic, part.endpoint, item)
        )
    }

    /// The expression for the value of a status item in a template: a boolean, a number,
    /// a structure or null.
    ///
    /// It is null for an empty message as well. That is how a retained item is deleted, and
    /// Home Assistant renders the templates of an entity with it when the item of a node goes
    /// before the entity does; there is no `value_json` then, and reading it is an error in
    /// Home Assistant's log.
    const fn value(&self) -> &'static str {
        if self.instance.json_payloads {
            "(value_json.val if value_json is defined else none)"
        } else {
            "(value_json if value_json is defined else none)"
        }
    }

    fn name(part: &ControlledPart, what: Option<&str>) -> Json {
        Self::labelled(part.label.as_deref(), what)
    }

    fn labelled(label: Option<&str>, what: Option<&str>) -> Json {
        match (label, what) {
            (Some(label), Some(what)) => json!(format!("{label} {what}")),
            (Some(label), None) => json!(label),
            (None, Some(what)) => json!(what),
            // The entity is the device itself.
            (None, None) => Json::Null,
        }
    }

    /// Adds an entity of a part; `what` tells the entities of the part apart.
    fn add(&mut self, part: &ControlledPart, what: &str, mut component: Json) {
        let key = format!("e{}_{what}", part.endpoint.raw());
        component["unique_id"] = json!(format!("{}_{key}", self.id));
        self.components.insert(key, component);
    }

    /// A template that scales a number; null gives no value.
    fn scaled(&self, expression: &str) -> String {
        self.scaled_or(expression, "None")
    }

    /// As [`scaled`](Self::scaled) for the brightness and colour temperature of a light and
    /// the positions of a cover. Home Assistant has no "not known" for these: it reads
    /// `None` as a number and logs an error. It ignores an empty text and keeps the last
    /// value.
    fn scaled_or_nothing(&self, expression: &str) -> String {
        self.scaled_or(expression, "''")
    }

    fn scaled_or(&self, expression: &str, otherwise: &str) -> String {
        format!(
            "{{% set v = {} %}}{{{{ ({expression}) if v is number else {otherwise} }}}}",
            self.value()
        )
    }

    /// A template that turns a boolean into one of two words; null gives no value.
    fn truth(&self, yes: &str, no: &str) -> String {
        format!(
            "{{% set v = {} %}}{{{{ ('{yes}' if v else '{no}') if v is boolean else None }}}}",
            self.value()
        )
    }

    /// A template for an item that is a word; null gives no value.
    fn word(&self) -> String {
        if self.instance.json_payloads {
            format!(
                "{{% set v = {} %}}{{{{ v if v is string else None }}}}",
                self.value()
            )
        } else {
            // Empty when the item was deleted.
            String::from("{{ value if value not in ['', 'null'] else None }}")
        }
    }

    fn switchable(&self, part: &ControlledPart, platform: &str) -> Json {
        json!({
            "platform": platform,
            "name": Self::name(part, None),
            "state_topic": self.status(part, "on_off"),
            // The words of the state are those of the command.
            "state_value_template": self.truth("true", "false"),
            "command_topic": self.set(part, "on_off"),
            "payload_on": "true",
            "payload_off": "false",
        })
    }

    fn light(&mut self, part: &ControlledPart) {
        let mut light = self.switchable(part, "light");
        if nodes::item_of(part, "level").is_some() {
            light["brightness_state_topic"] = json!(self.status(part, "level"));
            light["brightness_value_template"] = json!(self.scaled_or_nothing("v"));
            light["brightness_command_topic"] = json!(self.set(part, "level"));
            light["brightness_scale"] = json!(254);
            // Home Assistant switches the light on before it sends a brightness.
            light["on_command_type"] = json!("first");
        }
        if nodes::item_of(part, "color_temperature").is_some() {
            light["color_temp_state_topic"] = json!(self.status(part, "color_temperature"));
            light["color_temp_value_template"] = json!(self.scaled_or_nothing("v"));
            light["color_temp_command_topic"] = json!(self.set(part, "color_temperature"));
        }
        self.add(part, "light", light);
    }

    fn switch(&mut self, part: &ControlledPart) {
        let mut switch = self.switchable(part, "switch");
        // A switch names its state template differently from a light.
        if let Some(template) = switch
            .as_object_mut()
            .and_then(|object| object.remove("state_value_template"))
        {
            switch["value_template"] = template;
        }
        self.add(part, "switch", switch);
    }

    fn binary_sensor(&mut self, part: &ControlledPart, item: &str, class: &str, on_when: bool) {
        let (on, off) = if on_when {
            ("ON", "OFF")
        } else {
            ("OFF", "ON")
        };
        let sensor = json!({
            "platform": "binary_sensor",
            "name": Self::name(part, None),
            "device_class": class,
            "state_topic": self.status(part, item),
            "value_template": self.truth(on, off),
        });
        self.add(part, item, sensor);
    }

    fn sensor(
        &mut self,
        part: &ControlledPart,
        item: &str,
        class: &str,
        unit: &str,
        expression: &str,
    ) {
        let sensor = json!({
            "platform": "sensor",
            "name": Self::name(part, None),
            "device_class": class,
            "state_class": "measurement",
            "unit_of_measurement": unit,
            "state_topic": self.status(part, item),
            "value_template": self.scaled(expression),
        });
        self.add(part, item, sensor);
    }

    fn cover(&mut self, part: &ControlledPart) {
        let mut cover = json!({
            "platform": "cover",
            "name": Self::name(part, None),
            "command_topic": self.set(part, "command"),
            "payload_open": "open",
            "payload_close": "close",
            "payload_stop": "stop",
        });
        // Matter counts from open (0) to closed (10000), Home Assistant from closed (0) to
        // open (100).
        let percent = self.scaled_or_nothing("(100 - v / 100) | round(0) | int");
        let hundredths = "{{ ((100 - position) * 100) | int }}";
        if nodes::item_of(part, "position").is_some() {
            cover["position_topic"] = json!(self.status(part, "position"));
            cover["position_template"] = json!(percent);
            cover["set_position_topic"] = json!(self.set(part, "position"));
            cover["set_position_template"] = json!(hundredths);
        }
        if nodes::item_of(part, "tilt").is_some() {
            cover["tilt_status_topic"] = json!(self.status(part, "tilt"));
            cover["tilt_status_template"] = json!(percent);
            cover["tilt_command_topic"] = json!(self.set(part, "tilt"));
            cover["tilt_command_template"] = json!("{{ ((100 - tilt_position) * 100) | int }}");
        }
        self.add(part, "cover", cover);
    }

    fn climate(&mut self, part: &ControlledPart) {
        let degrees = self.scaled("(v / 100) | round(2)");
        let hundredths = "{{ (value * 100) | round(0) | int }}";
        let heats = part.has_feature(PartFeature::Heating);
        let cools = part.has_feature(PartFeature::Cooling);
        let mut modes = vec!["off"];
        if heats {
            modes.push("heat");
        }
        if cools {
            modes.push("cool");
        }
        if part.has_feature(PartFeature::AutoMode) {
            modes.push("auto");
        }
        let mut climate = json!({
            "platform": "climate",
            "name": Self::name(part, None),
            "temperature_unit": "C",
            "temp_step": 0.5,
            "modes": modes,
            "mode_state_topic": self.status(part, "system_mode"),
            "mode_state_template": self.word(),
            "mode_command_topic": self.set(part, "system_mode"),
            "current_temperature_topic": self.status(part, "local_temperature"),
            "current_temperature_template": degrees,
        });
        let setpoint = |keys: [&str; 3], item: &str, climate: &mut Json| {
            climate[keys[0]] = json!(self.status(part, item));
            climate[keys[1]] = json!(degrees);
            climate[keys[2]] = json!(self.set(part, item));
        };
        match (heats, cools) {
            (true, true) => {
                setpoint(
                    [
                        "temperature_low_state_topic",
                        "temperature_low_state_template",
                        "temperature_low_command_topic",
                    ],
                    "heating_setpoint",
                    &mut climate,
                );
                climate["temperature_low_command_template"] = json!(hundredths);
                setpoint(
                    [
                        "temperature_high_state_topic",
                        "temperature_high_state_template",
                        "temperature_high_command_topic",
                    ],
                    "cooling_setpoint",
                    &mut climate,
                );
                climate["temperature_high_command_template"] = json!(hundredths);
            }
            (heats, _) => {
                setpoint(
                    [
                        "temperature_state_topic",
                        "temperature_state_template",
                        "temperature_command_topic",
                    ],
                    if heats {
                        "heating_setpoint"
                    } else {
                        "cooling_setpoint"
                    },
                    &mut climate,
                );
                climate["temperature_command_template"] = json!(hundredths);
            }
        }
        if nodes::item_of(part, "running_state").is_some() {
            climate["action_topic"] = json!(self.status(part, "running_state"));
            climate["action_template"] = json!(self.word());
        }
        self.add(part, "climate", climate);
    }

    fn triggers(&mut self, part: &ControlledPart) {
        let mut actions = vec![("press", "button_short_press")];
        if part.has_feature(PartFeature::SwitchLongPress) {
            actions.push(("long-press", "button_long_press"));
            actions.push(("long-release", "button_long_release"));
        }
        if part.has_feature(PartFeature::SwitchMultiPress) {
            actions.push(("multi-press-2", "button_double_press"));
            actions.push(("multi-press-3", "button_triple_press"));
        }
        for (action, kind) in actions {
            let trigger = json!({
                "platform": "device_automation",
                "automation_type": "trigger",
                "topic": self.status(part, ACTION),
                "value_template": self.word(),
                "payload": action,
                "type": kind,
                "subtype": format!("button_{}", part.endpoint.raw()),
            });
            // A trigger is no entity and has no unique id.
            let key = format!(
                "e{}_{}",
                part.endpoint.raw(),
                kind.replacen("button_", "", 1)
            );
            self.components.insert(key, trigger);
        }
    }

    /// The sensors of an endpoint that measures: one per reading. Their keys are the
    /// items of the readings, which no entity of a part has.
    fn meter(&mut self, meter: &Meter) {
        for reading in &meter.readings {
            // The topics keep the units of the clusters, thousandths of the usual ones;
            // an energy is counted in kilowatt hours.
            let (what, class, unit, expression) = match reading {
                Reading::Power => ("Power", "power", "W", "v / 1000"),
                Reading::Voltage => ("Voltage", "voltage", "V", "v / 1000"),
                Reading::Current => ("Current", "current", "A", "v / 1000"),
                Reading::EnergyImported => ("Energy", "energy", "kWh", "v / 1000000"),
                Reading::EnergyExported => ("Energy exported", "energy", "kWh", "v / 1000000"),
                // A reading added later is announced when this table names its sensor.
                _ => continue,
            };
            let item = nodes::reading_item(*reading);
            let key = format!("e{}_{item}", meter.endpoint.raw());
            let sensor = json!({
                "platform": "sensor",
                "name": Self::labelled(meter.label.as_deref(), Some(what)),
                "device_class": class,
                // An energy only grows until the device resets its count.
                "state_class": if reading.is_cumulative() { "total_increasing" } else { "measurement" },
                "unit_of_measurement": unit,
                "state_topic": self.status_on(meter.endpoint, item),
                "value_template": self.scaled(expression),
                "unique_id": format!("{}_{key}", self.id),
            });
            self.components.insert(key, sensor);
        }
    }

    /// The entity of the node's firmware.
    fn firmware(&mut self, update: &FirmwareUpdate) {
        let topic = format!(
            "{}/status/{}",
            self.instance.name,
            nodes::node_topic(&self.device.topic, UPDATE)
        );
        let value = self.value();
        // A member that is not known is left out: Home Assistant refuses a null there. Not
        // every version comes with its text (`newer` and `in_progress` have the number only),
        // and Home Assistant logs a warning for a member that is read and not there. Nothing
        // is rendered when the item was deleted, which Home Assistant takes for no message.
        let state = [
            "{% macro name(v) %}{{ v.version_string ~ ' (' ~ v.version ~ ')' \
             if v.version_string is defined and v.version_string else v.version }}{% endmacro %}",
            &format!("{{% set u = {value} %}}"),
            "{% if u %}{% set r = u.in_progress %}",
            "{% set n = u.found or u.newer or \
             (u.installed if u.availability == 'up-to-date' else none) %}",
            "{% if r and (not n or n.version != r.version) %}\
             {% set n = {'version': r.version} %}{% endif %}",
            // Home Assistant keeps the summary it has when the member is missing, and refuses a
            // null: an empty text is what clears it.
            "{% set s = {'in_progress': r is not none, \
             'update_percentage': r.percent if r else none, \
             'release_summary': u.failure if u.failure is defined and u.failure else ''} %}",
            "{% if u.installed %}\
             {% set s = dict(s, installed_version=name(u.installed)) %}{% endif %}",
            "{% if n %}{% set s = dict(s, latest_version=name(n)) %}{% endif %}",
            "{{ s | to_json }}{% endif %}",
        ]
        .concat();
        let mut entity = json!({
            "platform": "update",
            "name": "Firmware",
            "device_class": "firmware",
            // Home Assistant puts an update beside the settings of a device by itself, but not
            // one that comes over MQTT: without this it stands among what is switched and
            // measured. The same with and without a button, so that it does not move.
            "entity_category": "config",
            "state_topic": topic,
            "value_template": state,
            "availability": [
                self.connected(),
                {
                    "topic": topic,
                    "value_template": format!(
                        "{{% set u = {value} %}}{{{{ 'online' if u and (u.in_progress or \
                         u.availability in ['available', 'up-to-date', 'newer-without-file']) \
                         else 'offline' }}}}"
                    ),
                },
            ],
            "availability_mode": "all",
            "unique_id": format!("{}_{UPDATE}", self.id),
        });
        if let Some(found) = update.availability.found() {
            if let Some(url) = &found.release_notes {
                entity["release_url"] = json!(url);
            }
            if self.device.set_allowed {
                entity["command_topic"] = json!(format!(
                    "{}/set/{}",
                    self.instance.name,
                    nodes::node_topic(&self.device.topic, UPDATE)
                ));
                entity["payload_install"] = json!(found.version.number.to_string());
            }
        }
        self.components.insert(String::from(UPDATE), entity);
    }

    /// The entry of an availability list that says whether the instance is connected.
    fn connected(&self) -> Json {
        json!({
            "topic": format!("{}/connected", self.instance.name),
            "value_template": "{{ 'online' if value | int(0) > 0 else 'offline' }}",
        })
    }

    fn part(&mut self, part: &ControlledPart) {
        match part.kind {
            DeviceKind::OnOffLight
            | DeviceKind::DimmableLight
            | DeviceKind::ColorTemperatureLight
            | DeviceKind::ExtendedColorLight => self.light(part),
            DeviceKind::OnOffPlugInUnit => self.switch(part),
            // The contact is closed when the state is true: the opening is then not open.
            DeviceKind::ContactSensor => self.binary_sensor(part, "state", "opening", false),
            DeviceKind::OccupancySensor => {
                self.binary_sensor(part, "occupancy", "occupancy", true);
            }
            DeviceKind::TemperatureSensor => {
                self.sensor(
                    part,
                    "temperature",
                    "temperature",
                    "°C",
                    "(v / 100) | round(2)",
                );
            }
            DeviceKind::HumiditySensor => {
                self.sensor(part, "humidity", "humidity", "%", "(v / 100) | round(2)");
            }
            DeviceKind::PressureSensor => self.sensor(part, "pressure", "pressure", "hPa", "v"),
            // 10000 x log10(lux) + 1; 0 says that it is too dark to measure.
            DeviceKind::LightSensor => self.sensor(
                part,
                "illuminance",
                "illuminance",
                "lx",
                "(10 ** ((v - 1) / 10000)) | round(1) if v > 0 else 0",
            ),
            DeviceKind::WindowCovering => self.cover(part),
            DeviceKind::Thermostat => self.climate(part),
            DeviceKind::GenericSwitch => self.triggers(part),
            // A kind added later is announced when this table names its component.
            _ => {}
        }
    }
}

/// The discovery message of a node with what is known of its firmware: `None` for a node
/// that is not mirrored or has neither a part nor a reading nor a firmware to announce,
/// whose message is then deleted.
#[must_use]
pub fn document(
    instance: Instance<'_>,
    device: &ControlledDevice,
    update: Option<&FirmwareUpdate>,
) -> Option<Json> {
    if !device.mirrored {
        return None;
    }
    let mut builder = Builder {
        instance,
        device,
        id: device_id(instance.name, device.node),
        components: Map::new(),
    };
    for part in &device.parts {
        builder.part(part);
    }
    for meter in &device.meters {
        builder.meter(meter);
    }
    if let Some(update) = update {
        builder.firmware(update);
    }
    if builder.components.is_empty() {
        return None;
    }
    let reachable = format!(
        "{}/status/{}",
        instance.name,
        nodes::node_topic(&device.topic, REACHABLE)
    );
    Some(json!({
        "device": {
            "identifiers": [builder.id],
            "name": device.name,
        },
        "origin": {
            "name": "matter-rs",
            "sw_version": instance.version,
            "support_url": "https://github.com/boesec/matter-rs",
        },
        "availability": [
            builder.connected(),
            {
                "topic": reachable,
                "value_template": format!(
                    "{{{{ 'online' if {} is true else 'offline' }}}}",
                    builder.value()
                ),
            },
        ],
        "availability_mode": "all",
        "components": builder.components,
    }))
}
