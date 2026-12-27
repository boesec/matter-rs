//! The reverse mapping: a Matter device of the controller in the terms of the bridge.
//!
//! The bridge maps a device kind to the clusters a Matter controller sees. This module goes
//! the other way for the devices the product controls itself: from the structure a device
//! reports to parts with a [`DeviceKind`], from its attribute reports to values of
//! [`Attribute`]s, from its Switch events to [`DeviceEvent`]s, and from a [`DeviceCommand`]
//! back to the command or the write the device takes. Everything here is a pure function;
//! nothing does input or output.
//!
//! # Parts
//!
//! An endpoint is a part when its device type list names the device type of one of the
//! bridge's kinds and the endpoint serves the clusters that kind needs. Where it names
//! several (a colour light also lists the dimmable light it is a superset of), the most
//! capable kind is taken; an endpoint is one part. What the part can do beyond the least
//! of its kind follows from the feature maps of its clusters:
//!
//! | Kind | Feature of the part | When |
//! |---|---|---|
//! | window covering | `LiftPosition` | Window Covering feature `PositionAwareLift` |
//! | | `TiltPosition` | features `Tilt` and `PositionAwareTilt` |
//! | | `MovementReports` | the device has `OperationalStatus` |
//! | thermostat | `Heating`, `SystemModeHeat` | Thermostat feature `Heating` |
//! | | `Cooling`, `SystemModeCool` | feature `Cooling` |
//! | | `AutoMode` | feature `AutoMode` with both of the above |
//! | | `RunningState` | the device has `ThermostatRunningState` |
//! | | `SystemModeOff` | always: a device that cannot be switched off refuses the write |
//! | generic switch | `SwitchRelease` | Switch feature `MomentarySwitchRelease` |
//! | | `SwitchLongPress`, `SwitchMultiPress` | their Switch features, with the release |
//!
//! Every other endpoint is listed as not exposed ([`NotExposed`]) with its device types and
//! the reason: it carries the structure of the node (root, aggregator, power source), it is
//! a device type the bridge has no kind for, or it is one the bridge cannot serve (a
//! latching switch, a thermostat that neither heats nor cools).
//!
//! A part whose endpoint also lists the Electrical Sensor (a plug that measures) says so
//! in [`ControlledPart::electrical`]; see [`electrical`](super::electrical). That is no
//! feature of its kind and none of its typed attributes.
//!
//! # Values
//!
//! The values are the device's, in the units of its clusters, which are the units of the
//! bridge. Two things are not the device's own attribute. A thermostat that does not serve
//! the absolute limits of a setpoint is read from its `Min`/`MaxHeatSetpointLimit` (and the
//! cooling ones) instead, and where it has neither, from the default the Thermostat cluster
//! names for the absent attribute ([`Source::Specification`]). Nothing else is ever filled
//! in: a value the device did not report is absent.
//!
//! The ids are those of the Matter 1.6 data model
//! (<https://github.com/project-chip/connectedhomeip>, `data_model/1.6`): the device types
//! in `device_types/*.xml`, clusters, commands and events in `clusters/*.xml`.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;

use matter_rs_bridge::ids::{
    boolean_state, color_control, identify, illuminance_measurement, level_control,
    occupancy_sensing, on_off, pressure_measurement, relative_humidity_measurement, switch,
    temperature_measurement, thermostat, window_covering,
};
use matter_rs_bridge::{
    Attribute, DeviceCommand, DeviceEvent, DeviceKind, PartFeature, SystemMode,
};
use matter_rs_controller::NodeStructure;
use matter_rs_controller::registry::EndpointStructure;
use matter_rs_engine::{
    AttributeId, ClusterId, CommandId, DeviceType, DeviceTypeId, EndpointId, EventId, Value,
};

use super::electrical::Electrical;
use super::{ControlRequest, ControlledSet, SetError};

/// The Bridged Device Basic Information cluster, whose `NodeLabel` names a bridged device.
const BRIDGED_DEVICE_BASIC_INFORMATION: ClusterId = ClusterId::new(0x0039);
/// `NodeLabel` of the Basic Information clusters.
const NODE_LABEL: AttributeId = AttributeId::new(0x0005);
/// The Descriptor cluster.
const DESCRIPTOR: ClusterId = ClusterId::new(0x001D);
/// `TagList` of the Descriptor cluster.
const TAG_LIST: AttributeId = AttributeId::new(0x0004);
/// The field of a semantic tag that holds its label.
const TAG_LABEL: u64 = 3;

/// The device types that carry the structure of a node and are never a device of their
/// own: root node, power source, the two OTA types, aggregator, bridged node.
const STRUCTURAL_TYPES: [u32; 6] = [0x0016, 0x0011, 0x0012, 0x0014, 0x000E, 0x0013];

/// The kinds in the order they are preferred when an endpoint names several device types:
/// the most capable light first.
const PREFERENCE: [DeviceKind; 14] = [
    DeviceKind::ExtendedColorLight,
    DeviceKind::ColorTemperatureLight,
    DeviceKind::DimmableLight,
    DeviceKind::OnOffLight,
    DeviceKind::OnOffPlugInUnit,
    DeviceKind::Thermostat,
    DeviceKind::WindowCovering,
    DeviceKind::GenericSwitch,
    DeviceKind::ContactSensor,
    DeviceKind::OccupancySensor,
    DeviceKind::TemperatureSensor,
    DeviceKind::HumiditySensor,
    DeviceKind::PressureSensor,
    DeviceKind::LightSensor,
];

/// Where the value of an attribute of a part comes from.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// The device's attribute with this id, in the cluster of the part's attribute. For
    /// nearly every attribute that is the attribute itself.
    Device(AttributeId),
    /// The device does not have the attribute: the default the cluster specification names
    /// for it.
    Specification(Value),
}

/// One attribute of a part with where its value comes from.
#[derive(Debug, Clone, PartialEq)]
pub struct PartAttribute {
    /// The attribute, in the bridge's terms.
    pub attribute: Attribute,
    /// Where its value comes from.
    pub source: Source,
}

/// One part of a controlled device: an endpoint with a device kind of the bridge.
#[derive(Debug, Clone, PartialEq)]
pub struct ControlledPart {
    /// The endpoint of the device.
    pub endpoint: EndpointId,
    /// The kind.
    pub kind: DeviceKind,
    /// What the part can do beyond the least of its kind.
    pub features: Vec<PartFeature>,
    /// The label of the part, where the device gives one: the name of a bridged device, the
    /// label of a semantic tag, or both.
    pub label: Option<String>,
    /// The attributes of the kind the device serves on this endpoint.
    pub attributes: Vec<PartAttribute>,
    /// Whether the part is bridged on to the fabrics the product's node is paired with.
    pub bridged: bool,
    /// What the part has of the Electrical Sensor: the clusters of a plug that measures,
    /// which a part that is bridged on passes on; see [`electrical`](super::electrical).
    pub electrical: Electrical,
}

/// Why an endpoint of a controlled device is no part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NotExposedReason {
    /// The endpoint carries the structure of the node: root, aggregator, bridged node,
    /// power source.
    Structure,
    /// None of its device types is a kind the bridge has.
    NoKind,
    /// It names a kind, and the bridge cannot serve this device as one; the text says why.
    Unsupported(&'static str),
}

impl NotExposedReason {
    /// The reason as a sentence fragment for the operator.
    #[must_use]
    pub const fn text(self) -> &'static str {
        match self {
            Self::Structure => "structure of the node",
            Self::NoKind => "no device kind for these device types",
            Self::Unsupported(why) => why,
        }
    }
}

/// An endpoint of a controlled device that is no part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotExposed {
    /// The endpoint.
    pub endpoint: EndpointId,
    /// Its device types, as the device lists them.
    pub device_types: Vec<DeviceType>,
    /// Why it is no part.
    pub reason: NotExposedReason,
}

/// The kind whose device type has this id.
#[must_use]
pub fn kind_of(device_type: DeviceTypeId) -> Option<DeviceKind> {
    DeviceKind::ALL
        .into_iter()
        .find(|kind| kind.device_type().id == device_type)
}

/// No cluster has this id: a kind this table does not know is no part.
const NO_CLUSTER: ClusterId = ClusterId::new(u32::MAX);

/// The clusters an endpoint must serve to be a part of this kind.
fn clusters_of(kind: DeviceKind) -> &'static [ClusterId] {
    match kind {
        DeviceKind::OnOffLight | DeviceKind::OnOffPlugInUnit => &[on_off::CLUSTER],
        DeviceKind::DimmableLight => &[on_off::CLUSTER, level_control::CLUSTER],
        DeviceKind::ColorTemperatureLight | DeviceKind::ExtendedColorLight => &[
            on_off::CLUSTER,
            level_control::CLUSTER,
            color_control::CLUSTER,
        ],
        DeviceKind::ContactSensor => &[boolean_state::CLUSTER],
        DeviceKind::TemperatureSensor => &[temperature_measurement::CLUSTER],
        DeviceKind::HumiditySensor => &[relative_humidity_measurement::CLUSTER],
        DeviceKind::PressureSensor => &[pressure_measurement::CLUSTER],
        DeviceKind::LightSensor => &[illuminance_measurement::CLUSTER],
        DeviceKind::OccupancySensor => &[occupancy_sensing::CLUSTER],
        DeviceKind::GenericSwitch => &[switch::CLUSTER],
        DeviceKind::WindowCovering => &[window_covering::CLUSTER],
        DeviceKind::Thermostat => &[thermostat::CLUSTER],
        // A kind added later is mapped when this table names its clusters.
        _ => &[NO_CLUSTER],
    }
}

fn feature_map(endpoint: &EndpointStructure, cluster: ClusterId) -> u32 {
    endpoint
        .clusters
        .get(&cluster)
        .and_then(|cluster| cluster.feature_map)
        .unwrap_or(0)
}

fn has_attribute(endpoint: &EndpointStructure, cluster: ClusterId, attribute: AttributeId) -> bool {
    endpoint
        .clusters
        .get(&cluster)
        .is_some_and(|cluster| cluster.attributes.contains(&attribute))
}

/// The features of a part of `kind` on `endpoint`, or why the bridge cannot serve it.
fn features_of(
    kind: DeviceKind,
    endpoint: &EndpointStructure,
) -> Result<Vec<PartFeature>, &'static str> {
    let mut features = Vec::new();
    match kind {
        DeviceKind::WindowCovering => {
            let map = feature_map(endpoint, window_covering::CLUSTER);
            if map & window_covering::FEATURE_POSITION_AWARE_LIFT != 0 {
                features.push(PartFeature::LiftPosition);
            }
            if map & window_covering::FEATURE_TILT != 0
                && map & window_covering::FEATURE_POSITION_AWARE_TILT != 0
            {
                features.push(PartFeature::TiltPosition);
            }
            if has_attribute(
                endpoint,
                window_covering::CLUSTER,
                window_covering::OPERATIONAL_STATUS,
            ) {
                features.push(PartFeature::MovementReports);
            }
        }
        DeviceKind::Thermostat => {
            let map = feature_map(endpoint, thermostat::CLUSTER);
            let heating = map & thermostat::FEATURE_HEATING != 0;
            let cooling = map & thermostat::FEATURE_COOLING != 0;
            if !heating && !cooling {
                return Err("a thermostat that neither heats nor cools");
            }
            if heating {
                features.push(PartFeature::Heating);
            }
            if cooling {
                features.push(PartFeature::Cooling);
            }
            if heating && cooling && map & thermostat::FEATURE_AUTO_MODE != 0 {
                features.push(PartFeature::AutoMode);
            }
            if has_attribute(
                endpoint,
                thermostat::CLUSTER,
                Attribute::ThermostatRunningState.path().1,
            ) {
                features.push(PartFeature::RunningState);
            }
            features.push(PartFeature::SystemModeOff);
            if heating {
                features.push(PartFeature::SystemModeHeat);
            }
            if cooling {
                features.push(PartFeature::SystemModeCool);
            }
        }
        DeviceKind::GenericSwitch => {
            let map = feature_map(endpoint, switch::CLUSTER);
            if map & switch::FEATURE_MOMENTARY == 0 {
                return Err("a latching switch: the bridge's switch is a momentary one");
            }
            if map & switch::FEATURE_MOMENTARY_RELEASE != 0 {
                features.push(PartFeature::SwitchRelease);
                if map & switch::FEATURE_MOMENTARY_LONG_PRESS != 0 {
                    features.push(PartFeature::SwitchLongPress);
                }
                if map & switch::FEATURE_MOMENTARY_MULTI_PRESS != 0 {
                    features.push(PartFeature::SwitchMultiPress);
                }
            }
        }
        _ => {}
    }
    Ok(features)
}

/// The limits of a thermostat's setpoints: the absolute limit, the attribute read in its
/// place when the device does not serve it, and the default of the specification
/// (hundredths of a degree Celsius).
const SETPOINT_LIMITS: [(Attribute, AttributeId, i16); 4] = [
    (
        Attribute::AbsMinHeatSetpointLimit,
        thermostat::MIN_HEAT_SETPOINT_LIMIT,
        700,
    ),
    (
        Attribute::AbsMaxHeatSetpointLimit,
        thermostat::MAX_HEAT_SETPOINT_LIMIT,
        3000,
    ),
    (
        Attribute::AbsMinCoolSetpointLimit,
        thermostat::MIN_COOL_SETPOINT_LIMIT,
        1600,
    ),
    (
        Attribute::AbsMaxCoolSetpointLimit,
        thermostat::MAX_COOL_SETPOINT_LIMIT,
        3200,
    ),
];

/// The attributes of a part of `kind` with `features` that `endpoint` serves.
fn attributes_of(
    kind: DeviceKind,
    features: &[PartFeature],
    endpoint: &EndpointStructure,
) -> Vec<PartAttribute> {
    kind.attributes_with(features)
        .into_iter()
        .filter_map(|attribute| {
            let (cluster, id) = attribute.path();
            if has_attribute(endpoint, cluster, id) {
                return Some(PartAttribute {
                    attribute,
                    source: Source::Device(id),
                });
            }
            let (_, stand_in, default) = SETPOINT_LIMITS
                .iter()
                .find(|(limit, _, _)| *limit == attribute)?;
            Some(PartAttribute {
                attribute,
                source: if has_attribute(endpoint, cluster, *stand_in) {
                    Source::Device(*stand_in)
                } else {
                    Source::Specification(Value::I16(*default))
                },
            })
        })
        .collect()
}

fn text(value: Option<&Value>) -> Option<&str> {
    match value {
        Some(Value::Utf8(text)) if !text.trim().is_empty() => Some(text.trim()),
        _ => None,
    }
}

/// The label of the first semantic tag of an endpoint that has one.
fn tag_label(value: Option<&Value>) -> Option<&str> {
    let Some(Value::List(tags)) = value else {
        return None;
    };
    tags.iter().find_map(|tag| {
        let Value::Struct(fields) = tag else {
            return None;
        };
        text(
            fields
                .iter()
                .find(|(field, _)| *field == TAG_LABEL)
                .map(|(_, value)| value),
        )
    })
}

/// The label of a part: the name of the bridged device the endpoint is or belongs to, and
/// the label of the endpoint's semantic tag.
pub(super) fn label_of<'v>(
    structure: &NodeStructure,
    endpoint: EndpointId,
    value: &impl Fn(EndpointId, ClusterId, AttributeId) -> Option<&'v Value>,
) -> Option<String> {
    let name = |endpoint| {
        text(value(
            endpoint,
            BRIDGED_DEVICE_BASIC_INFORMATION,
            NODE_LABEL,
        ))
    };
    let device = name(endpoint).or_else(|| {
        // The parent of a part of a composed device: an endpoint other than the root that
        // lists this one and has a name.
        structure
            .endpoints
            .iter()
            .filter(|(id, parent)| id.raw() != 0 && parent.parts.contains(&endpoint))
            .find_map(|(id, _)| name(*id))
    });
    let tag = tag_label(value(endpoint, DESCRIPTOR, TAG_LIST));
    match (device, tag) {
        (Some(device), Some(tag)) => Some(alloc::format!("{device} {tag}")),
        (Some(label), None) | (None, Some(label)) => Some(String::from(label)),
        (None, None) => None,
    }
}

/// The parts of a node and the endpoints that are none, each in ascending order of the
/// endpoints. `value` looks up what the node reported; it is asked for labels only.
///
/// No part is [`bridged`](ControlledPart::bridged): the host says which are.
pub fn describe<'v>(
    structure: &NodeStructure,
    value: impl Fn(EndpointId, ClusterId, AttributeId) -> Option<&'v Value>,
) -> (Vec<ControlledPart>, Vec<NotExposed>) {
    let mut parts = Vec::new();
    let mut not_exposed = Vec::new();
    for (id, endpoint) in &structure.endpoints {
        let named: Vec<DeviceKind> = PREFERENCE
            .into_iter()
            .filter(|kind| {
                endpoint
                    .device_types
                    .iter()
                    .any(|listed| listed.id == kind.device_type().id)
            })
            .collect();
        let mut refuse = |reason| {
            not_exposed.push(NotExposed {
                endpoint: *id,
                device_types: endpoint.device_types.clone(),
                reason,
            });
        };
        if named.is_empty() {
            let structural = endpoint
                .device_types
                .iter()
                .all(|listed| STRUCTURAL_TYPES.contains(&listed.id.raw()));
            refuse(if structural {
                NotExposedReason::Structure
            } else {
                NotExposedReason::NoKind
            });
            continue;
        }
        let served = named.into_iter().find(|kind| {
            clusters_of(*kind)
                .iter()
                .all(|cluster| endpoint.clusters.contains_key(cluster))
        });
        let Some(kind) = served else {
            refuse(NotExposedReason::Unsupported(
                "the endpoint does not serve the clusters of its device type",
            ));
            continue;
        };
        match features_of(kind, endpoint) {
            Ok(features) => {
                let attributes = attributes_of(kind, &features, endpoint);
                parts.push(ControlledPart {
                    endpoint: *id,
                    kind,
                    features,
                    label: label_of(structure, *id, &value),
                    attributes,
                    bridged: false,
                    electrical: Electrical::None,
                });
            }
            Err(why) => refuse(NotExposedReason::Unsupported(why)),
        }
    }
    // What a part measures is said of its own endpoint here, so whether it is the only
    // part decides what can be said.
    let alone = parts.len() == 1;
    for part in &mut parts {
        part.electrical = Electrical::of(structure, part.endpoint, alone);
    }
    (parts, not_exposed)
}

impl ControlledPart {
    /// Whether the part has the feature.
    #[must_use]
    pub fn has_feature(&self, feature: PartFeature) -> bool {
        self.features.contains(&feature)
    }

    /// Whether the device serves the attribute on this part.
    #[must_use]
    pub fn has_attribute(&self, attribute: Attribute) -> bool {
        self.attributes
            .iter()
            .any(|entry| entry.attribute == attribute)
    }

    /// The value of an attribute of the part, from what the device reported: `value` looks
    /// a reported value of the part's endpoint up by cluster and attribute. `None` when
    /// the part does not have the attribute or the device has not reported it.
    pub fn value<'v>(
        &self,
        attribute: Attribute,
        value: impl Fn(ClusterId, AttributeId) -> Option<&'v Value>,
    ) -> Option<Value> {
        let entry = self
            .attributes
            .iter()
            .find(|entry| entry.attribute == attribute)?;
        match &entry.source {
            Source::Device(id) => value(attribute.path().0, *id).cloned(),
            Source::Specification(default) => Some(default.clone()),
        }
    }

    /// The attributes of the part whose value is read from the device's attribute
    /// `attribute` of `cluster`: the ones to look at again when the device reports it.
    pub fn attributes_from(
        &self,
        cluster: ClusterId,
        attribute: AttributeId,
    ) -> impl Iterator<Item = Attribute> + '_ {
        self.attributes
            .iter()
            .filter(move |entry| {
                entry.attribute.path().0 == cluster && entry.source == Source::Device(attribute)
            })
            .map(|entry| entry.attribute)
    }

    /// The event of the bridge that an event of the device is: the presses of a generic
    /// switch. `None` for every other event, and for one whose fields are not those of the
    /// Switch cluster.
    #[must_use]
    pub fn event(
        &self,
        cluster: ClusterId,
        event: EventId,
        payload: &Value,
    ) -> Option<DeviceEvent> {
        if self.kind != DeviceKind::GenericSwitch || cluster != switch::CLUSTER {
            return None;
        }
        let Value::Struct(fields) = payload else {
            return None;
        };
        let field = |tag: u64| {
            fields
                .iter()
                .find(|(of, _)| *of == tag)
                .and_then(|(_, value)| u8::try_from(value.clone()).ok())
        };
        let position = field(0)?;
        Some(if event == switch::INITIAL_PRESS {
            DeviceEvent::InitialPress { position }
        } else if event == switch::LONG_PRESS {
            DeviceEvent::LongPress { position }
        } else if event == switch::SHORT_RELEASE {
            DeviceEvent::ShortRelease {
                previous_position: position,
            }
        } else if event == switch::LONG_RELEASE {
            DeviceEvent::LongRelease {
                previous_position: position,
            }
        } else if event == switch::MULTI_PRESS_ONGOING {
            DeviceEvent::MultiPressOngoing {
                position,
                count: field(1)?,
            }
        } else if event == switch::MULTI_PRESS_COMPLETE {
            DeviceEvent::MultiPressComplete {
                previous_position: position,
                count: field(1)?,
            }
        } else {
            return None;
        })
    }

    /// What a button did, when an event of the part completes a gesture; see
    /// [`SwitchAction`].
    #[must_use]
    pub fn action(&self, event: &DeviceEvent) -> Option<SwitchAction> {
        switch_action(&self.features, event)
    }

    /// The command that sets a value of the part from the outside. `current` looks up the
    /// value an attribute of the part has now ([`value`](Self::value)); it is asked for the
    /// other coordinate when one coordinate of a colour is set.
    ///
    /// # Errors
    ///
    /// [`SetError::Unsupported`] for something the part cannot be told,
    /// [`SetError::Invalid`] for a value the attribute does not take.
    pub fn command_for(
        &self,
        set: &ControlledSet,
        current: impl Fn(Attribute) -> Option<Value>,
    ) -> Result<DeviceCommand, SetError> {
        let (attribute, value) = match set {
            ControlledSet::Value { attribute, value } => (*attribute, value),
            covering => {
                if self.kind != DeviceKind::WindowCovering {
                    return Err(SetError::Unsupported("the part is no window covering"));
                }
                return Ok(match covering {
                    ControlledSet::Open => DeviceCommand::OpenCovering,
                    ControlledSet::Close => DeviceCommand::CloseCovering,
                    _ => DeviceCommand::StopCovering,
                });
            }
        };
        if !self.has_attribute(attribute) {
            return Err(SetError::Unsupported("the part does not have the item"));
        }
        let invalid = |what: &'static str| SetError::Invalid(String::from(what));
        let byte = || u8::try_from(value.clone()).map_err(|_| invalid("expected 0 to 255"));
        let word = || u16::try_from(value.clone()).map_err(|_| invalid("expected 0 to 65535"));
        let temperature =
            || i16::try_from(value.clone()).map_err(|_| invalid("expected -32768 to 32767"));
        let coordinate = |other: Attribute| {
            current(other)
                .and_then(|value| u16::try_from(value).ok())
                .ok_or(SetError::Unsupported(
                    "the other coordinate of the colour is not known yet",
                ))
        };
        Ok(match attribute {
            Attribute::OnOff => DeviceCommand::SetOnOff {
                on: bool::try_from(value.clone()).map_err(|_| invalid("expected a boolean"))?,
            },
            // With on/off: a light ignores a plain level while it is off, and whoever sets a
            // level wants to see it.
            Attribute::CurrentLevel => DeviceCommand::SetLevel {
                level: byte()?,
                transition: None,
                on_off: Some(true),
            },
            Attribute::ColorTemperatureMireds => DeviceCommand::SetColorTemperature {
                mireds: word()?,
                transition: None,
            },
            Attribute::CurrentHue => DeviceCommand::SetHue {
                hue: byte()?,
                transition: None,
            },
            Attribute::CurrentSaturation => DeviceCommand::SetSaturation {
                saturation: byte()?,
                transition: None,
            },
            Attribute::CurrentX => DeviceCommand::SetColorXy {
                x: word()?,
                y: coordinate(Attribute::CurrentY)?,
                transition: None,
            },
            Attribute::CurrentY => DeviceCommand::SetColorXy {
                x: coordinate(Attribute::CurrentX)?,
                y: word()?,
                transition: None,
            },
            Attribute::LiftPosition => DeviceCommand::SetLiftPosition {
                percent100ths: word()?,
            },
            Attribute::TiltPosition => DeviceCommand::SetTiltPosition {
                percent100ths: word()?,
            },
            Attribute::OccupiedHeatingSetpoint => DeviceCommand::SetHeatingSetpoint {
                temperature: temperature()?,
            },
            Attribute::OccupiedCoolingSetpoint => DeviceCommand::SetCoolingSetpoint {
                temperature: temperature()?,
            },
            Attribute::SystemMode => DeviceCommand::SetSystemMode {
                mode: SystemMode::from_value(byte()?)
                    .ok_or_else(|| invalid("no system mode a controller can set"))?,
            },
            _ => return Err(SetError::Unsupported("the item cannot be set")),
        })
    }

    /// What the device is asked to do for a command of the bridge: the commands to invoke
    /// and the attributes to write, in order.
    ///
    /// # Errors
    ///
    /// [`SetError::Unsupported`] for a command that is not one for the device: a command of
    /// another kind, and the ones the bridge serves itself (a rename, a write of one of the
    /// bridge's own attributes, the escapes of extra clusters).
    pub fn requests(&self, command: &DeviceCommand) -> Result<Vec<ControlRequest>, SetError> {
        let endpoint = self.endpoint;
        let needs = |cluster: ClusterId| {
            if clusters_of(self.kind).contains(&cluster) {
                Ok(())
            } else {
                Err(SetError::Unsupported(
                    "the command is not one of the part's kind",
                ))
            }
        };
        let invoke = |cluster: ClusterId, command: CommandId, fields: Vec<(u64, Value)>| {
            needs(cluster).map(|()| {
                vec![ControlRequest::Invoke {
                    endpoint,
                    cluster,
                    command,
                    fields: if fields.is_empty() {
                        Value::Null
                    } else {
                        Value::Struct(fields)
                    },
                }]
            })
        };
        let write = |attribute: Attribute, value: Value| {
            let (cluster, id) = attribute.path();
            needs(cluster).map(|()| {
                vec![ControlRequest::Write {
                    endpoint,
                    cluster,
                    attribute: id,
                    value,
                }]
            })
        };
        // The two option fields every command of the Level Control and Color Control
        // clusters ends with: no option is overridden, the device's own apply.
        let options = |first: u64| [(first, Value::U8(0)), (first + 1, Value::U8(0))];
        match command {
            DeviceCommand::SetOnOff { on } => invoke(
                on_off::CLUSTER,
                if *on { on_off::ON } else { on_off::OFF },
                Vec::new(),
            ),
            DeviceCommand::SetLevel {
                level,
                transition,
                on_off,
            } => {
                let mut fields = vec![
                    (0, Value::U8(*level)),
                    (1, transition.map_or(Value::Null, |t| Value::U16(tenths(t)))),
                ];
                fields.extend(options(2));
                invoke(
                    level_control::CLUSTER,
                    if on_off.is_some() {
                        level_control::MOVE_TO_LEVEL_WITH_ON_OFF
                    } else {
                        level_control::MOVE_TO_LEVEL
                    },
                    fields,
                )
            }
            DeviceCommand::SetColorTemperature { mireds, transition } => {
                let mut fields = vec![
                    (0, Value::U16(*mireds)),
                    (1, Value::U16(transition.map_or(0, tenths))),
                ];
                fields.extend(options(2));
                invoke(
                    color_control::CLUSTER,
                    color_control::MOVE_TO_COLOR_TEMPERATURE,
                    fields,
                )
            }
            DeviceCommand::SetHue { hue, transition } => {
                let mut fields = vec![
                    (0, Value::U8(*hue)),
                    // The direction: the shortest way round.
                    (1, Value::U8(0)),
                    (2, Value::U16(transition.map_or(0, tenths))),
                ];
                fields.extend(options(3));
                invoke(color_control::CLUSTER, color_control::MOVE_TO_HUE, fields)
            }
            DeviceCommand::SetSaturation {
                saturation,
                transition,
            } => {
                let mut fields = vec![
                    (0, Value::U8(*saturation)),
                    (1, Value::U16(transition.map_or(0, tenths))),
                ];
                fields.extend(options(2));
                invoke(
                    color_control::CLUSTER,
                    color_control::MOVE_TO_SATURATION,
                    fields,
                )
            }
            DeviceCommand::SetHueAndSaturation {
                hue,
                saturation,
                transition,
            } => {
                let mut fields = vec![
                    (0, Value::U8(*hue)),
                    (1, Value::U8(*saturation)),
                    (2, Value::U16(transition.map_or(0, tenths))),
                ];
                fields.extend(options(3));
                invoke(
                    color_control::CLUSTER,
                    color_control::MOVE_TO_HUE_AND_SATURATION,
                    fields,
                )
            }
            DeviceCommand::SetColorXy { x, y, transition } => {
                let mut fields = vec![
                    (0, Value::U16(*x)),
                    (1, Value::U16(*y)),
                    (2, Value::U16(transition.map_or(0, tenths))),
                ];
                fields.extend(options(3));
                invoke(color_control::CLUSTER, color_control::MOVE_TO_COLOR, fields)
            }
            DeviceCommand::OpenCovering => invoke(
                window_covering::CLUSTER,
                window_covering::UP_OR_OPEN,
                Vec::new(),
            ),
            DeviceCommand::CloseCovering => invoke(
                window_covering::CLUSTER,
                window_covering::DOWN_OR_CLOSE,
                Vec::new(),
            ),
            DeviceCommand::StopCovering => invoke(
                window_covering::CLUSTER,
                window_covering::STOP_MOTION,
                Vec::new(),
            ),
            DeviceCommand::SetLiftPosition { percent100ths } => invoke(
                window_covering::CLUSTER,
                window_covering::GO_TO_LIFT_PERCENTAGE,
                vec![(0, Value::U16(*percent100ths))],
            ),
            DeviceCommand::SetTiltPosition { percent100ths } => invoke(
                window_covering::CLUSTER,
                window_covering::GO_TO_TILT_PERCENTAGE,
                vec![(0, Value::U16(*percent100ths))],
            ),
            DeviceCommand::SetHeatingSetpoint { temperature } => {
                write(Attribute::OccupiedHeatingSetpoint, Value::I16(*temperature))
            }
            DeviceCommand::SetCoolingSetpoint { temperature } => {
                write(Attribute::OccupiedCoolingSetpoint, Value::I16(*temperature))
            }
            DeviceCommand::SetSystemMode { mode } => {
                write(Attribute::SystemMode, Value::U8(mode.value()))
            }
            // Every kind serves the Identify cluster.
            DeviceCommand::Identify { duration } => Ok(vec![ControlRequest::Invoke {
                endpoint,
                cluster: identify::CLUSTER,
                command: identify::IDENTIFY,
                fields: Value::Struct(vec![(
                    0,
                    Value::U16(u16::try_from(duration.as_secs()).unwrap_or(u16::MAX)),
                )]),
            }]),
            DeviceCommand::TriggerEffect { effect, variant } => Ok(vec![ControlRequest::Invoke {
                endpoint,
                cluster: identify::CLUSTER,
                command: identify::TRIGGER_EFFECT,
                fields: Value::Struct(vec![(0, Value::U8(*effect)), (1, Value::U8(*variant))]),
            }]),
            _ => Err(SetError::Unsupported(
                "the bridge serves this itself; it is nothing the device is told",
            )),
        }
    }
}

/// A transition time as the clusters carry it: tenths of a second, at most what 16 bits
/// hold.
fn tenths(transition: Duration) -> u16 {
    u16::try_from(transition.as_millis() / 100).unwrap_or(u16::MAX)
}

/// What a button did, as the gestures an adapter can pass on: one word per gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SwitchAction {
    /// One short press.
    Press,
    /// This many short presses in a row, at least two.
    MultiPress(u8),
    /// The button is held.
    LongPress,
    /// The button was released after it was held.
    LongRelease,
}

impl core::fmt::Display for SwitchAction {
    /// The word of the action: `press`, `multi-press-<n>`, `long-press`, `long-release`.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Press => f.write_str("press"),
            Self::MultiPress(count) => write!(f, "multi-press-{count}"),
            Self::LongPress => f.write_str("long-press"),
            Self::LongRelease => f.write_str("long-release"),
        }
    }
}

/// The gesture an event of a switch with these features completes, if it completes one.
///
/// A switch reports a short press with the event its features end one with: a switch that
/// counts presses with `MultiPressComplete` (one press is a count of one), one that only
/// reports its releases with `ShortRelease`, and one that reports nothing but the start of
/// a press with `InitialPress`. So every press is one action, whatever the switch can do.
#[must_use]
pub fn switch_action(features: &[PartFeature], event: &DeviceEvent) -> Option<SwitchAction> {
    let release = features.contains(&PartFeature::SwitchRelease);
    let multi = features.contains(&PartFeature::SwitchMultiPress);
    match event {
        DeviceEvent::InitialPress { .. } if !release => Some(SwitchAction::Press),
        DeviceEvent::ShortRelease { .. } if !multi => Some(SwitchAction::Press),
        DeviceEvent::MultiPressComplete { count: 1, .. } => Some(SwitchAction::Press),
        DeviceEvent::MultiPressComplete { count, .. } if *count >= 2 => {
            Some(SwitchAction::MultiPress(*count))
        }
        DeviceEvent::LongPress { .. } => Some(SwitchAction::LongPress),
        DeviceEvent::LongRelease { .. } => Some(SwitchAction::LongRelease),
        _ => None,
    }
}
