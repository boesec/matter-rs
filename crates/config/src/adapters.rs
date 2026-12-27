//! Composition of the adapter sections.
//!
//! Every `[adapters.<id>]` table names its adapter with `kind`; the other keys belong to the
//! adapter. Each adapter crate exports its config type (with serde and schemars derives), and
//! this crate adds it behind the adapter's Cargo feature in two places:
//!
//! 1. a variant of [`AdapterConfig`], whose serde tag is the kind, for example
//!    `#[cfg(feature = "adapter-mqtt")] Mqtt(matter_rs_adapter_mqtt::Config)`;
//! 2. an entry in [`adapter_kinds`] that names the kind and its feature. The entry exists in
//!    every build, so that a kind whose feature is missing is reported as "not compiled in",
//!    naming the feature, instead of as an unknown kind.
//!
//! An adapter that feeds devices also exports the type of a device's `mapping` table; it is
//! added to [`mapping_schema`], which the device check and the reference use.
//!
//! The schema of the whole file therefore contains exactly the adapter kinds the build has.
//! Builds of this crate's own unit tests add a test adapter to prove the mechanism.

use schemars::JsonSchema;
use serde::Deserialize;

/// One adapter kind the configuration knows about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdapterKind {
    /// The value of `kind` that selects the adapter.
    pub kind: &'static str,
    /// The Cargo feature that compiles the adapter in.
    pub feature: &'static str,
    /// Whether this build contains the adapter.
    pub compiled_in: bool,
}

/// Every adapter kind the configuration knows about, compiled in or not.
#[must_use]
pub fn adapter_kinds() -> &'static [AdapterKind] {
    KINDS
}

const KINDS: &[AdapterKind] = &[
    AdapterKind {
        kind: "mqtt",
        feature: "adapter-mqtt",
        compiled_in: cfg!(feature = "adapter-mqtt"),
    },
    AdapterKind {
        kind: "process",
        feature: "adapter-process",
        compiled_in: cfg!(feature = "adapter-process"),
    },
    #[cfg(test)]
    AdapterKind {
        kind: "test",
        feature: "adapter-test",
        compiled_in: true,
    },
    #[cfg(test)]
    AdapterKind {
        kind: "absent",
        feature: "adapter-absent",
        compiled_in: false,
    },
];

/// The configuration of one adapter instance, selected by its `kind`.
///
/// The enum has one variant per adapter compiled into this build.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case")]
#[schemars(
    description = "One adapter instance: `kind` selects the adapter, the other keys belong to it."
)]
#[non_exhaustive]
pub enum AdapterConfig {
    /// An MQTT broker; see the MQTT contract in `doc/mqtt.md`.
    #[cfg(feature = "adapter-mqtt")]
    Mqtt(matter_rs_adapter_mqtt::Config),
    /// A program the service starts and talks to over its standard input and output; see the
    /// contract in `doc/process-adapter.md`. Its devices come from the program.
    #[cfg(feature = "adapter-process")]
    Process(matter_rs_adapter_process::Config),
    /// An adapter that exists only in this crate's unit tests.
    #[cfg(test)]
    Test(TestAdapterConfig),
}

impl AdapterConfig {
    /// The `kind` that selected this adapter.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match *self {
            #[cfg(feature = "adapter-mqtt")]
            Self::Mqtt(_) => "mqtt",
            #[cfg(feature = "adapter-process")]
            Self::Process(_) => "process",
            #[cfg(test)]
            Self::Test(_) => "test",
        }
    }
}

/// The JSON schema of the `mapping` table of a device on an adapter of `kind`, or `None` when
/// the kind is not compiled in or takes no devices.
#[cfg(any(feature = "role-bridge", feature = "schema"))]
#[must_use]
pub(crate) fn mapping_schema(kind: &str) -> Option<serde_json::Value> {
    #[cfg(test)]
    MAPPING_SCHEMA_BUILDS.with(|builds| builds.set(builds.get() + 1));
    match kind {
        #[cfg(feature = "adapter-mqtt")]
        "mqtt" => Some(crate::schema::schema_of::<matter_rs_adapter_mqtt::Mapping>()),
        _ => None,
    }
}

#[cfg(all(test, any(feature = "role-bridge", feature = "schema")))]
thread_local! {
    /// How often [`mapping_schema`] ran on this thread; tests run on their own threads.
    pub(crate) static MAPPING_SCHEMA_BUILDS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// The mapping schemas of one configuration load, each built on first use and at most once per
/// kind.
///
/// Generating a schema allocates tens of kilobytes; a file with hundreds of devices of one kind
/// would otherwise build the same schema hundreds of times.
#[cfg(feature = "role-bridge")]
#[derive(Debug, Default)]
pub(crate) struct MappingSchemas {
    built: Vec<(&'static str, Option<serde_json::Value>)>,
}

#[cfg(feature = "role-bridge")]
impl MappingSchemas {
    /// The mapping schema of `kind`, see [`mapping_schema`].
    pub(crate) fn get(&mut self, kind: &'static str) -> Option<&serde_json::Value> {
        let index = match self.built.iter().position(|(built, _)| *built == kind) {
            Some(index) => index,
            None => {
                self.built.push((kind, mapping_schema(kind)));
                self.built.len() - 1
            }
        };
        self.built[index].1.as_ref()
    }
}

/// The kinds of this build whose adapters take devices, for the reference.
#[cfg(feature = "schema")]
#[must_use]
pub(crate) fn kinds_with_devices() -> Vec<&'static str> {
    KINDS
        .iter()
        .filter(|kind| kind.compiled_in && mapping_schema(kind.kind).is_some())
        .map(|kind| kind.kind)
        .collect()
}

/// Configuration of the test adapter.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TestAdapterConfig {
    /// A required setting.
    pub topic: String,
    /// An optional setting with a range.
    #[serde(default)]
    #[schemars(range(max = 10))]
    pub level: u8,
}

/// The JSON schemas of a device's `mapping` table, by adapter kind, for every kind of this
/// build whose adapters take devices. Together with [`config_schema`](crate::config_schema)
/// this is everything that describes the file: the file's schema leaves `mapping` open because
/// its keys depend on the kind of the device's adapter. The management API hands both out.
///
/// Empty in a build without the bridge role: there no adapter takes devices.
#[cfg(feature = "mgmt-api")]
#[must_use]
pub fn mapping_schemas() -> std::collections::BTreeMap<&'static str, serde_json::Value> {
    #[cfg(feature = "role-bridge")]
    return KINDS
        .iter()
        .filter(|kind| kind.compiled_in)
        .filter_map(|kind| Some((kind.kind, mapping_schema(kind.kind)?)))
        .collect();
    #[cfg(not(feature = "role-bridge"))]
    std::collections::BTreeMap::new()
}
