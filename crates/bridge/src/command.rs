//! What the bridge hands to adapters: typed device commands and bridge events.

use alloc::string::String;
use core::time::Duration;

use matter_rs_engine::{
    ClusterId, CommandId, CommissioningState, FabricIndex, FabricInfo, StopReason, Value,
};

use crate::bridge::{Confirmation, ResponseHandle};
use crate::ids::thermostat;
use crate::model::{Attribute, DeviceKey, PartIndex};

/// A command for a device, translated from a Matter command or write.
///
/// The typed variants carry *target values*: the bridge has already set the resulting attribute
/// values on the endpoint and answered the Matter client, and tells the adapter what the device
/// should now do. For a device in confirm mode
/// ([`DeviceOptions::confirm_commands`](crate::DeviceOptions::confirm_commands)) the
/// [confirmable](Self::confirmable) ones come with a [`Confirmation`] in their
/// [`CommandEvent`] instead: the client waits, and the bridge sets the values only once the
/// adapter confirmed. A `transition` is the time the client asked the change to take; it is a hint
/// for the device, the bridge does not animate anything, and `None` means the device's default.
///
/// [`Raw`](Self::Raw) and [`Write`](Self::Write) are the escapes for the extra clusters of a
/// part: the Matter client is still waiting, and the adapter answers through the
/// [`ResponseHandle`] (or lets the bridge answer `Failure` by dropping it or by missing the
/// response timeout).
#[derive(Debug, PartialEq)]
#[non_exhaustive]
pub enum DeviceCommand {
    /// Switch on or off.
    SetOnOff {
        /// The target state.
        on: bool,
    },
    /// Move to a brightness level.
    SetLevel {
        /// The target level, within the device's `MinLevel..=MaxLevel`.
        level: u8,
        /// How long the change should take.
        transition: Option<Duration>,
        /// Whether the On/Off state changes with the level (`MoveToLevelWithOnOff` and friends,
        /// or an `On` command with an `OnLevel`).
        on_off: Option<bool>,
    },
    /// Move to a colour temperature.
    SetColorTemperature {
        /// The target colour temperature in mireds.
        mireds: u16,
        /// How long the change should take.
        transition: Option<Duration>,
    },
    /// Move to a hue, keeping the saturation.
    SetHue {
        /// The target hue, `0..=254`.
        hue: u8,
        /// How long the change should take.
        transition: Option<Duration>,
    },
    /// Move to a saturation, keeping the hue.
    SetSaturation {
        /// The target saturation, `0..=254`.
        saturation: u8,
        /// How long the change should take.
        transition: Option<Duration>,
    },
    /// Move to a hue and a saturation.
    SetHueAndSaturation {
        /// The target hue, `0..=254`.
        hue: u8,
        /// The target saturation, `0..=254`.
        saturation: u8,
        /// How long the change should take.
        transition: Option<Duration>,
    },
    /// Move to a colour in CIE xy.
    SetColorXy {
        /// The target x, `0..=0xFEFF`.
        x: u16,
        /// The target y, `0..=0xFEFF`.
        y: u16,
        /// How long the change should take.
        transition: Option<Duration>,
    },
    /// Open a window covering fully: its lift, and its tilt where it has one.
    OpenCovering,
    /// Close a window covering fully: its lift, and its tilt where it has one.
    CloseCovering,
    /// Stop a window covering where it is.
    StopCovering,
    /// Move the lift of a window covering to a position.
    SetLiftPosition {
        /// The target in hundredths of a percent: `0` fully open, `10000` fully closed.
        percent100ths: u16,
    },
    /// Move the tilt of a window covering to a position.
    SetTiltPosition {
        /// The target in hundredths of a percent: `0` fully open, `10000` fully closed.
        percent100ths: u16,
    },
    /// Heat to a temperature: the new heating setpoint of a thermostat.
    SetHeatingSetpoint {
        /// The setpoint in hundredths of a degree Celsius, within the heating limits.
        temperature: i16,
    },
    /// Cool to a temperature: the new cooling setpoint of a thermostat.
    SetCoolingSetpoint {
        /// The setpoint in hundredths of a degree Celsius, within the cooling limits.
        temperature: i16,
    },
    /// Switch a thermostat to a system mode; one of the modes its part names.
    SetSystemMode {
        /// The mode.
        mode: SystemMode,
    },
    /// Identify the device to the user for a time; zero stops identification.
    Identify {
        /// How long to identify.
        duration: Duration,
    },
    /// Show an identification effect.
    TriggerEffect {
        /// The `EffectIdentifier`: `0` blink, `1` breathe, `2` okay, `11` channel change,
        /// `254` finish, `255` stop.
        effect: u8,
        /// The `EffectVariant`; `0` is the default.
        variant: u8,
    },
    /// A controller renamed the device; the bridge serves and persists the new label.
    Rename(String),
    /// A controller wrote one of the device's own writable attributes (`OnLevel`,
    /// `StartUpOnOff`, ...); the bridge accepted and stored it.
    Written {
        /// The attribute.
        attribute: Attribute,
        /// The written value.
        value: Value,
    },
    /// A controller wants to write an attribute of an extra cluster; the adapter decides.
    Write {
        /// The attribute.
        attribute: Attribute,
        /// The value the controller wants to write.
        value: Value,
        /// Answer here: `Success` makes the engine store the value.
        response: ResponseHandle,
    },
    /// A controller invoked a command of an extra cluster; the adapter decides.
    Raw {
        /// The cluster.
        cluster: ClusterId,
        /// The command.
        command: CommandId,
        /// The command fields; [`Value::Null`] when there are none.
        payload: Value,
        /// Answer here.
        response: ResponseHandle,
    },
}

impl DeviceCommand {
    /// Whether the command asks the device to do something, so that a device in confirm mode
    /// waits for the adapter's confirmation: every typed command except
    /// [`Rename`](Self::Rename) and [`Written`](Self::Written), which the bridge serves and
    /// keeps itself, and the escapes [`Raw`](Self::Raw) and [`Write`](Self::Write), which
    /// carry a [`ResponseHandle`] of their own.
    #[must_use]
    pub fn confirmable(&self) -> bool {
        !matches!(
            self,
            Self::Rename(_) | Self::Written { .. } | Self::Raw { .. } | Self::Write { .. }
        )
    }
}

/// A system mode a controller can switch a thermostat to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SystemMode {
    /// The thermostat asks for neither heating nor cooling.
    Off,
    /// The thermostat heats or cools as needed.
    Auto,
    /// The thermostat only cools.
    Cool,
    /// The thermostat only heats.
    Heat,
}

impl SystemMode {
    /// The value of the Thermostat cluster's `SystemMode` attribute.
    #[must_use]
    pub const fn value(self) -> u8 {
        match self {
            Self::Off => thermostat::MODE_OFF,
            Self::Auto => thermostat::MODE_AUTO,
            Self::Cool => thermostat::MODE_COOL,
            Self::Heat => thermostat::MODE_HEAT,
        }
    }

    /// The mode of a `SystemMode` value; `None` for the cluster's other modes, which no
    /// controller can set.
    #[must_use]
    pub const fn from_value(value: u8) -> Option<Self> {
        match value {
            thermostat::MODE_OFF => Some(Self::Off),
            thermostat::MODE_AUTO => Some(Self::Auto),
            thermostat::MODE_COOL => Some(Self::Cool),
            thermostat::MODE_HEAT => Some(Self::Heat),
            _ => None,
        }
    }
}

/// A command with the device and part it is for.
#[derive(Debug, PartialEq)]
pub struct CommandEvent {
    /// The device.
    pub key: DeviceKey,
    /// The part, or `None` for the device as a whole (a [`DeviceCommand::Rename`]).
    pub part: Option<PartIndex>,
    /// The command.
    pub command: DeviceCommand,
    /// For a device in confirm mode, how the adapter tells the bridge that the device took the
    /// command; the Matter client waits until it does. `None` when the client has its answer
    /// already, which is always so for a device that does not confirm its commands.
    pub confirmation: Option<Confirmation>,
}

/// What the bridge reports: device commands and the node's lifecycle.
#[derive(Debug, PartialEq)]
#[non_exhaustive]
pub enum BridgeEvent {
    /// A command for a device.
    Command(CommandEvent),
    /// The commissioning state changed.
    CommissioningChanged(CommissioningState),
    /// The node joined a fabric.
    FabricAdded(FabricInfo),
    /// The node left a fabric.
    FabricRemoved(FabricIndex),
    /// The node stopped; no further event follows.
    Stopped(StopReason),
}
