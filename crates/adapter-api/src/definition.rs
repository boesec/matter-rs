//! The devices the configuration defines for an adapter instance.
//!
//! The host reads the `[devices.<id>]` tables that name an instance, turns each into a
//! [`DeviceDefinition`] and hands the list to the instance with its context
//! ([`DeviceRegistrar::definitions`](crate::DeviceRegistrar::definitions)). What every adapter
//! needs (key, label, parts) is typed; what only one adapter kind understands (for MQTT: the
//! topic mapping) travels in [`DeviceSettings`], an opaque carrier the adapter reads back with
//! its own type.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::fmt;

use matter_rs_bridge::{DeviceKey, DeviceKind};

use crate::error::Error;

/// A device as the configuration defines it for one adapter instance.
#[derive(Debug, Clone)]
pub struct DeviceDefinition {
    /// The device key: the id of its `[devices.<id>]` table, unique across the configuration.
    pub key: DeviceKey,
    /// The label controllers show.
    pub name: String,
    /// The parts, in order; one for a single device.
    pub parts: Vec<PartDefinition>,
    /// What only the adapter kind understands, such as where the device lives on its bus.
    pub settings: DeviceSettings,
}

/// What changed in the device definitions of one adapter instance while it runs: the host
/// reloaded its configuration. Devices the change does not name are as they were.
///
/// The host passes it to [`Supervisor::update_devices`](crate::Supervisor::update_devices); an
/// adapter that takes changes while it runs gets it from
/// [`DeviceRegistrar::watch_definitions`](crate::DeviceRegistrar::watch_definitions).
#[derive(Debug, Clone, Default)]
pub struct DeviceChange {
    /// Devices that are new for the instance.
    pub added: Vec<DeviceDefinition>,
    /// Devices of the instance whose definition differs: label, parts or settings.
    pub changed: Vec<DeviceDefinition>,
    /// Devices that are no longer defined for the instance.
    pub removed: Vec<DeviceKey>,
}

impl DeviceChange {
    /// Whether the change names no device.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.removed.is_empty()
    }
}

/// One part of a defined device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartDefinition {
    /// The kind.
    pub kind: DeviceKind,
    /// The label of the part, for composed devices.
    pub label: Option<String>,
}

/// The adapter-specific settings of a device: one value of the adapter's own type, or none.
///
/// Cloning shares the value. The adapter reads it back with [`get`](Self::get), or with
/// [`require`](Self::require) when a device without it cannot be served.
#[derive(Clone, Default)]
pub struct DeviceSettings {
    value: Option<Arc<dyn Any + Send + Sync>>,
    type_name: Option<&'static str>,
}

impl DeviceSettings {
    /// Settings that carry `value`.
    #[must_use]
    pub fn new<T: Any + Send + Sync>(value: T) -> Self {
        Self {
            value: Some(Arc::new(value)),
            type_name: Some(core::any::type_name::<T>()),
        }
    }

    /// Settings without a value.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// The value, if there is one and it is a `T`.
    #[must_use]
    pub fn get<T: Any>(&self) -> Option<&T> {
        self.value.as_deref()?.downcast_ref::<T>()
    }

    /// Whether the settings carry no value.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.value.is_none()
    }

    /// The name of the type of the value, for messages; `None` without a value.
    #[must_use]
    pub fn type_name(&self) -> Option<&'static str> {
        self.type_name
    }

    /// The value as a `T`, for the device `key`.
    ///
    /// # Errors
    ///
    /// [`Error::Config`] naming the device and both types when there is no value or it is of
    /// another type. The supervisor does not restart an adapter that returns it from its run.
    pub fn require<T: Any>(&self, key: &DeviceKey) -> Result<&T, Error> {
        self.get::<T>().ok_or_else(|| {
            let wanted = core::any::type_name::<T>();
            Error::Config(match self.type_name {
                None => {
                    alloc::format!("device `{key}` has no settings; the adapter needs {wanted}")
                }
                Some(found) => alloc::format!(
                    "device `{key}` carries settings of type {found}; the adapter needs {wanted}"
                ),
            })
        })
    }
}

impl fmt::Debug for DeviceSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.type_name {
            Some(name) => write!(f, "DeviceSettings({name})"),
            None => f.write_str("DeviceSettings(none)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::{String, ToString};

    use matter_rs_bridge::DeviceKey;

    use super::DeviceSettings;
    use crate::error::Error;

    #[derive(Debug, PartialEq)]
    struct Topic(String);

    fn key() -> DeviceKey {
        DeviceKey::new("lamp").unwrap()
    }

    #[test]
    fn settings_give_back_their_own_type_only() {
        let settings = DeviceSettings::new(Topic("hue/lamp".into()));
        assert!(!settings.is_empty());
        assert_eq!(settings.get::<Topic>(), Some(&Topic("hue/lamp".into())));
        assert_eq!(settings.get::<String>(), None);
        let shared = settings.clone();
        assert!(core::ptr::eq(
            shared.get::<Topic>().unwrap(),
            settings.get::<Topic>().unwrap()
        ));
        assert!(alloc::format!("{settings:?}").contains("Topic"));
        assert!(settings.type_name().unwrap().ends_with("Topic"));
    }

    #[test]
    fn require_names_device_and_types() {
        let settings = DeviceSettings::new(42_u32);
        assert_eq!(settings.require::<u32>(&key()), Ok(&42));
        let Err(Error::Config(message)) = settings.require::<Topic>(&key()) else {
            panic!("a wrong type is a configuration error");
        };
        assert!(message.contains("`lamp`"), "{message}");
        assert!(message.contains("u32"), "{message}");
        assert!(message.contains("Topic"), "{message}");

        let none = DeviceSettings::none();
        assert!(none.is_empty());
        assert_eq!(none.type_name(), None);
        let error = none.require::<Topic>(&key()).unwrap_err();
        assert!(error.to_string().contains("no settings"), "{error}");
        assert_eq!(alloc::format!("{none:?}"), "DeviceSettings(none)");
    }
}
