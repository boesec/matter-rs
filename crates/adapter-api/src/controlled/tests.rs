//! The reverse mapping kind by kind, and the hub.
//!
//! The ids in the tables are written out as the Matter 1.6 data model has them
//! (<https://github.com/project-chip/connectedhomeip>, `data_model/1.6`), not taken from
//! the code under test.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};
use std::sync::Mutex;

use matter_rs_bridge::{Attribute, DeviceCommand, DeviceEvent, DeviceKind, PartFeature};
use matter_rs_controller::NodeStructure;
use matter_rs_controller::registry::{ClusterStructure, EndpointStructure};
use matter_rs_engine::{
    AttributeId, BoxFuture, ClusterId, CommandId, DeviceType, DeviceTypeId, EndpointId, EventId,
    NodeId, Value,
};

use super::reverse::{describe, kind_of, switch_action};
use super::*;

const EP: EndpointId = EndpointId::new(3);

/// One endpoint of a device: its device types and its clusters with feature map and
/// attributes.
fn endpoint(types: &[u32], clusters: &[(u32, u32, &[u32])]) -> EndpointStructure {
    EndpointStructure {
        device_types: types
            .iter()
            .map(|id| DeviceType {
                id: DeviceTypeId::new(*id),
                revision: 1,
            })
            .collect(),
        parts: Vec::new(),
        client_clusters: Vec::new(),
        clusters: clusters
            .iter()
            .map(|(id, features, attributes)| {
                (
                    ClusterId::new(*id),
                    ClusterStructure {
                        attributes: attributes.iter().map(|id| AttributeId::new(*id)).collect(),
                        accepted_commands: Vec::new(),
                        generated_commands: Vec::new(),
                        feature_map: Some(*features),
                        revision: Some(1),
                    },
                )
            })
            .collect(),
    }
}

fn node(endpoints: Vec<(u16, EndpointStructure)>) -> NodeStructure {
    NodeStructure {
        endpoints: endpoints
            .into_iter()
            .map(|(id, endpoint)| (EndpointId::new(id), endpoint))
            .collect(),
    }
}

fn no_values(_: EndpointId, _: ClusterId, _: AttributeId) -> Option<&'static Value> {
    None
}

fn invoke(cluster: u32, command: u32, fields: Value) -> ControlRequest {
    ControlRequest::Invoke {
        endpoint: EP,
        cluster: ClusterId::new(cluster),
        command: CommandId::new(command),
        fields,
    }
}

fn write(cluster: u32, attribute: u32, value: Value) -> ControlRequest {
    ControlRequest::Write {
        endpoint: EP,
        cluster: ClusterId::new(cluster),
        attribute: AttributeId::new(attribute),
        value,
    }
}

fn set(attribute: Attribute, value: Value) -> ControlledSet {
    ControlledSet::Value { attribute, value }
}

/// What a row of the table expects of a kind.
struct Row {
    kind: DeviceKind,
    device_type: u32,
    /// Cluster, feature map, attributes.
    clusters: &'static [(u32, u32, &'static [u32])],
    features: &'static [PartFeature],
    /// An attribute of the part and where the device reports it: cluster and attribute.
    reads: (Attribute, u32, u32),
    /// Something to set and what the device is asked for; `None` for a kind that takes
    /// nothing.
    sets: Option<(ControlledSet, ControlRequest)>,
}

const ON_OFF: (u32, u32, &[u32]) = (0x0006, 0, &[0x0000]);
const LEVEL: (u32, u32, &[u32]) = (0x0008, 0, &[0x0000]);

fn rows() -> Vec<Row> {
    let options = |first: u64| [(first, Value::U8(0)), (first + 1, Value::U8(0))];
    let with = |mut fields: Vec<(u64, Value)>, first: u64| {
        fields.extend(options(first));
        Value::Struct(fields)
    };
    vec![
        Row {
            kind: DeviceKind::OnOffLight,
            device_type: 0x0100,
            clusters: &[ON_OFF],
            features: &[],
            reads: (Attribute::OnOff, 0x0006, 0x0000),
            sets: Some((
                set(Attribute::OnOff, Value::Bool(true)),
                invoke(0x0006, 0x01, Value::Null),
            )),
        },
        Row {
            kind: DeviceKind::OnOffPlugInUnit,
            device_type: 0x010A,
            clusters: &[ON_OFF],
            features: &[],
            reads: (Attribute::OnOff, 0x0006, 0x0000),
            sets: Some((
                set(Attribute::OnOff, Value::Bool(false)),
                invoke(0x0006, 0x00, Value::Null),
            )),
        },
        Row {
            kind: DeviceKind::DimmableLight,
            device_type: 0x0101,
            clusters: &[ON_OFF, LEVEL],
            features: &[],
            reads: (Attribute::CurrentLevel, 0x0008, 0x0000),
            sets: Some((
                set(Attribute::CurrentLevel, Value::U8(128)),
                invoke(
                    0x0008,
                    0x04,
                    with(vec![(0, Value::U8(128)), (1, Value::Null)], 2),
                ),
            )),
        },
        Row {
            kind: DeviceKind::ColorTemperatureLight,
            device_type: 0x010C,
            clusters: &[ON_OFF, LEVEL, (0x0300, 0x10, &[0x0007, 0x0008])],
            features: &[],
            reads: (Attribute::ColorTemperatureMireds, 0x0300, 0x0007),
            sets: Some((
                set(Attribute::ColorTemperatureMireds, Value::U16(370)),
                invoke(
                    0x0300,
                    0x0A,
                    with(vec![(0, Value::U16(370)), (1, Value::U16(0))], 2),
                ),
            )),
        },
        Row {
            kind: DeviceKind::ExtendedColorLight,
            device_type: 0x010D,
            clusters: &[
                ON_OFF,
                LEVEL,
                (0x0300, 0x19, &[0x0000, 0x0001, 0x0003, 0x0004, 0x0007]),
            ],
            features: &[],
            reads: (Attribute::CurrentHue, 0x0300, 0x0000),
            sets: Some((
                set(Attribute::CurrentHue, Value::U8(40)),
                invoke(
                    0x0300,
                    0x00,
                    with(
                        vec![(0, Value::U8(40)), (1, Value::U8(0)), (2, Value::U16(0))],
                        3,
                    ),
                ),
            )),
        },
        Row {
            kind: DeviceKind::ContactSensor,
            device_type: 0x0015,
            clusters: &[(0x0045, 0, &[0x0000])],
            features: &[],
            reads: (Attribute::StateValue, 0x0045, 0x0000),
            sets: None,
        },
        Row {
            kind: DeviceKind::TemperatureSensor,
            device_type: 0x0302,
            clusters: &[(0x0402, 0, &[0x0000, 0x0001, 0x0002])],
            features: &[],
            reads: (Attribute::Temperature, 0x0402, 0x0000),
            sets: None,
        },
        Row {
            kind: DeviceKind::HumiditySensor,
            device_type: 0x0307,
            clusters: &[(0x0405, 0, &[0x0000, 0x0001, 0x0002])],
            features: &[],
            reads: (Attribute::Humidity, 0x0405, 0x0000),
            sets: None,
        },
        Row {
            kind: DeviceKind::PressureSensor,
            device_type: 0x0305,
            clusters: &[(0x0403, 0, &[0x0000, 0x0001, 0x0002])],
            features: &[],
            reads: (Attribute::Pressure, 0x0403, 0x0000),
            sets: None,
        },
        Row {
            kind: DeviceKind::LightSensor,
            device_type: 0x0106,
            clusters: &[(0x0400, 0, &[0x0000, 0x0001, 0x0002])],
            features: &[],
            reads: (Attribute::Illuminance, 0x0400, 0x0000),
            sets: None,
        },
        Row {
            kind: DeviceKind::OccupancySensor,
            device_type: 0x0107,
            clusters: &[(0x0406, 0, &[0x0000, 0x0001, 0x0002])],
            features: &[],
            reads: (Attribute::Occupancy, 0x0406, 0x0000),
            sets: None,
        },
        Row {
            kind: DeviceKind::GenericSwitch,
            device_type: 0x000F,
            // Momentary, release, long press, multi press.
            clusters: &[(0x003B, 0b1_1110, &[0x0000, 0x0001, 0x0002])],
            features: &[
                PartFeature::SwitchRelease,
                PartFeature::SwitchLongPress,
                PartFeature::SwitchMultiPress,
            ],
            reads: (Attribute::CurrentPosition, 0x003B, 0x0001),
            sets: None,
        },
        Row {
            kind: DeviceKind::WindowCovering,
            device_type: 0x0202,
            // Lift and position-aware lift; with the operational status.
            clusters: &[(0x0102, 0b0101, &[0x0000, 0x000A, 0x000B, 0x000E])],
            features: &[PartFeature::LiftPosition, PartFeature::MovementReports],
            reads: (Attribute::LiftPosition, 0x0102, 0x000E),
            sets: Some((
                set(Attribute::LiftPosition, Value::U16(2500)),
                invoke(0x0102, 0x05, Value::Struct(vec![(0, Value::U16(2500))])),
            )),
        },
        Row {
            kind: DeviceKind::Thermostat,
            device_type: 0x0301,
            // Heating only.
            clusters: &[(0x0201, 0b1, &[0x0000, 0x0012, 0x001B, 0x001C])],
            features: &[
                PartFeature::Heating,
                PartFeature::SystemModeOff,
                PartFeature::SystemModeHeat,
            ],
            reads: (Attribute::OccupiedHeatingSetpoint, 0x0201, 0x0012),
            sets: Some((
                set(Attribute::OccupiedHeatingSetpoint, Value::I16(2150)),
                write(0x0201, 0x0012, Value::I16(2150)),
            )),
        },
    ]
}

#[test]
fn every_kind_becomes_a_part_and_takes_its_command() {
    let rows = rows();
    for kind in DeviceKind::ALL {
        assert!(
            rows.iter().any(|row| row.kind == kind),
            "{kind:?} has no row"
        );
    }
    for row in rows {
        let kind = row.kind;
        assert_eq!(kind_of(DeviceTypeId::new(row.device_type)), Some(kind));
        let structure = node(vec![(3, endpoint(&[row.device_type], row.clusters))]);
        let (parts, not_exposed) = describe(&structure, no_values);
        assert!(not_exposed.is_empty(), "{kind:?}: {not_exposed:?}");
        assert_eq!(parts.len(), 1, "{kind:?}");
        let part = &parts[0];
        assert_eq!(part.endpoint, EP);
        assert_eq!(part.kind, kind);
        assert_eq!(part.features, row.features, "{kind:?}");
        assert!(!part.bridged);
        // The bridge takes a part of this kind with these features.
        kind.check_features(&part.features)
            .unwrap_or_else(|error| panic!("{kind:?}: {error}"));

        // A value the device reports is the value of the part's attribute.
        let (attribute, cluster, id) = row.reads;
        assert!(part.has_attribute(attribute), "{kind:?}");
        let reported = Value::U8(7);
        let value = part.value(attribute, |of, at| {
            (of == ClusterId::new(cluster) && at == AttributeId::new(id)).then_some(&reported)
        });
        assert_eq!(value, Some(Value::U8(7)), "{kind:?}");
        assert_eq!(part.value(attribute, |_, _| None), None, "{kind:?}");
        assert_eq!(
            part.attributes_from(ClusterId::new(cluster), AttributeId::new(id))
                .collect::<Vec<_>>(),
            [attribute],
            "{kind:?}"
        );

        match row.sets {
            Some((set, request)) => {
                let command = part
                    .command_for(&set, |_| None)
                    .unwrap_or_else(|error| panic!("{kind:?}: {error}"));
                assert_eq!(part.requests(&command), Ok(vec![request]), "{kind:?}");
            }
            None => {
                let refused = part.command_for(&set(attribute, Value::U8(1)), |_| None);
                assert!(
                    matches!(refused, Err(SetError::Unsupported(_))),
                    "{kind:?}: {refused:?}"
                );
                // Nor does it take a command of another kind.
                assert!(matches!(
                    part.requests(&DeviceCommand::SetOnOff { on: true }),
                    Err(SetError::Unsupported(_))
                ));
            }
        }
        // Every kind can be asked to identify itself.
        assert_eq!(
            part.requests(&DeviceCommand::Identify {
                duration: core::time::Duration::from_secs(5)
            }),
            Ok(vec![invoke(
                0x0003,
                0x00,
                Value::Struct(vec![(0, Value::U16(5))])
            )])
        );
    }
}

#[test]
fn the_other_commands_of_the_kinds() {
    let light = endpoint(
        &[0x010D],
        &[
            ON_OFF,
            LEVEL,
            (0x0300, 0x19, &[0x0000, 0x0001, 0x0003, 0x0004, 0x0007]),
        ],
    );
    let covering = endpoint(
        &[0x0202],
        // Lift, tilt and both position-aware.
        &[(0x0102, 0b1_0111, &[0x0000, 0x000A, 0x000E, 0x000F])],
    );
    let thermostat = endpoint(
        &[0x0301],
        // Heating, cooling, auto mode; with the running state.
        &[(
            0x0201,
            0b10_0011,
            &[0x0000, 0x0011, 0x0012, 0x001B, 0x001C, 0x0029],
        )],
    );
    let structure = node(vec![(3, light), (4, covering), (5, thermostat)]);
    let (parts, not_exposed) = describe(&structure, no_values);
    assert!(not_exposed.is_empty());
    let [light, covering, thermostat] = &parts[..] else {
        panic!("three parts: {parts:?}");
    };
    let request = |part: &ControlledPart, set: ControlledSet| {
        let known = |attribute| match attribute {
            Attribute::CurrentX => Some(Value::U16(100)),
            Attribute::CurrentY => Some(Value::U16(200)),
            _ => None,
        };
        let command = part.command_for(&set, known)?;
        part.requests(&command)
    };
    let on = |cluster, command, fields| {
        Ok(vec![ControlRequest::Invoke {
            endpoint: EndpointId::new(0),
            cluster: ClusterId::new(cluster),
            command: CommandId::new(command),
            fields,
        }])
    };
    let at = |result: Result<Vec<ControlRequest>, SetError>, endpoint: u16| {
        result.map(|requests| {
            requests
                .into_iter()
                .map(|request| match request {
                    ControlRequest::Invoke {
                        cluster,
                        command,
                        fields,
                        ..
                    } => ControlRequest::Invoke {
                        endpoint: EndpointId::new(endpoint),
                        cluster,
                        command,
                        fields,
                    },
                    ControlRequest::Write {
                        cluster,
                        attribute,
                        value,
                        ..
                    } => ControlRequest::Write {
                        endpoint: EndpointId::new(endpoint),
                        cluster,
                        attribute,
                        value,
                    },
                })
                .collect::<Vec<_>>()
        })
    };
    let tail = |first: u64| [(first, Value::U8(0)), (first + 1, Value::U8(0))];
    let fields = |mut fields: Vec<(u64, Value)>, first: u64| {
        fields.extend(tail(first));
        Value::Struct(fields)
    };

    // Saturation, and one coordinate of a colour with the other one as it is.
    assert_eq!(
        request(light, set(Attribute::CurrentSaturation, Value::U8(9))),
        at(
            on(
                0x0300,
                0x03,
                fields(vec![(0, Value::U8(9)), (1, Value::U16(0))], 2)
            ),
            3
        )
    );
    assert_eq!(
        request(light, set(Attribute::CurrentX, Value::U16(7))),
        at(
            on(
                0x0300,
                0x07,
                fields(
                    vec![(0, Value::U16(7)), (1, Value::U16(200)), (2, Value::U16(0))],
                    3
                )
            ),
            3
        )
    );
    assert_eq!(
        request(light, set(Attribute::CurrentY, Value::U16(7))),
        at(
            on(
                0x0300,
                0x07,
                fields(
                    vec![(0, Value::U16(100)), (1, Value::U16(7)), (2, Value::U16(0))],
                    3
                )
            ),
            3
        )
    );
    // Without the other coordinate nothing is invented.
    assert!(matches!(
        light
            .command_for(&set(Attribute::CurrentX, Value::U16(7)), |_| None)
            .map(|_| ()),
        Err(SetError::Unsupported(_))
    ));
    // What a Matter controller sends to the bridged part: level with on/off and a
    // transition, hue and saturation at once.
    assert_eq!(
        light.requests(&DeviceCommand::SetLevel {
            level: 3,
            transition: Some(core::time::Duration::from_millis(1500)),
            on_off: Some(true),
        }),
        at(
            on(
                0x0008,
                0x04,
                fields(vec![(0, Value::U8(3)), (1, Value::U16(15))], 2)
            ),
            3
        )
    );
    assert_eq!(
        light.requests(&DeviceCommand::SetHueAndSaturation {
            hue: 1,
            saturation: 2,
            transition: None,
        }),
        at(
            on(
                0x0300,
                0x06,
                fields(
                    vec![(0, Value::U8(1)), (1, Value::U8(2)), (2, Value::U16(0))],
                    3
                )
            ),
            3
        )
    );
    // Values that are none.
    for (attribute, value) in [
        (Attribute::OnOff, Value::U8(1)),
        (Attribute::CurrentLevel, Value::U16(256)),
        (Attribute::CurrentLevel, Value::Utf8("bright".into())),
        (Attribute::ColorTemperatureMireds, Value::I32(-1)),
    ] {
        assert!(matches!(
            light.command_for(&set(attribute, value), |_| None),
            Err(SetError::Invalid(_))
        ));
    }

    assert_eq!(
        covering.features,
        [
            PartFeature::LiftPosition,
            PartFeature::TiltPosition,
            PartFeature::MovementReports
        ]
    );
    assert_eq!(
        request(covering, ControlledSet::Open),
        at(on(0x0102, 0x00, Value::Null), 4)
    );
    assert_eq!(
        request(covering, ControlledSet::Close),
        at(on(0x0102, 0x01, Value::Null), 4)
    );
    assert_eq!(
        request(covering, ControlledSet::Stop),
        at(on(0x0102, 0x02, Value::Null), 4)
    );
    assert_eq!(
        request(covering, set(Attribute::TiltPosition, Value::U16(10_000))),
        at(
            on(0x0102, 0x08, Value::Struct(vec![(0, Value::U16(10_000))])),
            4
        )
    );
    assert!(matches!(
        request(light, ControlledSet::Open),
        Err(SetError::Unsupported(_))
    ));

    assert_eq!(
        thermostat.features,
        [
            PartFeature::Heating,
            PartFeature::Cooling,
            PartFeature::AutoMode,
            PartFeature::RunningState,
            PartFeature::SystemModeOff,
            PartFeature::SystemModeHeat,
            PartFeature::SystemModeCool,
        ]
    );
    DeviceKind::Thermostat
        .check_features(&thermostat.features)
        .expect("the bridge takes it");
    assert_eq!(
        request(
            thermostat,
            set(Attribute::OccupiedCoolingSetpoint, Value::I16(2600))
        ),
        Ok(vec![ControlRequest::Write {
            endpoint: EndpointId::new(5),
            cluster: ClusterId::new(0x0201),
            attribute: AttributeId::new(0x0011),
            value: Value::I16(2600),
        }])
    );
    assert_eq!(
        request(thermostat, set(Attribute::SystemMode, Value::U8(4))),
        Ok(vec![ControlRequest::Write {
            endpoint: EndpointId::new(5),
            cluster: ClusterId::new(0x0201),
            attribute: AttributeId::new(0x001C),
            value: Value::U8(4),
        }])
    );
    assert!(matches!(
        request(thermostat, set(Attribute::SystemMode, Value::U8(200))),
        Err(SetError::Invalid(_))
    ));
    // A value that is only reported cannot be set.
    assert!(matches!(
        request(thermostat, set(Attribute::LocalTemperature, Value::I16(1))),
        Err(SetError::Unsupported(_))
    ));
    // What the bridge serves itself is nothing for the device.
    assert!(matches!(
        thermostat.requests(&DeviceCommand::Rename(String::from("x"))),
        Err(SetError::Unsupported(_))
    ));
}

#[test]
fn the_limits_of_a_thermostat_come_from_the_device_or_the_specification() {
    let limit = |attribute: Attribute| attribute.path().1.raw();
    // The device serves the absolute minimum, only the settable maximum, and nothing for
    // cooling (it does not cool).
    let attributes = [
        0x0000,
        0x0012,
        0x001B,
        0x001C,
        limit(Attribute::AbsMinHeatSetpointLimit),
        0x0016, // MaxHeatSetpointLimit
    ];
    let structure = node(vec![(
        3,
        endpoint(&[0x0301], &[(0x0201, 0b1, &attributes)]),
    )]);
    let (parts, _) = describe(&structure, no_values);
    let part = &parts[0];
    let reported = Value::I16(1234);
    let from = |cluster: ClusterId, attribute: AttributeId| {
        (cluster == ClusterId::new(0x0201)
            && [limit(Attribute::AbsMinHeatSetpointLimit), 0x0016].contains(&attribute.raw()))
        .then_some(&reported)
    };
    assert_eq!(
        part.value(Attribute::AbsMinHeatSetpointLimit, from),
        Some(Value::I16(1234))
    );
    assert_eq!(
        part.value(Attribute::AbsMaxHeatSetpointLimit, from),
        Some(Value::I16(1234))
    );
    assert_eq!(
        part.attributes_from(ClusterId::new(0x0201), AttributeId::new(0x0016))
            .collect::<Vec<_>>(),
        [Attribute::AbsMaxHeatSetpointLimit]
    );
    assert!(!part.has_attribute(Attribute::AbsMinCoolSetpointLimit));

    // A device with neither: the default the cluster names.
    let structure = node(vec![(
        3,
        endpoint(
            &[0x0301],
            &[(0x0201, 0b1, &[0x0000, 0x0012, 0x001B, 0x001C])],
        ),
    )]);
    let (parts, _) = describe(&structure, no_values);
    assert_eq!(
        parts[0].value(Attribute::AbsMinHeatSetpointLimit, |_, _| None),
        Some(Value::I16(700))
    );
    assert_eq!(
        parts[0].value(Attribute::AbsMaxHeatSetpointLimit, |_, _| None),
        Some(Value::I16(3000))
    );
}

#[test]
fn endpoints_that_are_no_part_are_listed_with_their_device_types() {
    let structure = node(vec![
        // The root node.
        (0, endpoint(&[0x0016], &[(0x0028, 0, &[0x0000])])),
        // An aggregator.
        (1, endpoint(&[0x000E], &[])),
        // A fan: no kind of the bridge.
        (2, endpoint(&[0x002B], &[(0x0202, 0, &[0x0000])])),
        // A latching switch.
        (4, endpoint(&[0x000F], &[(0x003B, 0b1, &[0x0000, 0x0001])])),
        // A thermostat that neither heats nor cools.
        (5, endpoint(&[0x0301], &[(0x0201, 0, &[0x0000])])),
        // A light that lacks its cluster.
        (6, endpoint(&[0x0100], &[])),
        // A bridged light: a part.
        (7, endpoint(&[0x0100, 0x0013], &[ON_OFF])),
        // A device type from a vendor together with a light it does not serve, falling
        // back to the plug it does serve.
        (8, endpoint(&[0xFFF1_0001, 0x0101, 0x010A], &[ON_OFF])),
    ]);
    let (parts, not_exposed) = describe(&structure, no_values);
    assert_eq!(
        parts
            .iter()
            .map(|part| (part.endpoint.raw(), part.kind))
            .collect::<Vec<_>>(),
        [
            (7, DeviceKind::OnOffLight),
            (8, DeviceKind::OnOffPlugInUnit)
        ]
    );
    let listed: Vec<(u16, Vec<u32>, NotExposedReason)> = not_exposed
        .iter()
        .map(|entry| {
            (
                entry.endpoint.raw(),
                entry
                    .device_types
                    .iter()
                    .map(|listed| listed.id.raw())
                    .collect(),
                entry.reason,
            )
        })
        .collect();
    assert_eq!(listed.len(), 6);
    assert_eq!(listed[0], (0, vec![0x0016], NotExposedReason::Structure));
    assert_eq!(listed[1], (1, vec![0x000E], NotExposedReason::Structure));
    assert_eq!(listed[2], (2, vec![0x002B], NotExposedReason::NoKind));
    for (index, endpoint, device_type) in [(3, 4, 0x000F), (4, 5, 0x0301), (5, 6, 0x0100)] {
        assert_eq!(listed[index].0, endpoint);
        assert_eq!(listed[index].1, [device_type]);
        assert!(matches!(listed[index].2, NotExposedReason::Unsupported(_)));
        assert!(!listed[index].2.text().is_empty());
    }
}

#[test]
fn the_most_capable_kind_an_endpoint_names_is_taken() {
    let structure = node(vec![(
        3,
        endpoint(
            &[0x0100, 0x0101, 0x010C],
            &[ON_OFF, LEVEL, (0x0300, 0x10, &[0x0007])],
        ),
    )]);
    let (parts, _) = describe(&structure, no_values);
    assert_eq!(parts[0].kind, DeviceKind::ColorTemperatureLight);
}

#[test]
fn a_part_is_labelled_by_its_bridged_device_and_its_tag() {
    let mut parent = endpoint(&[0x0013], &[(0x0039, 0, &[0x0005])]);
    parent.parts = vec![EndpointId::new(4), EndpointId::new(5)];
    let mut root = endpoint(&[0x0016], &[]);
    root.parts = vec![
        EndpointId::new(2),
        EndpointId::new(3),
        EndpointId::new(4),
        EndpointId::new(5),
        EndpointId::new(6),
    ];
    let structure = node(vec![
        (0, root),
        (2, parent),
        (
            3,
            endpoint(&[0x0100, 0x0013], &[ON_OFF, (0x0039, 0, &[0x0005])]),
        ),
        (4, endpoint(&[0x0100], &[ON_OFF])),
        (5, endpoint(&[0x0100], &[ON_OFF, (0x001D, 0, &[0x0004])])),
        (6, endpoint(&[0x0100], &[ON_OFF])),
    ]);
    let values: BTreeMap<(u16, u32, u32), Value> = [
        ((2, 0x0039, 0x0005), Value::Utf8("Strip".into())),
        ((3, 0x0039, 0x0005), Value::Utf8("  Desk ".into())),
        (
            (5, 0x001D, 0x0004),
            Value::List(vec![Value::Struct(vec![
                (0, Value::Null),
                (1, Value::U8(7)),
                (2, Value::U8(1)),
                (3, Value::Utf8("left".into())),
            ])]),
        ),
        // The root's own label is not a part's.
        ((0, 0x0039, 0x0005), Value::Utf8("root".into())),
    ]
    .into();
    let (parts, _) = describe(&structure, |endpoint, cluster, attribute| {
        values.get(&(endpoint.raw(), cluster.raw(), attribute.raw()))
    });
    let labels: Vec<(u16, Option<&str>)> = parts
        .iter()
        .map(|part| (part.endpoint.raw(), part.label.as_deref()))
        .collect();
    assert_eq!(
        labels,
        [
            (3, Some("Desk")),
            (4, Some("Strip")),
            (5, Some("Strip left")),
            (6, None)
        ]
    );
}

#[test]
fn the_events_of_a_switch_become_the_four_actions() {
    let switch = |features: u32| {
        let structure = node(vec![(
            3,
            endpoint(&[0x000F], &[(0x003B, features, &[0x0000, 0x0001])]),
        )]);
        describe(&structure, no_values).0.remove(0)
    };
    let cluster = ClusterId::new(0x003B);
    let fields = |fields: &[(u64, u8)]| {
        Value::Struct(
            fields
                .iter()
                .map(|(tag, value)| (*tag, Value::U8(*value)))
                .collect(),
        )
    };
    let actions = |part: &ControlledPart, events: &[(u32, Value)]| -> Vec<String> {
        events
            .iter()
            .filter_map(|(id, payload)| part.event(cluster, EventId::new(*id), payload))
            .filter_map(|event| part.action(&event))
            .map(|action| action.to_string())
            .collect()
    };
    let press = [
        (1, fields(&[(0, 1)])),
        (3, fields(&[(0, 1)])),
        (6, fields(&[(0, 1), (1, 1)])),
    ];
    let double = [
        (1, fields(&[(0, 1)])),
        (3, fields(&[(0, 1)])),
        (1, fields(&[(0, 1)])),
        (5, fields(&[(0, 1), (1, 2)])),
        (3, fields(&[(0, 1)])),
        (6, fields(&[(0, 1), (1, 2)])),
    ];
    let long = [
        (1, fields(&[(0, 1)])),
        (2, fields(&[(0, 1)])),
        (4, fields(&[(0, 1)])),
    ];

    // Everything: one action per gesture.
    let full = switch(0b1_1110);
    assert_eq!(actions(&full, &press), ["press"]);
    assert_eq!(actions(&full, &double), ["multi-press-2"]);
    assert_eq!(actions(&full, &long), ["long-press", "long-release"]);
    // Releases, no counting: the release is the press.
    let releasing = switch(0b0_1110);
    assert_eq!(actions(&releasing, &press[..2]), ["press"]);
    assert_eq!(actions(&releasing, &long), ["long-press", "long-release"]);
    // Nothing but the start of a press.
    let plain = switch(0b0_0010);
    assert_eq!(plain.features, []);
    assert_eq!(actions(&plain, &press[..1]), ["press"]);

    // The event itself, in the bridge's terms.
    assert_eq!(
        full.event(cluster, EventId::new(6), &fields(&[(0, 1), (1, 3)])),
        Some(DeviceEvent::MultiPressComplete {
            previous_position: 1,
            count: 3
        })
    );
    // Events that are none of a switch, or lack their fields.
    assert_eq!(
        full.event(cluster, EventId::new(0), &fields(&[(0, 1)])),
        None
    );
    assert_eq!(
        full.event(cluster, EventId::new(6), &fields(&[(0, 1)])),
        None
    );
    assert_eq!(full.event(cluster, EventId::new(1), &Value::Null), None);
    assert_eq!(
        full.event(ClusterId::new(0x0006), EventId::new(1), &fields(&[(0, 1)])),
        None
    );
    assert_eq!(
        switch_action(
            &[],
            &DeviceEvent::MultiPressOngoing {
                position: 1,
                count: 2
            }
        ),
        None
    );
}

// The hub.

fn block_on<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    for _ in 0..1000 {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
    panic!("the future does not finish");
}

fn poll_once<T>(future: impl Future<Output = T>) -> Option<T> {
    let mut future = pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => Some(value),
        Poll::Pending => None,
    }
}

const NODE: NodeId = NodeId::new(5);

fn lamp(node: NodeId, topic: &str) -> ControlledDevice {
    let structure = self::node(vec![(3, endpoint(&[0x0101], &[ON_OFF, LEVEL]))]);
    let (parts, not_exposed) = describe(&structure, no_values);
    ControlledDevice {
        node,
        name: String::from("Lamp"),
        topic: String::from(topic),
        mirrored: true,
        set_allowed: true,
        parts,
        not_exposed,
        meters: Vec::new(),
    }
}

fn value(attribute: Attribute, value: Option<Value>) -> ValueChange {
    ValueChange {
        endpoint: EP,
        attribute,
        value,
    }
}

/// A host that records what it is asked for and answers as told.
#[derive(Default)]
struct Recording {
    asked: Mutex<Vec<(NodeId, Vec<ControlRequest>)>>,
    installs: Mutex<Vec<(NodeId, u32)>>,
    answer: Mutex<Option<SetError>>,
}

impl ControlledHost for Recording {
    fn request(
        &self,
        node: NodeId,
        requests: Vec<ControlRequest>,
    ) -> BoxFuture<'static, Result<(), SetError>> {
        self.asked.lock().unwrap().push((node, requests));
        let answer = self.answer.lock().unwrap().clone();
        Box::pin(async move { answer.map_or(Ok(()), Err) })
    }

    fn install_update(
        &self,
        node: NodeId,
        version: u32,
    ) -> BoxFuture<'static, Result<(), SetError>> {
        self.installs.lock().unwrap().push((node, version));
        let answer = self.answer.lock().unwrap().clone();
        Box::pin(async move { answer.map_or(Ok(()), Err) })
    }
}

#[test]
fn a_watcher_gets_the_snapshot_and_then_every_change_once() {
    let hub = ControlledHub::new();
    let devices = hub.devices();
    assert!(!devices.is_ready());
    hub.put(
        lamp(NODE, "lamp"),
        false,
        [((EP, Attribute::OnOff), Value::Bool(true))].into(),
    );

    let (snapshot, mut changes) = devices.watch();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].device.topic, "lamp");
    assert!(!snapshot[0].reachable);
    assert_eq!(
        snapshot[0].values.get(&(EP, Attribute::OnOff)),
        Some(&Value::Bool(true))
    );
    assert_eq!(poll_once(changes.next()), None);

    hub.set_ready();
    hub.set_ready();
    hub.reachable(NODE, true);
    hub.reachable(NODE, true);
    hub.values(
        NODE,
        vec![
            // Unchanged: not reported.
            value(Attribute::OnOff, Some(Value::Bool(true))),
            value(Attribute::CurrentLevel, Some(Value::U8(1))),
            value(Attribute::CurrentLevel, Some(Value::U8(2))),
            // No part there: dropped.
            ValueChange {
                endpoint: EndpointId::new(9),
                attribute: Attribute::OnOff,
                value: Some(Value::Bool(true)),
            },
        ],
    );
    hub.values(NODE, vec![value(Attribute::OnOff, Some(Value::Bool(true)))]);
    hub.event(NODE, EP, DeviceEvent::InitialPress { position: 1 });
    hub.event(
        NODE,
        EndpointId::new(9),
        DeviceEvent::InitialPress { position: 1 },
    );
    // The same device again changes nothing; another topic does.
    let now = devices.device(NODE).expect("known");
    hub.put(lamp(NODE, "lamp"), now.reachable, now.values.clone());
    hub.put(lamp(NODE, "desk"), now.reachable, now.values.clone());
    hub.values(NODE, vec![value(Attribute::CurrentLevel, None)]);
    hub.remove(NODE);
    hub.remove(NODE);
    hub.reachable(NODE, false);

    assert_eq!(block_on(changes.next()), Some(ControlledChange::Ready));
    assert_eq!(
        block_on(changes.next()),
        Some(ControlledChange::Reachable {
            node: NODE,
            reachable: true
        })
    );
    assert_eq!(
        block_on(changes.next()),
        Some(ControlledChange::Values {
            node: NODE,
            values: vec![value(Attribute::CurrentLevel, Some(Value::U8(2)))],
        })
    );
    assert_eq!(
        block_on(changes.next()),
        Some(ControlledChange::Event {
            node: NODE,
            endpoint: EP,
            event: DeviceEvent::InitialPress { position: 1 }
        })
    );
    let Some(ControlledChange::Device(state)) = block_on(changes.next()) else {
        panic!("the device changed");
    };
    assert_eq!(state.device.topic, "desk");
    assert!(state.reachable);
    assert_eq!(
        state.values.get(&(EP, Attribute::CurrentLevel)),
        Some(&Value::U8(2))
    );
    assert_eq!(
        block_on(changes.next()),
        Some(ControlledChange::Values {
            node: NODE,
            values: vec![value(Attribute::CurrentLevel, None)],
        })
    );
    assert_eq!(
        block_on(changes.next()),
        Some(ControlledChange::Removed(NODE))
    );
    assert_eq!(poll_once(changes.next()), None);
    assert!(devices.snapshot().is_empty());
    assert!(devices.is_ready());

    hub.close();
    assert_eq!(block_on(changes.next()), None);
    assert_eq!(block_on(changes.next()), None);

    // A watch that begins after the host stopped ends at once, with what there was.
    let (snapshot, mut late) = devices.watch();
    assert!(snapshot.is_empty());
    assert_eq!(block_on(late.next()), None);
}

#[test]
fn a_watcher_that_does_not_keep_up_is_told_so_and_no_other_is_held_up() {
    let hub = ControlledHub::new();
    let devices = hub.devices();
    hub.put(lamp(NODE, "lamp"), false, BTreeMap::new());
    let (_, mut slow) = devices.watch();
    for round in 0..=WATCH_CAPACITY {
        hub.reachable(NODE, round % 2 == 0);
    }
    // A watcher that came later and keeps up.
    let (snapshot, mut quick) = devices.watch();
    assert!(snapshot[0].reachable);
    hub.reachable(NODE, false);
    assert_eq!(
        block_on(quick.next()),
        Some(ControlledChange::Reachable {
            node: NODE,
            reachable: false
        })
    );

    assert_eq!(block_on(slow.next()), Some(ControlledChange::Lagged));
    // After the new snapshot the changes are in order again.
    assert!(!devices.snapshot()[0].reachable);
    hub.reachable(NODE, true);
    assert_eq!(
        block_on(slow.next()),
        Some(ControlledChange::Reachable {
            node: NODE,
            reachable: true
        })
    );
    // A watcher that went away costs nothing.
    drop(slow);
    hub.reachable(NODE, false);
    hub.all_unreachable();
}

#[test]
fn set_and_command_reach_the_host_as_requests_or_say_why_not() {
    let hub = ControlledHub::new();
    let devices = hub.devices();
    let on = set(Attribute::OnOff, Value::Bool(true));
    let command = DeviceCommand::SetOnOff { on: false };

    // No controller runs.
    assert_eq!(
        block_on(devices.set(NODE, EP, &on)),
        Err(SetError::NotRunning)
    );

    let host = Arc::new(Recording::default());
    hub.set_host(Some(host.clone()));
    assert_eq!(
        block_on(devices.set(NODE, EP, &on)),
        Err(SetError::UnknownDevice)
    );
    hub.put(lamp(NODE, "lamp"), true, BTreeMap::new());
    assert_eq!(
        block_on(devices.set(NODE, EndpointId::new(9), &on)),
        Err(SetError::UnknownPart(EndpointId::new(9)))
    );
    assert_eq!(
        block_on(devices.set(NODE, EP, &set(Attribute::OnOff, Value::U8(3))))
            .map_err(|error| { matches!(error, SetError::Invalid(_)) }),
        Err(true)
    );
    assert!(host.asked.lock().unwrap().is_empty());

    // The call queues the request, also when nobody polls the future.
    let pending = devices.set(NODE, EP, &on);
    assert_eq!(
        host.asked.lock().unwrap().as_slice(),
        [(NODE, vec![invoke(0x0006, 0x01, Value::Null)])]
    );
    assert_eq!(block_on(pending), Ok(()));

    // A part that is not bridged on takes no command of a Matter controller.
    assert_eq!(
        block_on(devices.command(NODE, EP, &command)),
        Err(SetError::NotBridged)
    );

    // Read-only: the adapters may not, the bridged part still takes its commands.
    let mut device = lamp(NODE, "lamp");
    device.set_allowed = false;
    device.parts[0].bridged = true;
    hub.put(device, true, BTreeMap::new());
    assert_eq!(
        block_on(devices.set(NODE, EP, &on)),
        Err(SetError::ReadOnly)
    );
    assert_eq!(block_on(devices.command(NODE, EP, &command)), Ok(()));
    assert_eq!(
        host.asked.lock().unwrap().last(),
        Some(&(NODE, vec![invoke(0x0006, 0x00, Value::Null)]))
    );

    // What the device says comes back.
    *host.answer.lock().unwrap() = Some(SetError::Refused(0x87));
    assert_eq!(
        block_on(devices.command(NODE, EP, &command)),
        Err(SetError::Refused(0x87))
    );

    hub.set_host(None);
    assert_eq!(
        block_on(devices.command(NODE, EP, &command)),
        Err(SetError::NotRunning)
    );
}

#[test]
fn a_level_from_an_adapter_switches_a_light_on_and_one_of_a_controller_keeps_its_variant() {
    let structure = node(vec![(3, endpoint(&[0x0101], &[ON_OFF, LEVEL]))]);
    let (parts, _) = describe(&structure, no_values);
    let light = &parts[0];
    let fields = Value::Struct(vec![
        (0, Value::U8(77)),
        (1, Value::Null),
        (2, Value::U8(0)),
        (3, Value::U8(0)),
    ]);

    // Set from the adapter's side: MoveToLevelWithOnOff, and nothing besides it.
    let command = light
        .command_for(&set(Attribute::CurrentLevel, Value::U8(77)), |_| None)
        .unwrap();
    assert_eq!(
        light.requests(&command),
        Ok(vec![invoke(0x0008, 0x04, fields.clone())])
    );

    // What a Matter controller sends without on/off stays MoveToLevel.
    assert_eq!(
        light.requests(&DeviceCommand::SetLevel {
            level: 77,
            transition: None,
            on_off: None,
        }),
        Ok(vec![invoke(0x0008, 0x00, fields)])
    );
}

/// The Electrical Power Measurement cluster with `Voltage`, `ActiveCurrent` and
/// `ActivePower`, and the Electrical Energy Measurement cluster with the cumulative
/// imported energy, as a plug that measures serves them.
const POWER: (u32, u32, &[u32]) = (0x0090, 0b10, &[0x0000, 0x0004, 0x0005, 0x0008]);
const ENERGY: (u32, u32, &[u32]) = (0x0091, 0b101, &[0x0000, 0x0001]);

#[test]
fn what_a_device_reports_for_a_reading_is_read_tolerantly_and_without_loss() {
    let energy = |fields: Vec<(u64, Value)>| Value::Struct(fields);
    for reading in [Reading::Power, Reading::Voltage, Reading::Current] {
        // Any integer that fits, at every width; the ends of 64 bits stay what they are.
        assert_eq!(reading.read(&Value::I64(i64::MAX)), Some(Some(i64::MAX)));
        assert_eq!(reading.read(&Value::I64(i64::MIN)), Some(Some(i64::MIN)));
        assert_eq!(
            reading.read(&Value::I64(9_007_199_254_740_993)),
            Some(Some(9_007_199_254_740_993))
        );
        assert_eq!(reading.read(&Value::U8(7)), Some(Some(7)));
        assert_eq!(reading.read(&Value::I8(-7)), Some(Some(-7)));
        assert_eq!(reading.read(&Value::U16(700)), Some(Some(700)));
        assert_eq!(reading.read(&Value::I16(-700)), Some(Some(-700)));
        assert_eq!(reading.read(&Value::U32(70_000)), Some(Some(70_000)));
        assert_eq!(reading.read(&Value::I32(-70_000)), Some(Some(-70_000)));
        assert_eq!(reading.read(&Value::U64(1 << 62)), Some(Some(1 << 62)));
        assert_eq!(reading.read(&Value::Null), Some(None));
        // What is no integer of 64 bits says nothing.
        for wrong in [
            Value::U64(u64::MAX),
            Value::Bool(true),
            Value::F64(1.5),
            Value::Utf8(String::from("12")),
            Value::List(vec![Value::I64(1)]),
            energy(vec![(0, Value::I64(1))]),
        ] {
            assert_eq!(reading.read(&wrong), None, "{reading:?} {wrong:?}");
        }
        assert!(!reading.is_cumulative());
    }
    for reading in [Reading::EnergyImported, Reading::EnergyExported] {
        assert!(reading.is_cumulative());
        assert_eq!(reading.read(&Value::Null), Some(None));
        // The energy alone, with every optional field, and with fields nobody knows.
        assert_eq!(
            reading.read(&energy(vec![(0, Value::I64(i64::MAX))])),
            Some(Some(i64::MAX))
        );
        assert_eq!(
            reading.read(&energy(vec![
                (1, Value::U32(800_000_000)),
                (2, Value::U32(800_000_060)),
                (3, Value::U64(1)),
                (4, Value::U64(60_001)),
                (0, Value::U32(123_456)),
                (5, Value::I64(9)),
                (6, Value::I64(9)),
                (77, Value::Utf8(String::from("?"))),
            ])),
            Some(Some(123_456))
        );
        // The wrong shape says nothing: no energy, an energy that is no integer or does
        // not fit, a bare number, a list.
        for wrong in [
            energy(Vec::new()),
            energy(vec![(1, Value::U32(5))]),
            energy(vec![(0, Value::Null)]),
            energy(vec![(0, Value::Utf8(String::from("5")))]),
            energy(vec![(0, Value::U64(u64::MAX))]),
            energy(vec![(0, energy(vec![(0, Value::I64(5))]))]),
            Value::I64(5),
            Value::List(vec![energy(vec![(0, Value::I64(5))])]),
            Value::Bool(false),
        ] {
            assert_eq!(reading.read(&wrong), None, "{reading:?} {wrong:?}");
        }
    }
    // Every reading has an attribute of its own.
    for reading in Reading::ALL {
        let (cluster, attribute) = reading.path();
        assert_eq!(Reading::from_path(cluster, attribute), Some(reading));
    }
    assert_eq!(
        Reading::from_path(ClusterId::new(0x0090), AttributeId::new(0x000B)),
        None
    );
    assert_eq!(
        Reading::from_path(ClusterId::new(0x0006), AttributeId::new(0x0008)),
        None
    );
}

#[test]
fn the_meters_of_a_node_are_the_endpoints_that_serve_a_reading() {
    let structure = node(vec![
        (0, endpoint(&[0x0016], &[(0x0028, 0, &[0x0003])])),
        // A plug that measures on its own endpoint.
        (1, endpoint(&[0x010A, 0x0510], &[ON_OFF, POWER, ENERGY])),
        // An electrical sensor on an endpoint of its own, with the exported energy only.
        (
            2,
            endpoint(&[0x0510], &[(0x0091, 0b110, &[0x0000, 0x0002])]),
        ),
        // A plug that does not measure, and one whose cluster has none of the attributes.
        (3, endpoint(&[0x010A], &[ON_OFF])),
        (
            4,
            endpoint(&[0x010A], &[ON_OFF, (0x0090, 0b10, &[0x0000, 0x000B])]),
        ),
    ]);
    let label = Value::List(vec![Value::Struct(vec![(
        3,
        Value::Utf8(String::from("Solar")),
    )])]);
    let meters = readings::meters(&structure, |endpoint, cluster, attribute| {
        ((endpoint.raw(), cluster.raw(), attribute.raw()) == (2, 0x001D, 0x0004)).then_some(&label)
    });
    assert_eq!(
        meters,
        vec![
            Meter {
                endpoint: EndpointId::new(1),
                label: None,
                readings: vec![
                    Reading::Power,
                    Reading::Voltage,
                    Reading::Current,
                    Reading::EnergyImported
                ],
            },
            Meter {
                endpoint: EndpointId::new(2),
                label: Some(String::from("Solar")),
                readings: vec![Reading::EnergyExported],
            },
        ]
    );
    // The parts are what they were: the plug is a part, the sensor is none.
    let (parts, not_exposed) = describe(&structure, no_values);
    assert_eq!(
        parts
            .iter()
            .map(|part| part.endpoint.raw())
            .collect::<Vec<_>>(),
        [1, 3, 4]
    );
    assert_eq!(
        not_exposed
            .iter()
            .map(|entry| (entry.endpoint.raw(), entry.reason))
            .collect::<Vec<_>>(),
        [
            (0, NotExposedReason::Structure),
            (2, NotExposedReason::NoKind)
        ]
    );

    // A meter reads its own readings and no others.
    let power = Value::I64(1_234);
    let exported = Value::Struct(vec![(0, Value::I64(5))]);
    let reported =
        |cluster: ClusterId, attribute: AttributeId| match (cluster.raw(), attribute.raw()) {
            (0x0090, 0x0008) => Some(&power),
            (0x0091, 0x0002) => Some(&exported),
            _ => None,
        };
    assert_eq!(meters[0].value(Reading::Power, reported), Some(Some(1_234)));
    assert_eq!(meters[0].value(Reading::Voltage, reported), None);
    assert_eq!(meters[0].value(Reading::EnergyExported, reported), None);
    assert_eq!(
        meters[1].value(Reading::EnergyExported, reported),
        Some(Some(5))
    );
    assert_eq!(
        meters[0].reading_from(ClusterId::new(0x0090), AttributeId::new(0x0008)),
        Some(Reading::Power)
    );
    assert_eq!(
        meters[1].reading_from(ClusterId::new(0x0090), AttributeId::new(0x0008)),
        None
    );
}

fn plug(node: NodeId) -> ControlledDevice {
    let structure = self::node(vec![
        (3, endpoint(&[0x010A, 0x0510], &[ON_OFF, POWER, ENERGY])),
        (4, endpoint(&[0x0510], &[POWER])),
    ]);
    let (parts, not_exposed) = describe(&structure, no_values);
    ControlledDevice {
        node,
        name: String::from("Plug"),
        topic: String::from("plug"),
        mirrored: true,
        set_allowed: true,
        parts,
        not_exposed,
        meters: readings::meters(&structure, no_values),
    }
}

fn reading(endpoint: EndpointId, reading: Reading, value: Option<Measured>) -> ReadingChange {
    ReadingChange {
        endpoint,
        reading,
        value,
    }
}

#[test]
fn readings_are_kept_with_the_device_and_reported_only_when_they_differ() {
    const SENSOR: EndpointId = EndpointId::new(4);
    let hub = ControlledHub::new();
    let devices = hub.devices();
    hub.put_measured(
        plug(NODE),
        true,
        BTreeMap::new(),
        [
            ((EP, Reading::Power), Some(1_000)),
            ((EP, Reading::Voltage), None),
            // No meter there, and a reading the meter does not have: dropped.
            ((EndpointId::new(9), Reading::Power), Some(1)),
            ((SENSOR, Reading::EnergyImported), Some(1)),
        ]
        .into(),
    );
    let (snapshot, mut changes) = devices.watch();
    assert_eq!(
        snapshot[0].readings,
        [
            ((EP, Reading::Power), Some(1_000)),
            ((EP, Reading::Voltage), None)
        ]
        .into()
    );

    // The same again says nothing.
    let now = devices.device(NODE).expect("known");
    hub.put_measured(plug(NODE), true, now.values.clone(), now.readings.clone());
    hub.readings(
        NODE,
        vec![
            // Unchanged: not reported, a number as little as a null.
            reading(EP, Reading::Power, Some(Some(1_000))),
            reading(EP, Reading::Voltage, Some(None)),
            // The last of two counts.
            reading(EP, Reading::Current, Some(Some(1))),
            reading(EP, Reading::Current, Some(Some(i64::MAX))),
            reading(SENSOR, Reading::Power, Some(Some(-5))),
            // No meter, no such reading on the meter, nothing to forget: dropped.
            reading(EndpointId::new(9), Reading::Power, Some(Some(1))),
            reading(SENSOR, Reading::EnergyImported, Some(Some(1))),
            reading(SENSOR, Reading::Voltage, None),
        ],
    );
    hub.readings(NODE, vec![reading(EP, Reading::Power, Some(Some(1_000)))]);
    hub.readings(NODE, vec![reading(SENSOR, Reading::Power, Some(Some(-5)))]);
    // A null after a number, and a reading that is not known any more.
    hub.readings(
        NODE,
        vec![
            reading(EP, Reading::Power, Some(None)),
            reading(EP, Reading::Voltage, None),
        ],
    );
    hub.readings(
        NodeId::new(99),
        vec![reading(EP, Reading::Power, Some(None))],
    );

    assert_eq!(
        block_on(changes.next()),
        Some(ControlledChange::Readings {
            node: NODE,
            readings: vec![
                reading(EP, Reading::Current, Some(Some(i64::MAX))),
                reading(SENSOR, Reading::Power, Some(Some(-5))),
            ],
        })
    );
    assert_eq!(
        block_on(changes.next()),
        Some(ControlledChange::Readings {
            node: NODE,
            readings: vec![
                reading(EP, Reading::Power, Some(None)),
                reading(EP, Reading::Voltage, None),
            ],
        })
    );
    assert_eq!(poll_once(changes.next()), None);
    assert_eq!(
        devices.device(NODE).expect("known").readings,
        [
            ((EP, Reading::Power), None),
            ((EP, Reading::Current), Some(i64::MAX)),
            ((SENSOR, Reading::Power), Some(-5)),
        ]
        .into()
    );

    // A device that is put without readings has none; values and readings do not mix.
    hub.put(plug(NODE), true, BTreeMap::new());
    let Some(ControlledChange::Device(state)) = block_on(changes.next()) else {
        panic!("the device changed");
    };
    assert!(state.readings.is_empty());
    assert_eq!(state.device.meters.len(), 2);
}

/// The Power Topology with `TreeTopology`, the complete power measurement of alternating
/// current with `Voltage` and `ActiveCurrent`, and the cumulative imported energy.
const TOPOLOGY_TREE: (u32, u32, &[u32]) = (0x009C, 0b010, &[]);
const TOPOLOGY_NODE: (u32, u32, &[u32]) = (0x009C, 0b001, &[]);
const FULL_POWER: (u32, u32, &[u32]) = (
    0x0090,
    0b10,
    // With the global attributes a device lists too.
    &[
        0x0000, 0x0001, 0x0002, 0x0004, 0x0005, 0x0008, 0xFFFC, 0xFFFD,
    ],
);
const FULL_ENERGY: (u32, u32, &[u32]) = (0x0091, 0b0101, &[0x0000, 0x0001, 0xFFFB]);
const SENSOR_PLUG: [u32; 2] = [0x010A, 0x0510];

fn electrical_of(endpoints: Vec<(u16, EndpointStructure)>, endpoint: u16) -> Electrical {
    let (parts, _) = describe(&node(endpoints), no_values);
    parts
        .into_iter()
        .find(|part| part.endpoint.raw() == endpoint)
        .expect("the part")
        .electrical
}

fn sensor_of(clusters: &[(u32, u32, &[u32])]) -> Electrical {
    let mut all = vec![ON_OFF];
    all.extend_from_slice(clusters);
    electrical_of(vec![(1, endpoint(&SENSOR_PLUG, &all))], 1)
}

fn ids(ids: &[u32]) -> Vec<AttributeId> {
    ids.iter().copied().map(AttributeId::new).collect()
}

#[test]
fn the_electrical_sensor_of_a_part_is_the_devices_clusters() {
    let Electrical::Sensor(sensor) = sensor_of(&[TOPOLOGY_TREE, FULL_POWER, FULL_ENERGY]) else {
        panic!("the plug has a sensor");
    };
    assert_eq!(sensor.device_type.id, DeviceTypeId::new(0x0510));
    assert_eq!(sensor.device_type.revision, 1);
    let [topology, power, energy] = sensor.clusters.as_slice() else {
        panic!("three clusters: {:?}", sensor.clusters);
    };
    // Revision, feature map and attributes are the device's; the global attributes are
    // the engine's to serve and are not listed.
    assert_eq!(topology.description.id, ClusterId::new(0x009C));
    assert_eq!(topology.description.feature_map, 0b010);
    assert!(topology.description.attributes.is_empty());
    assert!(topology.required.is_empty());
    assert_eq!(power.description.id, ClusterId::new(0x0090));
    assert_eq!(power.description.revision, 1);
    assert_eq!(power.description.feature_map, 0b10);
    assert_eq!(
        power.description.attributes,
        ids(&[0x0000, 0x0001, 0x0002, 0x0004, 0x0005, 0x0008])
    );
    assert_eq!(power.required, ids(&[0x0000, 0x0001, 0x0002, 0x0008]));
    assert!(power.description.events.is_empty());
    assert_eq!(energy.description.id, ClusterId::new(0x0091));
    assert_eq!(energy.description.feature_map, 0b0101);
    assert_eq!(energy.description.attributes, ids(&[0x0000, 0x0001]));
    assert_eq!(energy.required, ids(&[0x0000, 0x0001]));
    // `CumulativeEnergyMeasured`, and no periodic event.
    assert_eq!(energy.description.events, [EventId::new(0)]);
    for cluster in &sensor.clusters {
        assert!(cluster.description.accepted_commands.is_empty());
        assert!(cluster.description.manage_writes.is_empty());
    }

    // The attributes are raw attributes of the part, and only they.
    let power_cluster = ClusterId::new(0x0090);
    assert_eq!(sensor.attributes().count(), 8);
    assert_eq!(
        sensor.attribute_from(power_cluster, AttributeId::new(0x0008)),
        Some(Attribute::Raw(power_cluster, AttributeId::new(0x0008)))
    );
    assert_eq!(
        sensor.attribute_from(power_cluster, AttributeId::new(0x000B)),
        None
    );
    assert_eq!(
        sensor.attribute_from(power_cluster, AttributeId::new(0xFFFC)),
        None
    );
    assert_eq!(
        sensor.attribute_from(ClusterId::new(0x0006), AttributeId::new(0x0000)),
        None
    );

    // An event a cluster lists is passed on with its fields; any other is none.
    let fields = Value::Struct(vec![(0, Value::Struct(vec![(0, Value::I64(5))]))]);
    assert_eq!(
        sensor.event(ClusterId::new(0x0091), EventId::new(0), &fields),
        Some(DeviceEvent::Raw {
            cluster: ClusterId::new(0x0091),
            event: EventId::new(0),
            payload: fields.clone(),
        })
    );
    assert_eq!(
        sensor.event(ClusterId::new(0x0091), EventId::new(1), &fields),
        None
    );
    assert_eq!(sensor.event(power_cluster, EventId::new(0), &fields), None);
}

#[test]
fn the_features_of_the_device_decide_what_is_mandatory_and_which_events_there_are() {
    // Both energies, cumulative and periodic: four attributes and two events.
    let energy: (u32, u32, &[u32]) = (0x0091, 0b1111, &[0, 1, 2, 3, 4, 5]);
    // Harmonics and power quality, with `Ranges`.
    let power: (u32, u32, &[u32]) = (0x0090, 0b11010, &[0, 1, 2, 3, 8, 0x0F, 0x10]);
    let Electrical::Sensor(sensor) = sensor_of(&[TOPOLOGY_TREE, power, energy]) else {
        panic!("the plug has a sensor");
    };
    assert_eq!(sensor.clusters[1].required, ids(&[0, 1, 2, 8, 0x0F, 0x10]));
    assert_eq!(sensor.clusters[1].description.events, [EventId::new(0)]);
    assert_eq!(sensor.clusters[2].required, ids(&[0, 1, 2, 3, 4]));
    assert_eq!(
        sensor.clusters[2].description.events,
        [EventId::new(0), EventId::new(1)]
    );
    // The optional `CumulativeEnergyReset` is listed, and not required.
    assert_eq!(
        sensor.clusters[2].description.attributes,
        ids(&[0, 1, 2, 3, 4, 5])
    );
}

#[test]
fn a_cluster_the_device_does_not_serve_completely_is_left_out() {
    let clusters_of = |electrical: Electrical| -> Vec<u32> {
        match electrical {
            Electrical::Sensor(sensor) => sensor
                .clusters
                .iter()
                .map(|cluster| cluster.description.id.raw())
                .collect(),
            other => panic!("a sensor was expected: {other:?}"),
        }
    };
    // The power measurement without its mandatory `Accuracy`: the energy stays.
    let no_accuracy: (u32, u32, &[u32]) = (0x0090, 0b10, &[0x0000, 0x0001, 0x0008]);
    assert_eq!(
        clusters_of(sensor_of(&[TOPOLOGY_TREE, no_accuracy, FULL_ENERGY])),
        [0x009C, 0x0091]
    );
    // An energy measurement that says it counts and lists no count; one whose features
    // are none the cluster allows (neither imported nor exported; neither kind of count).
    for broken in [
        (0x0091, 0b0101, &[0x0000][..]),
        (0x0091, 0b0100, &[0x0000, 0x0001][..]),
        (0x0091, 0b0001, &[0x0000, 0x0001][..]),
    ] {
        assert_eq!(
            clusters_of(sensor_of(&[TOPOLOGY_TREE, FULL_POWER, broken])),
            [0x009C, 0x0090]
        );
    }
    // A power measurement of neither kind of current, and one with harmonics it does not
    // list.
    for broken in [
        (0x0090, 0b00, &[0x0000, 0x0001, 0x0002, 0x0008][..]),
        (0x0090, 0b1010, &[0x0000, 0x0001, 0x0002, 0x0008][..]),
    ] {
        assert_eq!(
            clusters_of(sensor_of(&[TOPOLOGY_TREE, broken, FULL_ENERGY])),
            [0x009C, 0x0091]
        );
    }
    // The energy alone is a sensor, the power alone too.
    assert_eq!(
        clusters_of(sensor_of(&[TOPOLOGY_TREE, FULL_ENERGY])),
        [0x009C, 0x0091]
    );
    assert_eq!(
        clusters_of(sensor_of(&[TOPOLOGY_TREE, FULL_POWER])),
        [0x009C, 0x0090]
    );

    // A cluster whose revision or feature map the device never reported is not served.
    let mut unversioned = endpoint(
        &SENSOR_PLUG,
        &[ON_OFF, TOPOLOGY_TREE, FULL_POWER, FULL_ENERGY],
    );
    unversioned
        .clusters
        .get_mut(&ClusterId::new(0x0090))
        .expect("the cluster")
        .revision = None;
    unversioned
        .clusters
        .get_mut(&ClusterId::new(0x0091))
        .expect("the cluster")
        .feature_map = None;
    assert!(matches!(
        electrical_of(vec![(1, unversioned)], 1),
        Electrical::LeftOut(_)
    ));
}

#[test]
fn a_sensor_that_cannot_be_said_for_this_node_is_left_out_with_the_reason() {
    let left_out = |electrical: Electrical| match electrical {
        Electrical::LeftOut(why) => why,
        other => panic!("expected to be left out: {other:?}"),
    };
    // Neither measurement cluster, or neither complete.
    assert!(left_out(sensor_of(&[TOPOLOGY_TREE])).contains("neither the power nor the energy"));
    // No Power Topology, which the device type makes mandatory.
    assert!(left_out(sensor_of(&[FULL_POWER, FULL_ENERGY])).contains("without the Power Topology"));
    // A set that changes, and mixes that are none of the topologies.
    for features in [0b1100, 0b0011, 0b0110, 0b0000] {
        let topology: (u32, u32, &[u32]) = (0x009C, features, &[0x0000]);
        assert!(
            left_out(sensor_of(&[topology, FULL_POWER, FULL_ENERGY]))
                .contains("cannot be said of this node"),
            "{features:#b}"
        );
    }

    // The whole node is this part when it is the only part of the device.
    assert!(matches!(
        sensor_of(&[TOPOLOGY_NODE, FULL_POWER]),
        Electrical::Sensor(sensor) if sensor.clusters[0].description.feature_map == 0b010
    ));
    let plug = || endpoint(&SENSOR_PLUG, &[ON_OFF, TOPOLOGY_NODE, FULL_POWER]);
    // Root and an endpoint that is no part beside it change nothing of that.
    let structural = vec![
        (0, endpoint(&[0x0016], &[(0x0028, 0, &[0x0003])])),
        (1, plug()),
        (2, endpoint(&[0x0011], &[])),
    ];
    assert!(matches!(
        electrical_of(structural, 1),
        Electrical::Sensor(_)
    ));
    // A second part does: the power of the whole node is more than this endpoint's.
    let two_parts = vec![(1, plug()), (2, endpoint(&[0x0100], &[ON_OFF]))];
    assert!(left_out(electrical_of(two_parts.clone(), 1)).contains("cannot be said"));
    assert_eq!(electrical_of(two_parts, 2), Electrical::None);

    // The endpoint and those below it are this part when there are none below it.
    let mut parent = endpoint(&SENSOR_PLUG, &[ON_OFF, TOPOLOGY_TREE, FULL_POWER]);
    assert!(matches!(
        electrical_of(vec![(1, parent.clone())], 1),
        Electrical::Sensor(_)
    ));
    parent.parts = vec![EndpointId::new(2)];
    let with_child = vec![(1, parent), (2, endpoint(&[0x0100], &[ON_OFF]))];
    assert!(left_out(electrical_of(with_child, 1)).contains("cannot be said"));

    // Without the device type the clusters are no sensor, whatever they hold.
    assert_eq!(
        electrical_of(
            vec![(
                1,
                endpoint(&[0x010A], &[ON_OFF, TOPOLOGY_TREE, FULL_POWER, FULL_ENERGY])
            )],
            1
        ),
        Electrical::None
    );
}

#[test]
fn what_is_served_of_a_sensor_follows_the_values_that_are_known() {
    let ranges: (u32, u32, &[u32]) = (0x0090, 0b10, &[0, 1, 2, 3, 4, 8]);
    let Electrical::Sensor(sensor) = sensor_of(&[TOPOLOGY_TREE, ranges, FULL_ENERGY]) else {
        panic!("the plug has a sensor");
    };
    let power = ClusterId::new(0x0090);
    let energy = ClusterId::new(0x0091);
    let raw = |cluster: ClusterId, id: u32| Attribute::Raw(cluster, AttributeId::new(id));
    let reported = Value::Null;
    let served = |missing: &[Attribute]| {
        sensor
            .served(|attribute| (!missing.contains(&attribute)).then_some(&reported))
            .map(|clusters| {
                clusters
                    .into_iter()
                    .map(|cluster| (cluster.id.raw(), cluster.attributes, cluster.events))
                    .collect::<Vec<_>>()
            })
    };
    // Everything is known: the clusters as the device has them.
    assert_eq!(
        served(&[]),
        Ok(vec![
            (0x009C, vec![], vec![]),
            (0x0090, ids(&[0, 1, 2, 3, 4, 8]), vec![EventId::new(0)]),
            (0x0091, ids(&[0, 1]), vec![EventId::new(0)]),
        ])
    );
    // An optional value that is not known is not listed, and with `Ranges` its event.
    assert_eq!(
        served(&[raw(power, 3), raw(power, 4)]),
        Ok(vec![
            (0x009C, vec![], vec![]),
            (0x0090, ids(&[0, 1, 2, 8]), vec![]),
            (0x0091, ids(&[0, 1]), vec![EventId::new(0)]),
        ])
    );
    // A mandatory value that is not known takes its cluster with it.
    assert_eq!(
        served(&[raw(power, 8)]),
        Ok(vec![
            (0x009C, vec![], vec![]),
            (0x0091, ids(&[0, 1]), vec![EventId::new(0)]),
        ])
    );
    // Without either measurement there is no sensor to serve.
    assert_eq!(
        served(&[raw(power, 2), raw(energy, 1)]),
        Err("the device has not reported the values a power or energy measurement needs")
    );
}

/// The layout of a plug as one is sold: the sensor before the plug in the device types,
/// clusters of revision 1, a `SetTopology` whose list is the plug's own endpoint, the power
/// measurement with the RMS readings, the energy measurement with all four energies.
const REAL_TOPOLOGY: (u32, u32, &[u32]) = (0x009C, 0b0100, &[0x0000, 0xFFFB, 0xFFFC, 0xFFFD]);
const REAL_POWER: (u32, u32, &[u32]) = (0x0090, 0b10, &[0, 1, 2, 8, 11, 12, 0xFFFB]);
const REAL_ENERGY: (u32, u32, &[u32]) = (0x0091, 0b1111, &[0, 1, 2, 3, 4, 0xFFFB]);

fn real_plug() -> EndpointStructure {
    endpoint(
        &[0x0510, 0x010A],
        &[ON_OFF, REAL_TOPOLOGY, REAL_POWER, REAL_ENERGY],
    )
}

/// A set of endpoints that is the endpoint itself is that endpoint: the part says so as a
/// tree with nothing below it, for as long as the device reports that list.
#[test]
fn a_set_of_the_endpoint_alone_is_served_as_the_endpoint() {
    let Electrical::Sensor(sensor) = electrical_of(vec![(1, real_plug())], 1) else {
        panic!("the plug has a sensor");
    };
    assert_eq!(sensor.set_of, Some(EndpointId::new(1)));
    let topology = &sensor.clusters[0].description;
    assert_eq!(
        (topology.id.raw(), topology.revision, topology.feature_map),
        (0x009C, 1, 0b010)
    );
    assert_eq!(topology.attributes, vec![], "a tree has no attribute");
    // The clusters are the device's: revision 1, its features, its attributes, the events
    // of cumulative and periodic energy.
    let listed: Vec<_> = sensor.clusters[1..]
        .iter()
        .map(|cluster| {
            let description = &cluster.description;
            (
                description.id.raw(),
                description.revision,
                description.feature_map,
                description.attributes.clone(),
                description.events.clone(),
                cluster.required.clone(),
            )
        })
        .collect();
    assert_eq!(
        listed,
        vec![
            (
                0x0090,
                1,
                0b10,
                ids(&[0, 1, 2, 8, 11, 12]),
                vec![],
                ids(&[0, 1, 2, 8])
            ),
            (
                0x0091,
                1,
                0b1111,
                ids(&[0, 1, 2, 3, 4]),
                vec![EventId::new(0), EventId::new(1)],
                ids(&[0, 1, 2, 3, 4])
            ),
        ]
    );
    // The list is watched, though it is not served.
    let list = Attribute::Raw(ClusterId::new(0x009C), AttributeId::new(0));
    assert_eq!(list, electrical::AVAILABLE_ENDPOINTS);
    assert_eq!(sensor.attributes().next(), Some(list));
    assert_eq!(
        sensor.attribute_from(ClusterId::new(0x009C), AttributeId::new(0)),
        Some(list)
    );

    // What is served follows the list the device reports.
    let known = Value::Null;
    let with = |reported: Option<Value>| {
        sensor
            .served(|attribute| {
                if attribute == list {
                    reported.as_ref()
                } else {
                    Some(&known)
                }
            })
            .map(|clusters| {
                clusters
                    .iter()
                    .map(|cluster| {
                        (
                            cluster.id.raw(),
                            cluster.feature_map,
                            cluster.attributes.len(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
    };
    let served = Ok(vec![
        (0x009C, 0b010, 0),
        (0x0090, 0b10, 6),
        (0x0091, 0b1111, 5),
    ]);
    for own in [Value::U8(1), Value::U16(1), Value::U32(1), Value::U64(1)] {
        assert_eq!(with(Some(Value::List(vec![own]))), served);
    }
    let refused = |reported: Option<Value>| with(reported).expect_err("no sensor");
    assert!(refused(None).contains("has not reported the endpoints"));
    assert!(refused(Some(Value::List(vec![]))).contains("lists no endpoint"));
    for others in [
        vec![Value::U16(2)],
        vec![Value::U16(1), Value::U16(2)],
        vec![Value::U16(1), Value::U16(1)],
        vec![Value::I16(1)],
        vec![Value::Null],
        vec![Value::Utf8("1".into())],
    ] {
        assert!(
            refused(Some(Value::List(others.clone()))).contains("other endpoints"),
            "{others:?}"
        );
    }
    for no_list in [Value::Null, Value::U16(1), Value::Struct(vec![])] {
        assert!(refused(Some(no_list)).contains("is no list"));
    }

    // A set is the endpoint alone only with nothing below it, as a tree is.
    let mut parent = real_plug();
    parent.parts = vec![EndpointId::new(2)];
    let with_child = vec![(1, parent), (2, endpoint(&[0x0100], &[ON_OFF]))];
    assert!(matches!(
        electrical_of(with_child, 1),
        Electrical::LeftOut(why) if why.contains("cannot be said")
    ));
    // Another part of the device does not concern it: the set says which endpoint.
    let two_parts = vec![(1, real_plug()), (2, endpoint(&[0x0100], &[ON_OFF]))];
    assert!(matches!(electrical_of(two_parts, 1), Electrical::Sensor(_)));
    // The topologies that need no value have none to watch.
    let Electrical::Sensor(tree) = sensor_of(&[TOPOLOGY_TREE, FULL_POWER]) else {
        panic!("the plug has a sensor");
    };
    assert_eq!(tree.set_of, None);
    assert_eq!(
        tree.attribute_from(ClusterId::new(0x009C), AttributeId::new(0)),
        None
    );
}

/// The shape of a value of the measuring clusters: a number, a structure or a list where
/// the attribute is one, a null only where it may be, anything for an attribute that is
/// not known here.
#[test]
fn a_value_fits_its_attribute_by_its_shape() {
    use super::electrical::fits;
    let power = ClusterId::new(0x0090);
    let energy = ClusterId::new(0x0091);
    let at = AttributeId::new;
    let structure = Value::Struct(vec![(0, Value::I64(1))]);
    let list = Value::List(vec![]);

    // PowerMode and NumberOfMeasurementTypes: numbers, never null.
    assert!(fits(power, at(0), &Value::U8(2)));
    assert!(!fits(power, at(0), &Value::Null));
    assert!(!fits(power, at(1), &Value::Utf8("3".into())));
    // Accuracy and Ranges: lists.
    assert!(fits(power, at(2), &list));
    assert!(!fits(power, at(2), &structure));
    assert!(!fits(power, at(3), &Value::Null));
    // The measurements: a number of any width, or null.
    for attribute in (0x04..=0x0E).chain([0x11, 0x12]) {
        assert!(fits(power, at(attribute), &Value::I64(i64::MIN)));
        assert!(fits(power, at(attribute), &Value::U16(230)));
        assert!(fits(power, at(attribute), &Value::Null));
        assert!(!fits(power, at(attribute), &Value::Bool(true)));
        assert!(!fits(power, at(attribute), &Value::F64(1.5)));
        assert!(!fits(power, at(attribute), &structure));
    }
    // The harmonics: lists or null.
    assert!(fits(power, at(0x0F), &list));
    assert!(fits(power, at(0x10), &Value::Null));
    assert!(!fits(power, at(0x0F), &Value::I64(1)));
    // The energy measurement: its accuracy a structure, the energies structures or null.
    assert!(fits(energy, at(0), &structure));
    assert!(!fits(energy, at(0), &Value::Null));
    for attribute in 1..=5 {
        assert!(fits(energy, at(attribute), &structure));
        assert!(fits(energy, at(attribute), &Value::Null));
        assert!(!fits(energy, at(attribute), &Value::I64(18_250_000)));
    }
    // What is not known here is the device's to say.
    assert!(fits(power, at(0x40), &Value::Utf8("new".into())));
    assert!(fits(ClusterId::new(0x009C), at(2), &Value::Bool(true)));
    // The endpoints of a Power Topology: lists.
    assert!(fits(ClusterId::new(0x009C), at(0), &list));
    assert!(!fits(ClusterId::new(0x009C), at(0), &Value::Null));
    assert!(!fits(ClusterId::new(0x009C), at(1), &Value::U16(1)));
}

/// A host from before there were firmware updates.
struct WithoutUpdates;

impl ControlledHost for WithoutUpdates {
    fn request(
        &self,
        _: NodeId,
        _: Vec<ControlRequest>,
    ) -> BoxFuture<'static, Result<(), SetError>> {
        Box::pin(core::future::ready(Ok(())))
    }
}

#[test]
fn the_firmware_of_a_device_is_kept_with_it_and_reported_only_when_it_differs() {
    let hub = ControlledHub::new();
    let devices = hub.devices();
    let firmware = FirmwareUpdate {
        installed: Some(FirmwareVersion {
            number: 1,
            text: None,
        }),
        ..FirmwareUpdate::default()
    };
    // Nothing is kept for a device the hub does not have.
    hub.update(NODE, Some(firmware.clone()));
    hub.put(lamp(NODE, "lamp"), true, BTreeMap::new());
    let (snapshot, mut changes) = devices.watch();
    assert_eq!(snapshot[0].update, None);

    hub.update(NODE, None);
    hub.update(NODE, Some(firmware.clone()));
    hub.update(NODE, Some(firmware.clone()));
    assert_eq!(
        block_on(changes.next()),
        Some(ControlledChange::Update {
            node: NODE,
            update: Some(Arc::new(firmware.clone())),
        })
    );
    assert_eq!(poll_once(changes.next()), None);

    // A device that changed keeps what is known of its firmware.
    hub.put(lamp(NODE, "desk"), true, BTreeMap::new());
    let Some(ControlledChange::Device(state)) = block_on(changes.next()) else {
        panic!("the device changed");
    };
    assert_eq!(state.update.as_deref(), Some(&firmware));

    hub.update(NODE, None);
    assert_eq!(
        block_on(changes.next()),
        Some(ControlledChange::Update {
            node: NODE,
            update: None,
        })
    );
    // A device that left takes it along.
    hub.update(NODE, Some(firmware));
    hub.remove(NODE);
    hub.put(lamp(NODE, "lamp"), true, BTreeMap::new());
    assert_eq!(devices.device(NODE).expect("known").update, None);
}

#[test]
fn an_installation_reaches_the_host_with_its_version_or_says_why_not() {
    let hub = ControlledHub::new();
    let devices = hub.devices();
    let install = || block_on(devices.install_update(NODE, 2));
    assert_eq!(install(), Err(SetError::NotRunning));
    let host = Arc::new(Recording::default());
    hub.set_host(Some(host.clone()));
    assert_eq!(install(), Err(SetError::UnknownDevice));
    hub.put(lamp(NODE, "lamp"), true, BTreeMap::new());
    assert!(matches!(install(), Err(SetError::Unsupported(_))));

    // The hub does not decide which version it is; the host knows what was found.
    hub.update(NODE, Some(FirmwareUpdate::default()));
    assert_eq!(install(), Ok(()));
    *host.answer.lock().unwrap() = Some(SetError::Failed(String::from("not the one found")));
    assert_eq!(
        install(),
        Err(SetError::Failed(String::from("not the one found")))
    );
    assert_eq!(*host.installs.lock().unwrap(), [(NODE, 2), (NODE, 2)]);

    let mut read_only = lamp(NODE, "lamp");
    read_only.set_allowed = false;
    hub.put(read_only, true, BTreeMap::new());
    assert_eq!(install(), Err(SetError::ReadOnly));
    assert_eq!(host.installs.lock().unwrap().len(), 2);
    assert!(host.asked.lock().unwrap().is_empty());

    // A host that knows nothing of updates keeps working and refuses.
    hub.put(lamp(NODE, "lamp"), true, BTreeMap::new());
    hub.set_host(Some(Arc::new(WithoutUpdates)));
    assert!(matches!(install(), Err(SetError::Unsupported(_))));
}
