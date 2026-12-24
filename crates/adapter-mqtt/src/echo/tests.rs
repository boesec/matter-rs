use std::sync::Arc;

use matter_rs_bridge::{Attribute, DeviceCommand, DeviceKey, DeviceKind, PartIndex, SystemMode};
use matter_rs_engine::Value;

use super::{Echo, expect, unconfirmable};
use crate::attributes::{self, SYSTEM_MODE};
use crate::mapping::{DeviceDefinition, PartDefinition, ResolvedDevice, resolve};

fn device(kinds: &[DeviceKind], mapping: &str) -> ResolvedDevice {
    resolve(&DeviceDefinition {
        layout: matter_rs_bridge::Layout::Composed,
        key: DeviceKey::new("dev").unwrap(),
        name: String::from("Device"),
        parts: kinds
            .iter()
            .map(|kind| PartDefinition {
                kind: *kind,
                label: None,
                name: None,
            })
            .collect(),
        mapping: Arc::new(toml::from_str(mapping).expect("the mapping parses")),
    })
    .expect("the mapping resolves")
}

/// What `command` waits for on part 0 when the device's current values are `values`.
fn echo_of(
    device: &ResolvedDevice,
    command: &DeviceCommand,
    values: &[(Attribute, Value)],
) -> Option<Echo> {
    let values = values.to_vec();
    expect(device, 0, command, &move |part: PartIndex, attribute| {
        (part == 0)
            .then(|| {
                values
                    .iter()
                    .find(|(a, _)| *a == attribute)
                    .map(|(_, v)| v.clone())
            })
            .flatten()
    })
}

#[test]
fn every_watched_item_names_an_attribute_of_the_table() {
    for name in [
        "on-off",
        "level",
        "color-temperature",
        "hue",
        "saturation",
        "color-x",
        "color-y",
        "position",
        "tilt",
        "moving",
        "heating-setpoint",
        "cooling-setpoint",
        SYSTEM_MODE,
    ] {
        assert!(
            attributes::by_name(name).is_some_and(|a| a.attribute.is_some()),
            "{name}"
        );
    }
}

#[test]
fn a_switch_waits_for_the_commanded_state() {
    let lamp = device(&[DeviceKind::OnOffLight], "source = \"hue/lamp\"");
    let command = DeviceCommand::SetOnOff { on: true };
    let mut echo = echo_of(&lamp, &command, &[(Attribute::OnOff, Value::Bool(false))]).unwrap();
    assert!(!echo.is_met());
    // Another attribute, or the old state again, is no echo.
    assert!(!echo.report(0, Attribute::CurrentLevel, &Value::Bool(true)));
    assert!(!echo.report(1, Attribute::OnOff, &Value::Bool(true)));
    assert!(!echo.report(0, Attribute::OnOff, &Value::Bool(false)));
    assert!(!echo.is_met());
    assert!(echo.report(0, Attribute::OnOff, &Value::Bool(true)));
    assert!(echo.is_met());

    // A lamp that is on already meets an `on` at once.
    let echo = echo_of(&lamp, &command, &[(Attribute::OnOff, Value::Bool(true))]).unwrap();
    assert!(echo.is_met());
}

#[test]
fn a_level_waits_for_the_target_or_a_step_towards_it_and_for_its_on_off() {
    // A source that counts in percent: 200 goes out as 79 and comes back as 201.
    let lamp = device(
        &[DeviceKind::DimmableLight],
        "source = \"hue/lamp\"\n[items.level]\nscale = [0, 100]\n",
    );
    let command = DeviceCommand::SetLevel {
        level: 200,
        transition: None,
        on_off: Some(true),
    };
    let values = [
        (Attribute::OnOff, Value::Bool(false)),
        (Attribute::CurrentLevel, Value::U8(10)),
    ];
    let mut echo = echo_of(&lamp, &command, &values).unwrap();
    // Away from the target, or the old value: no echo.
    assert!(!echo.report(0, Attribute::CurrentLevel, &Value::U8(5)));
    assert!(!echo.report(0, Attribute::CurrentLevel, &Value::U8(10)));
    // On the way: the level is confirmed; the on/off state still waits.
    assert!(echo.report(0, Attribute::CurrentLevel, &Value::U8(60)));
    assert!(!echo.is_met());
    assert!(echo.report(0, Attribute::OnOff, &Value::Bool(true)));
    assert!(echo.is_met());

    // The target as the source rounds it counts as well.
    let mut echo = echo_of(
        &lamp,
        &DeviceCommand::SetLevel {
            level: 200,
            transition: None,
            on_off: None,
        },
        &[(Attribute::CurrentLevel, Value::Null)],
    )
    .unwrap();
    let rounded = super::round_trip(lamp.item(0, "level").unwrap(), Value::U8(200));
    assert_eq!(rounded, Value::U8(201), "the scale rounds");
    assert!(!echo.report(0, Attribute::CurrentLevel, &Value::U8(100)));
    assert!(echo.report(0, Attribute::CurrentLevel, &rounded));
}

#[test]
fn a_level_that_switches_off_waits_for_the_state_only() {
    let lamp = device(&[DeviceKind::DimmableLight], "source = \"hue/lamp\"");
    let command = DeviceCommand::SetLevel {
        level: 1,
        transition: None,
        on_off: Some(false),
    };
    let values = [
        (Attribute::OnOff, Value::Bool(true)),
        (Attribute::CurrentLevel, Value::U8(100)),
    ];
    let mut echo = echo_of(&lamp, &command, &values).unwrap();
    assert!(echo.report(0, Attribute::OnOff, &Value::Bool(false)));
    assert!(echo.is_met());
}

#[test]
fn a_colour_waits_for_each_of_its_attributes() {
    let lamp = device(
        &[DeviceKind::ExtendedColorLight],
        "source = \"hue/lamp\"\n[items]\ncolor-temperature-min = { value = 153 }\n\
         color-temperature-max = { value = 500 }\n",
    );
    let command = DeviceCommand::SetColorXy {
        x: 1000,
        y: 2000,
        transition: None,
    };
    let values = [
        (Attribute::CurrentX, Value::U16(0)),
        (Attribute::CurrentY, Value::U16(0)),
    ];
    let mut echo = echo_of(&lamp, &command, &values).unwrap();
    assert!(echo.report(0, Attribute::CurrentX, &Value::U16(1000)));
    assert!(!echo.is_met());
    assert!(echo.report(0, Attribute::CurrentY, &Value::U16(1500)));
    assert!(echo.is_met());
}

#[test]
fn a_covering_waits_for_a_position_on_the_way_or_its_movement() {
    let blind = device(
        &[DeviceKind::WindowCovering],
        "source = \"hm/blind\"\n[items]\nposition = {}\nmoving = {}\n",
    );
    let at = |position: u16| {
        [
            (Attribute::LiftPosition, Value::U16(position)),
            (Attribute::CoveringOperationalStatus, Value::U8(0)),
        ]
    };
    let to = |percent100ths| DeviceCommand::SetLiftPosition { percent100ths };

    // Closing from 20 % to 75 %: a position on the way counts, one the other way does not.
    let mut echo = echo_of(&blind, &to(7500), &at(2000)).unwrap();
    assert!(!echo.report(0, Attribute::LiftPosition, &Value::U16(1000)));
    assert!(echo.report(0, Attribute::LiftPosition, &Value::U16(2500)));
    assert!(echo.is_met());
    // So does the movement in the right direction, and only that one.
    let mut echo = echo_of(&blind, &to(7500), &at(2000)).unwrap();
    assert!(!echo.report(0, Attribute::CoveringOperationalStatus, &Value::U8(0b01_01)));
    assert!(echo.report(0, Attribute::CoveringOperationalStatus, &Value::U8(0b10_10)));
    // Opening fully; a covering that is open already meets it at once.
    let mut echo = echo_of(&blind, &DeviceCommand::OpenCovering, &at(2000)).unwrap();
    assert!(echo.report(0, Attribute::LiftPosition, &Value::U16(0)));
    assert!(
        echo_of(&blind, &DeviceCommand::OpenCovering, &at(0))
            .unwrap()
            .is_met()
    );
    let mut echo = echo_of(&blind, &DeviceCommand::CloseCovering, &at(2000)).unwrap();
    assert!(echo.report(0, Attribute::CoveringOperationalStatus, &Value::U8(0b10_10)));
    // A stop waits for `moving` to say stopped; a covering that stands meets it at once.
    let moving = [(Attribute::CoveringOperationalStatus, Value::U8(0b10_10))];
    let mut echo = echo_of(&blind, &DeviceCommand::StopCovering, &moving).unwrap();
    assert!(!echo.report(0, Attribute::LiftPosition, &Value::U16(4000)));
    assert!(echo.report(0, Attribute::CoveringOperationalStatus, &Value::U8(0)));
    assert!(
        echo_of(&blind, &DeviceCommand::StopCovering, &at(4000))
            .unwrap()
            .is_met()
    );
}

#[test]
fn a_covering_without_moving_has_no_echo_for_a_stop() {
    let blind = device(
        &[DeviceKind::WindowCovering],
        "source = \"hm/blind\"\n[items]\nposition = {}\n",
    );
    assert!(echo_of(&blind, &DeviceCommand::StopCovering, &[]).is_none());
    assert!(echo_of(&blind, &DeviceCommand::OpenCovering, &[]).is_some());
    assert_eq!(unconfirmable(&blind), vec![String::from("stop")]);
    // Without position and movement nothing of a covering can be confirmed.
    let plain = device(&[DeviceKind::WindowCovering], "source = \"hm/blind\"");
    assert_eq!(unconfirmable(&plain), vec!["open", "close", "stop"]);
}

#[test]
fn a_thermostat_waits_for_its_setpoint_and_mode() {
    let valve = device(
        &[DeviceKind::Thermostat],
        "source = \"hm/valve\"\n[items]\nheating-setpoint = {}\n\
         heating-setpoint-min = { value = 5 }\nheating-setpoint-max = { value = 30 }\n",
    );
    let command = DeviceCommand::SetHeatingSetpoint { temperature: 2200 };
    let mut echo = echo_of(
        &valve,
        &command,
        &[(Attribute::OccupiedHeatingSetpoint, Value::I16(2000))],
    )
    .unwrap();
    // A setpoint does not travel: only the value itself is the echo.
    assert!(!echo.report(0, Attribute::OccupiedHeatingSetpoint, &Value::I16(2100)));
    assert!(echo.report(0, Attribute::OccupiedHeatingSetpoint, &Value::I16(2200)));
    let mut echo = echo_of(
        &valve,
        &DeviceCommand::SetSystemMode {
            mode: SystemMode::Heat,
        },
        &[(Attribute::SystemMode, Value::U8(0))],
    )
    .unwrap();
    assert!(echo.report(0, Attribute::SystemMode, &Value::U8(4)));
    assert!(unconfirmable(&valve).is_empty());
}

#[test]
fn what_is_not_mapped_or_fixed_has_no_echo() {
    // A lamp whose on/off state is fixed reports nothing to wait for.
    let lamp = device(
        &[DeviceKind::OnOffLight],
        "source = \"hue/lamp\"\n[items.on-off]\nvalue = true\n",
    );
    assert!(echo_of(&lamp, &DeviceCommand::SetOnOff { on: false }, &[]).is_none());
    assert_eq!(unconfirmable(&lamp), vec!["on/off"]);
    // Identification is never mapped, and not listed.
    let lamp = device(&[DeviceKind::OnOffLight], "source = \"hue/lamp\"");
    assert!(
        echo_of(
            &lamp,
            &DeviceCommand::Identify {
                duration: std::time::Duration::from_secs(1)
            },
            &[]
        )
        .is_none()
    );
    assert!(unconfirmable(&lamp).is_empty());
}

#[test]
fn a_composed_device_names_the_part() {
    let strip = device(
        &[DeviceKind::OnOffPlugInUnit, DeviceKind::OnOffPlugInUnit],
        "source = \"hm/strip\"\n[[parts]]\n[[parts]]\n[parts.items.on-off]\nvalue = false\n",
    );
    assert_eq!(unconfirmable(&strip), vec!["on/off of part 1"]);
}
