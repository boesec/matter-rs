//! The cluster semantics: from Matter commands and writes to target values and device commands.
//!
//! The bridge passes commands through with target values: every command that defines a resulting
//! state sets that state on the endpoint (`On` sets `OnOff`, `MoveToLevel` sets `CurrentLevel`,
//! `MoveToColorTemperature` sets `ColorTemperatureMireds` and `ColorMode`, ...) and becomes one
//! typed [`DeviceCommand`] for the adapter. Continuous commands (`Move`, `Step`, their colour
//! counterparts) are translated into the target they would reach: a step lands at the current
//! value plus or minus the step size, a move at the end of the range in its direction, with a
//! transition hint computed from the rate; `Stop` targets the current value with a zero
//! transition. Nothing is animated here; transitions are hints for the device behind the adapter.
//!
//! A window covering moves on its own time, and only the device knows where it is. A command
//! sets the *target* position and tells the adapter; the *current* position is what the adapter
//! reports. In between, the covering counts as opening or closing (`OperationalStatus`): from
//! the command until a reported position arrives at the target (within a tolerance), passes
//! it or turns away from it, which ends the movement and takes the target along. Positions on
//! the way leave the target as commanded. A covering stopped on the way at its wall switch is
//! ended by the travel timeout of the bridge, so that it is not "closing" for ever. An
//! adapter whose source says itself whether the covering moves reports the status instead
//! ([`PartFeature::MovementReports`]); [`follow_report`] is the half of this that runs when the
//! adapter reports a value.
//!
//! A thermostat keeps its setpoints within the limits its device has, and a write beyond them
//! is refused (`CONSTRAINT_ERROR`), never clamped: the controller learns that the device did
//! not take the value. With the `AutoMode` feature the cooling setpoint stays at least the
//! dead band above the heating setpoint; a write that comes closer moves the *other* setpoint
//! along, as the cluster prescribes, and is refused when that one cannot follow. The command
//! `SetpointRaiseLower` is the one place where a setpoint stops at its limit, because that is
//! what the command means. A system mode is accepted only when the part names it.
//!
//! The functions in this module are pure: they read the endpoint's values and return what the
//! bridge should set, answer and tell the adapter.

use alloc::vec::Vec;
use core::time::Duration;

use matter_rs_engine::{AttributeId, ClusterId, CommandId, Status, Value};

use crate::command::DeviceCommand;
use crate::command::SystemMode;
use crate::ids::{
    bridged_device_basic_information as bdbi, color_control as cc, identify, level_control as lc,
    on_off, thermostat as th, window_covering as wc,
};
use crate::kinds::{Access, following_limit};
use crate::model::{Attribute, Features, PartFeature};
use crate::plan::PlannedEndpoint;

/// What a Matter command amounts to.
#[derive(Debug, PartialEq)]
pub(crate) struct Translation {
    /// The status the bridge answers the client with.
    pub status: Status,
    /// The attribute values that result; the bridge sets them on the endpoint.
    pub changes: Vec<(ClusterId, AttributeId, Value)>,
    /// The commands for the adapter.
    pub commands: Vec<DeviceCommand>,
}

impl Translation {
    fn status(status: Status) -> Self {
        Self {
            status,
            changes: Vec::new(),
            commands: Vec::new(),
        }
    }

    fn success() -> Self {
        Self::status(Status::Success)
    }

    fn change(mut self, attribute: Attribute, value: impl Into<Value>) -> Self {
        let (cluster, id) = attribute.path();
        self.changes.push((cluster, id, value.into()));
        self
    }

    fn command(mut self, command: DeviceCommand) -> Self {
        self.commands.push(command);
        self
    }
}

/// What a Matter command means for an endpoint.
#[derive(Debug, PartialEq)]
pub(crate) enum CommandOutcome {
    /// The bridge handles it as described.
    Handled(Translation),
    /// A command of an extra cluster: the adapter answers.
    Forward,
}

/// What a Matter write means for an endpoint.
#[derive(Debug, PartialEq)]
pub(crate) enum WriteOutcome {
    /// The bridge accepts the write; the engine stores the value, the bridge keeps `stored` (in
    /// the attribute's width), persists it when the attribute is persisted, sets what else
    /// changes with it (`changes`) and tells the adapter with `commands`.
    Accepted {
        /// The written value in the attribute's width.
        stored: Value,
        /// Whether the value survives a restart.
        persist: bool,
        /// The other attribute values that change with the write: the setpoint of a
        /// thermostat that keeps the dead band to the written one.
        changes: Vec<(ClusterId, AttributeId, Value)>,
        /// The commands for the adapter.
        commands: Vec<DeviceCommand>,
    },
    /// The bridge refuses the write with this status.
    Rejected(Status),
    /// A write to an extra cluster: the adapter answers.
    Forward,
}

/// Translates a command invoked on an endpoint.
pub(crate) fn translate_command(
    endpoint: &PlannedEndpoint,
    cluster: ClusterId,
    command: CommandId,
    payload: &Value,
) -> CommandOutcome {
    let Some(spec) = endpoint.cluster(cluster) else {
        return CommandOutcome::Handled(Translation::status(Status::UnsupportedCluster));
    };
    if !spec.commands.contains(&command) {
        return CommandOutcome::Handled(Translation::status(Status::UnsupportedCommand));
    }
    let values = Values(endpoint);
    let translation = match cluster {
        on_off::CLUSTER => on_off_command(&values, command, payload),
        lc::CLUSTER => level_command(&values, command, payload),
        cc::CLUSTER => color_command(&values, spec.feature_map, command, payload),
        identify::CLUSTER => identify_command(command, payload),
        wc::CLUSTER => covering_command(&values, endpoint.features, command, payload),
        th::CLUSTER => thermostat_command(&values, endpoint.features, command, payload),
        _ => return CommandOutcome::Forward,
    };
    CommandOutcome::Handled(translation)
}

/// Translates a write requested on an endpoint.
pub(crate) fn translate_write(
    endpoint: &PlannedEndpoint,
    cluster: ClusterId,
    attribute: AttributeId,
    value: &Value,
) -> WriteOutcome {
    let typed = Attribute::from_path(cluster, attribute);
    let Some(spec) = endpoint.attribute(typed) else {
        return WriteOutcome::Rejected(Status::UnsupportedAttribute);
    };
    if endpoint.cluster(cluster).is_none_or(|c| c.id != cluster) {
        return WriteOutcome::Rejected(Status::UnsupportedCluster);
    }
    if spec.kind.is_none() {
        return WriteOutcome::Forward;
    }
    if spec.access == Access::ReadOnly {
        return WriteOutcome::Rejected(Status::UnsupportedWrite);
    }
    let stored = match spec.check(value) {
        Ok(stored) => stored,
        Err(_) if value.is_null() || value.kind() == spec.kind.unwrap_or(value.kind()) => {
            return WriteOutcome::Rejected(Status::ConstraintError);
        }
        Err(_) => return WriteOutcome::Rejected(Status::InvalidDataType),
    };
    let mut commands = Vec::new();
    let mut changes = Vec::new();
    match typed {
        Attribute::OccupiedHeatingSetpoint | Attribute::OccupiedCoolingSetpoint => {
            let side = if typed == Attribute::OccupiedHeatingSetpoint {
                Side::Heat
            } else {
                Side::Cool
            };
            let written = i16::try_from(stored.clone()).ok();
            let setpoints = Setpoints::of(&Values(endpoint), endpoint.features);
            let Some(moved) = written.and_then(|target| setpoints.write(side, target)) else {
                return WriteOutcome::Rejected(Status::ConstraintError);
            };
            for (side, temperature) in moved {
                if side.setpoint() != typed {
                    let (cluster, id) = side.setpoint().path();
                    changes.push((cluster, id, Value::I16(temperature)));
                }
                commands.push(side.command(temperature));
            }
        }
        Attribute::SystemMode => {
            let mode = u8::try_from(stored.clone())
                .ok()
                .and_then(SystemMode::from_value)
                .filter(|mode| endpoint.features.has(mode_feature(*mode)));
            let Some(mode) = mode else {
                return WriteOutcome::Rejected(Status::ConstraintError);
            };
            commands.push(DeviceCommand::SetSystemMode { mode });
        }
        Attribute::Raw(c, a) if (c, a) == (bdbi::CLUSTER, bdbi::NODE_LABEL) => {
            let Value::Utf8(label) = &stored else {
                return WriteOutcome::Rejected(Status::InvalidDataType);
            };
            if label.chars().count() > bdbi::MAX_LABEL_LENGTH {
                return WriteOutcome::Rejected(Status::ConstraintError);
            }
            commands.push(DeviceCommand::Rename(label.clone()));
        }
        Attribute::IdentifyTime => {
            let seconds = u16::try_from(stored.clone()).unwrap_or(0);
            commands.push(DeviceCommand::Identify {
                duration: Duration::from_secs(u64::from(seconds)),
            });
        }
        other => commands.push(DeviceCommand::Written {
            attribute: other,
            value: stored.clone(),
        }),
    }
    WriteOutcome::Accepted {
        stored,
        persist: spec.access == Access::Persisted,
        changes,
        commands,
    }
}

/// Whether the adapter may report `value` for `attribute` on this endpoint, beyond the type
/// and range of the attribute: a thermostat is in a system mode only when its features have
/// it (`Auto` needs the auto mode, `Heat` heating, `Cool` cooling).
pub(crate) fn check_report(
    endpoint: &PlannedEndpoint,
    attribute: Attribute,
    value: &Value,
) -> Result<(), alloc::string::String> {
    if attribute != Attribute::SystemMode {
        return Ok(());
    }
    let Ok(mode) = u8::try_from(value.clone()) else {
        return Ok(());
    };
    let (needs, has) = match mode {
        th::MODE_AUTO => ("AutoMode", PartFeature::AutoMode),
        th::MODE_HEAT | th::MODE_EMERGENCY_HEAT => ("Heating", PartFeature::Heating),
        th::MODE_COOL | th::MODE_PRECOOLING => ("Cooling", PartFeature::Cooling),
        2 => return Err(alloc::string::String::from("2 is not a system mode")),
        _ => return Ok(()),
    };
    if endpoint.features.has(has) {
        Ok(())
    } else {
        Err(alloc::format!(
            "the system mode {mode} needs the feature {needs}, which the part does not have"
        ))
    }
}

/// How close, in hundredths of a percent, a reported position has to come to the target of a
/// movement the bridge derived for the movement to count as arrived: one percent, the step of
/// a source that reports whole percents, so that a covering that comes to rest one step off
/// its target is not taken for still moving.
pub(crate) const ARRIVAL_TOLERANCE: u16 = 100;

/// What else changes on an endpoint when its adapter reports `value` for `attribute`: the
/// movement and the targets of a window covering, and the setpoint limit of a thermostat that
/// follows its absolute limit.
///
/// - While an axis does not move, its target is its position: whatever moved the covering,
///   it is where it is meant to be. A position that is not known (null) leaves the target.
/// - While an axis moves in a movement the bridge derived from a command, a position on the
///   way to the target is only the current position: the target stays as commanded and the
///   axis keeps moving. The movement ends, and the target follows the position, when the
///   position comes within [`ARRIVAL_TOLERANCE`] of the target, passes it, or moves away
///   from it by more than the tolerance (the covering was turned round, at its wall switch
///   for example). A position that is not known ends the movement and leaves the target. A
///   covering that stops on the way without saying so is ended by the travel timeout
///   ([`end_derived_movement`]).
/// - A status the adapter reports does the same for every axis it says has stopped; with
///   such reports, the movement is entirely the adapter's.
///
/// Nothing for every other attribute and every other kind.
pub(crate) fn follow_report(
    endpoint: &PlannedEndpoint,
    attribute: Attribute,
    value: &Value,
) -> Vec<(ClusterId, AttributeId, Value)> {
    let values = Values(endpoint);
    let mut changes = Vec::new();
    if let Some(follower) = following_limit(attribute) {
        let cluster = attribute.path().0;
        if endpoint.values.get(&(cluster, follower)) != Some(value) {
            changes.push((cluster, follower, value.clone()));
        }
        return changes;
    }
    let Some(status) = values.u8(Attribute::CoveringOperationalStatus) else {
        return changes;
    };
    let reported = endpoint.features.has(PartFeature::MovementReports);
    let mut change = |attribute: Attribute, value: Value| {
        if values.get(attribute) != Some(&value) {
            let (cluster, id) = attribute.path();
            changes.push((cluster, id, value));
        }
    };
    match attribute {
        Attribute::LiftPosition | Attribute::TiltPosition => {
            let axis = if attribute == Attribute::LiftPosition {
                Axis::Lift
            } else {
                Axis::Tilt
            };
            let moves = movement(status, axis);
            if !reported && moves != wc::STOPPED {
                if on_the_way(&values, axis, moves, value) {
                    return changes;
                }
                change(
                    Attribute::CoveringOperationalStatus,
                    Value::U8(with_movement(status, axis, wc::STOPPED)),
                );
            } else if moves != wc::STOPPED {
                // The adapter says the axis still moves.
                return changes;
            }
            if !value.is_null() {
                change(axis.target(), value.clone());
            }
        }
        Attribute::CoveringOperationalStatus if reported => {
            let Ok(status) = u8::try_from(value.clone()) else {
                return changes;
            };
            for axis in [Axis::Lift, Axis::Tilt] {
                if movement(status, axis) != wc::STOPPED {
                    continue;
                }
                if let Some(position) = values.get(axis.position())
                    && !position.is_null()
                    && values.has(axis.target())
                {
                    change(axis.target(), position.clone());
                }
            }
        }
        _ => {}
    }
    changes
}

/// Whether a reported position of an axis in a derived movement (`moves`, opening or closing)
/// is still on the way to its target: not within [`ARRIVAL_TOLERANCE`] of it, not past it, and
/// not further from it than the position before by more than the tolerance. A position or
/// target that is not known is never on the way.
fn on_the_way(values: &Values<'_>, axis: Axis, moves: u8, reported: &Value) -> bool {
    let (Ok(position), Some(target)) = (u16::try_from(reported.clone()), values.u16(axis.target()))
    else {
        return false;
    };
    let distance = position.abs_diff(target);
    if distance <= ARRIVAL_TOLERANCE || direction(position, target) != moves {
        return false;
    }
    match values.u16(axis.position()) {
        Some(before) => distance <= before.abs_diff(target).saturating_add(ARRIVAL_TOLERANCE),
        None => true,
    }
}

/// Whether the bridge derives the movement of this covering, and it moves right now: the
/// `OperationalStatus` is not stopped and no adapter reports it. Only then does a movement
/// have a timeout, because only then does nobody else say when it ends.
pub(crate) fn derived_movement_runs(endpoint: &PlannedEndpoint) -> bool {
    !endpoint.features.has(PartFeature::MovementReports)
        && Values(endpoint)
            .u8(Attribute::CoveringOperationalStatus)
            .is_some_and(|status| status != wc::STOPPED)
}

/// The changes that end a movement the bridge derived and the source never ended: the status
/// goes back to stopped. When the source reported positions during the movement
/// (`positions_reported`), the covering came to rest at the last of them, and the target of
/// every axis that moved follows its position; when it did not, nothing says the covering
/// moved at all, and the targets stay as commanded. Nothing when the movement is over already
/// or the adapter reports it.
pub(crate) fn end_derived_movement(
    endpoint: &PlannedEndpoint,
    positions_reported: bool,
) -> Vec<(ClusterId, AttributeId, Value)> {
    let mut changes = Vec::new();
    if !derived_movement_runs(endpoint) {
        return changes;
    }
    let values = Values(endpoint);
    if positions_reported {
        let status = values
            .u8(Attribute::CoveringOperationalStatus)
            .unwrap_or(wc::STOPPED);
        for axis in [Axis::Lift, Axis::Tilt] {
            if movement(status, axis) == wc::STOPPED {
                continue;
            }
            if let Some(position) = values.get(axis.position())
                && !position.is_null()
                && values.get(axis.target()) != Some(position)
            {
                let (cluster, id) = axis.target().path();
                changes.push((cluster, id, position.clone()));
            }
        }
    }
    let (cluster, id) = Attribute::CoveringOperationalStatus.path();
    changes.push((cluster, id, Value::U8(wc::STOPPED)));
    changes
}

/// Read access to an endpoint's values.
struct Values<'a>(&'a PlannedEndpoint);

impl Values<'_> {
    fn get(&self, attribute: Attribute) -> Option<&Value> {
        self.0.values.get(&attribute.path())
    }

    fn has(&self, attribute: Attribute) -> bool {
        self.0.attribute(attribute).is_some()
    }

    fn bool(&self, attribute: Attribute) -> Option<bool> {
        self.get(attribute)
            .and_then(|v| bool::try_from(v.clone()).ok())
    }

    fn u8(&self, attribute: Attribute) -> Option<u8> {
        self.get(attribute)
            .and_then(|v| u8::try_from(v.clone()).ok())
    }

    fn u16(&self, attribute: Attribute) -> Option<u16> {
        self.get(attribute)
            .and_then(|v| u16::try_from(v.clone()).ok())
    }

    fn i16(&self, attribute: Attribute) -> Option<i16> {
        self.get(attribute)
            .and_then(|v| i16::try_from(v.clone()).ok())
    }

    fn is_on(&self) -> bool {
        self.bool(Attribute::OnOff).unwrap_or(true)
    }

    fn min_level(&self) -> u8 {
        self.u8(Attribute::Raw(lc::CLUSTER, lc::MIN_LEVEL))
            .unwrap_or(lc::LIGHTING_MIN_LEVEL)
    }

    fn max_level(&self) -> u8 {
        self.u8(Attribute::Raw(lc::CLUSTER, lc::MAX_LEVEL))
            .unwrap_or(lc::LIGHTING_MAX_LEVEL)
    }

    /// Whether a command of a cluster with an `ExecuteIfOff` option runs while the device is
    /// off, given the stored options and the command's `OptionsMask` and `OptionsOverride`.
    fn executes(&self, options: Attribute, mask: Option<u8>, override_: Option<u8>) -> bool {
        if self.is_on() {
            return true;
        }
        let stored = self.u8(options).unwrap_or(0);
        let mask = mask.unwrap_or(0);
        let effective = (stored & !mask) | (override_.unwrap_or(0) & mask);
        effective & lc::OPTION_EXECUTE_IF_OFF != 0
    }
}

/// The field with `tag` of a struct payload.
fn field(payload: &Value, tag: u64) -> Option<&Value> {
    match payload {
        Value::Struct(fields) => fields.iter().find(|(t, _)| *t == tag).map(|(_, v)| v),
        _ => None,
    }
}

fn u8_field(payload: &Value, tag: u64) -> Option<u8> {
    field(payload, tag).and_then(|v| u8::try_from(v.clone()).ok())
}

fn u16_field(payload: &Value, tag: u64) -> Option<u16> {
    field(payload, tag).and_then(|v| u16::try_from(v.clone()).ok())
}

fn i8_field(payload: &Value, tag: u64) -> Option<i8> {
    field(payload, tag).and_then(|v| i8::try_from(v.clone()).ok())
}

fn i16_field(payload: &Value, tag: u64) -> Option<i16> {
    field(payload, tag).and_then(|v| i16::try_from(v.clone()).ok())
}

/// A nullable field: `None` when missing or malformed, `Some(None)` when null.
fn nullable_u16_field(payload: &Value, tag: u64) -> Option<Option<u16>> {
    field(payload, tag).and_then(|v| Option::<u16>::try_from(v.clone()).ok())
}

fn nullable_u8_field(payload: &Value, tag: u64) -> Option<Option<u8>> {
    field(payload, tag).and_then(|v| Option::<u8>::try_from(v.clone()).ok())
}

/// A transition time in tenths of a second as a duration.
fn tenths(value: u16) -> Duration {
    Duration::from_millis(u64::from(value) * 100)
}

/// The time a move over `distance` units takes at `rate` units per second; `None` without a
/// usable rate.
fn travel(distance: u32, rate: Option<u32>) -> Option<Duration> {
    match rate {
        Some(rate) if rate > 0 => Some(Duration::from_millis(
            u64::from(distance) * 1000 / u64::from(rate),
        )),
        _ => None,
    }
}

/// One of the two movements of a window covering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Axis {
    Lift,
    Tilt,
}

impl Axis {
    const fn position(self) -> Attribute {
        match self {
            Self::Lift => Attribute::LiftPosition,
            Self::Tilt => Attribute::TiltPosition,
        }
    }

    const fn target(self) -> Attribute {
        match self {
            Self::Lift => Attribute::TargetLiftPosition,
            Self::Tilt => Attribute::TargetTiltPosition,
        }
    }

    const fn shift(self) -> u8 {
        match self {
            Self::Lift => wc::STATUS_LIFT_SHIFT,
            Self::Tilt => wc::STATUS_TILT_SHIFT,
        }
    }
}

/// The movement of an axis in an `OperationalStatus`.
const fn movement(status: u8, axis: Axis) -> u8 {
    (status >> axis.shift()) & wc::STATUS_FIELD_MASK
}

/// An `OperationalStatus` with the movement of an axis replaced. The field of the covering as
/// a whole follows: the lift's movement, or the tilt's while the lift stands still.
const fn with_movement(status: u8, axis: Axis, movement_of_axis: u8) -> u8 {
    let cleared = status & !(wc::STATUS_FIELD_MASK << axis.shift()) & !wc::STATUS_FIELD_MASK;
    let fields = cleared | ((movement_of_axis & wc::STATUS_FIELD_MASK) << axis.shift());
    let lift = movement(fields, Axis::Lift);
    let global = if lift == wc::STOPPED {
        movement(fields, Axis::Tilt)
    } else {
        lift
    };
    fields | global
}

/// The direction from a position to a target; positions grow towards closed.
fn direction(current: u16, target: u16) -> u8 {
    match target.cmp(&current) {
        core::cmp::Ordering::Less => wc::OPENING,
        core::cmp::Ordering::Equal => wc::STOPPED,
        core::cmp::Ordering::Greater => wc::CLOSING,
    }
}

fn covering_command(
    values: &Values<'_>,
    features: Features,
    command: CommandId,
    payload: &Value,
) -> Translation {
    // The bridge derives the movement unless the adapter reports it.
    let derived = !features.has(PartFeature::MovementReports);
    let aware = |axis: Axis| values.has(axis.position());
    let before = values
        .u8(Attribute::CoveringOperationalStatus)
        .unwrap_or(wc::STOPPED);
    let mut status = before;
    let mut translation = Translation::success();

    // Sends an axis to a target. The movement is the direction from the position the adapter
    // reported last; where none is known yet, `towards` is the direction the command itself
    // names, and without one the status stays as it is.
    let mut go = |translation: Translation, axis: Axis, target: u16, towards: Option<u8>| {
        if derived {
            let moves = match values.u16(axis.position()) {
                Some(current) => Some(direction(current, target)),
                None => towards,
            };
            if let Some(moves) = moves {
                status = with_movement(status, axis, moves);
            }
        }
        translation.change(axis.target(), target)
    };

    let device_command = match command {
        wc::UP_OR_OPEN | wc::DOWN_OR_CLOSE => {
            let (target, towards, device_command) = if command == wc::UP_OR_OPEN {
                (wc::OPEN, wc::OPENING, DeviceCommand::OpenCovering)
            } else {
                (wc::CLOSED, wc::CLOSING, DeviceCommand::CloseCovering)
            };
            for axis in [Axis::Lift, Axis::Tilt] {
                if aware(axis) {
                    translation = go(translation, axis, target, Some(towards));
                }
            }
            device_command
        }
        wc::STOP_MOTION => {
            // The covering stays where it is: that is its target now, and no target while
            // the position is not known.
            for axis in [Axis::Lift, Axis::Tilt] {
                if let Some(position) = values.get(axis.position()) {
                    translation = translation.change(axis.target(), position.clone());
                }
            }
            if derived {
                status = wc::STOPPED;
            }
            DeviceCommand::StopCovering
        }
        wc::GO_TO_LIFT_PERCENTAGE | wc::GO_TO_TILT_PERCENTAGE => {
            let Some(target) = u16_field(payload, 0) else {
                return Translation::status(Status::InvalidCommand);
            };
            if target > wc::CLOSED {
                return Translation::status(Status::ConstraintError);
            }
            let axis = if command == wc::GO_TO_LIFT_PERCENTAGE {
                Axis::Lift
            } else {
                Axis::Tilt
            };
            translation = go(translation, axis, target, None);
            match axis {
                Axis::Lift => DeviceCommand::SetLiftPosition {
                    percent100ths: target,
                },
                Axis::Tilt => DeviceCommand::SetTiltPosition {
                    percent100ths: target,
                },
            }
        }
        _ => return Translation::status(Status::UnsupportedCommand),
    };
    if status != before {
        translation = translation.change(Attribute::CoveringOperationalStatus, status);
    }
    translation.command(device_command)
}

fn on_off_command(values: &Values<'_>, command: CommandId, payload: &Value) -> Translation {
    let current = values.is_on();
    let (on, global_scene) = match command {
        on_off::OFF => (false, None),
        on_off::ON | on_off::ON_WITH_RECALL_GLOBAL_SCENE => (true, Some(true)),
        on_off::TOGGLE => (!current, if current { None } else { Some(true) }),
        on_off::OFF_WITH_EFFECT => {
            if u8_field(payload, 0).is_none() || u8_field(payload, 1).is_none() {
                return Translation::status(Status::InvalidCommand);
            }
            (false, Some(false))
        }
        on_off::ON_WITH_TIMED_OFF => {
            let (Some(_control), Some(on_time), Some(off_wait)) = (
                u8_field(payload, 0),
                u16_field(payload, 1),
                u16_field(payload, 2),
            ) else {
                return Translation::status(Status::InvalidCommand);
            };
            return turn(values, true, Some(true))
                .change(Attribute::OnTime, on_time)
                .change(Attribute::OffWaitTime, off_wait);
        }
        _ => return Translation::status(Status::UnsupportedCommand),
    };
    turn(values, on, global_scene)
}

/// Switches on or off. Turning on a device with a Level Control cluster whose `OnLevel` is set
/// also moves it to that level, as the cluster's `OnOff` feature prescribes.
fn turn(values: &Values<'_>, on: bool, global_scene: Option<bool>) -> Translation {
    let mut translation = Translation::success().change(Attribute::OnOff, on);
    if let Some(global_scene) = global_scene
        && values.has(Attribute::Raw(
            on_off::CLUSTER,
            on_off::GLOBAL_SCENE_CONTROL,
        ))
    {
        translation = translation.change(
            Attribute::Raw(on_off::CLUSTER, on_off::GLOBAL_SCENE_CONTROL),
            global_scene,
        );
    }
    let on_level = if on {
        values.u8(Attribute::OnLevel)
    } else {
        None
    };
    match on_level {
        Some(level) => {
            translation
                .change(Attribute::CurrentLevel, level)
                .command(DeviceCommand::SetLevel {
                    level,
                    transition: None,
                    on_off: Some(true),
                })
        }
        None => translation.command(DeviceCommand::SetOnOff { on }),
    }
}

fn level_command(values: &Values<'_>, command: CommandId, payload: &Value) -> Translation {
    let min = values.min_level();
    let max = values.max_level();
    let with_on_off = matches!(
        command,
        lc::MOVE_TO_LEVEL_WITH_ON_OFF
            | lc::MOVE_WITH_ON_OFF
            | lc::STEP_WITH_ON_OFF
            | lc::STOP_WITH_ON_OFF
    );
    let (target, transition, options): (u8, Option<Duration>, (Option<u8>, Option<u8>)) =
        match command {
            lc::MOVE_TO_LEVEL | lc::MOVE_TO_LEVEL_WITH_ON_OFF => {
                let (Some(level), Some(transition)) =
                    (u8_field(payload, 0), nullable_u16_field(payload, 1))
                else {
                    return Translation::status(Status::InvalidCommand);
                };
                (
                    level.clamp(min, max),
                    transition.map(tenths),
                    (u8_field(payload, 2), u8_field(payload, 3)),
                )
            }
            lc::MOVE | lc::MOVE_WITH_ON_OFF => {
                let (Some(mode), Some(rate)) =
                    (u8_field(payload, 0), nullable_u8_field(payload, 1))
                else {
                    return Translation::status(Status::InvalidCommand);
                };
                let Some(current) = values.u8(Attribute::CurrentLevel) else {
                    return Translation::status(Status::InvalidInState);
                };
                let target = match mode {
                    lc::MODE_UP => max,
                    lc::MODE_DOWN => min,
                    _ => return Translation::status(Status::InvalidCommand),
                };
                let distance = u32::from(current.abs_diff(target));
                (
                    target,
                    travel(distance, rate.map(u32::from)),
                    (u8_field(payload, 2), u8_field(payload, 3)),
                )
            }
            lc::STEP | lc::STEP_WITH_ON_OFF => {
                let (Some(mode), Some(step), Some(transition)) = (
                    u8_field(payload, 0),
                    u8_field(payload, 1),
                    nullable_u16_field(payload, 2),
                ) else {
                    return Translation::status(Status::InvalidCommand);
                };
                let Some(current) = values.u8(Attribute::CurrentLevel) else {
                    return Translation::status(Status::InvalidInState);
                };
                let target = match mode {
                    lc::MODE_UP => current.saturating_add(step).min(max),
                    lc::MODE_DOWN => current.saturating_sub(step).max(min),
                    _ => return Translation::status(Status::InvalidCommand),
                };
                (
                    target,
                    transition.map(tenths),
                    (u8_field(payload, 3), u8_field(payload, 4)),
                )
            }
            lc::STOP | lc::STOP_WITH_ON_OFF => {
                let Some(current) = values.u8(Attribute::CurrentLevel) else {
                    return Translation::success();
                };
                (
                    current,
                    Some(Duration::ZERO),
                    (u8_field(payload, 0), u8_field(payload, 1)),
                )
            }
            _ => return Translation::status(Status::UnsupportedCommand),
        };
    if !with_on_off && !values.executes(Attribute::LevelOptions, options.0, options.1) {
        return Translation::success();
    }
    let mut translation = Translation::success().change(Attribute::CurrentLevel, target);
    let on_off = if with_on_off {
        let on = target > min;
        translation = translation.change(Attribute::OnOff, on);
        Some(on)
    } else {
        None
    };
    translation.command(DeviceCommand::SetLevel {
        level: target,
        transition,
        on_off,
    })
}

/// The target of a continuous move within `min..=max`: the end of the range in the move's
/// direction, or the current value for `Stop`. Returns the target and the transition.
fn move_target(
    mode: u8,
    rate: u16,
    current: u16,
    min: u16,
    max: u16,
) -> Option<(u16, Option<Duration>)> {
    let target = match mode {
        cc::MOVE_STOP => return Some((current, Some(Duration::ZERO))),
        cc::MODE_UP => max.max(min),
        cc::MODE_DOWN => min.min(max),
        _ => return None,
    };
    let distance = u32::from(current.abs_diff(target));
    Some((target, travel(distance, Some(u32::from(rate)))))
}

/// The target of a step within `min..=max`.
fn step_target(mode: u8, step: u16, current: u16, min: u16, max: u16) -> Option<u16> {
    match mode {
        cc::MODE_UP => Some(current.saturating_add(step).min(max).max(min)),
        cc::MODE_DOWN => Some(current.saturating_sub(step).max(min).min(max)),
        _ => None,
    }
}

fn color_command(
    values: &Values<'_>,
    features: u32,
    command: CommandId,
    payload: &Value,
) -> Translation {
    let hue = u16::from(values.u8(Attribute::CurrentHue).unwrap_or(0));
    let saturation = u16::from(values.u8(Attribute::CurrentSaturation).unwrap_or(0));
    let x = values
        .u16(Attribute::CurrentX)
        .unwrap_or(cc::DEFAULT_CURRENT_X);
    let y = values
        .u16(Attribute::CurrentY)
        .unwrap_or(cc::DEFAULT_CURRENT_Y);
    let mireds = values.u16(Attribute::ColorTemperatureMireds).unwrap_or(0);
    let physical_min = values
        .u16(Attribute::ColorTempPhysicalMinMireds)
        .unwrap_or(0);
    let physical_max = values
        .u16(Attribute::ColorTempPhysicalMaxMireds)
        .unwrap_or(cc::MAX_COLOR_COORDINATE);
    let max_hs = u16::from(cc::MAX_HUE_SATURATION);
    let max_xy = cc::MAX_COLOR_COORDINATE;
    let invalid = || Translation::status(Status::InvalidCommand);

    /// A colour target: what to set and what to tell the adapter.
    enum Target {
        Hue(u16, Option<Duration>),
        Saturation(u16, Option<Duration>),
        HueSaturation(u16, u16, Option<Duration>),
        Xy(u16, u16, Option<Duration>),
        Mireds(u16, Option<Duration>),
    }

    let (target, options) = match command {
        cc::MOVE_TO_HUE => {
            let (Some(hue), Some(_direction), Some(transition)) = (
                u8_field(payload, 0),
                u8_field(payload, 1),
                u16_field(payload, 2),
            ) else {
                return invalid();
            };
            (
                Target::Hue(u16::from(hue).min(max_hs), Some(tenths(transition))),
                (u8_field(payload, 3), u8_field(payload, 4)),
            )
        }
        cc::MOVE_HUE => {
            let (Some(mode), Some(rate)) = (u8_field(payload, 0), u8_field(payload, 1)) else {
                return invalid();
            };
            let Some((target, transition)) = move_target(mode, u16::from(rate), hue, 0, max_hs)
            else {
                return invalid();
            };
            (
                Target::Hue(target, transition),
                (u8_field(payload, 2), u8_field(payload, 3)),
            )
        }
        cc::STEP_HUE => {
            let (Some(mode), Some(step), Some(transition)) = (
                u8_field(payload, 0),
                u8_field(payload, 1),
                u8_field(payload, 2),
            ) else {
                return invalid();
            };
            // Hue wraps around the colour circle.
            let step = i32::from(step);
            let target = match mode {
                cc::MODE_UP => (i32::from(hue) + step).rem_euclid(i32::from(max_hs) + 1),
                cc::MODE_DOWN => (i32::from(hue) - step).rem_euclid(i32::from(max_hs) + 1),
                _ => return invalid(),
            };
            (
                Target::Hue(
                    u16::try_from(target).unwrap_or(0),
                    Some(tenths(u16::from(transition))),
                ),
                (u8_field(payload, 3), u8_field(payload, 4)),
            )
        }
        cc::MOVE_TO_SATURATION => {
            let (Some(saturation), Some(transition)) =
                (u8_field(payload, 0), u16_field(payload, 1))
            else {
                return invalid();
            };
            (
                Target::Saturation(u16::from(saturation).min(max_hs), Some(tenths(transition))),
                (u8_field(payload, 2), u8_field(payload, 3)),
            )
        }
        cc::MOVE_SATURATION => {
            let (Some(mode), Some(rate)) = (u8_field(payload, 0), u8_field(payload, 1)) else {
                return invalid();
            };
            let Some((target, transition)) =
                move_target(mode, u16::from(rate), saturation, 0, max_hs)
            else {
                return invalid();
            };
            (
                Target::Saturation(target, transition),
                (u8_field(payload, 2), u8_field(payload, 3)),
            )
        }
        cc::STEP_SATURATION => {
            let (Some(mode), Some(step), Some(transition)) = (
                u8_field(payload, 0),
                u8_field(payload, 1),
                u8_field(payload, 2),
            ) else {
                return invalid();
            };
            let Some(target) = step_target(mode, u16::from(step), saturation, 0, max_hs) else {
                return invalid();
            };
            (
                Target::Saturation(target, Some(tenths(u16::from(transition)))),
                (u8_field(payload, 3), u8_field(payload, 4)),
            )
        }
        cc::MOVE_TO_HUE_AND_SATURATION => {
            let (Some(hue), Some(saturation), Some(transition)) = (
                u8_field(payload, 0),
                u8_field(payload, 1),
                u16_field(payload, 2),
            ) else {
                return invalid();
            };
            (
                Target::HueSaturation(
                    u16::from(hue).min(max_hs),
                    u16::from(saturation).min(max_hs),
                    Some(tenths(transition)),
                ),
                (u8_field(payload, 3), u8_field(payload, 4)),
            )
        }
        cc::MOVE_TO_COLOR => {
            let (Some(x), Some(y), Some(transition)) = (
                u16_field(payload, 0),
                u16_field(payload, 1),
                u16_field(payload, 2),
            ) else {
                return invalid();
            };
            (
                Target::Xy(x.min(max_xy), y.min(max_xy), Some(tenths(transition))),
                (u8_field(payload, 3), u8_field(payload, 4)),
            )
        }
        cc::MOVE_COLOR => {
            let (Some(rate_x), Some(rate_y)) = (i16_field(payload, 0), i16_field(payload, 1))
            else {
                return invalid();
            };
            let axis = |rate: i16, current: u16| -> (u16, Option<Duration>) {
                let target = match rate {
                    0 => current,
                    r if r > 0 => max_xy,
                    _ => 0,
                };
                let distance = u32::from(current.abs_diff(target));
                (
                    target,
                    travel(distance, Some(u32::from(rate.unsigned_abs()))),
                )
            };
            let (target_x, time_x) = axis(rate_x, x);
            let (target_y, time_y) = axis(rate_y, y);
            let transition = match (time_x, time_y) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b).or(Some(Duration::ZERO)),
            };
            (
                Target::Xy(target_x, target_y, transition),
                (u8_field(payload, 2), u8_field(payload, 3)),
            )
        }
        cc::STEP_COLOR => {
            let (Some(step_x), Some(step_y), Some(transition)) = (
                i16_field(payload, 0),
                i16_field(payload, 1),
                u16_field(payload, 2),
            ) else {
                return invalid();
            };
            let stepped = |current: u16, step: i16| {
                u16::try_from((i32::from(current) + i32::from(step)).clamp(0, i32::from(max_xy)))
                    .unwrap_or(0)
            };
            (
                Target::Xy(
                    stepped(x, step_x),
                    stepped(y, step_y),
                    Some(tenths(transition)),
                ),
                (u8_field(payload, 3), u8_field(payload, 4)),
            )
        }
        cc::MOVE_TO_COLOR_TEMPERATURE => {
            let (Some(target), Some(transition)) = (u16_field(payload, 0), u16_field(payload, 1))
            else {
                return invalid();
            };
            (
                Target::Mireds(
                    target.clamp(physical_min, physical_max.max(physical_min)),
                    Some(tenths(transition)),
                ),
                (u8_field(payload, 2), u8_field(payload, 3)),
            )
        }
        cc::MOVE_COLOR_TEMPERATURE => {
            let (Some(mode), Some(rate), Some(min), Some(max)) = (
                u8_field(payload, 0),
                u16_field(payload, 1),
                u16_field(payload, 2),
                u16_field(payload, 3),
            ) else {
                return invalid();
            };
            let (min, max) = temperature_limits(min, max, physical_min, physical_max);
            let Some((target, transition)) = move_target(mode, rate, mireds, min, max) else {
                return invalid();
            };
            (
                Target::Mireds(target, transition),
                (u8_field(payload, 4), u8_field(payload, 5)),
            )
        }
        cc::STEP_COLOR_TEMPERATURE => {
            let (Some(mode), Some(step), Some(transition), Some(min), Some(max)) = (
                u8_field(payload, 0),
                u16_field(payload, 1),
                u16_field(payload, 2),
                u16_field(payload, 3),
                u16_field(payload, 4),
            ) else {
                return invalid();
            };
            let (min, max) = temperature_limits(min, max, physical_min, physical_max);
            let Some(target) = step_target(mode, step, mireds, min, max) else {
                return invalid();
            };
            (
                Target::Mireds(target, Some(tenths(transition))),
                (u8_field(payload, 5), u8_field(payload, 6)),
            )
        }
        cc::STOP_MOVE_STEP => {
            let mode = values
                .u8(Attribute::ColorMode)
                .unwrap_or(cc::MODE_COLOR_TEMPERATURE);
            let target = match mode {
                cc::MODE_HUE_SATURATION if features & cc::FEATURE_HUE_SATURATION != 0 => {
                    Target::HueSaturation(hue, saturation, Some(Duration::ZERO))
                }
                cc::MODE_XY if features & cc::FEATURE_XY != 0 => {
                    Target::Xy(x, y, Some(Duration::ZERO))
                }
                _ => Target::Mireds(mireds, Some(Duration::ZERO)),
            };
            (target, (u8_field(payload, 0), u8_field(payload, 1)))
        }
        _ => return Translation::status(Status::UnsupportedCommand),
    };
    if !values.executes(Attribute::ColorOptions, options.0, options.1) {
        return Translation::success();
    }
    let narrow = |v: u16| u8::try_from(v).unwrap_or(cc::MAX_HUE_SATURATION);
    let mode = |translation: Translation, mode: u8| {
        translation
            .change(Attribute::ColorMode, mode)
            .change(Attribute::Raw(cc::CLUSTER, cc::ENHANCED_COLOR_MODE), mode)
    };
    match target {
        Target::Hue(target, transition) => mode(
            Translation::success().change(Attribute::CurrentHue, narrow(target)),
            cc::MODE_HUE_SATURATION,
        )
        .command(DeviceCommand::SetHue {
            hue: narrow(target),
            transition,
        }),
        Target::Saturation(target, transition) => mode(
            Translation::success().change(Attribute::CurrentSaturation, narrow(target)),
            cc::MODE_HUE_SATURATION,
        )
        .command(DeviceCommand::SetSaturation {
            saturation: narrow(target),
            transition,
        }),
        Target::HueSaturation(hue, saturation, transition) => mode(
            Translation::success()
                .change(Attribute::CurrentHue, narrow(hue))
                .change(Attribute::CurrentSaturation, narrow(saturation)),
            cc::MODE_HUE_SATURATION,
        )
        .command(DeviceCommand::SetHueAndSaturation {
            hue: narrow(hue),
            saturation: narrow(saturation),
            transition,
        }),
        Target::Xy(x, y, transition) => mode(
            Translation::success()
                .change(Attribute::CurrentX, x)
                .change(Attribute::CurrentY, y),
            cc::MODE_XY,
        )
        .command(DeviceCommand::SetColorXy { x, y, transition }),
        Target::Mireds(target, transition) => mode(
            Translation::success().change(Attribute::ColorTemperatureMireds, target),
            cc::MODE_COLOR_TEMPERATURE,
        )
        .command(DeviceCommand::SetColorTemperature {
            mireds: target,
            transition,
        }),
    }
}

/// The limits of a colour temperature move or step: the command's limits where given (`0`
/// means "use the physical limit"), never beyond the physical ones.
fn temperature_limits(min: u16, max: u16, physical_min: u16, physical_max: u16) -> (u16, u16) {
    let min = if min == 0 {
        physical_min
    } else {
        min.max(physical_min)
    };
    let max = if max == 0 {
        physical_max
    } else {
        max.min(physical_max)
    };
    (min, max.max(min))
}

fn identify_command(command: CommandId, payload: &Value) -> Translation {
    match command {
        identify::IDENTIFY => {
            let Some(seconds) = u16_field(payload, 0) else {
                return Translation::status(Status::InvalidCommand);
            };
            Translation::success()
                .change(Attribute::IdentifyTime, seconds)
                .command(DeviceCommand::Identify {
                    duration: Duration::from_secs(u64::from(seconds)),
                })
        }
        identify::TRIGGER_EFFECT => {
            let (Some(effect), Some(variant)) = (u8_field(payload, 0), u8_field(payload, 1)) else {
                return Translation::status(Status::InvalidCommand);
            };
            Translation::success().command(DeviceCommand::TriggerEffect { effect, variant })
        }
        _ => Translation::status(Status::UnsupportedCommand),
    }
}

/// The feature of a part that lets a controller switch its thermostat to a mode.
const fn mode_feature(mode: SystemMode) -> PartFeature {
    match mode {
        SystemMode::Off => PartFeature::SystemModeOff,
        SystemMode::Auto => PartFeature::AutoMode,
        SystemMode::Cool => PartFeature::SystemModeCool,
        SystemMode::Heat => PartFeature::SystemModeHeat,
    }
}

/// One of the two setpoints of a thermostat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Heat,
    Cool,
}

impl Side {
    const fn setpoint(self) -> Attribute {
        match self {
            Self::Heat => Attribute::OccupiedHeatingSetpoint,
            Self::Cool => Attribute::OccupiedCoolingSetpoint,
        }
    }

    /// The limits that bound the setpoint: those a user could narrow, which the bridge keeps
    /// equal to the absolute ones.
    const fn limits(self) -> (Attribute, Attribute) {
        let (min, max) = match self {
            Self::Heat => (th::MIN_HEAT_SETPOINT_LIMIT, th::MAX_HEAT_SETPOINT_LIMIT),
            Self::Cool => (th::MIN_COOL_SETPOINT_LIMIT, th::MAX_COOL_SETPOINT_LIMIT),
        };
        (
            Attribute::Raw(th::CLUSTER, min),
            Attribute::Raw(th::CLUSTER, max),
        )
    }

    const fn command(self, temperature: i16) -> DeviceCommand {
        match self {
            Self::Heat => DeviceCommand::SetHeatingSetpoint { temperature },
            Self::Cool => DeviceCommand::SetCoolingSetpoint { temperature },
        }
    }
}

/// A setpoint with its limits, in hundredths of a degree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Setpoint {
    value: i32,
    min: i32,
    max: i32,
}

impl Setpoint {
    const fn allows(self, value: i32) -> bool {
        value >= self.min && value <= self.max
    }
}

/// The setpoints of a thermostat and what keeps them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Setpoints {
    heat: Option<Setpoint>,
    cool: Option<Setpoint>,
    /// The dead band in hundredths of a degree; `None` without the auto mode.
    dead_band: Option<i32>,
}

impl Setpoints {
    fn of(values: &Values<'_>, features: Features) -> Self {
        let side = |side: Side| {
            let (min, max) = side.limits();
            Some(Setpoint {
                value: i32::from(values.i16(side.setpoint())?),
                min: i32::from(values.i16(min)?),
                max: i32::from(values.i16(max)?),
            })
        };
        let dead_band = if features.has(PartFeature::AutoMode) {
            values
                .get(Attribute::MinSetpointDeadBand)
                .and_then(|v| i8::try_from(v.clone()).ok())
                .map(|tenths| i32::from(tenths) * 10)
        } else {
            None
        };
        Self {
            heat: side(Side::Heat),
            cool: side(Side::Cool),
            dead_band,
        }
    }

    const fn side(&self, side: Side) -> Option<Setpoint> {
        match side {
            Side::Heat => self.heat,
            Side::Cool => self.cool,
        }
    }

    /// The other setpoint as it has to be for `side` to stand at `target`: further away by
    /// the dead band when `target` comes closer than that. `None` when nothing has to move.
    fn pushed(&self, side: Side, target: i32) -> Option<(Side, i32)> {
        let dead_band = self.dead_band?;
        match side {
            Side::Heat => {
                let cool = self.cool?;
                (target > cool.value - dead_band).then_some((Side::Cool, target + dead_band))
            }
            Side::Cool => {
                let heat = self.heat?;
                (target < heat.value + dead_band).then_some((Side::Heat, target - dead_band))
            }
        }
    }

    /// What a write of `target` to the setpoint of `side` sets: that setpoint, and the other
    /// one where the dead band moves it. `None` when a limit forbids the write; nothing is
    /// clamped.
    fn write(&self, side: Side, target: i16) -> Option<Vec<(Side, i16)>> {
        let target = i32::from(target);
        if !self.side(side)?.allows(target) {
            return None;
        }
        let mut moved = alloc::vec![(side, i16::try_from(target).ok()?)];
        if let Some((other, pushed)) = self.pushed(side, target) {
            if !self.side(other)?.allows(pushed) {
                return None;
            }
            moved.push((other, i16::try_from(pushed).ok()?));
        }
        Some(moved)
    }

    /// What `SetpointRaiseLower` sets: the setpoints of `sides` moved by `delta` and stopped
    /// at their limits, and the dead band kept by moving the other setpoint, or, where that
    /// one is at its limit, by stopping short of it. `None` when the limits leave no room
    /// for both.
    fn raise(&self, sides: &[Side], delta: i32) -> Option<Vec<(Side, i16)>> {
        let mut heat = self.heat;
        let mut cool = self.cool;
        for side in sides {
            let setpoint = match side {
                Side::Heat => heat.as_mut()?,
                Side::Cool => cool.as_mut()?,
            };
            if setpoint.min > setpoint.max {
                return None;
            }
            setpoint.value = (setpoint.value + delta).clamp(setpoint.min, setpoint.max);
        }
        if let (Some(dead_band), Some(heat), Some(cool)) = (self.dead_band, &mut heat, &mut cool)
            && cool.value - heat.value < dead_band
        {
            if sides.contains(&Side::Heat) {
                // The heating setpoint was asked for: the cooling setpoint makes room.
                cool.value = (heat.value + dead_band).min(cool.max);
                heat.value = heat.value.min(cool.value - dead_band);
            } else {
                heat.value = (cool.value - dead_band).max(heat.min);
                cool.value = cool.value.max(heat.value + dead_band);
            }
            if !heat.allows(heat.value) || !cool.allows(cool.value) {
                return None;
            }
        }
        let mut moved = Vec::new();
        for (side, before, after) in [(Side::Heat, self.heat, heat), (Side::Cool, self.cool, cool)]
        {
            if let (Some(before), Some(after)) = (before, after)
                && (sides.contains(&side) || before.value != after.value)
            {
                moved.push((side, i16::try_from(after.value).ok()?));
            }
        }
        Some(moved)
    }
}

fn thermostat_command(
    values: &Values<'_>,
    features: Features,
    command: CommandId,
    payload: &Value,
) -> Translation {
    if command != th::SETPOINT_RAISE_LOWER {
        return Translation::status(Status::UnsupportedCommand);
    }
    let (Some(mode), Some(amount)) = (u8_field(payload, 0), i8_field(payload, 1)) else {
        return Translation::status(Status::InvalidCommand);
    };
    // `Both` means the setpoints the thermostat has; `Heat` and `Cool` name one it must
    // have.
    let wanted: &[Side] = match mode {
        th::RAISE_LOWER_HEAT => &[Side::Heat],
        th::RAISE_LOWER_COOL => &[Side::Cool],
        th::RAISE_LOWER_BOTH => &[Side::Heat, Side::Cool],
        _ => return Translation::status(Status::InvalidCommand),
    };
    let sides: Vec<Side> = wanted
        .iter()
        .copied()
        .filter(|side| values.has(side.setpoint()))
        .collect();
    if sides.is_empty() {
        return Translation::status(Status::InvalidCommand);
    }
    // The amount counts tenths of a degree.
    let delta = i32::from(amount) * 10;
    let Some(moved) = Setpoints::of(values, features).raise(&sides, delta) else {
        return Translation::status(Status::ConstraintError);
    };
    let mut translation = Translation::success();
    for (side, temperature) in moved {
        if values.i16(side.setpoint()) != Some(temperature) {
            translation = translation.change(side.setpoint(), Value::I16(temperature));
        }
        translation = translation.command(side.command(temperature));
    }
    translation
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;
    use core::time::Duration;

    use matter_rs_engine::{
        AttributeId, ClusterDescription, ClusterId, CommandId, EndpointId, Status, Value,
    };

    use super::{
        ARRIVAL_TOLERANCE, CommandOutcome, Translation, WriteOutcome, end_derived_movement,
        follow_report, translate_command, translate_write,
    };
    use crate::command::DeviceCommand;
    use crate::ids::{
        bridged_device_basic_information as bdbi, color_control as cc, identify,
        level_control as lc, on_off, thermostat as th, window_covering as wc,
    };
    use crate::kinds::DeviceKind;
    use crate::model::{Attribute, DeviceKey, DeviceSpec, InitialValues, PartFeature, PartSpec};
    use crate::plan::{Numbers, PlannedEndpoint, SharedSpecs, plan_device};

    fn endpoint(kind: DeviceKind, initial: InitialValues) -> PlannedEndpoint {
        let spec = DeviceSpec::single(DeviceKey::new("dev").unwrap(), "Device", kind);
        plan_device(
            &spec,
            &initial,
            &Numbers {
                parent: None,
                parts: vec![EndpointId::new(2)],
            },
            &|_, _| None,
            &mut SharedSpecs::new(),
        )
        .unwrap()
        .endpoints
        .remove(0)
    }

    fn light(on: bool, level: u8) -> PlannedEndpoint {
        endpoint(
            DeviceKind::DimmableLight,
            InitialValues::new()
                .value(Attribute::OnOff, on)
                .value(Attribute::CurrentLevel, Value::U8(level)),
        )
    }

    fn color_light(on: bool) -> PlannedEndpoint {
        endpoint(
            DeviceKind::ExtendedColorLight,
            InitialValues::new()
                .value(Attribute::OnOff, on)
                .value(Attribute::CurrentLevel, Value::U8(100))
                .value(Attribute::ColorTemperatureMireds, Value::U16(300))
                .value(Attribute::ColorTempPhysicalMinMireds, Value::U16(153))
                .value(Attribute::ColorTempPhysicalMaxMireds, Value::U16(500))
                .value(Attribute::CurrentHue, Value::U8(100))
                .value(Attribute::CurrentSaturation, Value::U8(200))
                .value(Attribute::CurrentX, Value::U16(1000))
                .value(Attribute::CurrentY, Value::U16(2000)),
        )
    }

    fn fields(fields: &[(u64, Value)]) -> Value {
        Value::Struct(fields.to_vec())
    }

    fn handled(outcome: CommandOutcome) -> Translation {
        match outcome {
            CommandOutcome::Handled(translation) => translation,
            CommandOutcome::Forward => panic!("forwarded"),
        }
    }

    fn changes(translation: &Translation) -> Vec<(Attribute, Value)> {
        translation
            .changes
            .iter()
            .map(|(c, a, v)| (Attribute::from_path(*c, *a), v.clone()))
            .collect()
    }

    fn gsc() -> Attribute {
        Attribute::Raw(on_off::CLUSTER, on_off::GLOBAL_SCENE_CONTROL)
    }

    #[test]
    fn on_off_commands_set_the_state() {
        let ep = light(false, 10);
        let t = handled(translate_command(
            &ep,
            on_off::CLUSTER,
            on_off::ON,
            &Value::Null,
        ));
        assert_eq!(t.status, Status::Success);
        assert_eq!(
            changes(&t),
            vec![
                (Attribute::OnOff, Value::Bool(true)),
                (gsc(), Value::Bool(true))
            ]
        );
        assert_eq!(t.commands, vec![DeviceCommand::SetOnOff { on: true }]);

        let t = handled(translate_command(
            &ep,
            on_off::CLUSTER,
            on_off::TOGGLE,
            &Value::Null,
        ));
        assert_eq!(changes(&t)[0], (Attribute::OnOff, Value::Bool(true)));

        let ep = light(true, 10);
        let t = handled(translate_command(
            &ep,
            on_off::CLUSTER,
            on_off::TOGGLE,
            &Value::Null,
        ));
        assert_eq!(changes(&t), vec![(Attribute::OnOff, Value::Bool(false))]);
        assert_eq!(t.commands, vec![DeviceCommand::SetOnOff { on: false }]);

        let t = handled(translate_command(
            &ep,
            on_off::CLUSTER,
            on_off::OFF_WITH_EFFECT,
            &fields(&[(0, Value::U8(0)), (1, Value::U8(0))]),
        ));
        assert_eq!(
            changes(&t),
            vec![
                (Attribute::OnOff, Value::Bool(false)),
                (gsc(), Value::Bool(false))
            ]
        );
        assert_eq!(t.commands, vec![DeviceCommand::SetOnOff { on: false }]);
        let t = handled(translate_command(
            &ep,
            on_off::CLUSTER,
            on_off::OFF_WITH_EFFECT,
            &Value::Null,
        ));
        assert_eq!(t.status, Status::InvalidCommand);

        let t = handled(translate_command(
            &light(false, 10),
            on_off::CLUSTER,
            on_off::ON_WITH_TIMED_OFF,
            &fields(&[(0, Value::U8(0)), (1, Value::U16(600)), (2, Value::U16(50))]),
        ));
        assert_eq!(
            changes(&t),
            vec![
                (Attribute::OnOff, Value::Bool(true)),
                (gsc(), Value::Bool(true)),
                (Attribute::OnTime, Value::U16(600)),
                (Attribute::OffWaitTime, Value::U16(50)),
            ]
        );
        assert_eq!(t.commands, vec![DeviceCommand::SetOnOff { on: true }]);
    }

    #[test]
    fn on_with_on_level_moves_to_that_level() {
        let ep = endpoint(
            DeviceKind::DimmableLight,
            InitialValues::new()
                .value(Attribute::OnOff, false)
                .value(Attribute::CurrentLevel, Value::U8(10))
                .value(Attribute::OnLevel, Value::U8(200)),
        );
        let t = handled(translate_command(
            &ep,
            on_off::CLUSTER,
            on_off::ON,
            &Value::Null,
        ));
        assert_eq!(
            changes(&t),
            vec![
                (Attribute::OnOff, Value::Bool(true)),
                (gsc(), Value::Bool(true)),
                (Attribute::CurrentLevel, Value::U8(200)),
            ]
        );
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetLevel {
                level: 200,
                transition: None,
                on_off: Some(true)
            }]
        );
    }

    #[test]
    fn level_commands_translate_to_targets() {
        let ep = light(true, 100);
        let t = handled(translate_command(
            &ep,
            lc::CLUSTER,
            lc::MOVE_TO_LEVEL,
            &fields(&[
                (0, Value::U8(50)),
                (1, Value::U16(20)),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
        ));
        assert_eq!(changes(&t), vec![(Attribute::CurrentLevel, Value::U8(50))]);
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetLevel {
                level: 50,
                transition: Some(Duration::from_secs(2)),
                on_off: None
            }]
        );
        // Null transition means the device's default; level 0 is clamped to the minimum and
        // turns the light off with the on/off variant.
        let t = handled(translate_command(
            &ep,
            lc::CLUSTER,
            lc::MOVE_TO_LEVEL_WITH_ON_OFF,
            &fields(&[
                (0, Value::U8(0)),
                (1, Value::Null),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
        ));
        assert_eq!(
            changes(&t),
            vec![
                (Attribute::CurrentLevel, Value::U8(1)),
                (Attribute::OnOff, Value::Bool(false)),
            ]
        );
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetLevel {
                level: 1,
                transition: None,
                on_off: Some(false)
            }]
        );
        // Move up runs to the maximum at the rate; 154 units at 77 per second take 2 s.
        let t = handled(translate_command(
            &ep,
            lc::CLUSTER,
            lc::MOVE,
            &fields(&[
                (0, Value::U8(0)),
                (1, Value::U8(77)),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
        ));
        assert_eq!(changes(&t), vec![(Attribute::CurrentLevel, Value::U8(254))]);
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetLevel {
                level: 254,
                transition: Some(Duration::from_secs(2)),
                on_off: None
            }]
        );
        // Move down with on/off reaches the minimum and turns off; a null rate has no hint.
        let t = handled(translate_command(
            &ep,
            lc::CLUSTER,
            lc::MOVE_WITH_ON_OFF,
            &fields(&[
                (0, Value::U8(1)),
                (1, Value::Null),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetLevel {
                level: 1,
                transition: None,
                on_off: Some(false)
            }]
        );
        // Step down by 30 from 100.
        let t = handled(translate_command(
            &ep,
            lc::CLUSTER,
            lc::STEP,
            &fields(&[
                (0, Value::U8(1)),
                (1, Value::U8(30)),
                (2, Value::U16(5)),
                (3, Value::U8(0)),
                (4, Value::U8(0)),
            ]),
        ));
        assert_eq!(changes(&t), vec![(Attribute::CurrentLevel, Value::U8(70))]);
        // Step up beyond the maximum is clamped.
        let t = handled(translate_command(
            &ep,
            lc::CLUSTER,
            lc::STEP_WITH_ON_OFF,
            &fields(&[
                (0, Value::U8(0)),
                (1, Value::U8(200)),
                (2, Value::Null),
                (3, Value::U8(0)),
                (4, Value::U8(0)),
            ]),
        ));
        assert_eq!(
            changes(&t),
            vec![
                (Attribute::CurrentLevel, Value::U8(254)),
                (Attribute::OnOff, Value::Bool(true)),
            ]
        );
        // Stop targets the current level with a zero transition.
        let t = handled(translate_command(
            &ep,
            lc::CLUSTER,
            lc::STOP,
            &fields(&[(0, Value::U8(0)), (1, Value::U8(0))]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetLevel {
                level: 100,
                transition: Some(Duration::ZERO),
                on_off: None
            }]
        );
        // Malformed payloads are invalid commands.
        let t = handled(translate_command(
            &ep,
            lc::CLUSTER,
            lc::MOVE_TO_LEVEL,
            &Value::Null,
        ));
        assert_eq!(t.status, Status::InvalidCommand);
        let t = handled(translate_command(
            &ep,
            lc::CLUSTER,
            lc::MOVE,
            &fields(&[(0, Value::U8(7)), (1, Value::U8(1))]),
        ));
        assert_eq!(t.status, Status::InvalidCommand);
    }

    #[test]
    fn level_commands_without_on_off_respect_execute_if_off() {
        let ep = light(false, 100);
        let payload = fields(&[
            (0, Value::U8(50)),
            (1, Value::Null),
            (2, Value::U8(0)),
            (3, Value::U8(0)),
        ]);
        let t = handled(translate_command(
            &ep,
            lc::CLUSTER,
            lc::MOVE_TO_LEVEL,
            &payload,
        ));
        assert_eq!(t.status, Status::Success);
        assert!(t.changes.is_empty());
        assert!(t.commands.is_empty());
        // The override sets ExecuteIfOff for this command.
        let payload = fields(&[
            (0, Value::U8(50)),
            (1, Value::Null),
            (2, Value::U8(1)),
            (3, Value::U8(1)),
        ]);
        let t = handled(translate_command(
            &ep,
            lc::CLUSTER,
            lc::MOVE_TO_LEVEL,
            &payload,
        ));
        assert_eq!(changes(&t), vec![(Attribute::CurrentLevel, Value::U8(50))]);
        // The stored option does the same.
        let ep = endpoint(
            DeviceKind::DimmableLight,
            InitialValues::new()
                .value(Attribute::OnOff, false)
                .value(Attribute::CurrentLevel, Value::U8(100))
                .value(Attribute::LevelOptions, Value::U8(1)),
        );
        let payload = fields(&[
            (0, Value::U8(50)),
            (1, Value::Null),
            (2, Value::U8(0)),
            (3, Value::U8(0)),
        ]);
        let t = handled(translate_command(
            &ep,
            lc::CLUSTER,
            lc::MOVE_TO_LEVEL,
            &payload,
        ));
        assert_eq!(changes(&t), vec![(Attribute::CurrentLevel, Value::U8(50))]);
        // With-on/off variants always execute.
        let ep = light(false, 100);
        let t = handled(translate_command(
            &ep,
            lc::CLUSTER,
            lc::MOVE_TO_LEVEL_WITH_ON_OFF,
            &payload,
        ));
        assert_eq!(changes(&t).len(), 2);
    }

    fn mode_changes(mode: u8) -> Vec<(Attribute, Value)> {
        vec![
            (Attribute::ColorMode, Value::U8(mode)),
            (
                Attribute::Raw(cc::CLUSTER, cc::ENHANCED_COLOR_MODE),
                Value::U8(mode),
            ),
        ]
    }

    #[test]
    fn color_temperature_commands_translate_to_targets() {
        let ep = color_light(true);
        // Clamped to the physical range.
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::MOVE_TO_COLOR_TEMPERATURE,
            &fields(&[
                (0, Value::U16(100)),
                (1, Value::U16(10)),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
        ));
        let mut expected = vec![(Attribute::ColorTemperatureMireds, Value::U16(153))];
        expected.extend(mode_changes(cc::MODE_COLOR_TEMPERATURE));
        assert_eq!(changes(&t), expected);
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetColorTemperature {
                mireds: 153,
                transition: Some(Duration::from_secs(1))
            }]
        );
        // Move up (warmer) to the command's maximum, 100 mireds at 50 per second.
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::MOVE_COLOR_TEMPERATURE,
            &fields(&[
                (0, Value::U8(1)),
                (1, Value::U16(50)),
                (2, Value::U16(0)),
                (3, Value::U16(400)),
                (4, Value::U8(0)),
                (5, Value::U8(0)),
            ]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetColorTemperature {
                mireds: 400,
                transition: Some(Duration::from_secs(2))
            }]
        );
        // Move stop holds the current value.
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::MOVE_COLOR_TEMPERATURE,
            &fields(&[
                (0, Value::U8(0)),
                (1, Value::U16(50)),
                (2, Value::U16(0)),
                (3, Value::U16(0)),
                (4, Value::U8(0)),
                (5, Value::U8(0)),
            ]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetColorTemperature {
                mireds: 300,
                transition: Some(Duration::ZERO)
            }]
        );
        // Step down by 500 is clamped to the physical minimum.
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::STEP_COLOR_TEMPERATURE,
            &fields(&[
                (0, Value::U8(3)),
                (1, Value::U16(500)),
                (2, Value::U16(0)),
                (3, Value::U16(0)),
                (4, Value::U16(0)),
                (5, Value::U8(0)),
                (6, Value::U8(0)),
            ]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetColorTemperature {
                mireds: 153,
                transition: Some(Duration::ZERO)
            }]
        );
        // StopMoveStep in colour temperature mode.
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::STOP_MOVE_STEP,
            &fields(&[(0, Value::U8(0)), (1, Value::U8(0))]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetColorTemperature {
                mireds: 300,
                transition: Some(Duration::ZERO)
            }]
        );
    }

    #[test]
    fn hue_saturation_and_xy_commands_translate_to_targets() {
        let ep = color_light(true);
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::MOVE_TO_HUE,
            &fields(&[
                (0, Value::U8(42)),
                (1, Value::U8(0)),
                (2, Value::U16(0)),
                (3, Value::U8(0)),
                (4, Value::U8(0)),
            ]),
        ));
        let mut expected = vec![(Attribute::CurrentHue, Value::U8(42))];
        expected.extend(mode_changes(cc::MODE_HUE_SATURATION));
        assert_eq!(changes(&t), expected);
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetHue {
                hue: 42,
                transition: Some(Duration::ZERO)
            }]
        );
        // Step hue wraps around the circle: 100 + 200 = 300 -> 45.
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::STEP_HUE,
            &fields(&[
                (0, Value::U8(1)),
                (1, Value::U8(200)),
                (2, Value::U8(10)),
                (3, Value::U8(0)),
                (4, Value::U8(0)),
            ]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetHue {
                hue: 45,
                transition: Some(Duration::from_secs(1))
            }]
        );
        // Move hue down runs to 0 at 50 per second: 2 s.
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::MOVE_HUE,
            &fields(&[
                (0, Value::U8(3)),
                (1, Value::U8(50)),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetHue {
                hue: 0,
                transition: Some(Duration::from_secs(2))
            }]
        );
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::MOVE_TO_SATURATION,
            &fields(&[
                (0, Value::U8(254)),
                (1, Value::U16(5)),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetSaturation {
                saturation: 254,
                transition: Some(Duration::from_millis(500))
            }]
        );
        // Step saturation up is clamped at 254.
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::STEP_SATURATION,
            &fields(&[
                (0, Value::U8(1)),
                (1, Value::U8(100)),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
                (4, Value::U8(0)),
            ]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetSaturation {
                saturation: 254,
                transition: Some(Duration::ZERO)
            }]
        );
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::MOVE_SATURATION,
            &fields(&[
                (0, Value::U8(1)),
                (1, Value::U8(27)),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetSaturation {
                saturation: 254,
                transition: Some(Duration::from_secs(2))
            }]
        );
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::MOVE_TO_HUE_AND_SATURATION,
            &fields(&[
                (0, Value::U8(1)),
                (1, Value::U8(2)),
                (2, Value::U16(0)),
                (3, Value::U8(0)),
                (4, Value::U8(0)),
            ]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetHueAndSaturation {
                hue: 1,
                saturation: 2,
                transition: Some(Duration::ZERO)
            }]
        );
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::MOVE_TO_COLOR,
            &fields(&[
                (0, Value::U16(30000)),
                (1, Value::U16(0xFFFF)),
                (2, Value::U16(0)),
                (3, Value::U8(0)),
                (4, Value::U8(0)),
            ]),
        ));
        let mut expected = vec![
            (Attribute::CurrentX, Value::U16(30000)),
            (Attribute::CurrentY, Value::U16(0xFEFF)),
        ];
        expected.extend(mode_changes(cc::MODE_XY));
        assert_eq!(changes(&t), expected);
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetColorXy {
                x: 30000,
                y: 0xFEFF,
                transition: Some(Duration::ZERO)
            }]
        );
        // Step colour: x + 500, y - 5000 clamped at 0.
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::STEP_COLOR,
            &fields(&[
                (0, Value::I16(500)),
                (1, Value::I16(-5000)),
                (2, Value::U16(0)),
                (3, Value::U8(0)),
                (4, Value::U8(0)),
            ]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetColorXy {
                x: 1500,
                y: 0,
                transition: Some(Duration::ZERO)
            }]
        );
        // Move colour: x towards the maximum at 1000 per second, y held.
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::MOVE_COLOR,
            &fields(&[
                (0, Value::I16(1000)),
                (1, Value::I16(0)),
                (2, Value::U8(0)),
                (3, Value::U8(0)),
            ]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetColorXy {
                x: 0xFEFF,
                y: 2000,
                transition: Some(Duration::from_millis((0xFEFF - 1000) * 1000 / 1000))
            }]
        );
        // StopMoveStep follows the colour mode.
        let mut ep = color_light(true);
        ep.values.insert(
            Attribute::ColorMode.path(),
            Value::U8(cc::MODE_HUE_SATURATION),
        );
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::STOP_MOVE_STEP,
            &fields(&[(0, Value::U8(0)), (1, Value::U8(0))]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetHueAndSaturation {
                hue: 100,
                saturation: 200,
                transition: Some(Duration::ZERO)
            }]
        );
    }

    #[test]
    fn color_commands_respect_execute_if_off_and_features() {
        let ep = color_light(false);
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::MOVE_TO_HUE,
            &fields(&[
                (0, Value::U8(42)),
                (1, Value::U8(0)),
                (2, Value::U16(0)),
                (3, Value::U8(0)),
                (4, Value::U8(0)),
            ]),
        ));
        assert_eq!(t.status, Status::Success);
        assert!(t.commands.is_empty());
        // A colour temperature light has no hue commands: unsupported by the engine already, and
        // by the bridge as a second line.
        let ct = endpoint(
            DeviceKind::ColorTemperatureLight,
            InitialValues::new()
                .value(Attribute::OnOff, true)
                .value(Attribute::CurrentLevel, Value::U8(100))
                .value(Attribute::ColorTemperatureMireds, Value::U16(300))
                .value(Attribute::ColorTempPhysicalMinMireds, Value::U16(153))
                .value(Attribute::ColorTempPhysicalMaxMireds, Value::U16(500)),
        );
        let t = handled(translate_command(
            &ct,
            cc::CLUSTER,
            cc::MOVE_TO_HUE,
            &Value::Null,
        ));
        assert_eq!(t.status, Status::UnsupportedCommand);
    }

    #[test]
    fn identify_commands() {
        let ep = light(true, 10);
        let t = handled(translate_command(
            &ep,
            identify::CLUSTER,
            identify::IDENTIFY,
            &fields(&[(0, Value::U16(15))]),
        ));
        assert_eq!(changes(&t), vec![(Attribute::IdentifyTime, Value::U16(15))]);
        assert_eq!(
            t.commands,
            vec![DeviceCommand::Identify {
                duration: Duration::from_secs(15)
            }]
        );
        let t = handled(translate_command(
            &ep,
            identify::CLUSTER,
            identify::TRIGGER_EFFECT,
            &fields(&[(0, Value::U8(1)), (1, Value::U8(0))]),
        ));
        assert_eq!(
            t.commands,
            vec![DeviceCommand::TriggerEffect {
                effect: 1,
                variant: 0
            }]
        );
        let t = handled(translate_command(
            &ep,
            identify::CLUSTER,
            identify::IDENTIFY,
            &Value::Null,
        ));
        assert_eq!(t.status, Status::InvalidCommand);
    }

    #[test]
    fn unknown_commands_and_clusters_are_unsupported() {
        let ep = light(true, 10);
        let t = handled(translate_command(
            &ep,
            on_off::CLUSTER,
            CommandId::new(0x7F),
            &Value::Null,
        ));
        assert_eq!(t.status, Status::UnsupportedCommand);
        let t = handled(translate_command(
            &ep,
            cc::CLUSTER,
            cc::MOVE_TO_HUE,
            &Value::Null,
        ));
        assert_eq!(t.status, Status::UnsupportedCluster);
    }

    #[test]
    fn extra_cluster_commands_and_writes_are_forwarded() {
        let vendor = ClusterId::new(0xFFF1_FC01);
        let mut spec = DeviceSpec::single(
            DeviceKey::new("dev").unwrap(),
            "Device",
            DeviceKind::OnOffLight,
        );
        spec.parts[0].extra_clusters.push(ClusterDescription {
            id: vendor,
            revision: 1,
            feature_map: 0,
            attributes: vec![AttributeId::new(0)],
            accepted_commands: vec![CommandId::new(1)],
            generated_commands: vec![],
            events: vec![],
            manage_writes: vec![],
        });
        let ep = plan_device(
            &spec,
            &InitialValues::new()
                .value(Attribute::OnOff, true)
                .value(Attribute::Raw(vendor, AttributeId::new(0)), Value::U8(0)),
            &Numbers {
                parent: None,
                parts: vec![EndpointId::new(2)],
            },
            &|_, _| None,
            &mut SharedSpecs::new(),
        )
        .unwrap()
        .endpoints
        .remove(0);
        assert_eq!(
            translate_command(&ep, vendor, CommandId::new(1), &Value::Null),
            CommandOutcome::Forward
        );
        assert_eq!(
            translate_command(&ep, vendor, CommandId::new(2), &Value::Null),
            CommandOutcome::Handled(Translation::status(Status::UnsupportedCommand))
        );
        assert_eq!(
            translate_write(&ep, vendor, AttributeId::new(0), &Value::U8(1)),
            WriteOutcome::Forward
        );
    }

    #[test]
    fn writes_are_checked_stored_and_reported() {
        let ep = light(true, 10);
        // OnLevel: persisted, within range, width normalised.
        assert_eq!(
            translate_write(&ep, lc::CLUSTER, lc::ON_LEVEL, &Value::U16(77)),
            WriteOutcome::Accepted {
                stored: Value::U8(77),
                persist: true,
                changes: vec![],
                commands: vec![DeviceCommand::Written {
                    attribute: Attribute::OnLevel,
                    value: Value::U8(77)
                }],
            }
        );
        assert_eq!(
            translate_write(&ep, lc::CLUSTER, lc::ON_LEVEL, &Value::Null),
            WriteOutcome::Accepted {
                stored: Value::Null,
                persist: true,
                changes: vec![],
                commands: vec![DeviceCommand::Written {
                    attribute: Attribute::OnLevel,
                    value: Value::Null
                }],
            }
        );
        assert_eq!(
            translate_write(&ep, lc::CLUSTER, lc::ON_LEVEL, &Value::U8(0)),
            WriteOutcome::Rejected(Status::ConstraintError)
        );
        assert_eq!(
            translate_write(&ep, lc::CLUSTER, lc::ON_LEVEL, &Value::Bool(true)),
            WriteOutcome::Rejected(Status::InvalidDataType)
        );
        // StartUpOnOff: enum range.
        assert_eq!(
            translate_write(&ep, on_off::CLUSTER, on_off::START_UP_ON_OFF, &Value::U8(3)),
            WriteOutcome::Rejected(Status::ConstraintError)
        );
        assert!(matches!(
            translate_write(&ep, on_off::CLUSTER, on_off::START_UP_ON_OFF, &Value::U8(1)),
            WriteOutcome::Accepted { persist: true, .. }
        ));
        // OnTime is stored but not persisted.
        assert!(matches!(
            translate_write(&ep, on_off::CLUSTER, on_off::ON_TIME, &Value::U16(5)),
            WriteOutcome::Accepted { persist: false, .. }
        ));
        // Read-only and unknown attributes.
        assert_eq!(
            translate_write(&ep, on_off::CLUSTER, on_off::ON_OFF, &Value::Bool(true)),
            WriteOutcome::Rejected(Status::UnsupportedWrite)
        );
        assert_eq!(
            translate_write(
                &ep,
                on_off::CLUSTER,
                AttributeId::new(0x77),
                &Value::Bool(true)
            ),
            WriteOutcome::Rejected(Status::UnsupportedAttribute)
        );
        // Null where not allowed is a constraint error.
        assert_eq!(
            translate_write(&ep, lc::CLUSTER, lc::OPTIONS, &Value::Null),
            WriteOutcome::Rejected(Status::ConstraintError)
        );
        // IdentifyTime starts identification.
        assert_eq!(
            translate_write(
                &ep,
                identify::CLUSTER,
                identify::IDENTIFY_TIME,
                &Value::U8(3)
            ),
            WriteOutcome::Accepted {
                stored: Value::U16(3),
                persist: false,
                changes: vec![],
                commands: vec![DeviceCommand::Identify {
                    duration: Duration::from_secs(3)
                }],
            }
        );
    }

    #[test]
    fn node_label_write_is_a_rename() {
        let ep = light(true, 10);
        assert_eq!(
            translate_write(
                &ep,
                bdbi::CLUSTER,
                bdbi::NODE_LABEL,
                &Value::from("Kitchen")
            ),
            WriteOutcome::Accepted {
                stored: Value::from("Kitchen"),
                persist: true,
                changes: vec![],
                commands: vec![DeviceCommand::Rename(alloc::string::String::from(
                    "Kitchen"
                ))],
            }
        );
        assert_eq!(
            translate_write(
                &ep,
                bdbi::CLUSTER,
                bdbi::NODE_LABEL,
                &Value::from("x".repeat(33).as_str())
            ),
            WriteOutcome::Rejected(Status::ConstraintError)
        );
        assert_eq!(
            translate_write(&ep, bdbi::CLUSTER, bdbi::NODE_LABEL, &Value::U8(1)),
            WriteOutcome::Rejected(Status::InvalidDataType)
        );
        assert_eq!(
            translate_write(&ep, bdbi::CLUSTER, bdbi::REACHABLE, &Value::Bool(false)),
            WriteOutcome::Rejected(Status::UnsupportedWrite)
        );
    }

    const LIFT: &[PartFeature] = &[PartFeature::LiftPosition];
    const LIFT_AND_TILT: &[PartFeature] = &[PartFeature::LiftPosition, PartFeature::TiltPosition];
    const STATUS: Attribute = Attribute::CoveringOperationalStatus;
    /// `OperationalStatus` of a covering whose lift opens, or closes.
    const LIFT_OPENING: u8 = 0b00_01_01;
    const LIFT_CLOSING: u8 = 0b00_10_10;

    /// A window covering with these features and, where it has them, these positions.
    fn covering(features: &[PartFeature], lift: Option<u16>, tilt: Option<u16>) -> PlannedEndpoint {
        let mut part = PartSpec::new(DeviceKind::WindowCovering);
        part.features = features.to_vec();
        let mut initial = InitialValues::new();
        if let Some(lift) = lift {
            initial = initial.value(Attribute::LiftPosition, Value::U16(lift));
        }
        if let Some(tilt) = tilt {
            initial = initial.value(Attribute::TiltPosition, Value::U16(tilt));
        }
        plan_device(
            &DeviceSpec {
                layout: crate::Layout::Composed,
                key: DeviceKey::new("blind").unwrap(),
                name: "Blind".into(),
                parts: vec![part],
            },
            &initial,
            &Numbers {
                parent: None,
                parts: vec![EndpointId::new(2)],
            },
            &|_, _| None,
            &mut SharedSpecs::new(),
        )
        .unwrap()
        .endpoints
        .remove(0)
    }

    /// Invokes a Window Covering command and sets what it changes, as the bridge does.
    fn invoke(ep: &mut PlannedEndpoint, command: CommandId, payload: &Value) -> Translation {
        let translation = handled(translate_command(ep, wc::CLUSTER, command, payload));
        if translation.status.is_success() {
            for (cluster, attribute, value) in &translation.changes {
                ep.values.insert((*cluster, *attribute), value.clone());
            }
        }
        translation
    }

    /// Reports a value as the adapter does, and returns what else changed.
    fn report(
        ep: &mut PlannedEndpoint,
        attribute: Attribute,
        value: Value,
    ) -> Vec<(Attribute, Value)> {
        let followers = follow_report(ep, attribute, &value);
        ep.values.insert(attribute.path(), value);
        for (cluster, id, value) in &followers {
            ep.values.insert((*cluster, *id), value.clone());
        }
        followers
            .into_iter()
            .map(|(c, a, v)| (Attribute::from_path(c, a), v))
            .collect()
    }

    fn value_of(ep: &PlannedEndpoint, attribute: Attribute) -> Value {
        ep.values.get(&attribute.path()).cloned().unwrap()
    }

    fn go_to(percent100ths: u16) -> Value {
        fields(&[(0, Value::U16(percent100ths))])
    }

    #[test]
    fn a_covering_without_position_only_opens_closes_and_stops() {
        let mut ep = covering(&[], None, None);
        for (command, expected) in [
            (wc::UP_OR_OPEN, DeviceCommand::OpenCovering),
            (wc::DOWN_OR_CLOSE, DeviceCommand::CloseCovering),
            (wc::STOP_MOTION, DeviceCommand::StopCovering),
        ] {
            let t = invoke(&mut ep, command, &Value::Null);
            assert_eq!(t.status, Status::Success);
            // Nothing says when such a covering arrives, so it is never shown as moving.
            assert!(t.changes.is_empty(), "{:?}", t.changes);
            assert_eq!(t.commands, vec![expected]);
        }
        for command in [wc::GO_TO_LIFT_PERCENTAGE, wc::GO_TO_TILT_PERCENTAGE] {
            let t = invoke(&mut ep, command, &go_to(5000));
            assert_eq!(t.status, Status::UnsupportedCommand);
            assert!(t.commands.is_empty());
        }
        // A command the cluster does not have at all.
        let t = invoke(&mut ep, CommandId::new(0x04), &go_to(1));
        assert_eq!(t.status, Status::UnsupportedCommand);
    }

    #[test]
    fn open_and_close_target_the_ends_and_move_towards_them() {
        let mut ep = covering(LIFT, Some(5000), None);
        let t = invoke(&mut ep, wc::UP_OR_OPEN, &Value::Null);
        assert_eq!(t.status, Status::Success);
        assert_eq!(
            changes(&t),
            vec![
                (Attribute::TargetLiftPosition, Value::U16(0)),
                (STATUS, Value::U8(LIFT_OPENING)),
            ]
        );
        assert_eq!(t.commands, vec![DeviceCommand::OpenCovering]);

        let t = invoke(&mut ep, wc::DOWN_OR_CLOSE, &Value::Null);
        assert_eq!(
            changes(&t),
            vec![
                (Attribute::TargetLiftPosition, Value::U16(10000)),
                (STATUS, Value::U8(LIFT_CLOSING)),
            ]
        );
        assert_eq!(t.commands, vec![DeviceCommand::CloseCovering]);
        // The position is the adapter's to report: no command changes it.
        assert_eq!(value_of(&ep, Attribute::LiftPosition), Value::U16(5000));
    }

    #[test]
    fn a_covering_that_is_there_already_does_not_move() {
        let mut ep = covering(LIFT, Some(0), None);
        let t = invoke(&mut ep, wc::UP_OR_OPEN, &Value::Null);
        assert_eq!(
            changes(&t),
            vec![(Attribute::TargetLiftPosition, Value::U16(0))]
        );
        // The command still goes out: the source may know better where the covering is.
        assert_eq!(t.commands, vec![DeviceCommand::OpenCovering]);
        assert_eq!(value_of(&ep, STATUS), Value::U8(0));
    }

    #[test]
    fn go_to_lift_percentage_sets_the_target_and_the_direction() {
        for (current, target, status) in [
            (5000, 2500, LIFT_OPENING),
            (5000, 7500, LIFT_CLOSING),
            (5000, 5000, 0),
            (10000, 0, LIFT_OPENING),
            (0, 10000, LIFT_CLOSING),
            (4999, 5000, LIFT_CLOSING),
        ] {
            let mut ep = covering(LIFT, Some(current), None);
            let t = invoke(&mut ep, wc::GO_TO_LIFT_PERCENTAGE, &go_to(target));
            assert_eq!(t.status, Status::Success);
            assert_eq!(
                t.commands,
                vec![DeviceCommand::SetLiftPosition {
                    percent100ths: target
                }]
            );
            assert_eq!(
                value_of(&ep, Attribute::TargetLiftPosition),
                Value::U16(target)
            );
            assert_eq!(
                value_of(&ep, STATUS),
                Value::U8(status),
                "{current} {target}"
            );
        }
        // A client encodes a small number in one byte.
        let mut ep = covering(LIFT, Some(5000), None);
        let t = invoke(
            &mut ep,
            wc::GO_TO_LIFT_PERCENTAGE,
            &fields(&[(0, Value::U8(50))]),
        );
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetLiftPosition { percent100ths: 50 }]
        );
        assert_eq!(value_of(&ep, Attribute::TargetLiftPosition), Value::U16(50));
    }

    #[test]
    fn a_target_out_of_range_is_a_constraint_error() {
        let mut ep = covering(LIFT_AND_TILT, Some(5000), Some(5000));
        for command in [wc::GO_TO_LIFT_PERCENTAGE, wc::GO_TO_TILT_PERCENTAGE] {
            for (payload, status) in [
                (go_to(10001), Status::ConstraintError),
                (go_to(u16::MAX), Status::ConstraintError),
                (fields(&[(0, Value::U32(70000))]), Status::InvalidCommand),
                (fields(&[(0, Value::I16(-1))]), Status::InvalidCommand),
                (fields(&[(0, Value::from("half"))]), Status::InvalidCommand),
                (fields(&[(0, Value::Null)]), Status::InvalidCommand),
                (fields(&[(1, Value::U16(5000))]), Status::InvalidCommand),
                (fields(&[]), Status::InvalidCommand),
                (Value::Null, Status::InvalidCommand),
                (Value::U16(5000), Status::InvalidCommand),
            ] {
                let t = invoke(&mut ep, command, &payload);
                assert_eq!(t.status, status, "{payload:?}");
                assert!(t.changes.is_empty());
                assert!(t.commands.is_empty());
            }
        }
        // Nothing of it reached the endpoint.
        assert_eq!(value_of(&ep, Attribute::TargetLiftPosition), Value::Null);
        assert_eq!(value_of(&ep, STATUS), Value::U8(0));
        // The ends of the range are in it.
        assert_eq!(
            invoke(&mut ep, wc::GO_TO_LIFT_PERCENTAGE, &go_to(10000)).status,
            Status::Success
        );
        assert_eq!(
            invoke(&mut ep, wc::GO_TO_TILT_PERCENTAGE, &go_to(0)).status,
            Status::Success
        );
    }

    #[test]
    fn a_stop_during_a_movement_ends_it_where_the_covering_is() {
        let mut ep = covering(LIFT, Some(2000), None);
        invoke(&mut ep, wc::GO_TO_LIFT_PERCENTAGE, &go_to(10000));
        assert_eq!(value_of(&ep, STATUS), Value::U8(LIFT_CLOSING));

        let t = invoke(&mut ep, wc::STOP_MOTION, &Value::Null);
        assert_eq!(t.status, Status::Success);
        assert_eq!(
            changes(&t),
            vec![
                (Attribute::TargetLiftPosition, Value::U16(2000)),
                (STATUS, Value::U8(0)),
            ]
        );
        assert_eq!(t.commands, vec![DeviceCommand::StopCovering]);

        // The source reports where the covering came to rest: the target follows.
        assert_eq!(
            report(&mut ep, Attribute::LiftPosition, Value::U16(3400)),
            vec![(Attribute::TargetLiftPosition, Value::U16(3400))]
        );
        // A stop while nothing moves changes nothing, and still goes out.
        let t = invoke(&mut ep, wc::STOP_MOTION, &Value::Null);
        assert_eq!(
            changes(&t),
            vec![(Attribute::TargetLiftPosition, Value::U16(3400))]
        );
        assert_eq!(t.commands, vec![DeviceCommand::StopCovering]);
    }

    #[test]
    fn a_position_report_at_the_target_ends_the_movement() {
        // The target is reached.
        let mut ep = covering(LIFT, Some(2000), None);
        invoke(&mut ep, wc::GO_TO_LIFT_PERCENTAGE, &go_to(8000));
        assert_eq!(
            report(&mut ep, Attribute::LiftPosition, Value::U16(8000)),
            vec![(STATUS, Value::U8(0))]
        );
        assert_eq!(
            value_of(&ep, Attribute::TargetLiftPosition),
            Value::U16(8000)
        );

        // One percent short of the target is there: the target follows the position.
        invoke(&mut ep, wc::GO_TO_LIFT_PERCENTAGE, &go_to(2300));
        assert_eq!(value_of(&ep, STATUS), Value::U8(LIFT_OPENING));
        assert_eq!(
            report(
                &mut ep,
                Attribute::LiftPosition,
                Value::U16(2300 + ARRIVAL_TOLERANCE)
            ),
            vec![
                (STATUS, Value::U8(0)),
                (Attribute::TargetLiftPosition, Value::U16(2400)),
            ]
        );

        // A position that is not known ends the movement and is no target.
        invoke(&mut ep, wc::DOWN_OR_CLOSE, &Value::Null);
        assert_eq!(
            report(&mut ep, Attribute::LiftPosition, Value::Null),
            vec![(STATUS, Value::U8(0))]
        );
        assert_eq!(
            value_of(&ep, Attribute::TargetLiftPosition),
            Value::U16(10000)
        );

        // Moved by hand while nothing was commanded: the target follows, nothing else.
        assert_eq!(
            report(&mut ep, Attribute::LiftPosition, Value::U16(1200)),
            vec![(Attribute::TargetLiftPosition, Value::U16(1200))]
        );
        assert!(report(&mut ep, Attribute::LiftPosition, Value::U16(1200)).is_empty());
    }

    #[test]
    fn positions_on_the_way_keep_the_commanded_target_and_the_movement() {
        // A source that reports whole percents once a second while the covering travels from
        // 100 % closed to 77 % closed: none of the positions on the way is the target.
        let mut ep = covering(LIFT, Some(10000), None);
        invoke(&mut ep, wc::GO_TO_LIFT_PERCENTAGE, &go_to(7700));
        assert_eq!(value_of(&ep, STATUS), Value::U8(LIFT_OPENING));
        for position in [10000, 9900, 9500, 9000, 8400, 7900] {
            assert!(
                report(&mut ep, Attribute::LiftPosition, Value::U16(position)).is_empty(),
                "{position}"
            );
            assert_eq!(
                value_of(&ep, Attribute::TargetLiftPosition),
                Value::U16(7700)
            );
            assert_eq!(value_of(&ep, STATUS), Value::U8(LIFT_OPENING));
            assert_eq!(value_of(&ep, Attribute::LiftPosition), Value::U16(position));
        }
        // It arrives.
        assert_eq!(
            report(&mut ep, Attribute::LiftPosition, Value::U16(7700)),
            vec![(STATUS, Value::U8(0))]
        );

        // The other way, closing.
        invoke(&mut ep, wc::DOWN_OR_CLOSE, &Value::Null);
        assert_eq!(value_of(&ep, STATUS), Value::U8(LIFT_CLOSING));
        assert!(report(&mut ep, Attribute::LiftPosition, Value::U16(8500)).is_empty());
        assert_eq!(
            value_of(&ep, Attribute::TargetLiftPosition),
            Value::U16(10000)
        );
        // A stop from the controller ends it where the covering is.
        let t = invoke(&mut ep, wc::STOP_MOTION, &Value::Null);
        assert_eq!(
            changes(&t),
            vec![
                (Attribute::TargetLiftPosition, Value::U16(8500)),
                (STATUS, Value::U8(0)),
            ]
        );
    }

    #[test]
    fn a_position_past_the_target_or_turned_away_ends_the_movement() {
        // Past the target: the covering is not going there any more.
        let mut ep = covering(LIFT, Some(2000), None);
        invoke(&mut ep, wc::GO_TO_LIFT_PERCENTAGE, &go_to(5000));
        assert!(report(&mut ep, Attribute::LiftPosition, Value::U16(3000)).is_empty());
        assert_eq!(
            report(&mut ep, Attribute::LiftPosition, Value::U16(6000)),
            vec![
                (STATUS, Value::U8(0)),
                (Attribute::TargetLiftPosition, Value::U16(6000)),
            ]
        );

        // Turned round at the wall switch: further from the target than before.
        invoke(&mut ep, wc::UP_OR_OPEN, &Value::Null);
        assert!(report(&mut ep, Attribute::LiftPosition, Value::U16(4000)).is_empty());
        // Within the tolerance, a step back is noise.
        assert!(
            report(
                &mut ep,
                Attribute::LiftPosition,
                Value::U16(4000 + ARRIVAL_TOLERANCE)
            )
            .is_empty()
        );
        assert_eq!(
            report(&mut ep, Attribute::LiftPosition, Value::U16(4400)),
            vec![
                (STATUS, Value::U8(0)),
                (Attribute::TargetLiftPosition, Value::U16(4400)),
            ]
        );
    }

    #[test]
    fn the_travel_timeout_ends_a_movement_where_the_source_last_was() {
        let mut ep = covering(LIFT, Some(2000), None);
        invoke(&mut ep, wc::GO_TO_LIFT_PERCENTAGE, &go_to(8000));
        // Nothing reported since the command: the targets stay as commanded.
        let status = Attribute::CoveringOperationalStatus.path();
        assert_eq!(
            end_derived_movement(&ep, false),
            vec![(status.0, status.1, Value::U8(0))]
        );
        // Positions on the way, then silence: the covering rests at the last one.
        report(&mut ep, Attribute::LiftPosition, Value::U16(5100));
        let target = Attribute::TargetLiftPosition.path();
        assert_eq!(
            end_derived_movement(&ep, true),
            vec![
                (target.0, target.1, Value::U16(5100)),
                (status.0, status.1, Value::U8(0)),
            ]
        );
        // Nothing once the movement is over.
        report(&mut ep, Attribute::LiftPosition, Value::U16(8000));
        assert!(end_derived_movement(&ep, true).is_empty());
    }

    #[test]
    fn a_position_that_is_not_known_yet_takes_the_direction_of_the_command() {
        let mut ep = covering(LIFT, None, None);
        // Where to is known, where from is not: no direction.
        let t = invoke(&mut ep, wc::GO_TO_LIFT_PERCENTAGE, &go_to(4000));
        assert_eq!(
            changes(&t),
            vec![(Attribute::TargetLiftPosition, Value::U16(4000))]
        );
        // Open and close name their direction themselves.
        invoke(&mut ep, wc::DOWN_OR_CLOSE, &Value::Null);
        assert_eq!(value_of(&ep, STATUS), Value::U8(LIFT_CLOSING));
        invoke(&mut ep, wc::UP_OR_OPEN, &Value::Null);
        assert_eq!(value_of(&ep, STATUS), Value::U8(LIFT_OPENING));
        // A stop leaves no target where there is no position.
        let t = invoke(&mut ep, wc::STOP_MOTION, &Value::Null);
        assert_eq!(
            changes(&t),
            vec![
                (Attribute::TargetLiftPosition, Value::Null),
                (STATUS, Value::U8(0)),
            ]
        );
    }

    #[test]
    fn lift_and_tilt_move_on_their_own() {
        let mut ep = covering(LIFT_AND_TILT, Some(5000), Some(5000));
        // Open and close are for both.
        let t = invoke(&mut ep, wc::DOWN_OR_CLOSE, &Value::Null);
        assert_eq!(
            changes(&t),
            vec![
                (Attribute::TargetLiftPosition, Value::U16(10000)),
                (Attribute::TargetTiltPosition, Value::U16(10000)),
                (STATUS, Value::U8(0b10_10_10)),
            ]
        );
        assert_eq!(t.commands, vec![DeviceCommand::CloseCovering]);
        // The lift arrives; the covering as a whole still closes its tilt.
        assert_eq!(
            report(&mut ep, Attribute::LiftPosition, Value::U16(10000)),
            vec![(STATUS, Value::U8(0b10_00_10))]
        );
        assert_eq!(
            report(&mut ep, Attribute::TiltPosition, Value::U16(10000)),
            vec![(STATUS, Value::U8(0))]
        );

        // The tilt alone.
        let t = invoke(&mut ep, wc::GO_TO_TILT_PERCENTAGE, &go_to(2500));
        assert_eq!(
            changes(&t),
            vec![
                (Attribute::TargetTiltPosition, Value::U16(2500)),
                (STATUS, Value::U8(0b01_00_01)),
            ]
        );
        assert_eq!(
            t.commands,
            vec![DeviceCommand::SetTiltPosition {
                percent100ths: 2500
            }]
        );
        // The lift the other way: the whole follows the lift.
        invoke(&mut ep, wc::GO_TO_LIFT_PERCENTAGE, &go_to(10000));
        assert_eq!(value_of(&ep, STATUS), Value::U8(0b01_00_01));
        invoke(&mut ep, wc::GO_TO_LIFT_PERCENTAGE, &go_to(0));
        assert_eq!(value_of(&ep, STATUS), Value::U8(0b01_01_01));
        report(&mut ep, Attribute::TiltPosition, Value::U16(2500));
        assert_eq!(value_of(&ep, STATUS), Value::U8(0b00_01_01));

        // A stop is for both.
        let t = invoke(&mut ep, wc::STOP_MOTION, &Value::Null);
        assert_eq!(
            changes(&t),
            vec![
                (Attribute::TargetLiftPosition, Value::U16(10000)),
                (Attribute::TargetTiltPosition, Value::U16(2500)),
                (STATUS, Value::U8(0)),
            ]
        );
    }

    #[test]
    fn an_adapter_that_reports_the_movement_owns_the_status() {
        let mut ep = covering(
            &[PartFeature::LiftPosition, PartFeature::MovementReports],
            Some(2000),
            None,
        );
        // A command sets the target and leaves the status to the source.
        let t = invoke(&mut ep, wc::GO_TO_LIFT_PERCENTAGE, &go_to(8000));
        assert_eq!(
            changes(&t),
            vec![(Attribute::TargetLiftPosition, Value::U16(8000))]
        );
        assert!(report(&mut ep, STATUS, Value::U8(LIFT_CLOSING)).is_empty());
        // Positions on the way change neither the status nor the target.
        assert!(report(&mut ep, Attribute::LiftPosition, Value::U16(5000)).is_empty());
        assert_eq!(value_of(&ep, STATUS), Value::U8(LIFT_CLOSING));
        // A stop sets the target and leaves the status to the source as well.
        let t = invoke(&mut ep, wc::STOP_MOTION, &Value::Null);
        assert_eq!(
            changes(&t),
            vec![(Attribute::TargetLiftPosition, Value::U16(5000))]
        );
        report(&mut ep, Attribute::LiftPosition, Value::U16(5600));
        // The source says the covering has stopped: where it is, is its target.
        assert_eq!(
            report(&mut ep, STATUS, Value::U8(0)),
            vec![(Attribute::TargetLiftPosition, Value::U16(5600))]
        );
        // And a position reported while it stands still takes the target along.
        assert_eq!(
            report(&mut ep, Attribute::LiftPosition, Value::U16(5700)),
            vec![(Attribute::TargetLiftPosition, Value::U16(5700))]
        );
    }

    #[test]
    fn reports_of_other_kinds_have_no_followers() {
        let ep = light(true, 10);
        assert!(follow_report(&ep, Attribute::CurrentLevel, &Value::U8(20)).is_empty());
        assert!(follow_report(&ep, Attribute::OnOff, &Value::Bool(false)).is_empty());
        // A covering without positions has nothing that follows either.
        let ep = covering(&[], None, None);
        assert!(follow_report(&ep, STATUS, &Value::U8(LIFT_OPENING)).is_empty());
    }

    mod covering_properties {
        use proptest::prelude::*;

        use super::*;

        fn any_value() -> impl Strategy<Value = Value> {
            prop_oneof![
                Just(Value::Null),
                any::<bool>().prop_map(Value::Bool),
                any::<u8>().prop_map(Value::U8),
                any::<u16>().prop_map(Value::U16),
                any::<u32>().prop_map(Value::U32),
                any::<u64>().prop_map(Value::U64),
                any::<i16>().prop_map(Value::I16),
                any::<i64>().prop_map(Value::I64),
                ".{0,8}".prop_map(|text| Value::from(text.as_str())),
            ]
        }

        fn any_payload() -> impl Strategy<Value = Value> {
            prop_oneof![
                any_value(),
                proptest::collection::vec((0u64..3, any_value()), 0..4).prop_map(Value::Struct),
            ]
        }

        proptest! {
            /// Whatever a client sends and the adapter reports, in any order: nothing panics,
            /// every position stays in range, and the status only ever holds the three
            /// movements the cluster has.
            #[test]
            fn any_sequence_keeps_the_covering_consistent(
                features in 0u8..8,
                steps in proptest::collection::vec(
                    (0u32..10, any_payload(), proptest::option::of(0u16..=10000), any::<bool>()),
                    0..24,
                ),
            ) {
                let all = [
                    PartFeature::LiftPosition,
                    PartFeature::TiltPosition,
                    PartFeature::MovementReports,
                ];
                let features: Vec<PartFeature> = all
                    .into_iter()
                    .enumerate()
                    .filter(|(bit, _)| features & (1 << bit) != 0)
                    .map(|(_, feature)| feature)
                    .collect();
                let mut ep = covering(&features, None, None);
                for (command, payload, position, tilt) in steps {
                    if command < 9 {
                        let t = invoke(&mut ep, CommandId::new(command), &payload);
                        prop_assert_eq!(t.commands.len(), usize::from(t.status.is_success()));
                    } else {
                        let attribute = if tilt {
                            Attribute::TiltPosition
                        } else {
                            Attribute::LiftPosition
                        };
                        if ep.attribute(attribute).is_some() {
                            let value = position.map_or(Value::Null, Value::U16);
                            report(&mut ep, attribute, value);
                        }
                    }
                    let status = u8::try_from(value_of(&ep, STATUS)).unwrap();
                    for shift in [0, 2, 4] {
                        prop_assert!((status >> shift) & 0b11 != 0b11, "{status:#b}");
                    }
                    prop_assert_eq!(status >> 6, 0);
                    for attribute in [Attribute::TargetLiftPosition, Attribute::TargetTiltPosition] {
                        if let Some(spec) = ep.attribute(attribute) {
                            prop_assert!(spec.check(&value_of(&ep, attribute)).is_ok());
                        }
                    }
                }
            }
        }
    }

    // ---- Thermostat ----

    const HEAT: &[PartFeature] = &[
        PartFeature::Heating,
        PartFeature::SystemModeOff,
        PartFeature::SystemModeHeat,
    ];
    const COOL: &[PartFeature] = &[
        PartFeature::Cooling,
        PartFeature::SystemModeOff,
        PartFeature::SystemModeCool,
    ];
    const HEAT_COOL: &[PartFeature] = &[
        PartFeature::Heating,
        PartFeature::Cooling,
        PartFeature::SystemModeOff,
        PartFeature::SystemModeHeat,
        PartFeature::SystemModeCool,
    ];
    const AUTO: &[PartFeature] = &[
        PartFeature::Heating,
        PartFeature::Cooling,
        PartFeature::AutoMode,
        PartFeature::SystemModeOff,
        PartFeature::SystemModeHeat,
        PartFeature::SystemModeCool,
    ];
    const HEATING: Attribute = Attribute::OccupiedHeatingSetpoint;
    const COOLING: Attribute = Attribute::OccupiedCoolingSetpoint;

    /// A thermostat with these features: heating 20 °C within 5 to 30 °C, cooling 26 °C
    /// within 16 to 32 °C, a dead band of 2.5 °C, each where the features have it.
    fn thermostat(features: &[PartFeature]) -> PlannedEndpoint {
        let mut part = PartSpec::new(DeviceKind::Thermostat);
        part.features = features.to_vec();
        let mut initial = InitialValues::new()
            .value(Attribute::LocalTemperature, Value::I16(2150))
            .value(Attribute::SystemMode, Value::U8(th::MODE_OFF));
        if features.contains(&PartFeature::Heating) {
            initial = initial
                .value(HEATING, Value::I16(2000))
                .value(Attribute::AbsMinHeatSetpointLimit, Value::I16(500))
                .value(Attribute::AbsMaxHeatSetpointLimit, Value::I16(3000));
        }
        if features.contains(&PartFeature::Cooling) {
            initial = initial
                .value(COOLING, Value::I16(2600))
                .value(Attribute::AbsMinCoolSetpointLimit, Value::I16(1600))
                .value(Attribute::AbsMaxCoolSetpointLimit, Value::I16(3200));
        }
        if features.contains(&PartFeature::AutoMode) {
            initial = initial.value(Attribute::MinSetpointDeadBand, Value::I8(25));
        }
        plan_device(
            &DeviceSpec {
                layout: crate::Layout::Composed,
                key: DeviceKey::new("thermostat").unwrap(),
                name: "Thermostat".into(),
                parts: vec![part],
            },
            &initial,
            &Numbers {
                parent: None,
                parts: vec![EndpointId::new(2)],
            },
            &|_, _| None,
            &mut SharedSpecs::new(),
        )
        .unwrap()
        .endpoints
        .remove(0)
    }

    /// Writes an attribute as a controller does and, when the write is accepted, sets what
    /// it changes, as the bridge does. Returns the status and the commands for the adapter.
    fn write(
        ep: &mut PlannedEndpoint,
        attribute: Attribute,
        value: Value,
    ) -> (Status, Vec<DeviceCommand>) {
        let (cluster, id) = attribute.path();
        match translate_write(ep, cluster, id, &value) {
            WriteOutcome::Accepted {
                stored,
                persist,
                changes,
                commands,
            } => {
                assert!(!persist, "the device owns the values of a thermostat");
                ep.values.insert((cluster, id), stored);
                for (cluster, id, value) in changes {
                    ep.values.insert((cluster, id), value);
                }
                (Status::Success, commands)
            }
            WriteOutcome::Rejected(status) => (status, vec![]),
            WriteOutcome::Forward => panic!("forwarded"),
        }
    }

    fn heat(temperature: i16) -> DeviceCommand {
        DeviceCommand::SetHeatingSetpoint { temperature }
    }

    fn cool(temperature: i16) -> DeviceCommand {
        DeviceCommand::SetCoolingSetpoint { temperature }
    }

    fn raise_lower(ep: &mut PlannedEndpoint, mode: u8, amount: i8) -> Translation {
        let payload = fields(&[(0, Value::U8(mode)), (1, Value::I8(amount))]);
        let translation = handled(translate_command(
            ep,
            th::CLUSTER,
            th::SETPOINT_RAISE_LOWER,
            &payload,
        ));
        if translation.status.is_success() {
            for (cluster, attribute, value) in &translation.changes {
                ep.values.insert((*cluster, *attribute), value.clone());
            }
        } else {
            assert!(translation.changes.is_empty());
            assert!(translation.commands.is_empty());
        }
        translation
    }

    #[test]
    fn a_setpoint_within_its_limits_is_written_and_passed_on() {
        let mut ep = thermostat(HEAT_COOL);
        // The limits themselves are within the limits; a client may encode a small number
        // in one byte.
        for (attribute, value, expected) in [
            (HEATING, Value::I16(2150), heat(2150)),
            (HEATING, Value::I16(500), heat(500)),
            (HEATING, Value::I16(3000), heat(3000)),
            (COOLING, Value::I16(1600), cool(1600)),
            (COOLING, Value::I16(3200), cool(3200)),
            (COOLING, Value::I16(2450), cool(2450)),
        ] {
            let (status, commands) = write(&mut ep, attribute, value.clone());
            assert_eq!(status, Status::Success, "{attribute:?} {value:?}");
            assert_eq!(commands, vec![expected]);
            assert_eq!(value_of(&ep, attribute), value);
        }
        // Without the auto mode the two setpoints do not bound each other.
        assert_eq!(value_of(&ep, HEATING), Value::I16(3000));
        assert_eq!(value_of(&ep, COOLING), Value::I16(2450));
        let mut narrow = thermostat(HEAT);
        let (status, commands) = write(&mut narrow, HEATING, Value::I8(100));
        assert_eq!(status, Status::ConstraintError);
        assert!(commands.is_empty());
        let (status, commands) = write(&mut narrow, HEATING, Value::I16(600));
        assert_eq!((status, commands), (Status::Success, vec![heat(600)]));
    }

    #[test]
    fn a_setpoint_beyond_its_limits_is_a_constraint_error_and_never_clamped() {
        let mut ep = thermostat(HEAT_COOL);
        for (attribute, value) in [
            (HEATING, Value::I16(499)),
            (HEATING, Value::I16(3001)),
            (HEATING, Value::I16(i16::MAX)),
            (HEATING, Value::I16(-27315)),
            (COOLING, Value::I16(1599)),
            (COOLING, Value::I16(3201)),
            // Below absolute zero: no temperature at all.
            (COOLING, Value::I16(i16::MIN)),
            (HEATING, Value::Null),
        ] {
            let (status, commands) = write(&mut ep, attribute, value.clone());
            assert_eq!(status, Status::ConstraintError, "{attribute:?} {value:?}");
            assert!(commands.is_empty());
        }
        assert_eq!(
            write(&mut ep, HEATING, Value::from("warm")).0,
            Status::InvalidDataType
        );
        // Nothing of it reached the endpoint.
        assert_eq!(value_of(&ep, HEATING), Value::I16(2000));
        assert_eq!(value_of(&ep, COOLING), Value::I16(2600));

        // A setpoint the thermostat does not have, and the limits, which are the device's.
        let mut heat_only = thermostat(HEAT);
        assert_eq!(
            write(&mut heat_only, COOLING, Value::I16(2400)).0,
            Status::UnsupportedAttribute
        );
        for attribute in [
            Attribute::AbsMinHeatSetpointLimit,
            Attribute::AbsMaxHeatSetpointLimit,
            Attribute::Raw(th::CLUSTER, th::MIN_HEAT_SETPOINT_LIMIT),
            Attribute::Raw(th::CLUSTER, th::MAX_HEAT_SETPOINT_LIMIT),
            Attribute::Raw(th::CLUSTER, th::CONTROL_SEQUENCE_OF_OPERATION),
            Attribute::LocalTemperature,
        ] {
            assert_eq!(
                write(&mut heat_only, attribute, Value::I16(1000)).0,
                Status::UnsupportedWrite,
                "{attribute:?}"
            );
        }
    }

    #[test]
    fn the_limits_the_adapter_reports_bound_the_next_write() {
        let mut ep = thermostat(HEAT);
        assert_eq!(
            write(&mut ep, HEATING, Value::I16(3100)).0,
            Status::ConstraintError
        );
        // The device takes more now: the limit a user could narrow follows the absolute one.
        assert_eq!(
            report(
                &mut ep,
                Attribute::AbsMaxHeatSetpointLimit,
                Value::I16(3500)
            ),
            vec![(
                Attribute::Raw(th::CLUSTER, th::MAX_HEAT_SETPOINT_LIMIT),
                Value::I16(3500)
            )]
        );
        assert!(
            report(
                &mut ep,
                Attribute::AbsMaxHeatSetpointLimit,
                Value::I16(3500)
            )
            .is_empty()
        );
        assert_eq!(write(&mut ep, HEATING, Value::I16(3100)).0, Status::Success);
        assert_eq!(
            report(
                &mut ep,
                Attribute::AbsMinHeatSetpointLimit,
                Value::I16(1000)
            ),
            vec![(
                Attribute::Raw(th::CLUSTER, th::MIN_HEAT_SETPOINT_LIMIT),
                Value::I16(1000)
            )]
        );
        assert_eq!(
            write(&mut ep, HEATING, Value::I16(900)).0,
            Status::ConstraintError
        );
        // A setpoint, a temperature or a mode the adapter reports moves nothing else.
        for (attribute, value) in [
            (HEATING, Value::I16(700)),
            (Attribute::LocalTemperature, Value::Null),
            (Attribute::SystemMode, Value::U8(th::MODE_HEAT)),
        ] {
            assert!(report(&mut ep, attribute, value).is_empty());
        }
    }

    #[test]
    fn the_dead_band_moves_the_cooling_setpoint_up_with_the_heating_setpoint() {
        let mut ep = thermostat(AUTO);
        // 2.5 degrees below the cooling setpoint is as close as heating gets on its own.
        let (status, commands) = write(&mut ep, HEATING, Value::I16(2350));
        assert_eq!((status, commands), (Status::Success, vec![heat(2350)]));
        assert_eq!(value_of(&ep, COOLING), Value::I16(2600));

        // One step closer: the cooling setpoint makes room, and the adapter hears both.
        let (status, commands) = write(&mut ep, HEATING, Value::I16(2400));
        assert_eq!(status, Status::Success);
        assert_eq!(commands, vec![heat(2400), cool(2650)]);
        assert_eq!(value_of(&ep, HEATING), Value::I16(2400));
        assert_eq!(value_of(&ep, COOLING), Value::I16(2650));

        // Up to where the cooling setpoint can still follow.
        let (status, commands) = write(&mut ep, HEATING, Value::I16(2950));
        assert_eq!(
            (status, commands),
            (Status::Success, vec![heat(2950), cool(3200)])
        );
        // Beyond that the cooling setpoint would leave its limit: refused, nothing moves.
        let (status, commands) = write(&mut ep, HEATING, Value::I16(3000));
        assert_eq!(status, Status::ConstraintError);
        assert!(commands.is_empty());
        assert_eq!(value_of(&ep, HEATING), Value::I16(2950));
        assert_eq!(value_of(&ep, COOLING), Value::I16(3200));
    }

    #[test]
    fn the_dead_band_moves_the_heating_setpoint_down_with_the_cooling_setpoint() {
        let mut ep = thermostat(AUTO);
        let (status, commands) = write(&mut ep, COOLING, Value::I16(2250));
        assert_eq!((status, commands), (Status::Success, vec![cool(2250)]));
        assert_eq!(value_of(&ep, HEATING), Value::I16(2000));

        let (status, commands) = write(&mut ep, COOLING, Value::I16(2200));
        assert_eq!(status, Status::Success);
        assert_eq!(commands, vec![cool(2200), heat(1950)]);
        assert_eq!(value_of(&ep, HEATING), Value::I16(1950));
        assert_eq!(value_of(&ep, COOLING), Value::I16(2200));

        // The lowest cooling setpoint leaves the heating setpoint room above its own limit.
        let (status, commands) = write(&mut ep, COOLING, Value::I16(1600));
        assert_eq!(
            (status, commands),
            (Status::Success, vec![cool(1600), heat(1350)])
        );

        // A heating limit that leaves no room refuses the write.
        report(
            &mut ep,
            Attribute::AbsMinHeatSetpointLimit,
            Value::I16(1400),
        );
        report(&mut ep, HEATING, Value::I16(1500));
        report(&mut ep, COOLING, Value::I16(2000));
        let (status, commands) = write(&mut ep, COOLING, Value::I16(1600));
        assert_eq!(status, Status::ConstraintError);
        assert!(commands.is_empty());
        assert_eq!(value_of(&ep, HEATING), Value::I16(1500));
        assert_eq!(value_of(&ep, COOLING), Value::I16(2000));

        // The dead band is the adapter's to report, and a wider one counts at once.
        report(&mut ep, Attribute::MinSetpointDeadBand, Value::I8(50));
        let (status, commands) = write(&mut ep, COOLING, Value::I16(1950));
        assert_eq!(
            (status, commands),
            (Status::Success, vec![cool(1950), heat(1450)])
        );
        assert_eq!(
            write(&mut ep, Attribute::MinSetpointDeadBand, Value::I8(10)).0,
            Status::UnsupportedWrite
        );
    }

    #[test]
    fn setpoint_raise_lower_moves_the_heating_setpoint_in_tenths() {
        let mut ep = thermostat(HEAT);
        let t = raise_lower(&mut ep, th::RAISE_LOWER_HEAT, 15);
        assert_eq!(t.status, Status::Success);
        assert_eq!(changes(&t), vec![(HEATING, Value::I16(2150))]);
        assert_eq!(t.commands, vec![heat(2150)]);
        let t = raise_lower(&mut ep, th::RAISE_LOWER_HEAT, -40);
        assert_eq!(changes(&t), vec![(HEATING, Value::I16(1750))]);
        assert_eq!(t.commands, vec![heat(1750)]);
        // `Both` moves the setpoints the thermostat has.
        let t = raise_lower(&mut ep, th::RAISE_LOWER_BOTH, 5);
        assert_eq!(changes(&t), vec![(HEATING, Value::I16(1800))]);
        assert_eq!(t.commands, vec![heat(1800)]);
        // The command stops at the limit: that is what raising and lowering means.
        let t = raise_lower(&mut ep, th::RAISE_LOWER_HEAT, 127);
        assert_eq!(t.status, Status::Success);
        assert_eq!(changes(&t), vec![(HEATING, Value::I16(3000))]);
        assert_eq!(t.commands, vec![heat(3000)]);
        // At the limit nothing changes; the adapter still hears where the setpoint is.
        let t = raise_lower(&mut ep, th::RAISE_LOWER_HEAT, 1);
        assert_eq!(t.status, Status::Success);
        assert!(t.changes.is_empty());
        assert_eq!(t.commands, vec![heat(3000)]);
        let t = raise_lower(&mut ep, th::RAISE_LOWER_HEAT, -128);
        assert_eq!(changes(&t), vec![(HEATING, Value::I16(1720))]);
        let t = raise_lower(&mut ep, th::RAISE_LOWER_HEAT, -128);
        assert_eq!(changes(&t), vec![(HEATING, Value::I16(500))]);
        // A thermostat that only heats has no cooling setpoint to move.
        let t = raise_lower(&mut ep, th::RAISE_LOWER_COOL, 10);
        assert_eq!(t.status, Status::InvalidCommand);
    }

    #[test]
    fn setpoint_raise_lower_moves_the_cooling_setpoint_in_tenths() {
        let mut ep = thermostat(COOL);
        let t = raise_lower(&mut ep, th::RAISE_LOWER_COOL, -20);
        assert_eq!(t.status, Status::Success);
        assert_eq!(changes(&t), vec![(COOLING, Value::I16(2400))]);
        assert_eq!(t.commands, vec![cool(2400)]);
        let t = raise_lower(&mut ep, th::RAISE_LOWER_BOTH, 30);
        assert_eq!(changes(&t), vec![(COOLING, Value::I16(2700))]);
        assert_eq!(t.commands, vec![cool(2700)]);
        let t = raise_lower(&mut ep, th::RAISE_LOWER_COOL, -128);
        assert_eq!(changes(&t), vec![(COOLING, Value::I16(1600))]);
        let t = raise_lower(&mut ep, th::RAISE_LOWER_HEAT, 10);
        assert_eq!(t.status, Status::InvalidCommand);
    }

    #[test]
    fn setpoint_raise_lower_moves_both_setpoints() {
        let mut ep = thermostat(HEAT_COOL);
        let t = raise_lower(&mut ep, th::RAISE_LOWER_BOTH, 10);
        assert_eq!(t.status, Status::Success);
        assert_eq!(
            changes(&t),
            vec![(HEATING, Value::I16(2100)), (COOLING, Value::I16(2700))]
        );
        assert_eq!(t.commands, vec![heat(2100), cool(2700)]);
        // Each stops at its own limit.
        let t = raise_lower(&mut ep, th::RAISE_LOWER_BOTH, 80);
        assert_eq!(
            changes(&t),
            vec![(HEATING, Value::I16(2900)), (COOLING, Value::I16(3200))]
        );
        // One of the two alone leaves the other.
        let t = raise_lower(&mut ep, th::RAISE_LOWER_HEAT, -100);
        assert_eq!(changes(&t), vec![(HEATING, Value::I16(1900))]);
        assert_eq!(t.commands, vec![heat(1900)]);
        let t = raise_lower(&mut ep, th::RAISE_LOWER_COOL, -100);
        assert_eq!(changes(&t), vec![(COOLING, Value::I16(2200))]);
        assert_eq!(t.commands, vec![cool(2200)]);
    }

    #[test]
    fn setpoint_raise_lower_keeps_the_dead_band() {
        let mut ep = thermostat(AUTO);
        // Heating raised to within the dead band: cooling makes room.
        let t = raise_lower(&mut ep, th::RAISE_LOWER_HEAT, 50);
        assert_eq!(
            changes(&t),
            vec![(HEATING, Value::I16(2500)), (COOLING, Value::I16(2750))]
        );
        assert_eq!(t.commands, vec![heat(2500), cool(2750)]);
        // Cooling lowered: heating gives way.
        let t = raise_lower(&mut ep, th::RAISE_LOWER_COOL, -30);
        assert_eq!(
            changes(&t),
            vec![(HEATING, Value::I16(2200)), (COOLING, Value::I16(2450))]
        );
        assert_eq!(t.commands, vec![heat(2200), cool(2450)]);
        // Both together keep their distance.
        let t = raise_lower(&mut ep, th::RAISE_LOWER_BOTH, -10);
        assert_eq!(
            changes(&t),
            vec![(HEATING, Value::I16(2100)), (COOLING, Value::I16(2350))]
        );
        // Where the cooling setpoint is at its limit, heating stops short of it.
        let t = raise_lower(&mut ep, th::RAISE_LOWER_HEAT, 127);
        assert_eq!(t.status, Status::Success);
        assert_eq!(
            changes(&t),
            vec![(HEATING, Value::I16(2950)), (COOLING, Value::I16(3200))]
        );
        // And the other way round: heating at its limit holds the cooling setpoint up.
        report(
            &mut ep,
            Attribute::AbsMinHeatSetpointLimit,
            Value::I16(1500),
        );
        let t = raise_lower(&mut ep, th::RAISE_LOWER_COOL, -128);
        assert_eq!(t.status, Status::Success);
        assert_eq!(
            changes(&t),
            vec![(HEATING, Value::I16(1670)), (COOLING, Value::I16(1920))]
        );
        let t = raise_lower(&mut ep, th::RAISE_LOWER_COOL, -128);
        assert_eq!(
            changes(&t),
            vec![(HEATING, Value::I16(1500)), (COOLING, Value::I16(1750))]
        );
    }

    #[test]
    fn a_malformed_setpoint_raise_lower_is_an_invalid_command() {
        let mut ep = thermostat(HEAT_COOL);
        for payload in [
            Value::Null,
            fields(&[]),
            fields(&[(0, Value::U8(0))]),
            fields(&[(1, Value::I8(5))]),
            fields(&[(0, Value::U8(3)), (1, Value::I8(5))]),
            fields(&[(0, Value::U8(0)), (1, Value::I16(300))]),
            fields(&[(0, Value::from("heat")), (1, Value::I8(5))]),
            fields(&[(0, Value::U8(0)), (1, Value::Null)]),
        ] {
            let t = handled(translate_command(
                &ep,
                th::CLUSTER,
                th::SETPOINT_RAISE_LOWER,
                &payload,
            ));
            assert_eq!(t.status, Status::InvalidCommand, "{payload:?}");
            assert!(t.changes.is_empty() && t.commands.is_empty());
        }
        // A command the cluster has and the bridge does not serve.
        let t = handled(translate_command(
            &ep,
            th::CLUSTER,
            CommandId::new(0x06),
            &Value::Null,
        ));
        assert_eq!(t.status, Status::UnsupportedCommand);
        // Limits that leave no room at all (the device has not said yet what it takes).
        report(
            &mut ep,
            Attribute::AbsMinHeatSetpointLimit,
            Value::I16(3100),
        );
        let t = raise_lower(&mut ep, th::RAISE_LOWER_HEAT, 5);
        assert_eq!(t.status, Status::ConstraintError);
    }

    #[test]
    fn a_system_mode_is_written_only_when_the_part_names_it() {
        use crate::command::SystemMode;
        let off = (th::MODE_OFF, SystemMode::Off);
        let auto = (th::MODE_AUTO, SystemMode::Auto);
        let cooling = (th::MODE_COOL, SystemMode::Cool);
        let heating = (th::MODE_HEAT, SystemMode::Heat);
        for (features, mapped) in [
            (HEAT, vec![off, heating]),
            (COOL, vec![off, cooling]),
            (HEAT_COOL, vec![off, cooling, heating]),
            (AUTO, vec![off, auto, cooling, heating]),
            // A radiator valve that cannot be switched off, and one without any mode to set.
            (
                &[PartFeature::Heating, PartFeature::SystemModeHeat][..],
                vec![heating],
            ),
            (&[PartFeature::Heating][..], vec![]),
        ] {
            let mut ep = thermostat(features);
            for value in 0..=u8::MAX {
                let (status, commands) = write(&mut ep, Attribute::SystemMode, Value::U8(value));
                match mapped.iter().find(|(mode, _)| *mode == value) {
                    Some((_, mode)) => {
                        assert_eq!(status, Status::Success, "{features:?} {value}");
                        assert_eq!(commands, vec![DeviceCommand::SetSystemMode { mode: *mode }]);
                        assert_eq!(value_of(&ep, Attribute::SystemMode), Value::U8(value));
                    }
                    None => {
                        assert_eq!(status, Status::ConstraintError, "{features:?} {value}");
                        assert!(commands.is_empty());
                    }
                }
            }
            assert_eq!(
                write(&mut ep, Attribute::SystemMode, Value::Null).0,
                Status::ConstraintError
            );
            assert_eq!(
                write(&mut ep, Attribute::SystemMode, Value::from("heat")).0,
                Status::InvalidDataType
            );
        }
    }

    #[test]
    fn the_adapter_reports_only_modes_the_features_have() {
        use super::check_report;
        let mode = |ep: &PlannedEndpoint, value: u8| {
            check_report(ep, Attribute::SystemMode, &Value::U8(value))
        };
        let heat_only = thermostat(HEAT);
        // Off, heating, and the modes that need neither setpoint (fan only, dry, sleep).
        for value in [0, 4, 5, 7, 8, 9] {
            assert_eq!(mode(&heat_only, value), Ok(()), "{value}");
        }
        for value in [1, 2, 3, 6] {
            assert!(mode(&heat_only, value).is_err(), "{value}");
        }
        let cool_only = thermostat(COOL);
        for value in [0, 3, 6, 7] {
            assert_eq!(mode(&cool_only, value), Ok(()), "{value}");
        }
        for value in [1, 4, 5] {
            assert!(mode(&cool_only, value).is_err(), "{value}");
        }
        assert!(mode(&thermostat(HEAT_COOL), 1).is_err());
        assert_eq!(mode(&thermostat(AUTO), 1), Ok(()));
        // Every other attribute is checked by its type and range alone.
        assert_eq!(
            check_report(&heat_only, HEATING, &Value::I16(-5000)),
            Ok(())
        );
    }
}
