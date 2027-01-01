//! Loading tests. They run inside the crate so that they can use the test adapter kinds, a fake
//! environment and a build description with features switched off.

use std::path::{Path, PathBuf};

use matter_rs_engine::Secret;

use super::{Build, ConfigSource, Loaded, load_with_build};
use crate::adapters::{AdapterConfig, TestAdapterConfig, adapter_kinds};
use crate::diagnostic::{Diagnostic, Location, Severity};
use crate::environment::fake::FakeEnvironment;
use crate::error::Error;

const FILE: &str = "config.toml";

/// A valid node section; tests append to it or replace lines in it.
const MINIMAL: &str = "[node]
passcode = 13572468
discriminator = 3840
";

fn environment() -> FakeEnvironment {
    FakeEnvironment::default().with_var("HOME", "/home/someone")
}

fn build() -> Build {
    Build {
        role_bridge: true,
        adapter_kinds: adapter_kinds(),
        linux: true,
        log_json: true,
        mgmt_api: true,
        role_controller: cfg!(feature = "role-controller"),
        // Both radios whenever the build knows the section, whichever feature brought it.
        ble: cfg!(feature = "bluetooth"),
        ble_proxy: cfg!(feature = "bluetooth"),
        host_wifi: cfg!(feature = "bluetooth"),
        thread: cfg!(feature = "thread"),
        thread_radio: cfg!(feature = "thread-radio"),
        self_update: true,
    }
}

fn source(text: &str) -> ConfigSource<'_> {
    ConfigSource {
        name: FILE,
        text,
        directory: None,
        mode: None,
    }
}

fn load_text(text: &str) -> Result<Loaded, Error> {
    load_with_build(&source(text), &environment(), &build())
}

fn loaded(text: &str) -> Loaded {
    match load_text(text) {
        Ok(loaded) => loaded,
        Err(Error::Invalid(report)) => panic!("unexpected errors:\n{report}"),
        Err(error) => panic!("unexpected error: {error}"),
    }
}

/// The errors of an invalid file.
fn errors(text: &str) -> Vec<Diagnostic> {
    errors_with(text, &environment(), &build())
}

fn errors_with(text: &str, environment: &FakeEnvironment, build: &Build) -> Vec<Diagnostic> {
    match load_with_build(&source(text), environment, build) {
        Ok(loaded) => panic!("expected errors, the file loaded: {loaded:?}"),
        Err(Error::Invalid(report)) => {
            assert!(report.has_errors());
            report.errors().cloned().collect()
        }
        Err(error) => panic!("unexpected error: {error}"),
    }
}

fn warnings(loaded: &Loaded) -> Vec<String> {
    loaded.report.warnings().map(ToString::to_string).collect()
}

/// Asserts that exactly one error exists and returns it.
fn single_error(text: &str) -> Diagnostic {
    let errors = errors(text);
    assert_eq!(errors.len(), 1, "expected one error, got {errors:#?}");
    errors.into_iter().next().unwrap()
}

fn at(line: usize, column: usize) -> Location {
    Location { line, column }
}

#[test]
fn max_endpoints_is_checked_against_its_range() {
    for (value, expected) in [
        ("1", "must be between 2 and 65535"),
        ("65536", "must be between 2 and 65535"),
        ("\"many\"", "must be an integer"),
    ] {
        let error = single_error(&format!("{MINIMAL}max_endpoints = {value}\n"));
        assert_eq!(error.location, at(4, 17), "{error}");
        assert!(error.message.contains("`node.max_endpoints`"), "{error}");
        assert!(error.message.contains(expected), "{error}");
    }
}

/// In controller mode the derived limit has room for the parts that are bridged on; a limit of
/// the file stays as it is, and bridge mode gets none of it.
#[cfg(feature = "role-controller")]
#[test]
fn controller_mode_derives_a_limit_with_room_for_bridged_on_parts() {
    let limit = |mode: &str, more: &str| {
        let text = format!("mode = \"{mode}\"\n{MINIMAL}{more}[bridge]\n");
        loaded(&text).config.node.endpoints
    };
    assert_eq!(limit("bridge", "").limit, 18);
    let controller = limit("controller", "");
    assert_eq!((controller.limit, controller.configured), (50, false));
    for mode in ["bridge", "controller"] {
        let set = limit(mode, "max_endpoints = 20\n");
        assert_eq!((set.limit, set.configured), (20, true), "{mode}");
    }
}

#[test]
fn max_endpoints_without_devices_is_the_limit() {
    let capacity = loaded(&format!("{MINIMAL}max_endpoints = 2\n"))
        .config
        .node
        .endpoints;
    assert_eq!((capacity.needed, capacity.limit), (2, 2));
    assert!(capacity.configured);
    assert_eq!(capacity.bridged(), 0);
}

#[test]
fn minimal_file_loads_with_defaults() {
    let loaded = loaded(MINIMAL);
    let config = &loaded.config;
    assert_eq!(config.node.vendor_id, 0xFFF1);
    assert_eq!(config.node.product_id, 0x8001);
    assert_eq!(config.node.discriminator, 3840);
    assert_eq!(config.node.setup, Secret::new(13_572_468).into());
    assert_eq!(
        config.node.endpoints,
        crate::capacity::EndpointCapacity::empty()
    );
    assert_eq!(config.network.port, 5540);
    assert!(config.network.ipv4 && config.network.ipv6);
    assert_eq!(config.log.level, crate::LogLevel::Info);
    assert!(config.bridge.is_none());
    assert!(config.adapters.is_empty());
    assert_eq!(
        config.state.dir,
        PathBuf::from("/home/someone/.local/state/matter-rs")
    );
    assert!(config.state.is_default);
    assert_eq!(loaded.sections, ["node"]);
    assert!(loaded.report.diagnostics().is_empty());
}

#[test]
fn full_file_loads() {
    let text = format!(
        "{MINIMAL}vendor_id = 0xFFF2
product_id = 0x8_002
serial_number = \"0001\"

[network]
interface = \"eth0\"
ipv4 = false
port = 5541

[state]
dir = \"/srv/matter\"

[log]
level = \"debug\"
format = \"json\"

[bridge]
enabled = false

[adapters.home]
kind = \"test\"
topic = \"home\"
level = 3
"
    );
    let loaded = loaded(&text);
    let config = &loaded.config;
    assert_eq!(config.node.vendor_id, 0xFFF2);
    assert_eq!(config.node.product_id, 0x8002);
    assert_eq!(config.node.serial_number.as_deref(), Some("0001"));
    assert_eq!(config.network.interface.as_deref(), Some("eth0"));
    assert!(!config.network.ipv4);
    assert_eq!(config.state.dir, PathBuf::from("/srv/matter"));
    assert!(!config.state.is_default);
    assert_eq!(config.log.format, crate::LogFormat::Json);
    assert_eq!(config.bridge.as_ref().map(|b| b.enabled), Some(false));
    assert_eq!(
        config.adapters["home"],
        AdapterConfig::Test(TestAdapterConfig {
            topic: String::from("home"),
            level: 3
        })
    );
    assert_eq!(config.adapters["home"].kind(), "test");
    assert_eq!(
        loaded.sections,
        ["adapters.home", "bridge", "log", "network", "node", "state"]
    );
}

#[test]
fn syntax_error_has_location() {
    let text = "[node]\npasscode = 13572468\ndiscriminator = \n";
    let error = single_error(text);
    assert_eq!(error.severity, Severity::Error);
    assert_eq!(error.file, FILE);
    assert_eq!(error.location.line, 3);
    assert!(error.to_string().starts_with("config.toml:3:"), "{error}");
}

#[test]
fn every_syntax_error_is_reported() {
    let text = "[node]\npasscode = \ndiscriminator = unquoted\n";
    let errors = errors(text);
    assert!(errors.len() >= 2, "{errors:#?}");
    assert!(errors.iter().any(|e| e.location.line == 2), "{errors:#?}");
    assert!(errors.iter().any(|e| e.location.line == 3), "{errors:#?}");
}

#[test]
fn range_error_has_location() {
    let text = "[node]\npasscode = 13572468\ndiscriminator = 5000\n";
    let error = single_error(text);
    assert_eq!(error.location, at(3, 17));
    assert_eq!(
        error.to_string(),
        "config.toml:3:17: error: `node.discriminator` must be between 0 and 4095"
    );
}

#[test]
fn port_zero_asks_for_a_free_port() {
    let loaded = loaded(&format!("{MINIMAL}[network]\nport = 0\n"));
    assert_eq!(loaded.config.network.port, 0);
    assert!(loaded.report.diagnostics().is_empty(), "{}", loaded.report);

    let error = single_error(&format!("{MINIMAL}[network]\nport = 65536\n"));
    assert!(error.message.contains("between 0 and 65535"), "{error}");
}

#[test]
fn all_errors_reported() {
    let text = "[node]
passcode = 11111111
discriminator = 5000
vendor_name = \"a name that is much longer than thirty-two characters\"
colour = \"blue\"

[network]
port = \"5540\"

[log]
level = \"verbose\"

[unknown]
";
    let errors = errors(text);
    let found: Vec<(usize, &str)> = errors
        .iter()
        .map(|error| (error.location.line, error.message.as_str()))
        .collect();
    let expected_lines = [2, 3, 4, 5, 8, 11, 13];
    assert_eq!(
        found.iter().map(|(line, _)| *line).collect::<Vec<_>>(),
        expected_lines,
        "{found:#?}"
    );
    assert!(found[0].1.contains("forbids"));
    assert!(found[1].1.contains("node.discriminator"));
    assert!(found[2].1.contains("at most 32 characters"));
    assert!(found[3].1.contains("`colour`"));
    assert!(found[4].1.contains("must be an integer, found a string"));
    assert!(found[5].1.contains("`\"info\"`"));
    assert!(found[6].1.contains("`unknown`"));
}

#[test]
fn missing_required_keys_are_reported_at_their_table() {
    let errors = errors("[node]\nvendor_name = \"x\"\n");
    let messages: Vec<String> = errors.iter().map(ToString::to_string).collect();
    assert_eq!(
        messages,
        [
            "config.toml:1:1: error: missing required key `discriminator` in `[node]`",
            "config.toml:1:1: error: missing required key `passcode` in `[node]` (or \
             `[node.passcode_verifier]`, for a node that is not to know its passcode)",
        ]
    );
    let error = single_error("[log]\n");
    assert_eq!(
        error.to_string(),
        "config.toml:1:1: error: missing required table `[node]`"
    );
}

#[test]
fn unknown_key_rejected() {
    let error = single_error(&format!("{MINIMAL}colour = \"blue\"\n"));
    assert_eq!(error.location, at(4, 1));
    assert!(
        error
            .message
            .starts_with("unknown key `colour` in `[node]`; expected one of `vendor_id`"),
        "{error}"
    );

    let error = single_error(&format!("verbose = true\n{MINIMAL}"));
    assert_eq!(error.location, at(1, 1));
    assert!(
        error.message.starts_with("unknown key `verbose`;"),
        "{error}"
    );
}

#[test]
fn unknown_kind_rejected() {
    let error = single_error(&format!("{MINIMAL}[adapters.home]\nkind = \"zigbee\"\n"));
    assert_eq!(error.location, at(5, 8));
    assert_eq!(
        error.message,
        "unknown adapter kind `zigbee` in `[adapters.home]`; known kinds are `mqtt`, `process`, `test`, `absent`"
    );
}

#[test]
fn kind_not_compiled_in_names_feature() {
    let error = single_error(&format!("{MINIMAL}[adapters.home]\nkind = \"absent\"\n"));
    assert_eq!(error.location, at(5, 8));
    assert!(error.message.contains("`absent`"), "{error}");
    assert!(error.message.contains("`adapter-absent`"), "{error}");
}

#[test]
fn adapter_keys_are_checked_against_their_kind() {
    let text = format!(
        "{MINIMAL}[adapters.home]\nkind = \"test\"\nlevel = 11\nqos = 1\n\n[adapters.away]\ntopic = \"x\"\n"
    );
    let messages: Vec<String> = errors(&text).iter().map(ToString::to_string).collect();
    assert_eq!(
        messages,
        [
            "config.toml:4:1: error: missing required key `topic` in `[adapters.home]`",
            "config.toml:6:9: error: `adapters.home.level` must be between 0 and 10",
            "config.toml:7:1: error: unknown key `qos` in `[adapters.home]`; expected one of \
             `kind`, `topic`, `level`",
            "config.toml:9:1: error: missing required key `kind` in `[adapters.away]`; it \
             selects the adapter",
        ]
    );
}

#[test]
fn adapter_id_must_be_a_simple_name() {
    let error = single_error(&format!(
        "{MINIMAL}[adapters.\"Home Hub\"]\nkind = \"test\"\ntopic = \"x\"\n"
    ));
    assert!(error.message.contains("adapter id `Home Hub`"), "{error}");
}

#[test]
fn bridge_without_role_names_feature() {
    let build = Build {
        role_bridge: false,
        ..build()
    };
    let errors = errors_with(&format!("{MINIMAL}[bridge]\n"), &environment(), &build);
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(errors[0].location, at(4, 2));
    assert!(errors[0].message.contains("`role-bridge`"), "{}", errors[0]);
}

#[test]
fn devices_without_role_names_feature() {
    let build = Build {
        role_bridge: false,
        ..build()
    };
    let errors = errors_with(
        &format!("{MINIMAL}[devices.lamp]\nadapter = \"home\"\nmapping = {{}}\n"),
        &environment(),
        &build,
    );
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(errors[0].location, at(4, 2));
    assert!(errors[0].message.contains("`role-bridge`"), "{}", errors[0]);
}

#[cfg(all(feature = "role-bridge", feature = "adapter-mqtt"))]
mod mqtt {
    //! The `mqtt` kind and the `[devices]` on it.

    use matter_rs_adapter_mqtt::SecretText;
    use matter_rs_bridge::DeviceKind;
    use matter_rs_engine::Secret;

    use super::{MINIMAL, at, environment, errors, errors_with, loaded, single_error, warnings};
    use crate::adapters::AdapterConfig;
    use crate::capacity::EndpointCapacity;
    use crate::load::{Build, DeviceMapping};

    /// The two-device configuration of the contract: a dimmable light and a temperature sensor.
    const TWO_DEVICES: &str = "[bridge]

[adapters.home]
kind = \"mqtt\"
url = \"mqtt://broker.local\"

[devices.lamp]
kind = \"dimmable-light\"
adapter = \"home\"
name = \"Lamp\"
mapping = { source = \"hue/lamp\", items = { level = { scale = [0, 100] } } }

[devices.thermometer]
kind = \"temperature-sensor\"
adapter = \"home\"
[devices.thermometer.mapping]
source = \"hue/thermometer\"
items.temperature.factor = 100
";

    /// Two adapters on one broker with the given instance names; `first_rest` and
    /// `second_rest` say what else their tables hold.
    fn two_instances(first: &str, first_rest: &str, second: &str, second_rest: &str) -> String {
        format!(
            "{MINIMAL}[bridge]
[adapters.one]
kind = \"mqtt\"
url = \"mqtt://user:hunter2@broker.local\"
name = \"{first}\"
{first_rest}[adapters.two]
kind = \"mqtt\"
url = \"mqtt://broker.local:1883\"
password = \"swordfish\"
username = \"other\"
name = \"{second}\"
{second_rest}"
        )
    }

    const ON: &str = "ha_discovery = true\n";

    #[test]
    fn instance_names_that_give_one_discovery_id_are_refused() {
        // Both announce, or only one of the two: the silent one deletes the other's.
        for (first, second) in [(ON, ON), (ON, ""), ("", ON)] {
            let error = single_error(&two_instances("a.b", first, "a_b", second));
            assert_eq!(error.location, at(14 + first.lines().count(), 8));
            let message = error.to_string();
            for part in ["`adapters.two.name`", "`adapters.one.name`", "`ha_prefix`"] {
                assert!(message.contains(part), "{message}");
            }
            for secret in ["hunter2", "swordfish", "broker.local", "a.b"] {
                assert!(!message.contains(secret), "{message}");
            }
        }
    }

    #[test]
    fn instance_names_that_cannot_collide_are_accepted() {
        // Different ids, discovery off on both sides, and a prefix of its own.
        loaded(&two_instances("a.b", ON, "a-b", ON));
        loaded(&two_instances("a.b", "", "a_b", ""));
        loaded(&two_instances("a.b", ON, "a_b", "ha_prefix = \"other\"\n"));
    }

    #[test]
    fn mqtt_device_config_validates() {
        let loaded = loaded(&format!("{MINIMAL}{TWO_DEVICES}"));
        let config = &loaded.config;
        let AdapterConfig::Mqtt(mqtt) = &config.adapters["home"] else {
            panic!("not an MQTT adapter: {:?}", config.adapters["home"]);
        };
        assert_eq!(mqtt.url, "mqtt://broker.local");
        assert_eq!(mqtt.name, "matter");
        assert_eq!(config.devices.len(), 2);
        let lamp = &config.devices["lamp"];
        assert_eq!(lamp.adapter, "home");
        assert_eq!(lamp.name, "Lamp");
        assert_eq!(lamp.parts.len(), 1);
        assert_eq!(lamp.parts[0].kind, DeviceKind::DimmableLight);
        let DeviceMapping::Mqtt(mapping) = &lamp.mapping;
        assert_eq!(mapping.source, "hue/lamp");
        assert_eq!(mapping.items["level"].scale, Some([0.0, 100.0]));
        let thermometer = &config.devices["thermometer"];
        assert_eq!(thermometer.name, "thermometer");
        let DeviceMapping::Mqtt(mapping) = &thermometer.mapping;
        assert_eq!(mapping.items["temperature"].factor, Some(100.0));

        let definitions = config.mqtt_devices("home");
        assert_eq!(definitions.len(), 2);
        assert_eq!(definitions[0].key.as_str(), "lamp");
        // The definitions the adapter and its supervisor get point to the mapping the
        // configuration keeps, also as the settings of the generic definition.
        let DeviceMapping::Mqtt(kept) = &lamp.mapping;
        assert!(std::sync::Arc::ptr_eq(&definitions[0].mapping, kept));
        let generic = matter_rs_adapter_api::DeviceDefinition::from(definitions[0].clone());
        let carried = generic
            .settings
            .get_shared::<matter_rs_adapter_mqtt::Mapping>()
            .expect("the settings carry the mapping");
        assert!(std::sync::Arc::ptr_eq(&carried, kept));
        assert_eq!(definitions[1].parts[0].kind, DeviceKind::TemperatureSensor);
        assert!(config.mqtt_devices("other").is_empty());
        assert_eq!(
            loaded.sections,
            [
                "adapters.home",
                "bridge",
                "devices.lamp",
                "devices.thermometer",
                "node"
            ]
        );
        assert!(warnings(&loaded).is_empty());
    }

    #[test]
    fn confirm_commands_is_read_per_adapter_and_per_device() {
        let text = format!(
            "{MINIMAL}[bridge]\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n\
             confirm_commands = true\n\n\
             [devices.lamp]\nkind = \"on-off-light\"\nadapter = \"home\"\n\
             mapping = {{ source = \"hue/lamp\" }}\n\n\
             [devices.plug]\nkind = \"on-off-plug-in-unit\"\nadapter = \"home\"\n\
             mapping = {{ source = \"hue/plug\", confirm_commands = false }}\n\n\
             [adapters.away]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n"
        );
        let loaded = loaded(&text);
        let config = &loaded.config;
        let AdapterConfig::Mqtt(home) = &config.adapters["home"] else {
            panic!("not an MQTT adapter");
        };
        assert!(home.confirm_commands);
        let AdapterConfig::Mqtt(away) = &config.adapters["away"] else {
            panic!("not an MQTT adapter");
        };
        assert!(!away.confirm_commands, "off by default");
        let DeviceMapping::Mqtt(lamp) = &config.devices["lamp"].mapping;
        assert_eq!(lamp.confirm_commands, None, "the adapter's setting applies");
        let DeviceMapping::Mqtt(plug) = &config.devices["plug"].mapping;
        assert_eq!(plug.confirm_commands, Some(false));
        assert!(warnings(&loaded).is_empty());

        // The device's setting wins over the adapter's when the adapter resolves it.
        let resolve = |mapping: &matter_rs_adapter_mqtt::Mapping| {
            let definitions = config.mqtt_devices("home");
            let definition = definitions
                .iter()
                .find(|definition| definition.mapping.source == mapping.source)
                .expect("the device is defined");
            matter_rs_adapter_mqtt::mapping::resolve(definition)
                .expect("the mapping resolves")
                .confirm_commands
                .unwrap_or(home.confirm_commands)
        };
        assert!(resolve(lamp));
        assert!(!resolve(plug));
    }

    #[test]
    fn confirm_commands_warns_about_commands_without_echo() {
        // A covering without `position` and `moving` cannot show any of its commands; a lamp
        // that confirms its commands is fine, and so is a covering that does not confirm.
        let text = format!(
            "{MINIMAL}[bridge]\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n\n\
             [devices.blind]\nkind = \"window-covering\"\nadapter = \"home\"\n\
             mapping = {{ source = \"hm/blind\", confirm_commands = true }}\n\n\
             [devices.shade]\nkind = \"window-covering\"\nadapter = \"home\"\n\
             mapping = {{ source = \"hm/shade\" }}\n\n\
             [devices.lamp]\nkind = \"on-off-light\"\nadapter = \"home\"\n\
             mapping = {{ source = \"hue/lamp\", confirm_commands = true }}\n"
        );
        let loaded = loaded(&text);
        let warnings = warnings(&loaded);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("device `blind`")
                && warnings[0].contains("open, close, stop")
                && warnings[0].contains("answered at once"),
            "{warnings:?}"
        );
    }

    #[test]
    fn missing_required_mapping_is_an_error_with_location() {
        // A colour temperature light needs the physical bounds, which have no default item.
        let text = format!(
            "{MINIMAL}[bridge]\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n\n\
             [devices.spot]\nkind = \"color-temperature-light\"\nadapter = \"home\"\n\
             [devices.spot.mapping]\nsource = \"hue/spot\"\n"
        );
        let errors = errors(&text);
        assert_eq!(errors.len(), 2, "{errors:#?}");
        for (error, attribute) in errors.iter().zip(["max", "min"]) {
            // Both errors sit at the mapping table and are sorted by their text.
            assert_eq!(error.location, at(12, 1), "{error}");
            assert!(error.message.contains("`mapping.items`"), "{error}");
            assert!(
                error
                    .message
                    .contains(&format!("`color-temperature-{attribute}`")),
                "{error}"
            );
            assert!(error.message.contains("fixed"), "{error}");
        }

        // With the bounds as fixed values the device loads.
        let fixed = format!(
            "{text}items.color-temperature-min.value = 153\nitems.color-temperature-max.value = 500\n"
        );
        assert_eq!(loaded(&fixed).config.devices.len(), 1);
    }

    #[test]
    fn transform_errors_point_at_their_key() {
        let text = format!(
            "{MINIMAL}[bridge]\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n\n\
             [devices.lamp]\nkind = \"on-off-light\"\nadapter = \"home\"\n\
             [devices.lamp.mapping]\nsource = \"hue/lamp\"\n\
             [devices.lamp.mapping.items.on-off]\nscale = [0, 1]\n"
        );
        let error = single_error(&text);
        assert_eq!(error.location, at(15, 9), "{error}");
        assert!(error.message.contains("`scale`"), "{error}");
        assert!(error.message.contains("numeric"), "{error}");
    }

    #[test]
    fn mapping_keys_are_checked_against_the_schema() {
        let text = format!(
            "{MINIMAL}[bridge]\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n\n\
             [devices.lamp]\nkind = \"on-off-light\"\nadapter = \"home\"\n\
             mapping = {{ topic = \"x\" }}\n"
        );
        let messages: Vec<String> = errors(&text).iter().map(ToString::to_string).collect();
        assert_eq!(
            messages,
            [
                "config.toml:12:11: error: missing required key `source` in \
                 `[devices.lamp.mapping]`",
                "config.toml:12:13: error: unknown key `topic` in `[devices.lamp.mapping]`; \
                 expected one of `source`, `source_availability`, `availability`, `online`, `query`, \
                 `items`, `events`, `travel_timeout`, `parts`, `confirm_commands`",
            ]
        );
    }

    /// A button of a source that publishes one JSON object per device; the tests append the
    /// `map` of its events table.
    const BUTTON: &str = "[bridge]
[adapters.home]
kind = \"mqtt\"
url = \"mqtt://b\"

[devices.button]
kind = \"generic-switch\"
adapter = \"home\"

[devices.button.mapping]
source = \"zigbee2mqtt/0x01\"

[devices.button.mapping.events]
status = \"zigbee2mqtt/Button\"
path = \"/action\"
";

    #[test]
    fn a_switch_loads_with_its_events_table() {
        let text = format!(
            "{MINIMAL}{BUTTON}map = {{ single = \"press\", double = \"multi-press-2\", \
             hold = \"long-press\", release = \"long-release\" }}\n"
        );
        let loaded = loaded(&text);
        let button = &loaded.config.devices["button"];
        assert_eq!(button.parts[0].kind, DeviceKind::GenericSwitch);
        let DeviceMapping::Mqtt(mapping) = &button.mapping;
        let events = mapping.events.as_ref().expect("an events table");
        assert_eq!(events.status.as_deref(), Some("zigbee2mqtt/Button"));
        assert_eq!(events.map["double"], "multi-press-2");
    }

    #[test]
    fn invalid_events_tables_are_errors_at_their_key() {
        // The `map` line is line 19 of the file.
        for (map, column, expected) in [
            (
                "map = { single = \"click\" }",
                18,
                "`mapping.events.map.single`: `click` is not an event; the events are `press`, \
                 `multi-press-<n>` (n from 2 to 255), `long-press` and `long-release`",
            ),
            (
                "map = {}",
                7,
                "`mapping.events.map`: must list at least one action value with its event, \
                 for example `{ single = \"press\" }`",
            ),
            (
                "map = { single = \"multi-press-1\" }",
                18,
                "`mapping.events.map.single`: `multi-press-1` is a single press, which is \
                 `press`; a multi-press has 2 to 255 presses",
            ),
        ] {
            let error = single_error(&format!("{MINIMAL}{BUTTON}{map}\n"));
            assert_eq!(error.location, at(19, column), "{error}");
            assert_eq!(error.message, expected, "{error}");
        }

        // A switch without the table, and the table on a device that is no switch.
        let without = BUTTON
            .split("[devices.button.mapping.events]")
            .next()
            .expect("the text before the events table");
        let error = single_error(&format!("{MINIMAL}{without}"));
        assert!(
            error
                .message
                .starts_with("`mapping.events`: part 0 is a generic switch"),
            "{error}"
        );
        let light = BUTTON.replace("generic-switch", "on-off-light");
        let error = single_error(&format!("{MINIMAL}{light}map = {{ single = \"press\" }}\n"));
        assert!(
            error
                .message
                .contains("only a `generic-switch` has `events`"),
            "{error}"
        );

        // A key the table does not have is refused by the schema.
        let messages: Vec<String> = errors(&format!(
            "{MINIMAL}{BUTTON}map = {{ single = \"press\" }}\nretain = true\n"
        ))
        .iter()
        .map(ToString::to_string)
        .collect();
        assert_eq!(
            messages,
            ["config.toml:20:1: error: unknown key `retain` in \
              `[devices.button.mapping.events]`; expected one of `item`, `status`, `path`, `map`"]
        );
    }

    /// A blind of a source that publishes one JSON object per device and counts 100 as open;
    /// the tests append to its `items`.
    const BLIND: &str = "[bridge]
[adapters.home]
kind = \"mqtt\"
url = \"mqtt://b\"

[devices.blind]
kind = \"window-covering\"
adapter = \"home\"

[devices.blind.mapping]
source = \"zigbee2mqtt/0x01\"

[devices.blind.mapping.items]
command = { set = \"zigbee2mqtt/Blind/set\", path = \"/state\", map = { OPEN = \"open\", CLOSE = \"close\", STOP = \"stop\" } }
";

    #[test]
    fn a_window_covering_loads_with_its_position_mapping() {
        let text = format!(
            "{MINIMAL}{BLIND}position = {{ status = \"zigbee2mqtt/Blind\", \
             set = \"zigbee2mqtt/Blind/set\", path = \"/position\", scale = [0, 100], \
             invert = true }}\n"
        );
        let loaded = loaded(&text);
        let blind = &loaded.config.devices["blind"];
        assert_eq!(blind.parts[0].kind, DeviceKind::WindowCovering);
        let DeviceMapping::Mqtt(mapping) = &blind.mapping;
        let position = &mapping.items["position"];
        assert_eq!(position.scale, Some([0.0, 100.0]));
        assert!(position.invert);
        assert_eq!(
            mapping.items["command"].map.as_ref().map(|map| map.len()),
            Some(3)
        );

        // Without a position the covering still loads: it is opened, closed and stopped.
        let loaded = self::loaded(&format!("{MINIMAL}{BLIND}"));
        assert_eq!(
            loaded.config.devices["blind"].parts[0].kind,
            DeviceKind::WindowCovering
        );
    }

    #[test]
    fn invalid_covering_items_are_errors_at_their_key() {
        // The appended line is line 18 of the file.
        for (item, expected) in [
            (
                "position = { map = { up = \"open\" } }",
                "`mapping.items.position.map`",
            ),
            ("moving = { factor = 2 }", "`mapping.items.moving.factor`"),
            ("tilt = { scale = [5, 5] }", "`mapping.items.tilt.scale`"),
        ] {
            let error = single_error(&format!("{MINIMAL}{BLIND}{item}\n"));
            assert_eq!(error.location.line, 18, "{error}");
            assert!(error.message.starts_with(expected), "{error}");
        }

        // The commands are told, never read.
        let text = format!("{MINIMAL}{BLIND}").replace(
            "command = { set",
            "command = { status = \"zigbee2mqtt/Blind\", set",
        );
        let error = single_error(&text);
        assert!(
            error.message.starts_with(
                "`mapping.items.command.status`: `command` carries what the device is told to do"
            ),
            "{error}"
        );

        // An item of another kind is refused on a covering.
        let error = single_error(&format!("{MINIMAL}{BLIND}level = {{ scale = [0, 254] }}\n"));
        assert!(error.message.contains("`level`"), "{error}");
    }

    /// A radiator valve of a source that publishes one JSON object per device, in degrees; the
    /// tests append to its `items`.
    const VALVE: &str = "[bridge]
[adapters.home]
kind = \"mqtt\"
url = \"mqtt://b\"

[devices.valve]
kind = \"thermostat\"
adapter = \"home\"

[devices.valve.mapping]
source = \"zigbee2mqtt/0x02\"

[devices.valve.mapping.items]
local-temperature = { status = \"zigbee2mqtt/Valve\", path = \"/local_temperature\", factor = 100 }
heating-setpoint = { status = \"zigbee2mqtt/Valve\", set = \"zigbee2mqtt/Valve/set\", path = \"/occupied_heating_setpoint\", factor = 100 }
heating-setpoint-min = { value = 500 }
heating-setpoint-max = { value = 3000 }
";

    #[test]
    fn a_thermostat_loads_with_its_setpoints_and_modes() {
        let text = format!(
            "{MINIMAL}{VALVE}system-mode = {{ status = \"zigbee2mqtt/Valve\", \
             set = \"zigbee2mqtt/Valve/set\", path = \"/system_mode\", \
             map = {{ off = \"off\", heat = \"heat\" }} }}\n"
        );
        let loaded = loaded(&text);
        let valve = &loaded.config.devices["valve"];
        assert_eq!(valve.parts[0].kind, DeviceKind::Thermostat);
        let DeviceMapping::Mqtt(mapping) = &valve.mapping;
        assert_eq!(mapping.items["heating-setpoint"].factor, Some(100.0));
        assert_eq!(
            mapping.items["heating-setpoint-max"].value,
            Some(serde_json::json!(3000))
        );
        assert_eq!(
            mapping.items["system-mode"]
                .map
                .as_ref()
                .map(|map| map.len()),
            Some(2)
        );

        // Without a word for its modes the thermostat still loads.
        let loaded = self::loaded(&format!("{MINIMAL}{VALVE}"));
        assert_eq!(
            loaded.config.devices["valve"].parts[0].kind,
            DeviceKind::Thermostat
        );
    }

    #[test]
    fn invalid_thermostat_items_are_errors_at_their_key() {
        // The appended line is line 21 of the file.
        for (item, expected) in [
            (
                "system-mode = { map = { cool = \"cool\" } }",
                "`mapping.items.system-mode.map`",
            ),
            (
                "cooling-setpoint-max = { value = 3200 }",
                "`mapping.items.cooling-setpoint-max`",
            ),
            ("dead-band = { value = 20 }", "`mapping.items.dead-band`"),
            (
                "system-mode = { map = { boost = \"boost\" } }",
                "`mapping.items.system-mode.map`",
            ),
        ] {
            let error = single_error(&format!("{MINIMAL}{VALVE}{item}\n"));
            assert_eq!(error.location.line, 21, "{error}");
            assert!(error.message.starts_with(expected), "{error}");
        }

        // A thermostat without a setpoint heats and cools nothing.
        let text = format!("{MINIMAL}{VALVE}")
            .lines()
            .filter(|line| !line.starts_with("heating-setpoint"))
            .fold(String::new(), |text, line| text + line + "\n");
        let error = single_error(&text);
        assert!(
            error.message.contains("a thermostat heats, cools or both"),
            "{error}"
        );

        // A limit is never assumed: a setpoint without one is an error.
        let text =
            format!("{MINIMAL}{VALVE}").replace("heating-setpoint-min = { value = 500 }\n", "");
        let error = single_error(&text);
        assert!(error.message.contains("`heating-setpoint-min`"), "{error}");
    }

    /// A plug of a source that is no mqtt-smarthome instance; the tests append the mapping.
    const PLUG: &str = "[bridge]
[adapters.home]
kind = \"mqtt\"
url = \"mqtt://b\"

[devices.plug]
kind = \"on-off-plug-in-unit\"
adapter = \"home\"
[devices.plug.mapping]
source = \"zigbee2mqtt/plug\"
";

    #[test]
    fn availability_topics_load_with_their_payload_maps() {
        let text = format!(
            "{MINIMAL}{PLUG}\
             source_availability = {{ topic = \"zigbee2mqtt/bridge/state\", path = \"/state\", \
             map = {{ online = true, offline = false }} }}\n\
             [devices.plug.mapping.availability]\n\
             topic = \"zigbee2mqtt/Plug one/availability\"\n\
             map = {{ online = true, offline = false }}\n"
        );
        let loaded = loaded(&text);
        assert!(warnings(&loaded).is_empty());
        let DeviceMapping::Mqtt(mapping) = &loaded.config.devices["plug"].mapping;
        let source = mapping.source_availability.as_ref().expect("the source");
        assert_eq!(source.topic, "zigbee2mqtt/bridge/state");
        assert_eq!(source.path.as_deref(), Some("/state"));
        assert!(source.map["online"]);
        assert!(!source.map["offline"]);
        let device = mapping.availability.as_ref().expect("the device");
        assert_eq!(device.topic, "zigbee2mqtt/Plug one/availability");
        assert_eq!(device.path, None);

        // Without the keys the mapping is what it always was.
        let plain = loaded_plain();
        let DeviceMapping::Mqtt(mapping) = &plain.config.devices["plug"].mapping;
        assert_eq!(mapping.source_availability, None);
        assert_eq!(mapping.availability, None);
    }

    fn loaded_plain() -> crate::load::Loaded {
        loaded(&format!("{MINIMAL}{PLUG}"))
    }

    #[test]
    fn availability_keys_are_checked_against_the_schema() {
        let text = format!(
            "{MINIMAL}{PLUG}\
             [devices.plug.mapping.source_availability]\n\
             topic = \"zigbee2mqtt/bridge/state\"\n\
             payload = \"online\"\n\
             [devices.plug.mapping.availability]\n\
             topic = 5\n\
             map = {{ online = \"yes\" }}\n"
        );
        let messages: Vec<String> = errors(&text).iter().map(ToString::to_string).collect();
        assert_eq!(
            messages,
            [
                "config.toml:14:1: error: missing required table `map` in \
                 `[devices.plug.mapping.source_availability]`",
                "config.toml:16:1: error: unknown key `payload` in \
                 `[devices.plug.mapping.source_availability]`; expected one of `topic`, `path`, \
                 `map`",
                "config.toml:18:9: error: `devices.plug.mapping.availability.topic` must be a \
                 string, found an integer",
                "config.toml:19:18: error: `devices.plug.mapping.availability.map.online` must \
                 be a boolean, found a string",
            ]
        );
    }

    #[test]
    fn availability_rules_point_at_their_key() {
        let text = format!(
            "{MINIMAL}{PLUG}\
             [devices.plug.mapping.source_availability]\n\
             topic = \"zigbee2mqtt/#\"\n\
             path = \"state\"\n\
             map = {{ offline = false }}\n\
             [devices.plug.mapping.availability]\n\
             topic = \"zigbee2mqtt/plug/availability\"\n\
             map = {{ online = true, ONLINE = false }}\n"
        );
        let messages: Vec<String> = errors(&text).iter().map(ToString::to_string).collect();
        assert_eq!(
            messages,
            [
                "config.toml:15:9: error: `mapping.source_availability.topic`: the topic must \
                 not contain the wildcards `+` or `#`",
                "config.toml:16:8: error: `mapping.source_availability.path`: must be a JSON \
                 pointer starting with `/`, for example `/state`",
                "config.toml:17:7: error: `mapping.source_availability.map`: maps no payload \
                 to `true`, so the device could never be reachable",
                "config.toml:20:7: error: `mapping.availability.map`: lists a payload twice; \
                 payloads are matched case-insensitively",
            ]
        );
    }

    #[test]
    fn devices_need_a_kind_an_adapter_and_a_table() {
        let text = format!(
            "{MINIMAL}[bridge]\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n\n\
             [devices.a]\nadapter = \"home\"\nmapping = {{ source = \"x/a\" }}\n\n\
             [devices.b]\nkind = \"toaster\"\nadapter = \"nope\"\nmapping = {{ source = \"x/b\" }}\n\n\
             [devices.c]\nkind = \"on-off-light\"\nparts = [{{ kind = \"on-off-light\" }}]\n\
             adapter = \"home\"\nmapping = {{ source = \"x/c\" }}\n\n\
             [devices.\"D d\"]\nkind = \"on-off-light\"\nadapter = \"home\"\nmapping = {{ source = \"x/d\" }}\n"
        );
        let messages: Vec<String> = errors(&text).iter().map(ToString::to_string).collect();
        assert_eq!(
            messages,
            [
                "config.toml:9:1: error: missing `kind` (or `parts` for a composed device) in \
                 `[devices.a]`",
                "config.toml:14:8: error: `devices.b.kind` is not a device kind; known kinds are \
                 `on-off-light`, `dimmable-light`, `color-temperature-light`, \
                 `extended-color-light`, `on-off-plug-in-unit`, `contact-sensor`, \
                 `temperature-sensor`, `humidity-sensor`, `pressure-sensor`, `light-sensor`, \
                 `occupancy-sensor`, `generic-switch`, `window-covering`, \
                 `thermostat`",
                "config.toml:15:11: error: `devices.b.adapter` names no `[adapters.<id>]` table; \
                 known adapters are `home`",
                "config.toml:20:1: error: `kind` and `parts` exclude each other in \
                 `[devices.c]`; a composed device lists its kinds in `parts` only",
                "config.toml:24:10: error: device id `D d` is not valid; use lower-case letters, \
                 digits, `-` and `_`, starting with a letter or digit",
            ]
        );
    }

    #[test]
    fn a_device_id_with_the_prefix_of_bridged_on_parts_is_refused() {
        let text = format!(
            "{MINIMAL}[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://localhost\"\n\n\
             [devices.\"node:2:1\"]\nkind = \"on-off-light\"\nadapter = \"home\"\nmapping = {{ source = \"x/d\" }}\n"
        );
        let messages: Vec<String> = errors(&text).iter().map(ToString::to_string).collect();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            messages[0].ends_with(
                "error: device id `node:2:1` is not valid; ids that begin with `node:` are \
                 reserved for the parts of the Matter devices the controller bridges on"
            ),
            "{messages:?}"
        );
    }

    #[test]
    fn composed_devices_load_with_their_parts() {
        let text = format!(
            "{MINIMAL}[bridge]\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n\n\
             [devices.strip]\nadapter = \"home\"\n\
             parts = [{{ kind = \"on-off-plug-in-unit\", label = \"Left\" }}, \
             {{ kind = \"on-off-plug-in-unit\", label = \"Right\" }}]\n\
             mapping = {{ source = \"x/strip\", parts = [{{ prefix = \"left\" }}, {{ prefix = \"right\" }}] }}\n"
        );
        let loaded = loaded(&text);
        let strip = &loaded.config.devices["strip"];
        assert_eq!(strip.parts.len(), 2);
        assert_eq!(strip.parts[1].label.as_deref(), Some("Right"));
        assert_eq!(loaded.config.mqtt_devices("home")[0].parts.len(), 2);
    }

    /// A strip of two sockets and a sensor with `layout = "<layout>"` (no key when empty).
    fn strip_with_layout(layout: &str) -> String {
        let layout = if layout.is_empty() {
            String::new()
        } else {
            format!("layout = \"{layout}\"\n")
        };
        format!(
            "{MINIMAL}[bridge]\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n\n\
             [devices.strip]\nadapter = \"home\"\nname = \"Strip\"\n{layout}\
             parts = [{{ kind = \"on-off-plug-in-unit\", label = \"Left\" }}, \
             {{ kind = \"on-off-plug-in-unit\", label = \"Right\", name = \"Reading lamp\" }}, \
             {{ kind = \"temperature-sensor\" }}]\n\
             mapping = {{ source = \"x/strip\", parts = [{{ prefix = \"left\" }}, \
             {{ prefix = \"right\" }}, {{}}] }}\n"
        )
    }

    #[test]
    fn a_split_device_loads_with_its_layout_and_part_names() {
        let loaded = loaded(&strip_with_layout("split"));
        assert!(warnings(&loaded).is_empty(), "{:?}", warnings(&loaded));
        let strip = &loaded.config.devices["strip"];
        assert_eq!(strip.layout, matter_rs_bridge::Layout::Split);
        assert_eq!(strip.parts[1].name.as_deref(), Some("Reading lamp"));
        assert_eq!(strip.parts[0].name, None);
        let definition = &loaded.config.mqtt_devices("home")[0];
        assert_eq!(definition.layout, matter_rs_bridge::Layout::Split);
        assert_eq!(definition.parts[1].name.as_deref(), Some("Reading lamp"));
        // Endpoint 0, the aggregator and one endpoint per part: no parent.
        assert_eq!(loaded.config.node.endpoints.needed, 5);
    }

    #[test]
    fn the_layout_is_composed_unless_the_table_says_split() {
        let default = loaded(&strip_with_layout(""));
        assert_eq!(
            default.config.devices["strip"].layout,
            matter_rs_bridge::Layout::Composed
        );
        // Endpoint 0, the aggregator, the parent and its three parts.
        assert_eq!(default.config.node.endpoints.needed, 6);
        let explicit = loaded(&strip_with_layout("composed"));
        assert_eq!(
            explicit.config.devices["strip"].layout,
            matter_rs_bridge::Layout::Composed
        );
        let messages: Vec<String> = errors(&strip_with_layout("separate"))
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            messages[0].contains("`devices.strip.layout`") && messages[0].contains("split"),
            "{messages:?}"
        );
    }

    #[test]
    fn keys_the_layout_does_not_use_are_warnings() {
        // The part `name` of a composed device is not served.
        let composed = loaded(&strip_with_layout("composed"));
        let warnings_composed = warnings(&composed);
        assert_eq!(warnings_composed.len(), 1, "{warnings_composed:?}");
        assert!(
            warnings_composed[0]
                .contains("the `name` of a part is used only with `layout = \"split\"`"),
            "{warnings_composed:?}"
        );
        // A single device has nothing to split.
        let text = format!(
            "{MINIMAL}[bridge]\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n\n\
             [devices.lamp]\nkind = \"on-off-light\"\nlayout = \"split\"\nadapter = \"home\"\n\
             mapping = {{ source = \"x/lamp\" }}\n"
        );
        let single = loaded(&text);
        let warnings_single = warnings(&single);
        assert_eq!(warnings_single.len(), 1, "{warnings_single:?}");
        assert!(
            warnings_single[0].contains("config.toml:11:")
                && warnings_single[0].contains("changes nothing for a device with one kind"),
            "{warnings_single:?}"
        );
        assert_eq!(single.config.node.endpoints.needed, 3);
    }

    /// A single device and a composed one with two parts: endpoint 0, the aggregator, one
    /// endpoint for the lamp, and the strip's parent with its two sockets.
    fn lamp_and_strip(node_keys: &str) -> String {
        format!(
            "{MINIMAL}{node_keys}[bridge]\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n\n\
             [devices.lamp]\nkind = \"on-off-light\"\nadapter = \"home\"\n\
             mapping = {{ source = \"x/lamp\" }}\n\n\
             [devices.strip]\nadapter = \"home\"\n\
             parts = [{{ kind = \"on-off-plug-in-unit\" }}, {{ kind = \"on-off-plug-in-unit\" }}]\n\
             mapping = {{ source = \"x/strip\", parts = [{{ prefix = \"left\" }}, {{ prefix = \"right\" }}] }}\n"
        )
    }

    #[test]
    fn endpoint_capacity_counts_devices_and_parts() {
        let capacity = loaded(&lamp_and_strip("")).config.node.endpoints;
        assert_eq!(
            capacity,
            EndpointCapacity {
                needed: 6,
                limit: 22,
                configured: false
            }
        );
        assert_eq!(capacity.headroom(), 16);
        assert_eq!(capacity.bridged(), 20);
    }

    #[test]
    fn endpoint_capacity_grows_by_a_quarter_for_many_devices() {
        use std::fmt::Write as _;

        let mut text =
            format!("{MINIMAL}[bridge]\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n");
        for index in 0..250 {
            let _ = write!(
                text,
                "\n[devices.d{index}]\nkind = \"on-off-light\"\nadapter = \"home\"\n\
                 mapping = {{ source = \"x/d{index}\" }}\n"
            );
        }
        let capacity = loaded(&text).config.node.endpoints;
        assert_eq!((capacity.needed, capacity.limit), (252, 315));
    }

    /// A configuration with `count` single lights.
    fn lights(count: usize) -> String {
        use std::fmt::Write as _;

        let mut text =
            format!("{MINIMAL}[bridge]\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n");
        for index in 0..count {
            let _ = write!(
                text,
                "\n[devices.d{index}]\nkind = \"on-off-light\"\nadapter = \"home\"\n\
                 mapping = {{ source = \"x/d{index}\" }}\n"
            );
        }
        text
    }

    #[test]
    fn the_size_alexa_was_seen_to_commission_has_no_warning() {
        let loaded = loaded(&lights(crate::ALEXA_DEVICE_ENDPOINTS));
        assert_eq!(loaded.config.node.endpoints.needed, 101);
        assert!(warnings(&loaded).is_empty(), "{:?}", warnings(&loaded));
    }

    #[test]
    fn more_endpoints_than_alexa_was_seen_to_commission_is_a_warning() {
        let loaded = loaded(&lights(crate::ALEXA_DEVICE_ENDPOINTS + 1));
        // Still a valid configuration: the node starts with all of its devices.
        assert_eq!(loaded.config.node.endpoints.needed, 102);
        let warnings = warnings(&loaded);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("warning: the devices and their parts take 100 endpoints"),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("Amazon Alexa"), "{warnings:?}");
    }

    #[test]
    fn the_alexa_warning_counts_parts_and_their_parent() {
        // 32 composed devices of two parts take 96 endpoints, a 33rd makes it 99, a 34th 102.
        use std::fmt::Write as _;

        let strips = |count: usize| {
            let mut text = format!(
                "{MINIMAL}[bridge]\n[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n"
            );
            for index in 0..count {
                let _ = write!(
                    text,
                    "\n[devices.s{index}]\nadapter = \"home\"\n\
                     parts = [{{ kind = \"on-off-plug-in-unit\" }}, {{ kind = \"on-off-plug-in-unit\" }}]\n\
                     mapping = {{ source = \"x/s{index}\", parts = [{{ prefix = \"left\" }}, {{ prefix = \"right\" }}] }}\n"
                );
            }
            text
        };
        assert!(warnings(&loaded(&strips(33))).is_empty());
        let warnings = warnings(&loaded(&strips(34)));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("take 102 endpoints"), "{warnings:?}");
    }

    #[test]
    fn max_endpoints_at_or_above_the_need_is_the_limit() {
        let exact = loaded(&lamp_and_strip("max_endpoints = 6\n"));
        assert_eq!(
            exact.config.node.endpoints,
            EndpointCapacity {
                needed: 6,
                limit: 6,
                configured: true
            }
        );
        assert!(warnings(&exact).is_empty());
        let roomy = loaded(&lamp_and_strip("max_endpoints = 500\n"))
            .config
            .node
            .endpoints;
        assert_eq!((roomy.limit, roomy.headroom()), (500, 494));
    }

    #[test]
    fn max_endpoints_below_the_need_is_refused_with_need_and_limit() {
        let error = single_error(&lamp_and_strip("max_endpoints = 5\n"));
        assert_eq!(
            error.to_string(),
            "config.toml:4:17: error: the configuration needs 6 endpoints (endpoint 0, the \
             aggregator and 4 for the devices and their parts), but `node.max_endpoints` is 5; \
             raise it to at least 6, or remove it so that the limit follows the configured devices"
        );
    }

    #[test]
    fn mqtt_adapter_rules_have_locations() {
        let text = format!(
            "{MINIMAL}[adapters.home]\nkind = \"mqtt\"\nurl = \"ftp://broker\"\nname = \"a/b\"\n\
             reconnect = {{ initial = 9, max = 1 }}\n"
        );
        let errors = errors(&text);
        let messages: Vec<String> = errors.iter().map(ToString::to_string).collect();
        assert_eq!(
            messages,
            [
                "config.toml:6:7: error: `adapters.home.url`: the broker URL must start with \
                 `mqtt://` or `mqtts://`",
                "config.toml:7:8: error: `adapters.home.name`: the instance name must not contain \
                 `/`, `+` or `#`",
                "config.toml:8:13: error: `adapters.home.reconnect`: `initial` must not exceed \
                 `max`",
            ]
        );
    }

    #[test]
    fn mqtt_password_is_resolved_and_never_echoed() {
        let text = format!(
            "{MINIMAL}[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n\
             password = {{ env = \"MQTT_PW\" }}\n\n\
             [adapters.away]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\npassword = {{ file = \"pw.txt\" }}\n"
        );
        let environment = environment()
            .with_var("MQTT_PW", "from-env")
            .with_file("pw.txt", " from-file\n");
        let loaded = super::load_with_build(&super::source(&text), &environment, &super::build())
            .unwrap_or_else(|error| panic!("{error}"));
        let password = |id: &str| match &loaded.config.adapters[id] {
            AdapterConfig::Mqtt(config) => config.password.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            password("home"),
            Some(SecretText::Plain(Secret::new("from-env".into())))
        );
        assert_eq!(
            password("away"),
            Some(SecretText::Plain(Secret::new("from-file".into())))
        );
        let debug = format!("{:?}", loaded.config);
        assert!(
            !debug.contains("from-env") && !debug.contains("from-file"),
            "{debug}"
        );

        let errors = errors_with(&text, &super::environment(), &super::build());
        let messages: Vec<String> = errors.iter().map(ToString::to_string).collect();
        assert_eq!(
            messages,
            [
                "config.toml:7:12: error: `adapters.home.password`: the environment variable \
                 `MQTT_PW` is not set",
                "config.toml:12:12: error: `adapters.away.password`: the secret file `pw.txt` \
                 cannot be read: file not found",
            ]
        );
    }

    #[test]
    fn plain_mqtt_password_in_a_readable_file_warns() {
        let text = format!(
            "{MINIMAL}[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\npassword = \"hunter2\"\n"
        );
        let source = super::ConfigSource {
            mode: Some(0o644),
            ..super::source(&text)
        };
        let loaded = super::load_with_build(&source, &super::environment(), &super::build())
            .unwrap_or_else(|error| panic!("{error}"));
        let warnings = warnings(&loaded);
        assert_eq!(warnings.len(), 2, "{warnings:#?}");
        assert!(
            warnings[1].contains("`adapters.home.password`"),
            "{}",
            warnings[1]
        );
        assert!(!warnings[1].contains("hunter2"), "{}", warnings[1]);
    }

    #[test]
    fn placeholder_password_is_refused() {
        let text = format!(
            "{MINIMAL}[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\npassword = \"<redacted>\"\n"
        );
        let errors = errors(&text);
        assert_eq!(errors.len(), 1, "{errors:#?}");
        assert!(
            errors[0]
                .message
                .starts_with("`adapters.home.password` is the placeholder"),
            "{}",
            errors[0]
        );
    }

    #[test]
    fn test_adapter_feeds_no_devices() {
        let text = format!(
            "{MINIMAL}[bridge]\n[adapters.t]\nkind = \"test\"\ntopic = \"x\"\n\n\
             [devices.lamp]\nkind = \"on-off-light\"\nadapter = \"t\"\nmapping = {{}}\n"
        );
        let error = single_error(&text);
        assert!(error.message.contains("feeds no devices"), "{error}");
        assert_eq!(error.location, at(12, 11));
    }

    #[test]
    fn devices_are_rejected_when_the_role_is_not_built() {
        let build = Build {
            role_bridge: false,
            ..super::build()
        };
        let errors = errors_with(
            &format!("{MINIMAL}{TWO_DEVICES}"),
            &super::environment(),
            &build,
        );
        assert!(
            errors.iter().any(|e| e.message.contains("`role-bridge`")),
            "{errors:#?}"
        );
    }
}

#[test]
fn json_log_format_without_the_feature_is_refused() {
    let build = Build {
        log_json: false,
        ..build()
    };
    let text = format!(
        "{MINIMAL}[log]
format = \"json\"
"
    );
    let errors = errors_with(&text, &environment(), &build);
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(errors[0].location, at(5, 10));
    assert!(
        errors[0]
            .message
            .contains("this build has no JSON logging (feature `log-json`)"),
        "{}",
        errors[0]
    );
    // Text logging needs no feature.
    let text = format!(
        "{MINIMAL}[log]
format = \"text\"
"
    );
    load_with_build(&source(&text), &environment(), &build).unwrap();
}

#[test]
fn journald_outside_linux_warns() {
    let build = Build {
        linux: false,
        ..build()
    };
    let text = format!("{MINIMAL}[log]\njournald = true\n");
    let loaded = load_with_build(&source(&text), &environment(), &build).unwrap();
    let warnings = warnings(&loaded);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("config.toml:5:12: warning:"),
        "{warnings:?}"
    );

    let loaded = load_with_build(&source(&text), &environment(), &self::build()).unwrap();
    assert!(loaded.report.diagnostics().is_empty());
}

/// The engine's own level is optional; a level that lifts the cap on the engine's secrets
/// warns, one that keeps it does not.
#[test]
fn engine_level_below_info_warns() {
    assert_eq!(loaded(MINIMAL).config.log.engine_level, None);
    for (level, warns) in [
        ("error", false),
        ("warn", false),
        ("info", false),
        ("debug", true),
        ("trace", true),
    ] {
        let text = format!("{MINIMAL}[log]\nengine_level = \"{level}\"\n");
        let loaded = loaded(&text);
        assert!(loaded.config.log.engine_level.is_some(), "{level}");
        let warnings = warnings(&loaded);
        if warns {
            assert_eq!(warnings.len(), 1, "{level}: {warnings:?}");
            assert!(
                warnings[0].contains("log.engine_level") && warnings[0].contains("secrets"),
                "{warnings:?}"
            );
        } else {
            assert!(warnings.is_empty(), "{level}: {warnings:?}");
        }
    }
}

#[test]
fn both_address_families_off_is_an_error() {
    let error = single_error(&format!("{MINIMAL}[network]\nipv4 = false\nipv6 = false\n"));
    assert_eq!(error.location, at(6, 8));
    assert!(error.message.contains("at least one"), "{error}");
}

#[test]
fn secret_sources_resolve() {
    let plain = loaded(MINIMAL);
    let environment = environment()
        .with_var("PASSCODE", " 13572468\n")
        .with_file("/run/secrets/passcode", "13572468\n")
        .with_file(
            Path::new("/etc/matter-rs").join("relative-code"),
            "13572468",
        );

    let from_env = load_with_build(
        &source("[node]\npasscode = { env = \"PASSCODE\" }\ndiscriminator = 1\n"),
        &environment,
        &build(),
    )
    .unwrap();
    let from_file = load_with_build(
        &source("[node]\npasscode = { file = \"/run/secrets/passcode\" }\ndiscriminator = 1\n"),
        &environment,
        &build(),
    )
    .unwrap();
    let relative_text = "[node]\npasscode = { file = \"relative-code\" }\ndiscriminator = 1\n";
    let from_relative = load_with_build(
        &ConfigSource {
            directory: Some(Path::new("/etc/matter-rs")),
            ..source(relative_text)
        },
        &environment,
        &build(),
    )
    .unwrap();

    let expected = matter_rs_engine::SetupCredentials::from(Secret::new(13_572_468_u32));
    assert_eq!(plain.config.node.setup, expected);
    assert_eq!(from_env.config.node.setup, expected);
    assert_eq!(from_file.config.node.setup, expected);
    assert_eq!(from_relative.config.node.setup, expected);
}

#[test]
fn loaded_config_debug_redacts() {
    let environment = environment().with_var("PASSCODE", "24681357");
    for text in [
        MINIMAL.to_owned(),
        "[node]\npasscode = { env = \"PASSCODE\" }\ndiscriminator = 1\n".to_owned(),
    ] {
        let loaded = load_with_build(&source(&text), &environment, &build()).unwrap();
        let output = format!("{loaded:?} {loaded:#?}");
        assert!(!output.contains("13572468"), "{output}");
        assert!(!output.contains("24681357"), "{output}");
        assert!(output.contains("[REDACTED]"), "{output}");

        let file: crate::ConfigFile = toml::from_str(&text).unwrap();
        let output = format!("{file:?}");
        assert!(!output.contains("13572468"), "{output}");
    }
}

#[test]
fn missing_secret_source_is_error() {
    let error = single_error("[node]\npasscode = { env = \"NOT_SET\" }\ndiscriminator = 1\n");
    assert_eq!(error.location, at(2, 12));
    assert!(error.message.contains("`NOT_SET` is not set"), "{error}");

    let error = single_error("[node]\npasscode = { file = \"/missing\" }\ndiscriminator = 1\n");
    assert_eq!(error.location, at(2, 12));
    assert!(
        error.message.contains("`/missing` cannot be read"),
        "{error}"
    );

    let environment = environment().with_var("PASSCODE", "secret-text");
    let errors = errors_with(
        "[node]\npasscode = { env = \"PASSCODE\" }\ndiscriminator = 1\n",
        &environment,
        &build(),
    );
    assert_eq!(errors.len(), 1);
    assert!(errors[0].message.contains("does not hold a valid value"));
    assert!(!errors[0].message.contains("secret-text"), "{}", errors[0]);
}

#[test]
fn secret_of_the_wrong_shape_is_rejected_without_echoing_it() {
    let error = single_error("[node]\npasscode = \"letmein\"\ndiscriminator = 1\n");
    assert_eq!(error.location, at(2, 12));
    assert_eq!(
        error.message,
        "`node.passcode` must be an integer, a table with `env` or a table with `file`"
    );

    let error =
        single_error("[node]\npasscode = { env = \"X\", file = \"y\" }\ndiscriminator = 1\n");
    assert!(error.message.contains("must be"), "{error}");

    let error = single_error("[node]\npasscode = -13572468\ndiscriminator = 1\n");
    assert!(!error.message.contains("13572468"), "{error}");
}

#[test]
fn forbidden_passcodes_rejected() {
    for passcode in [
        "0",
        "11111111",
        "22222222",
        "33333333",
        "44444444",
        "55555555",
        "66666666",
        "77777777",
        "88888888",
        "99999999",
        "12345678",
        "87654321",
        "100000000",
    ] {
        let error = single_error(&format!(
            "[node]\npasscode = {passcode}\ndiscriminator = 1\n"
        ));
        assert_eq!(error.location, at(2, 12), "{passcode}");
        assert!(error.message.starts_with("`node.passcode`: "), "{error}");
        assert!(!error.message.contains(passcode), "{error}");
    }
}

#[test]
fn test_passcode_warns() {
    let loaded = loaded("[node]\npasscode = 20202021\ndiscriminator = 3840\n");
    let warnings = warnings(&loaded);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("config.toml:2:12: warning: `node.passcode` is the well-known"),
        "{warnings:?}"
    );
    assert!(!warnings[0].contains("20202021"));
}

#[test]
fn plain_secret_in_a_readable_file_warns() {
    let readable = load_with_build(
        &ConfigSource {
            mode: Some(0o100_644),
            ..source(MINIMAL)
        },
        &environment(),
        &build(),
    )
    .unwrap();
    let warnings = warnings(&readable);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("mode 644"), "{warnings:?}");

    let private = load_with_build(
        &ConfigSource {
            mode: Some(0o100_600),
            ..source(MINIMAL)
        },
        &environment(),
        &build(),
    )
    .unwrap();
    assert!(private.report.diagnostics().is_empty());

    let environment = environment().with_var("PASSCODE", "13572468");
    let indirect = load_with_build(
        &ConfigSource {
            mode: Some(0o100_644),
            ..source("[node]\npasscode = { env = \"PASSCODE\" }\ndiscriminator = 1\n")
        },
        &environment,
        &build(),
    )
    .unwrap();
    assert!(indirect.report.diagnostics().is_empty());
}

#[test]
fn relative_state_dir_is_relative_to_the_config_file() {
    let text = format!("{MINIMAL}[state]\ndir = \"state\"\n");
    let loaded = load_with_build(
        &ConfigSource {
            directory: Some(Path::new("/etc/matter-rs")),
            ..source(&text)
        },
        &environment(),
        &build(),
    )
    .unwrap();
    assert_eq!(
        loaded.config.state.dir,
        Path::new("/etc/matter-rs").join("state")
    );
}

#[test]
fn unknown_default_state_dir_is_an_error() {
    let errors = errors_with(MINIMAL, &FakeEnvironment::default(), &build());
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert!(errors[0].message.contains("`[state] dir`"), "{}", errors[0]);
}

#[test]
fn damaged_files_never_panic() {
    // A cheap stand-in for the fuzz target in the normal test run: every prefix of a full file,
    // and the file with each line removed, either loads or reports errors.
    let text = format!(
        "{MINIMAL}vendor_name = \"ä name\"\n[network]\nport = 1\n[log]\nlevel = \"info\"\n\
         [bridge]\n[adapters.a]\nkind = \"test\"\ntopic = \"t\"\n[adapters.b]\nkind = \"absent\"\n"
    );
    for end in (0..=text.len()).filter(|end| text.is_char_boundary(*end)) {
        let _ = load_text(&text[..end]);
    }
    let lines: Vec<&str> = text.lines().collect();
    for skip in 0..lines.len() {
        let damaged: Vec<&str> = lines
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != skip)
            .map(|(_, line)| *line)
            .collect();
        let _ = load_text(&damaged.join("\n"));
    }
}

#[test]
fn integers_in_every_notation_are_checked() {
    let loaded = loaded("[node]\npasscode = 13_572_468\ndiscriminator = 0xFFF\n");
    assert_eq!(loaded.config.node.discriminator, 4095);
    let error = single_error("[node]\npasscode = 13572468\ndiscriminator = 0x1000\n");
    assert!(error.message.contains("between 0 and 4095"), "{error}");
    let error = single_error("[node]\npasscode = 13572468\ndiscriminator = 1.5\n");
    assert!(error.message.contains("found a float"), "{error}");
}

mod management {
    use std::net::SocketAddr;

    use matter_rs_engine::Secret;

    use super::{
        Build, MINIMAL, at, build, environment, errors, errors_with, load_with_build, loaded,
        single_error, source, warnings,
    };

    const TOKEN: &str = "t0ken-0123456789-abcdef";

    fn listen(address: &str) -> SocketAddr {
        address.parse().unwrap()
    }

    #[test]
    fn section_is_optional_and_defaults_to_loopback_and_off() {
        assert_eq!(loaded(MINIMAL).config.management, None);

        let loaded = loaded(&format!("{MINIMAL}[management]\n"));
        let management = loaded.config.management.expect("the section is present");
        assert!(!management.enabled);
        assert_eq!(management.listen, listen("127.0.0.1:8080"));
        assert_eq!(management.token, None);
        assert!(loaded.sections.contains(&String::from("management")));
        assert!(loaded.report.diagnostics().is_empty(), "{}", loaded.report);
    }

    #[test]
    fn token_is_resolved_from_every_form() {
        let environment = environment()
            .with_var("MGMT_TOKEN", &format!(" {TOKEN}\n"))
            .with_file("token.txt", &format!("{TOKEN}\n"));
        for token in [
            format!("token = \"{TOKEN}\""),
            String::from("token = { env = \"MGMT_TOKEN\" }"),
            String::from("token = { file = \"token.txt\" }"),
            String::from("token_file = \"token.txt\""),
        ] {
            let text = format!(
                "{MINIMAL}[management]\nenabled = true\nlisten = \"0.0.0.0:9000\"\n{token}\n"
            );
            let loaded = load_with_build(&source(&text), &environment, &build())
                .unwrap_or_else(|error| panic!("{token}: {error:?}"));
            let management = loaded.config.management.clone().expect("the section");
            assert!(management.enabled);
            assert_eq!(management.listen, listen("0.0.0.0:9000"));
            assert_eq!(
                management.token,
                Some(Secret::new(String::from(TOKEN))),
                "{token}"
            );
            assert!(loaded.report.diagnostics().is_empty(), "{}", loaded.report);
            let debug = format!(
                "{loaded:?} {:?}",
                toml::from_str::<crate::ConfigFile>(&text)
            );
            assert!(!debug.contains(TOKEN), "{debug}");
        }
    }

    #[test]
    fn non_loopback_listen_without_token_is_refused() {
        for address in ["0.0.0.0:8080", "[::]:8080", "192.168.1.20:8080"] {
            let error = single_error(&format!(
                "{MINIMAL}[management]\nenabled = true\nlisten = \"{address}\"\n"
            ));
            assert_eq!(error.location, at(6, 10), "{address}");
            assert!(
                error.message.starts_with(
                    "`management.listen` is not a loopback address, so the management API \
                     needs a token"
                ),
                "{error}"
            );
        }
        // The rule holds for a section that is switched off as well.
        let error = single_error(&format!("{MINIMAL}[management]\nlisten = \"0.0.0.0:1\"\n"));
        assert!(error.message.contains("needs a token"), "{error}");

        // Loopback needs none, in either address family; port 0 takes a free port.
        for address in ["127.0.0.1:0", "127.8.9.10:8080", "[::1]:8080"] {
            let loaded = loaded(&format!("{MINIMAL}[management]\nlisten = \"{address}\"\n"));
            assert_eq!(loaded.config.management.unwrap().listen, listen(address));
        }
        // With a token any address is accepted.
        let loaded = loaded(&format!(
            "{MINIMAL}[management]\nlisten = \"[::]:8080\"\ntoken = \"{TOKEN}\"\n"
        ));
        assert_eq!(
            loaded.config.management.unwrap().listen,
            listen("[::]:8080")
        );
    }

    #[test]
    fn listen_must_be_an_address_with_a_port() {
        for address in [
            "localhost:8080",
            "127.0.0.1",
            "8080",
            "http://127.0.0.1:8080",
        ] {
            let error = single_error(&format!("{MINIMAL}[management]\nlisten = \"{address}\"\n"));
            assert_eq!(error.location, at(5, 10), "{address}");
            assert!(
                error.message.contains("must be an IP address with a port"),
                "{error}"
            );
        }
        let error = single_error(&format!("{MINIMAL}[management]\nlisten = 8080\n"));
        assert!(error.message.contains("must be a string"), "{error}");
        let error = single_error(&format!("{MINIMAL}[management]\nport = 8080\n"));
        assert!(error.message.contains("unknown key `port`"), "{error}");
    }

    #[test]
    fn token_and_token_file_exclude_each_other() {
        let error = single_error(&format!(
            "{MINIMAL}[management]\ntoken = \"{TOKEN}\"\ntoken_file = \"token.txt\"\n"
        ));
        assert_eq!(error.location, at(6, 14));
        assert!(error.message.contains("are both set"), "{error}");
        assert!(!error.message.contains(TOKEN), "{error}");
    }

    #[test]
    fn unusable_tokens_are_refused_without_echoing_them() {
        for (token, reason) in [
            ("", "must not be empty"),
            ("two words-0123456789", "printable ASCII"),
            ("geheim-äöü-0123456789", "printable ASCII"),
            ("tab\\t-0123456789-abcdef", "printable ASCII"),
        ] {
            let error = single_error(&format!("{MINIMAL}[management]\ntoken = \"{token}\"\n"));
            assert_eq!(error.location, at(5, 9), "{token:?}");
            assert!(error.message.contains(reason), "{error}");
            assert!(
                token.is_empty() || !error.message.contains(token),
                "{error}"
            );
        }
        // A source that does not exist, and a file that holds nothing.
        let errors = errors(&format!(
            "{MINIMAL}[management]\ntoken_file = \"missing.txt\"\n"
        ));
        assert_eq!(errors.len(), 1, "{errors:#?}");
        assert!(
            errors[0].message.starts_with(
                "`management.token_file`: the secret file `missing.txt` cannot be read"
            ),
            "{}",
            errors[0]
        );
        let environment = environment().with_file("empty.txt", " \n");
        let errors = errors_with(
            &format!("{MINIMAL}[management]\ntoken_file = \"empty.txt\"\n"),
            &environment,
            &build(),
        );
        assert_eq!(errors.len(), 1, "{errors:#?}");
        assert!(
            errors[0].message.contains("must not be empty"),
            "{}",
            errors[0]
        );
        // A token of the wrong type is a schema error that does not show it.
        let error = single_error(&format!("{MINIMAL}[management]\ntoken = 1234567890123\n"));
        assert!(!error.message.contains("1234567890123"), "{error}");
    }

    #[test]
    fn weak_and_exposed_tokens_warn() {
        let short = loaded(&format!("{MINIMAL}[management]\ntoken = \"short\"\n"));
        let messages = warnings(&short);
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            messages[0].contains("shorter than 16 characters"),
            "{messages:?}"
        );
        assert!(!messages[0].contains("\"short\""), "{messages:?}");

        let text = format!("{MINIMAL}[management]\ntoken = \"{TOKEN}\"\n");
        let source = super::ConfigSource {
            mode: Some(0o644),
            ..source(&text)
        };
        let loaded = load_with_build(&source, &environment(), &build()).unwrap();
        let messages = warnings(&loaded);
        // The passcode and the token are both written into the readable file.
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(
            messages[1].starts_with(
                "config.toml:5:9: warning: `management.token` is written into a file that other \
                 users can read (mode 644)"
            ),
            "{messages:?}"
        );
        assert!(!messages.join(" ").contains(TOKEN), "{messages:?}");
    }

    #[test]
    fn section_without_the_feature_is_refused() {
        let build = Build {
            mgmt_api: false,
            ..build()
        };
        // Whatever the section holds: the build cannot serve it, and says so once.
        for section in [
            String::from("[management]\n"),
            String::from("[management]\nenabled = false\n"),
            format!(
                "[management]\nenabled = true\nlisten = \"nonsense\"\ntoken = \"{TOKEN}\"\nx = 1\n"
            ),
        ] {
            let errors = errors_with(&format!("{MINIMAL}{section}"), &environment(), &build);
            assert_eq!(errors.len(), 1, "{errors:#?}");
            assert_eq!(errors[0].location, at(4, 2));
            assert_eq!(
                errors[0].message,
                "the `[management]` section: this build has no management API (Cargo feature \
                 `mgmt-api`)"
            );
        }
        // A file without the section loads as before.
        let loaded = load_with_build(&source(MINIMAL), &environment(), &build).unwrap();
        assert_eq!(loaded.config.management, None);
    }

    #[test]
    fn the_redaction_placeholder_is_never_a_secret() {
        let error = single_error(&format!("{MINIMAL}[management]\ntoken = \"<redacted>\"\n"));
        assert_eq!(error.location, at(5, 9));
        assert!(
            error
                .message
                .starts_with("`management.token` is the placeholder `\"<redacted>\"`"),
            "{error}"
        );
    }
}

#[test]
fn devices_file_without_role_names_feature() {
    let build = Build {
        role_bridge: false,
        ..build()
    };
    let errors = errors_with(
        &format!("devices_file = \"devices.toml\"\n{MINIMAL}"),
        &environment(),
        &build,
    );
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(errors[0].location, at(1, 1));
    assert!(errors[0].message.contains("`role-bridge`"), "{}", errors[0]);
}

#[cfg(all(feature = "role-bridge", feature = "adapter-mqtt"))]
mod devices_file {
    //! The devices file a configuration names with `devices_file`.

    use std::path::{Path, PathBuf};

    use matter_rs_bridge::DeviceKind;

    use super::{FILE, MINIMAL, build, environment};
    use crate::capacity::EndpointCapacity;
    use crate::diagnostic::Diagnostic;
    use crate::environment::fake::FakeEnvironment;
    use crate::error::Error;
    use crate::load::{ConfigSource, Loaded, load_with_build};

    /// A main file in `/etc/matter-rs` that names `devices.toml` and has one device of its own.
    fn main_file(extra: &str) -> String {
        format!(
            "devices_file = \"devices.toml\"\n{MINIMAL}{extra}[bridge]\n\n[adapters.home]\n\
             kind = \"mqtt\"\nurl = \"mqtt://broker.local\"\n\n[devices.lamp]\n\
             kind = \"on-off-light\"\nadapter = \"home\"\nmapping = {{ source = \"hue/lamp\" }}\n"
        )
    }

    const DEVICES: &str = "# Edited by hand.
[devices.thermometer]
kind = \"temperature-sensor\"
adapter = \"home\"
name = \"Thermometer\"
[devices.thermometer.mapping]
source = \"hue/thermometer\"
items.temperature.factor = 100

[devices.strip]
adapter = \"home\"
parts = [{ kind = \"on-off-plug-in-unit\" }, { kind = \"on-off-plug-in-unit\" }]
mapping = { source = \"hue/strip\" }
";

    fn load_in(
        directory: Option<&Path>,
        text: &str,
        environment: &FakeEnvironment,
    ) -> Result<Loaded, Error> {
        let source = ConfigSource {
            name: FILE,
            text,
            directory,
            mode: None,
        };
        load_with_build(&source, environment, &build())
    }

    fn load(text: &str, devices: &str) -> Result<Loaded, Error> {
        let environment = environment().with_file("/etc/matter-rs/devices.toml", devices);
        load_in(Some(Path::new("/etc/matter-rs")), text, &environment)
    }

    fn loaded(text: &str, devices: &str) -> Loaded {
        match load(text, devices) {
            Ok(loaded) => loaded,
            Err(Error::Invalid(report)) => panic!("unexpected errors:\n{report}"),
            Err(error) => panic!("unexpected error: {error}"),
        }
    }

    fn errors(text: &str, devices: &str) -> Vec<Diagnostic> {
        match load(text, devices) {
            Ok(loaded) => panic!("expected errors, the file loaded: {loaded:?}"),
            Err(Error::Invalid(report)) => report.errors().cloned().collect(),
            Err(error) => panic!("unexpected error: {error}"),
        }
    }

    /// A diagnostic as text, with the path separator of the platform written as `/`: the
    /// devices file's path is joined onto the directory of the main file, which gives
    /// `/etc/matter-rs\devices.toml` on Windows.
    fn portable(diagnostic: &Diagnostic) -> String {
        diagnostic
            .to_string()
            .replace(std::path::MAIN_SEPARATOR, "/")
    }

    fn messages(text: &str, devices: &str) -> Vec<String> {
        errors(text, devices).iter().map(portable).collect()
    }

    #[test]
    fn devices_of_both_files_are_loaded_and_typed() {
        let loaded = loaded(&main_file(""), DEVICES);
        let config = &loaded.config;
        assert_eq!(
            config.devices_file.as_deref(),
            Some(Path::new("/etc/matter-rs/devices.toml"))
        );
        assert_eq!(
            config.devices.keys().collect::<Vec<_>>(),
            ["lamp", "strip", "thermometer"]
        );
        let thermometer = &config.devices["thermometer"];
        assert_eq!(thermometer.name, "Thermometer");
        assert_eq!(thermometer.adapter, "home");
        assert_eq!(thermometer.parts[0].kind, DeviceKind::TemperatureSensor);
        assert_eq!(config.devices["strip"].parts.len(), 2);
        assert_eq!(config.mqtt_devices("home").len(), 3);
        assert_eq!(
            loaded.sections,
            [
                "adapters.home",
                "bridge",
                "devices.lamp",
                "devices.strip",
                "devices.thermometer",
                "node"
            ]
        );
        assert_eq!(loaded.report.diagnostics(), []);
    }

    #[test]
    fn the_mapping_schema_is_built_once_per_kind_per_load() {
        use crate::adapters::MAPPING_SCHEMA_BUILDS;

        // Many devices of one kind, in the main file and in the devices file.
        let mut main = main_file("");
        let mut devices = String::from(DEVICES);
        for index in 0..40 {
            let table = format!(
                "\n[devices.lamp-{index}]\nkind = \"on-off-light\"\nadapter = \"home\"\n\
                 mapping = {{ source = \"hue/lamp-{index}\" }}\n"
            );
            if index % 2 == 0 {
                main.push_str(&table);
            } else {
                devices.push_str(&table.replace("lamp-", "spot-"));
            }
        }
        MAPPING_SCHEMA_BUILDS.with(|builds| builds.set(0));
        let first = loaded(&main, &devices);
        assert_eq!(first.config.devices.len(), 43);
        assert_eq!(MAPPING_SCHEMA_BUILDS.with(std::cell::Cell::get), 1);

        // A second load builds it again: the cache lives as long as one load.
        let _ = loaded(&main, &devices);
        assert_eq!(MAPPING_SCHEMA_BUILDS.with(std::cell::Cell::get), 2);
    }

    #[test]
    fn a_file_without_the_key_has_no_devices_file() {
        let text = main_file("").replace("devices_file = \"devices.toml\"\n", "");
        let loaded = loaded(&text, DEVICES);
        assert_eq!(loaded.config.devices_file, None);
        assert_eq!(loaded.config.devices.len(), 1);
    }

    #[test]
    fn an_empty_devices_file_is_valid() {
        for devices in ["", "\n# nothing yet\n"] {
            let loaded = loaded(&main_file(""), devices);
            assert_eq!(loaded.config.devices.len(), 1);
            assert!(loaded.config.devices_file.is_some());
        }
    }

    #[test]
    fn the_path_is_relative_to_the_main_file_or_absolute() {
        // Relative: next to the main file, also in a directory below it.
        let text = main_file("").replace("devices.toml", "lists/zigbee.toml");
        let files = environment().with_file("/etc/matter-rs/lists/zigbee.toml", DEVICES);
        let loaded = load_in(Some(Path::new("/etc/matter-rs")), &text, &files)
            .expect("the configuration loads");
        assert_eq!(
            loaded.config.devices_file,
            Some(PathBuf::from("/etc/matter-rs/lists/zigbee.toml"))
        );
        assert_eq!(loaded.config.devices.len(), 3);

        // Absolute: as written, wherever the main file is.
        let text = main_file("").replace("devices.toml", "/srv/devices.toml");
        let files = environment().with_file("/srv/devices.toml", DEVICES);
        let loaded = load_in(Some(Path::new("/etc/matter-rs")), &text, &files)
            .expect("the configuration loads");
        assert_eq!(
            loaded.config.devices_file,
            Some(PathBuf::from("/srv/devices.toml"))
        );

        // Without a directory of the main file the path stays as written.
        let files = environment().with_file("devices.toml", DEVICES);
        let loaded = load_in(None, &main_file(""), &files).expect("the configuration loads");
        assert_eq!(
            loaded.config.devices_file,
            Some(PathBuf::from("devices.toml"))
        );
    }

    #[test]
    fn a_devices_file_that_cannot_be_read_is_an_error_at_the_key() {
        let Err(Error::Invalid(report)) = load_in(
            Some(Path::new("/etc/matter-rs")),
            &main_file(""),
            &environment(),
        ) else {
            panic!("a missing devices file must not load");
        };
        let errors: Vec<String> = report.errors().map(portable).collect();
        assert_eq!(
            errors,
            ["config.toml:1:16: error: cannot read the devices file \
              `/etc/matter-rs/devices.toml`: file not found"]
        );
    }

    #[test]
    fn an_empty_path_and_a_wrong_type_are_errors() {
        let text = main_file("").replace("\"devices.toml\"", "\"\"");
        assert_eq!(
            messages(&text, DEVICES),
            ["config.toml:1:16: error: `devices_file` must not be empty"]
        );
        let text = main_file("").replace("\"devices.toml\"", "7");
        assert_eq!(
            messages(&text, DEVICES),
            ["config.toml:1:16: error: `devices_file` must be a string, found an integer"]
        );
    }

    #[test]
    fn an_id_in_both_files_is_refused_with_both_locations() {
        let devices = format!(
            "{DEVICES}\n[devices.lamp]\nkind = \"on-off-light\"\nadapter = \"home\"\n\
             mapping = {{ source = \"hue/other\" }}\n"
        );
        let expected = "device `lamp` is defined twice: at `config.toml:11:10` and at \
                        `/etc/matter-rs/devices.toml:15:10`; remove one of the two tables";
        assert_eq!(
            messages(&main_file(""), &devices),
            [
                format!("config.toml:11:10: error: {expected}"),
                format!("/etc/matter-rs/devices.toml:15:10: error: {expected}"),
            ]
        );
    }

    #[test]
    fn errors_in_the_devices_file_name_it_with_line_and_column() {
        let devices = "[devices.sensor]
kind = \"thermometer\"
adapter = \"cellar\"
mapping = { source = \"hue/sensor\" }

[devices.spot]
kind = \"dimmable-light\"
adapter = \"home\"
colour = \"red\"
[devices.spot.mapping]
source = \"hue/spot\"
items.level.scale = [0, 100]
items.level.factor = 2
";
        let messages = messages(&main_file(""), devices);
        assert_eq!(messages.len(), 3, "{messages:#?}");
        assert!(
            messages[0].starts_with(
                "/etc/matter-rs/devices.toml:2:8: error: `devices.sensor.kind` is not a device \
                 kind"
            ),
            "{messages:#?}"
        );
        assert_eq!(
            messages[1],
            "/etc/matter-rs/devices.toml:3:11: error: `devices.sensor.adapter` names no \
             `[adapters.<id>]` table; known adapters are `home`"
        );
        assert!(
            messages[2].starts_with(
                "/etc/matter-rs/devices.toml:9:1: error: unknown key `colour` in \
                 `[devices.spot]`"
            ),
            "{messages:#?}"
        );
        // A mapping rule of the adapter, found when the tables are typed.
        let devices = devices.replace("colour = \"red\"\n", "").replace(
            "kind = \"thermometer\"\nadapter = \"cellar\"",
            "kind = \"temperature-sensor\"\nadapter = \"home\"",
        );
        let messages = super::devices_file::messages(&main_file(""), &devices);
        assert_eq!(messages.len(), 1, "{messages:#?}");
        assert!(
            messages[0].starts_with("/etc/matter-rs/devices.toml:"),
            "{messages:#?}"
        );
        assert!(
            messages[0].contains("`mapping.items.level"),
            "{messages:#?}"
        );
    }

    #[test]
    fn a_devices_file_holds_device_tables_only() {
        let devices = format!("name = \"x\"\n{DEVICES}\n[node]\ndiscriminator = 1\n");
        assert_eq!(
            messages(&main_file(""), &devices),
            [
                "/etc/matter-rs/devices.toml:1:1: error: unknown key `name`; a devices file \
                 holds `[devices.<id>]` tables only",
                "/etc/matter-rs/devices.toml:16:2: error: unknown key `node`; a devices file \
                 holds `[devices.<id>]` tables only",
            ]
        );
    }

    #[test]
    fn syntax_errors_of_the_devices_file_are_reported_with_those_of_the_main_file() {
        let text = main_file("").replace("kind = \"on-off-light\"", "kind = \"lantern\"");
        let messages = messages(&text, "[devices.x\nkind = 1\n");
        assert_eq!(messages.len(), 2, "{messages:#?}");
        assert!(
            messages[0].starts_with("config.toml:12:8: error:"),
            "{messages:#?}"
        );
        assert!(
            messages[1].starts_with("/etc/matter-rs/devices.toml:1:"),
            "{messages:#?}"
        );
    }

    #[test]
    fn the_endpoint_capacity_counts_the_devices_of_both_files() {
        // Endpoint 0, the aggregator, the lamp, the thermometer, the strip and its two sockets.
        let capacity = loaded(&main_file(""), DEVICES).config.node.endpoints;
        assert_eq!(
            capacity,
            EndpointCapacity {
                needed: 7,
                limit: 23,
                configured: false
            }
        );

        let exact = loaded(&main_file("max_endpoints = 7\n"), DEVICES);
        assert_eq!(exact.config.node.endpoints.limit, 7);

        assert_eq!(
            messages(&main_file("max_endpoints = 6\n"), DEVICES),
            [
                "config.toml:5:17: error: the configuration needs 7 endpoints (endpoint 0, the \
              aggregator and 5 for the devices and their parts), but `node.max_endpoints` is 6; \
              raise it to at least 7, or remove it so that the limit follows the configured \
              devices"
            ]
        );
    }

    #[test]
    fn damaged_devices_files_never_panic() {
        for cut in 0..=DEVICES.len() {
            if !DEVICES.is_char_boundary(cut) {
                continue;
            }
            let _ = load(&main_file(""), &DEVICES[..cut]);
            let _ = load(&main_file(""), &DEVICES[cut..]);
        }
    }
}

#[cfg(feature = "mgmt-api")]
mod devices_file_path {
    use std::path::Path;
    #[cfg(feature = "role-bridge")]
    use std::path::PathBuf;

    use super::super::{ConfigSource, devices_file_path};

    fn path_of(text: &str, directory: Option<&Path>) -> Option<std::path::PathBuf> {
        devices_file_path(&ConfigSource {
            name: "config.toml",
            text,
            directory,
            mode: None,
        })
    }

    #[cfg(feature = "role-bridge")]
    #[test]
    fn the_path_is_found_without_loading_the_file() {
        let directory = Path::new("/etc/matter-rs");
        // The rest of the file need not be valid.
        let text = "devices_file = \"devices.toml\"\n[node]\nunknown = 1\n";
        assert_eq!(
            path_of(text, Some(directory)),
            Some(directory.join("devices.toml"))
        );
        assert_eq!(path_of(text, None), Some(PathBuf::from("devices.toml")));
        assert_eq!(
            path_of("devices_file = \"/srv/devices.toml\"\n", Some(directory)),
            Some(PathBuf::from("/srv/devices.toml"))
        );
    }

    #[test]
    fn no_path_without_the_key_or_without_toml() {
        for text in [
            "",
            "[node]\n",
            "devices_file = \"\"\n",
            "devices_file = 5\n",
            "devices_file = \"devices.toml\"\n[node\n",
        ] {
            assert_eq!(path_of(text, None), None, "{text:?}");
        }
    }
}

#[cfg(all(feature = "adapter-mqtt", feature = "mgmt-api"))]
#[test]
fn every_kind_with_devices_has_a_mapping_schema() {
    let schemas = crate::adapters::mapping_schemas();
    let kinds: Vec<&&str> = schemas.keys().collect();
    assert_eq!(kinds, [&"mqtt"]);
    assert_eq!(schemas["mqtt"]["type"], "object");
    assert!(schemas["mqtt"]["properties"]["source"].is_object());
}

mod controller {
    use super::*;

    /// A build without the controller role, whatever the features of this test build are.
    fn bridge_only() -> Build {
        Build {
            role_controller: false,
            ..build()
        }
    }

    #[test]
    fn section_without_the_feature_is_refused() {
        // Whatever the section holds: the build has no controller, and says so once.
        for section in [
            "[controller]\n",
            "[controller.attestation]\naccept = [\"unknown-root\"]\n",
            "[controller.attestation]\naccept = [\"nonce-mismatch\"]\nx = 1\n",
            "[controller.attestation.dcl]\nrefresh = 5\n",
        ] {
            let errors = errors_with(
                &format!("{MINIMAL}{section}"),
                &environment(),
                &bridge_only(),
            );
            assert_eq!(errors.len(), 1, "{errors:#?}");
            assert_eq!(errors[0].location, at(4, 2));
            assert_eq!(
                errors[0].message,
                "the `[controller]` section needs the Cargo feature `role-controller`, which is \
                 not compiled into this build"
            );
        }
        // And a file without the section loads in such a build.
        load_with_build(&source(MINIMAL), &environment(), &bridge_only()).unwrap();
    }

    #[test]
    fn controller_mode_without_the_feature_is_refused() {
        let text = format!("mode = \"controller\"\n{MINIMAL}[bridge]\n");
        let errors = errors_with(&text, &environment(), &bridge_only());
        assert_eq!(errors.len(), 1, "{errors:#?}");
        assert_eq!(errors[0].location, at(1, 8));
        assert_eq!(
            errors[0].message,
            "`mode = \"controller\"` needs the Cargo feature `role-controller`, which is not \
             compiled into this build"
        );
        // Bridge mode is every build's, written out or not.
        for text in [
            String::from(MINIMAL),
            format!("mode = \"bridge\"\n{MINIMAL}"),
        ] {
            let loaded = load_with_build(&source(&text), &environment(), &bridge_only()).unwrap();
            assert_eq!(loaded.config.mode, crate::Mode::Bridge);
        }
    }

    #[test]
    fn an_unknown_mode_is_refused() {
        let error = single_error(&format!("mode = \"both\"\n{MINIMAL}"));
        assert!(error.message.contains("`mode`"), "{error}");
        assert!(error.message.contains("\"bridge\""), "{error}");
        let error = single_error(&format!("mode = 2\n{MINIMAL}"));
        assert!(error.message.contains("`mode`"), "{error}");
    }

    #[cfg(feature = "role-controller")]
    mod mode {
        use core::time::Duration;

        use super::super::*;
        use crate::Mode;

        #[test]
        fn controller_mode_needs_the_bridge() {
            for text in [
                format!("mode = \"controller\"\n{MINIMAL}"),
                format!("mode = \"controller\"\n{MINIMAL}[bridge]\nenabled = false\n"),
            ] {
                let error = single_error(&text);
                assert_eq!(error.location, at(1, 8), "{text}");
                assert!(error.message.contains("needs the bridge role"), "{error}");
            }
        }

        #[test]
        fn controller_mode_loads_with_and_without_its_section() {
            let loaded = loaded(&format!("mode = \"controller\"\n{MINIMAL}[bridge]\n"));
            assert_eq!(loaded.config.mode, Mode::Controller);
            assert_eq!(loaded.config.controller, None);
            assert!(warnings(&loaded).is_empty());

            let loaded = super::super::loaded(&format!(
                "mode = \"controller\"\n{MINIMAL}[bridge]\n[controller]\nmax_nodes = 50\n\
                 report_interval = 60\n"
            ));
            let controller = loaded.config.controller.clone().expect("the section");
            assert_eq!(controller.max_nodes, 50);
            assert_eq!(controller.report_interval, Duration::from_secs(60));
            assert!(super::super::warnings(&loaded).is_empty());
        }

        #[test]
        fn the_section_in_bridge_mode_is_a_warning() {
            let loaded = loaded(&format!("{MINIMAL}[controller]\nmax_nodes = 50\n"));
            assert_eq!(loaded.config.mode, Mode::Bridge);
            let warnings = warnings(&loaded);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].starts_with(
                    "config.toml:4:1: warning: the `[controller]` section has no effect in \
                     bridge mode"
                ),
                "{warnings:?}"
            );
        }

        #[test]
        fn the_fabric_label_has_a_default_and_can_be_switched_off() {
            for (keys, expected) in [
                ("", "matter-rs"),
                ("fabric_label = \"Cellar\"\n", "Cellar"),
                ("fabric_label = \"\"\n", ""),
                ("fabric_label = \"ääääääääääääääää\"\n", "ääääääääääääääää"),
            ] {
                let loaded = loaded(&format!(
                    "mode = \"controller\"\n{MINIMAL}[bridge]\n[controller]\n{keys}"
                ));
                let controller = loaded.config.controller.expect("the section");
                assert_eq!(controller.fabric_label, expected, "{keys:?}");
            }
        }

        #[test]
        fn a_fabric_label_that_a_device_cannot_take_is_refused_by_name() {
            for value in [
                "\"012345678901234567890123456789012\"",
                "\"ääääääääääääääääx\"",
                "\"two\\nlines\"",
                "\"bell\\u0007\"",
                "7",
            ] {
                let text = format!(
                    "mode = \"controller\"\n{MINIMAL}[bridge]\n[controller]\n\
                     fabric_label = {value}\n"
                );
                let found = errors(&text);
                assert_eq!(found.len(), 1, "{value}: {found:?}");
                assert!(
                    found[0].to_string().contains("fabric_label"),
                    "{value}: {found:?}"
                );
            }
        }

        #[test]
        fn the_number_of_nodes_and_the_report_interval_have_ranges() {
            for (line, good) in [
                ("max_nodes = 1", true),
                ("max_nodes = 200", true),
                ("max_nodes = 0", false),
                ("max_nodes = 201", false),
                ("max_nodes = \"many\"", false),
                ("report_interval = 5", true),
                ("report_interval = 300", true),
                ("report_interval = 4", false),
                ("report_interval = 301", false),
            ] {
                let text =
                    format!("mode = \"controller\"\n{MINIMAL}[bridge]\n[controller]\n{line}\n");
                let result = load_with_build(&source(&text), &environment(), &build());
                assert_eq!(result.is_ok(), good, "{line}");
            }
        }
    }

    #[cfg(feature = "role-controller")]
    mod attestation {
        use core::time::Duration;
        use std::path::PathBuf;

        use matter_rs_engine::{AttestationFindingKind, AttestationPolicy};

        use super::super::*;
        use crate::load::{AttestationConfig, ControllerConfig, DclConfig, UpdatesConfig};

        /// A minimal file in controller mode, where the section is in use.
        const MINIMAL: &str = "mode = \"controller\"\n[node]\npasscode = 13572468\n\
                               discriminator = 3840\n[bridge]\n";

        fn attestation(text: &str) -> AttestationConfig {
            loaded(&format!("{MINIMAL}{text}"))
                .config
                .controller
                .expect("the section is present")
                .attestation
        }

        #[test]
        fn no_section_is_no_controller_configuration() {
            let loaded = loaded(MINIMAL);
            assert_eq!(loaded.config.controller, None);
            assert!(!loaded.sections.contains(&String::from("controller")));
        }

        #[test]
        fn defaults_are_strict_with_the_production_ledger_once_a_day() {
            let expected = AttestationConfig {
                trust_dir: None,
                policy: AttestationPolicy::strict(),
                dcl: DclConfig {
                    enabled: true,
                    testnet: false,
                    refresh: Duration::from_secs(24 * 60 * 60),
                },
            };
            for text in [
                "[controller]\n",
                "[controller.attestation]\n",
                "[controller.attestation.dcl]\n",
                "[controller.attestation]\naccept = []\n",
            ] {
                let loaded = loaded(&format!("{MINIMAL}{text}"));
                assert_eq!(
                    loaded.config.controller,
                    Some(ControllerConfig {
                        max_nodes: 128,
                        report_interval: Duration::from_secs(300),
                        fabric_label: String::from("matter-rs"),
                        attestation: expected.clone(),
                        #[cfg(feature = "bluetooth")]
                        wifi: None,
                        updates: UpdatesConfig::default(),
                    }),
                    "{text}"
                );
                assert!(warnings(&loaded).is_empty(), "{text}");
                assert!(loaded.sections.contains(&String::from("controller")));
            }
            assert_eq!(AttestationConfig::default(), expected);
        }

        #[test]
        fn the_whole_section_is_read() {
            let config = attestation(
                "[controller.attestation]\n\
                 trust_dir = \"/etc/matter-rs/paa\"\n\
                 accept = [\"unknown-root\", \"test-declaration-signer\", \"unknown-root\"]\n\
                 [controller.attestation.dcl]\n\
                 enabled = false\n\
                 testnet = false\n\
                 refresh = \"12h\"\n",
            );
            assert_eq!(config.trust_dir, Some(PathBuf::from("/etc/matter-rs/paa")));
            assert_eq!(
                config.policy.accepted().collect::<Vec<_>>(),
                [
                    AttestationFindingKind::UnknownRoot,
                    AttestationFindingKind::TestDeclarationSigner
                ]
            );
            assert_eq!(
                config.dcl,
                DclConfig {
                    enabled: false,
                    testnet: false,
                    refresh: Duration::from_secs(12 * 60 * 60),
                }
            );
        }

        #[test]
        fn every_acceptable_kind_can_be_accepted() {
            for kind in matter_rs_controller::attestation::ACCEPTABLE_FINDINGS {
                let config = attestation(&format!(
                    "[controller.attestation]\naccept = [\"{}\"]\n",
                    kind.name()
                ));
                assert_eq!(config.policy.accepted().collect::<Vec<_>>(), [kind]);
            }
        }

        #[test]
        fn kinds_that_are_never_acceptable_are_refused() {
            let never: Vec<_> = AttestationFindingKind::ALL
                .into_iter()
                .filter(|kind| !matter_rs_controller::attestation::is_acceptable(*kind))
                .collect();
            assert!(never.contains(&AttestationFindingKind::NonceMismatch));
            for kind in never {
                let error = single_error(&format!(
                    "{MINIMAL}[controller.attestation]\naccept = [\"unknown-root\", \"{}\"]\n",
                    kind.name()
                ));
                assert_eq!(error.location, at(7, 27), "{error}");
                assert_eq!(
                    error.message,
                    format!(
                        "`controller.attestation.accept`: the attestation finding {} can never \
                         be accepted; the findings that can be accepted are `unknown-root`, \
                         `certificate-expired`, `test-declaration-signer`, \
                         `unknown-declaration-signer`",
                        kind.name()
                    )
                );
            }
        }

        #[test]
        fn unknown_kinds_are_refused_each_at_its_place() {
            let errors = errors(&format!(
                "{MINIMAL}[controller.attestation]\naccept = [\"Unknown-Root\", \"all\"]\n"
            ));
            assert_eq!(errors.len(), 2, "{errors:#?}");
            assert_eq!(errors[0].location, at(7, 11));
            assert!(
                errors[0].message.starts_with(
                    "`controller.attestation.accept`: unknown attestation finding \
                     \"Unknown-Root\"; the findings that can be accepted are `unknown-root`"
                ),
                "{}",
                errors[0]
            );
            assert_eq!(errors[1].location, at(7, 27));
            // Not a list of strings: the structure check says so.
            let error = single_error(&format!(
                "{MINIMAL}[controller.attestation]\naccept = \"unknown-root\"\n"
            ));
            assert!(
                error.message.contains("`controller.attestation.accept`"),
                "{error}"
            );
        }

        #[test]
        fn unknown_keys_are_refused() {
            for (text, key) in [
                ("[controller]\nmode = 1\n", "key `mode` in `[controller]`"),
                (
                    "[controller.attestation]\naccept_all = true\n",
                    "key `accept_all` in `[controller.attestation]`",
                ),
                (
                    "[controller.attestation.dcl]\nurl = \"https://example.org\"\n",
                    "key `url` in `[controller.attestation.dcl]`",
                ),
            ] {
                let error = single_error(&format!("{MINIMAL}{text}"));
                assert!(error.message.contains(key), "{error}");
                assert!(error.message.contains("unknown"), "{error}");
            }
        }

        #[test]
        fn the_refresh_period_is_a_number_with_a_unit_within_its_range() {
            for (text, seconds) in [
                ("1h", 3600),
                ("60m", 3600),
                ("30d", 2_592_000),
                ("2d", 172_800),
            ] {
                let config = attestation(&format!(
                    "[controller.attestation.dcl]\nrefresh = \"{text}\"\n"
                ));
                assert_eq!(config.dcl.refresh, Duration::from_secs(seconds), "{text}");
            }
            for text in [
                "59m", "0h", "31d", "24", "1 h", "daily", "24hours", "1s", "-1h",
            ] {
                let error = single_error(&format!(
                    "{MINIMAL}[controller.attestation.dcl]\nrefresh = \"{text}\"\n"
                ));
                assert_eq!(error.location, at(7, 11), "{text}");
                assert!(
                    error.message.starts_with(
                        "`controller.attestation.dcl.refresh` must be a whole number with a unit"
                    ),
                    "{error}"
                );
            }
            let error = single_error(&format!(
                "{MINIMAL}[controller.attestation.dcl]\nrefresh = 24\n"
            ));
            assert!(error.message.contains("must be a string"), "{error}");
        }

        #[test]
        fn the_test_ledger_is_a_switch_with_a_warning() {
            let loaded = loaded(&format!(
                "{MINIMAL}[controller.attestation.dcl]\ntestnet = true\n"
            ));
            let config = loaded.config.controller.clone().unwrap().attestation;
            assert!(config.dcl.enabled && config.dcl.testnet);
            let warnings = warnings(&loaded);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].starts_with(
                    "config.toml:7:11: warning: `controller.attestation.dcl.testnet` trusts the \
                     root certificates of the test ledger"
                ),
                "{warnings:?}"
            );

            // Without the ledger there is no test ledger either, and the file says so.
            let loaded = super::super::loaded(&format!(
                "{MINIMAL}[controller.attestation.dcl]\nenabled = false\ntestnet = true\n"
            ));
            let config = loaded.config.controller.clone().unwrap().attestation;
            assert!(!config.dcl.enabled && !config.dcl.testnet);
            let warnings = super::super::warnings(&loaded);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("has no effect"), "{warnings:?}");
        }

        #[test]
        fn a_relative_trust_directory_is_relative_to_the_file() {
            let text = format!("{MINIMAL}[controller.attestation]\ntrust_dir = \"paa\"\n");
            let source = ConfigSource {
                directory: Some(Path::new("/etc/matter-rs")),
                ..source(&text)
            };
            let config = load_with_build(&source, &environment(), &build())
                .unwrap()
                .config
                .controller
                .unwrap()
                .attestation;
            assert_eq!(config.trust_dir, Some(PathBuf::from("/etc/matter-rs/paa")));
        }

        fn updates(section: &str) -> UpdatesConfig {
            let loaded = loaded(&format!("{MINIMAL}{section}"));
            loaded.config.controller.clone().unwrap().updates
        }

        #[test]
        fn updates_are_looked_for_in_the_production_ledger_once_a_day_by_default() {
            let expected = UpdatesConfig {
                check: true,
                refresh: Duration::from_secs(24 * 60 * 60),
                testnet: false,
                ledger_url: None,
                dir: None,
                max_image_size: 256_000_000,
                max_cache_size: 512_000_000,
            };
            assert_eq!(UpdatesConfig::default(), expected);
            for text in ["[controller]\n", "[controller.updates]\n"] {
                let loaded = loaded(&format!("{MINIMAL}{text}"));
                assert_eq!(loaded.config.controller.clone().unwrap().updates, expected);
                assert!(warnings(&loaded).is_empty(), "{text}");
            }
        }

        #[test]
        fn the_whole_updates_table_is_read() {
            let text = format!(
                "{MINIMAL}[controller.updates]\ncheck = false\nrefresh = \"6h\"\n\
                 dir = \"updates\"\nmax_image_size = 8\nmax_cache_size = 8\n"
            );
            let source = ConfigSource {
                directory: Some(Path::new("/etc/matter-rs")),
                ..source(&text)
            };
            let loaded = load_with_build(&source, &environment(), &build()).unwrap();
            assert!(warnings(&loaded).is_empty());
            assert_eq!(
                loaded.config.controller.unwrap().updates,
                UpdatesConfig {
                    check: false,
                    refresh: Duration::from_secs(6 * 60 * 60),
                    testnet: false,
                    ledger_url: None,
                    // A relative folder is relative to the file.
                    dir: Some(PathBuf::from("/etc/matter-rs/updates")),
                    max_image_size: 8_000_000,
                    max_cache_size: 8_000_000,
                }
            );
            assert_eq!(
                updates("[controller.updates]\ndir = \"/srv/ota\"\n").dir,
                Some(PathBuf::from("/srv/ota"))
            );
        }

        #[test]
        fn a_test_ledger_is_asked_by_configuration_only_and_with_a_warning() {
            let loaded = loaded(&format!("{MINIMAL}[controller.updates]\ntestnet = true\n"));
            assert!(loaded.config.controller.clone().unwrap().updates.testnet);
            let warnings = warnings(&loaded);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("for development only"), "{warnings:?}");

            // A stand-in replaces the public ledgers, the test ledger included.
            let loaded = super::super::loaded(&format!(
                "{MINIMAL}[controller.updates]\ntestnet = true\n\
                 ledger_url = \"http://127.0.0.1:8099/\"\n"
            ));
            let config = loaded.config.controller.clone().unwrap().updates;
            assert_eq!(config.ledger_url.as_deref(), Some("http://127.0.0.1:8099"));
            assert!(!config.testnet);
            let warnings = super::super::warnings(&loaded);
            assert_eq!(warnings.len(), 2, "{warnings:?}");
            assert!(warnings.iter().any(|w| w.contains("set it for tests only")));
            assert!(warnings.iter().any(|w| w.contains("has no effect with")));

            // Without the check no ledger is asked, whatever else the table names.
            let loaded = super::super::loaded(&format!(
                "{MINIMAL}[controller.updates]\ncheck = false\ntestnet = true\n\
                 ledger_url = \"https://ledger.example\"\n"
            ));
            let config = loaded.config.controller.clone().unwrap().updates;
            assert!(!config.check && !config.testnet && config.ledger_url.is_none());
            let warnings = super::super::warnings(&loaded);
            assert_eq!(warnings.len(), 2, "{warnings:?}");
            assert!(warnings.iter().all(|w| w.contains("has no effect while")));
        }

        #[test]
        fn a_stand_in_for_the_ledger_is_https_or_on_the_loopback_interface() {
            for accepted in [
                "https://ledger.example",
                "https://ledger.example:8443/base",
                "http://127.0.0.1:8099",
                "http://localhost:8099",
                "http://[::1]:8099",
                "http://[::1]",
            ] {
                assert_eq!(
                    updates(&format!(
                        "[controller.updates]\nledger_url = \"{accepted}\"\n"
                    ))
                    .ledger_url
                    .as_deref(),
                    Some(accepted)
                );
            }
            for refused in [
                "http://ledger.example",
                "http://192.168.1.4:8099",
                "http://127.0.0.1.example.org",
                "http://[::1].example.org",
                "ftp://ledger.example",
                "ledger.example",
                "https://",
                "https://user:secret@ledger.example",
                "https://ledger.example/?x=1",
                "https://ledger.example/#x",
                "https://ledger.example/a b",
            ] {
                let errors = errors(&format!(
                    "{MINIMAL}[controller.updates]\nledger_url = \"{refused}\"\n"
                ));
                assert_eq!(errors.len(), 1, "{refused}: {errors:#?}");
                assert!(
                    errors[0]
                        .message
                        .starts_with("`controller.updates.ledger_url` "),
                    "{refused}: {errors:#?}"
                );
                // The message does not repeat the address, which may carry credentials.
                assert!(!errors[0].message.contains("secret"), "{errors:#?}");
            }
        }

        #[test]
        fn the_limits_and_the_period_of_updates_are_checked() {
            for (section, needle) in [
                ("refresh = \"5m\"\n", "`controller.updates.refresh` must be"),
                (
                    "refresh = \"31d\"\n",
                    "`controller.updates.refresh` must be",
                ),
                (
                    "refresh = \"daily\"\n",
                    "`controller.updates.refresh` must be",
                ),
                (
                    "max_image_size = 100\nmax_cache_size = 99\n",
                    "`controller.updates.max_cache_size` (99) must be at least",
                ),
                ("max_image_size = 0\n", "max_image_size"),
                ("max_image_size = 4097\n", "max_image_size"),
                ("max_cache_size = 0\n", "max_cache_size"),
                ("check = \"yes\"\n", "check"),
                ("folder = \"x\"\n", "folder"),
            ] {
                let errors = errors(&format!("{MINIMAL}[controller.updates]\n{section}"));
                assert!(
                    errors.iter().any(|error| error.message.contains(needle)),
                    "{section}: {errors:#?}"
                );
            }
        }

        #[test]
        fn errors_of_the_section_do_not_hide_others() {
            let errors = errors(
                "[node]\npasscode = 13572468\n[controller.attestation]\n\
                 accept = [\"nonce-mismatch\"]\n[controller.attestation.dcl]\nrefresh = \"x\"\n",
            );
            let messages: Vec<&str> = errors.iter().map(|e| e.message.as_str()).collect();
            assert_eq!(messages.len(), 3, "{messages:#?}");
            assert!(messages.iter().any(|m| m.contains("discriminator")));
            assert!(messages.iter().any(|m| m.contains("nonce-mismatch")));
            assert!(messages.iter().any(|m| m.contains("refresh")));
        }
    }
}

#[cfg(feature = "adapter-process")]
mod process {
    use std::path::Path;

    use matter_rs_adapter_process::SecretValue;
    use matter_rs_engine::Secret;

    use super::{MINIMAL, environment, errors, errors_with, loaded, warnings};
    use crate::adapters::AdapterConfig;
    use crate::load::ConfigSource;

    /// What makes a path absolute on this platform: Windows wants a drive.
    const ROOT: &str = if cfg!(windows) { "C:" } else { "" };

    fn process(loaded: &crate::load::Loaded, id: &str) -> matter_rs_adapter_process::Config {
        match &loaded.config.adapters[id] {
            AdapterConfig::Process(config) => config.clone(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_program_with_everything_loads() {
        let loaded = loaded(&format!(
            "{MINIMAL}[adapters.garden]\nkind = \"process\"\ncommand = \"{ROOT}/usr/bin/python3\"\n\
             args = [\"{ROOT}/opt/garden/adapter.py\", \"--port\", \"/dev/ttyUSB0\"]\n\
             cwd = \"{ROOT}/opt/garden\"\nenv = {{ LANG = \"C.UTF-8\" }}\n"
        ));
        let config = process(&loaded, "garden");
        assert_eq!(
            config.command,
            Path::new(&format!("{ROOT}/usr/bin/python3"))
        );
        assert_eq!(
            config.args,
            [
                format!("{ROOT}/opt/garden/adapter.py").as_str(),
                "--port",
                "/dev/ttyUSB0"
            ]
        );
        assert_eq!(
            config.cwd.as_deref(),
            Some(Path::new(&format!("{ROOT}/opt/garden")))
        );
        assert_eq!(
            config.env["LANG"],
            SecretValue::Plain(Secret::new("C.UTF-8".into()))
        );
        assert_eq!(loaded.config.adapters["garden"].kind(), "process");
        assert!(warnings(&loaded).is_empty(), "{:?}", warnings(&loaded));
    }

    #[test]
    fn the_program_alone_is_enough() {
        let loaded = loaded(&format!(
            "{MINIMAL}[adapters.lamp]\nkind = \"process\"\ncommand = \"{ROOT}/opt/lamp\"\n"
        ));
        let config = process(&loaded, "lamp");
        assert!(config.args.is_empty() && config.env.is_empty() && config.cwd.is_none());
    }

    #[test]
    fn the_rules_of_the_program_have_locations() {
        let text = format!(
            "{MINIMAL}[adapters.lamp]\nkind = \"process\"\ncommand = \"lamp.py\"\n\
             cwd = \"here\"\nenv = {{ \"A=B\" = \"x\" }}\n"
        );
        let messages: Vec<String> = errors(&text).iter().map(ToString::to_string).collect();
        assert_eq!(
            messages,
            [
                "config.toml:6:11: error: `adapters.lamp.command` must be an absolute path: \
                 nothing is searched for and no shell is involved",
                "config.toml:7:7: error: `adapters.lamp.cwd` must be an absolute path: nothing \
                 is searched for and no shell is involved",
                "config.toml:8:7: error: `adapters.lamp.env` has a variable whose name is empty \
                 or contains `=`",
            ]
        );
    }

    #[test]
    fn unknown_keys_and_a_missing_program_are_refused() {
        let unknown = errors(&format!(
            "{MINIMAL}[adapters.lamp]\nkind = \"process\"\ncommand = \"{ROOT}/opt/lamp\"\nshell = true\n"
        ));
        assert_eq!(unknown.len(), 1, "{unknown:#?}");
        assert!(unknown[0].message.contains("shell"), "{}", unknown[0]);
        let missing = errors(&format!("{MINIMAL}[adapters.lamp]\nkind = \"process\"\n"));
        assert_eq!(missing.len(), 1, "{missing:#?}");
        assert!(missing[0].message.contains("command"), "{}", missing[0]);
    }

    #[test]
    fn the_environment_is_resolved_and_never_echoed() {
        let text = format!(
            "{MINIMAL}[adapters.lamp]\nkind = \"process\"\ncommand = \"{ROOT}/opt/lamp\"\n\n\
             [adapters.lamp.env]\nPLAIN = \"written-here\"\nTOKEN = {{ env = \"LAMP_TOKEN\" }}\n\
             KEY = {{ file = \"key.txt\" }}\n"
        );
        let environment = environment()
            .with_var("LAMP_TOKEN", "from-env")
            .with_file("/etc/matter-rs/key.txt", " from-file\n");
        let source = ConfigSource {
            directory: Some(Path::new("/etc/matter-rs")),
            ..super::source(&text)
        };
        let loaded = super::load_with_build(&source, &environment, &super::build())
            .unwrap_or_else(|error| panic!("{error}"));
        let config = process(&loaded, "lamp");
        let value = |name: &str| config.env[name].plain().unwrap().expose().clone();
        assert_eq!(value("PLAIN"), "written-here");
        assert_eq!(value("TOKEN"), "from-env");
        assert_eq!(value("KEY"), "from-file");
        let debug = format!("{:?}", loaded.config);
        for secret in ["written-here", "from-env", "from-file"] {
            assert!(!debug.contains(secret), "{debug}");
        }

        let errors = errors_with(&text, &super::environment(), &super::build());
        let messages: Vec<String> = errors.iter().map(ToString::to_string).collect();
        assert_eq!(
            messages,
            [
                "config.toml:10:9: error: `adapters.lamp.env`: the environment variable \
                 `LAMP_TOKEN` is not set",
                "config.toml:11:7: error: `adapters.lamp.env`: the secret file `key.txt` cannot \
                 be read: file not found",
            ]
        );
    }

    #[test]
    fn a_value_from_a_file_is_held_to_the_bounds_and_not_repeated() {
        let text = format!(
            "{MINIMAL}[adapters.lamp]\nkind = \"process\"\ncommand = \"{ROOT}/opt/lamp\"\n\
             env = {{ KEY = {{ file = \"/key\" }} }}\n"
        );
        let environment = environment().with_file("/key", "SECRET\0SECRET");
        let errors = errors_with(&text, &environment, &super::build());
        assert_eq!(errors.len(), 1, "{errors:#?}");
        let message = errors[0].to_string();
        assert!(
            message.contains("variable `KEY`: the value contains a NUL character"),
            "{message}"
        );
        assert!(!message.contains("SECRET"), "{message}");
    }

    #[test]
    fn the_placeholder_is_no_value_of_the_environment() {
        let errors = errors(&format!(
            "{MINIMAL}[adapters.lamp]\nkind = \"process\"\ncommand = \"{ROOT}/opt/lamp\"\n\
             env = {{ TOKEN = \"<redacted>\" }}\n"
        ));
        assert_eq!(errors.len(), 1, "{errors:#?}");
        assert!(
            errors[0].message.contains("is the placeholder"),
            "{}",
            errors[0]
        );
    }

    /// The devices of a process adapter come from its program.
    #[cfg(feature = "role-bridge")]
    #[test]
    fn a_device_of_the_configuration_cannot_name_a_program() {
        let errors = errors(&format!(
            "{MINIMAL}[adapters.lamp]\nkind = \"process\"\ncommand = \"{ROOT}/opt/lamp\"\n\n\
             [devices.light]\nadapter = \"lamp\"\nname = \"Light\"\nkind = \"on-off-light\"\n\
             mapping = {{ source = \"x\" }}\n"
        ));
        assert_eq!(errors.len(), 1, "{errors:#?}");
        assert!(
            errors[0]
                .message
                .contains("whose devices come from its program and not from the configuration"),
            "{}",
            errors[0]
        );
    }
}

mod thread {
    use super::*;

    #[test]
    fn section_without_the_feature_is_refused_by_its_name() {
        let without = Build {
            thread: false,
            ..build()
        };
        for section in [
            "[thread]\n",
            "[thread]\nenabled = false\n",
            "[thread]\nx = 1\n",
        ] {
            let errors = errors_with(&format!("{MINIMAL}{section}"), &environment(), &without);
            assert_eq!(errors.len(), 1, "{errors:#?}");
            assert_eq!(errors[0].location, at(4, 2));
            assert_eq!(
                errors[0].message,
                "the `[thread]` section needs the Cargo feature `thread`, which is not compiled \
                 into this build"
            );
        }
        load_with_build(&source(MINIMAL), &environment(), &without).unwrap();
    }

    #[cfg(feature = "thread")]
    mod with_the_feature {
        use super::super::*;

        const CONTROLLER: &str = "mode = \"controller\"\n[node]\npasscode = 13572468\n\
                                  discriminator = 3840\n[bridge]\n";

        #[test]
        fn the_section_switches_thread_networks_on() {
            let none = loaded(CONTROLLER);
            assert!(!none.config.thread);
            assert!(!none.sections.contains(&String::from("thread")));
            let on = loaded(&format!("{CONTROLLER}[thread]\n"));
            assert!(on.config.thread);
            assert!(on.sections.contains(&String::from("thread")));
            assert!(warnings(&on).is_empty());
            assert!(
                loaded(&format!("{CONTROLLER}[thread]\nenabled = true\n"))
                    .config
                    .thread
            );
            let off = loaded(&format!("{CONTROLLER}[thread]\nenabled = false\n"));
            assert!(!off.config.thread);
        }

        #[test]
        fn what_the_section_does_not_have_is_refused() {
            for bad in ["enabled = 1", "dataset = \"0e08\"", "network = \"home\""] {
                let errors = errors(&format!("{CONTROLLER}[thread]\n{bad}\n"));
                assert_eq!(errors.len(), 1, "{bad}: {errors:#?}");
            }
        }

        #[test]
        fn thread_in_bridge_mode_is_a_warning() {
            let loaded = loaded(&format!("{MINIMAL}[thread]\n"));
            let warnings = warnings(&loaded);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].contains("has no effect in bridge mode"),
                "{warnings:?}"
            );
            let off = super::super::loaded(&format!("{MINIMAL}[thread]\nenabled = false\n"));
            assert!(super::super::warnings(&off).is_empty());
        }

        #[test]
        fn the_radio_without_its_feature_is_refused_by_its_name() {
            let without = Build {
                thread_radio: false,
                ..build()
            };
            for table in [
                "[thread.radio]\ndevice = \"/dev/ttyACM0\"\n",
                "[thread.radio]\nenabled = false\ndevice = \"/dev/ttyACM0\"\n",
            ] {
                let errors = errors_with(
                    &format!("{CONTROLLER}[thread]\n{table}"),
                    &environment(),
                    &without,
                );
                assert_eq!(errors.len(), 1, "{errors:#?}");
                assert_eq!(
                    errors[0].message,
                    "`[thread.radio]` needs the Cargo feature `thread-radio`, which is not \
                     compiled into this build"
                );
            }
            // Thread networks without a radio load as before.
            load_with_build(
                &source(&format!("{CONTROLLER}[thread]\n")),
                &environment(),
                &without,
            )
            .unwrap();
        }
    }

    #[cfg(feature = "thread-radio")]
    mod radio {
        use super::super::*;
        use crate::{RadioSettings, thread_radio_from_text};

        const CONTROLLER: &str = "mode = \"controller\"\n[node]\npasscode = 13572468\n\
                                  discriminator = 3840\n[bridge]\n";

        fn radio(table: &str) -> Option<RadioSettings> {
            let loaded = loaded(&format!("{CONTROLLER}[thread]\n[thread.radio]\n{table}"));
            assert!(warnings(&loaded).is_empty(), "{:?}", warnings(&loaded));
            loaded.config.thread_radio
        }

        #[test]
        fn the_table_names_the_radio_with_its_defaults() {
            assert_eq!(loaded(CONTROLLER).config.thread_radio, None);
            assert_eq!(
                loaded(&format!("{CONTROLLER}[thread]\n"))
                    .config
                    .thread_radio,
                None
            );
            let defaults = radio("device = \"/dev/ttyACM0\"\n").expect("a radio");
            assert_eq!(
                defaults,
                RadioSettings {
                    device: String::from("/dev/ttyACM0"),
                    baudrate: 460_800,
                    flow_control: false,
                    interface: String::from("wpan0"),
                    backbone: None,
                    forwarding: true,
                }
            );
            assert_eq!(defaults.baudrate, matter_rs_thread_radio::DEFAULT_BAUDRATE);
            assert_eq!(
                defaults.interface,
                matter_rs_thread_radio::DEFAULT_INTERFACE
            );
            let all = radio(
                "device = \"/dev/serial/by-id/usb-Example_Stick-if00\"\nbaudrate = 115200\n\
                 flow_control = true\ninterface = \"thread0\"\nbackbone = \"eth0\"\n\
                 forwarding = false\n",
            );
            assert_eq!(
                all,
                Some(RadioSettings {
                    device: String::from("/dev/serial/by-id/usb-Example_Stick-if00"),
                    baudrate: 115_200,
                    flow_control: true,
                    interface: String::from("thread0"),
                    backbone: Some(String::from("eth0")),
                    forwarding: false,
                })
            );
        }

        #[test]
        fn a_radio_or_thread_that_is_switched_off_is_no_radio() {
            assert_eq!(radio("enabled = false\ndevice = \"/dev/ttyACM0\"\n"), None);
            let off = loaded(&format!(
                "{CONTROLLER}[thread]\nenabled = false\n[thread.radio]\ndevice = \"/dev/ttyACM0\"\n"
            ));
            assert_eq!(off.config.thread_radio, None);
        }

        #[test]
        fn what_is_no_radio_is_refused_by_its_key() {
            for (table, key) in [
                ("", "device"),
                ("device = \"ttyACM0\"\n", "device"),
                ("device = \"/etc/passwd\"\n", "device"),
                ("device = \"/dev/../etc/passwd\"\n", "device"),
                ("device = \"/dev/ttyACM0?forkpty-arg=1\"\n", "device"),
                ("device = \"spinel+hdlc+forkpty:///bin/sh\"\n", "device"),
                ("device = 7\n", "device"),
                ("device = \"/dev/ttyACM0\"\nbaudrate = 460801\n", "baudrate"),
                (
                    "device = \"/dev/ttyACM0\"\nbaudrate = \"fast\"\n",
                    "baudrate",
                ),
                (
                    "device = \"/dev/ttyACM0\"\ninterface = \"Wpan-0\"\n",
                    "interface",
                ),
                (
                    "device = \"/dev/ttyACM0\"\nbackbone = \"eth 0\"\n",
                    "backbone",
                ),
                (
                    "device = \"/dev/ttyACM0\"\nbackbone = \"wpan0\"\n",
                    "interface",
                ),
                ("device = \"/dev/ttyACM0\"\ndataset = \"0e08\"\n", "dataset"),
                (
                    "device = \"/dev/ttyACM0\"\nnetwork_key = \"00\"\n",
                    "network_key",
                ),
            ] {
                let errors = errors(&format!("{CONTROLLER}[thread]\n[thread.radio]\n{table}"));
                assert_eq!(errors.len(), 1, "{table}: {errors:#?}");
                assert!(
                    errors[0].message.contains(key),
                    "{table}: {}",
                    errors[0].message
                );
            }
        }

        #[test]
        fn the_radio_in_bridge_mode_is_a_warning() {
            let loaded = loaded(&format!(
                "{MINIMAL}[thread]\n[thread.radio]\ndevice = \"/dev/ttyACM0\"\n"
            ));
            let warnings = warnings(&loaded);
            assert!(
                warnings
                    .iter()
                    .any(|warning| warning.contains("does not use `[thread.radio]` in bridge mode")),
                "{warnings:?}"
            );
        }

        #[test]
        fn the_unit_of_the_agent_reads_the_table_alone() {
            let radio = "[thread.radio]\ndevice = \"/dev/ttyUSB0\"\nbackbone = \"end0\"\n";
            // A secret from the environment of the service, a section this function does
            // not know and a value that is wrong elsewhere do not keep the agent from
            // starting.
            let file = format!(
                "mode = \"elsewhere\"\n[node]\npasscode = {{ env = \"NOT_SET_HERE\" }}\n\
                 [adapters.mqtt]\nkind = 7\n{radio}[something]\nnew = true\n"
            );
            let settings = thread_radio_from_text(&file)
                .expect("a readable file")
                .expect("a radio");
            assert_eq!(settings.device, "/dev/ttyUSB0");
            assert_eq!(settings.backbone.as_deref(), Some("end0"));
            assert_eq!(settings.baudrate, 460_800);

            assert_eq!(thread_radio_from_text(""), Ok(None));
            assert_eq!(thread_radio_from_text("[thread]\n"), Ok(None));
            assert_eq!(
                thread_radio_from_text(&format!("[thread]\nenabled = false\n{radio}")),
                Ok(None)
            );
            assert_eq!(
                thread_radio_from_text(
                    "[thread.radio]\nenabled = false\ndevice = \"/dev/ttyUSB0\"\n"
                ),
                Ok(None)
            );
            for bad in [
                "[thread.radio]\ndevice = \"/bin/sh\"\n",
                "[thread.radio]\ndevice = \"/dev/ttyUSB0\"\nbaudrate = 1\n",
                "[thread.radio]\n",
                "[thread.radio]\ndevice = \"/dev/ttyUSB0\"\nprogram = \"/bin/sh\"\n",
                "[thread\n",
                "\u{0}",
            ] {
                let error = thread_radio_from_text(bad).expect_err(bad);
                // What it says names keys and rules, never what the file holds.
                assert!(!error.contains("/bin/sh"), "{error}");
                assert!(!error.contains('\n'), "{error}");
            }
        }
    }
}

mod bluetooth {
    use super::*;

    /// A build without Bluetooth, whatever the features of this test build are.
    fn without_ble() -> Build {
        Build {
            ble: false,
            ble_proxy: false,
            ..build()
        }
    }

    #[test]
    fn section_without_the_feature_is_refused_by_its_name() {
        for section in [
            "[bluetooth]\n",
            "[bluetooth]\nenabled = false\n",
            "[bluetooth]\nadapter = 7\nx = 1\n",
            "[bluetooth]\nadvertise = true\n",
        ] {
            let errors = errors_with(
                &format!("{MINIMAL}{section}"),
                &environment(),
                &without_ble(),
            );
            assert_eq!(errors.len(), 1, "{errors:#?}");
            assert_eq!(errors[0].location, at(4, 2));
            assert_eq!(
                errors[0].message,
                "the `[bluetooth]` section needs the Cargo feature `ble` or `ble-proxy`, neither \
                 of which is compiled into this build"
            );
        }
        load_with_build(&source(MINIMAL), &environment(), &without_ble()).unwrap();
    }

    #[cfg(feature = "role-controller")]
    #[test]
    fn default_network_without_the_feature_is_refused_by_its_name() {
        let text = format!(
            "mode = \"controller\"\n{MINIMAL}[bridge]\n[controller.wifi]\nssid = \"home\"\n\
             password = \"a-password-of-the-test\"\n"
        );
        let errors = errors_with(&text, &environment(), &without_ble());
        assert_eq!(errors.len(), 1, "{errors:#?}");
        assert_eq!(
            errors[0].message,
            "`[controller.wifi]` needs the Cargo feature `ble` or `ble-proxy`, neither of which \
             is compiled into this build"
        );
        assert!(!errors[0].to_string().contains("a-password-of-the-test"));
    }

    #[cfg(feature = "bluetooth")]
    mod with_the_feature {
        use super::*;
        use crate::{BluetoothConfig, BluetoothProxyConfig, HostWifiBackend, WifiConfig};

        const CONTROLLER: &str = "mode = \"controller\"\n[node]\npasscode = 13572468\n\
                                  discriminator = 3840\n[bridge]\n";

        #[test]
        fn no_section_is_no_bluetooth() {
            let loaded = loaded(CONTROLLER);
            assert_eq!(loaded.config.bluetooth, None);
            assert!(!loaded.sections.contains(&String::from("bluetooth")));
        }

        #[test]
        fn the_section_switches_bluetooth_on_with_the_first_adapter() {
            let loaded = loaded(&format!("{CONTROLLER}[bluetooth]\n"));
            assert_eq!(
                loaded.config.bluetooth,
                Some(BluetoothConfig {
                    enabled: true,
                    adapter: None,
                    advertise: false,
                    host_wifi: HostWifiBackend::Off,
                    proxy: None,
                })
            );
            assert!(warnings(&loaded).is_empty(), "{:?}", warnings(&loaded));
            assert!(loaded.sections.contains(&String::from("bluetooth")));
        }

        #[test]
        fn the_whole_section_is_read() {
            let loaded = loaded(&format!(
                "{CONTROLLER}[bluetooth]\nenabled = false\nadapter = \"hci1\"\n"
            ));
            assert_eq!(
                loaded.config.bluetooth,
                Some(BluetoothConfig {
                    enabled: false,
                    adapter: Some(String::from("hci1")),
                    advertise: false,
                    host_wifi: HostWifiBackend::Off,
                    proxy: None,
                })
            );
        }

        #[test]
        fn an_adapter_name_is_a_name() {
            for bad in [
                "\"\"",
                "\"hci 0\"",
                "\"/org/bluez/hci0\"",
                "\"hci0\\n\"",
                "0",
            ] {
                let errors = errors(&format!("{CONTROLLER}[bluetooth]\nadapter = {bad}\n"));
                assert_eq!(errors.len(), 1, "{bad}: {errors:#?}");
                assert!(
                    errors[0].message.contains("bluetooth.adapter"),
                    "{bad}: {}",
                    errors[0]
                );
            }
            let errors = errors(&format!("{CONTROLLER}[bluetooth]\nadaptor = \"hci0\"\n"));
            assert_eq!(errors.len(), 1, "{errors:#?}");
            assert!(errors[0].message.contains("unknown key `adaptor`"));
        }

        #[test]
        fn bluetooth_in_bridge_mode_is_a_warning() {
            let loaded = loaded(&format!("{MINIMAL}[bluetooth]\n"));
            let warnings = warnings(&loaded);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].contains("has no effect in bridge mode"),
                "{warnings:?}"
            );
            // Switched off, it says nothing.
            let loaded = super::loaded(&format!("{MINIMAL}[bluetooth]\nenabled = false\n"));
            assert!(super::warnings(&loaded).is_empty());
        }

        /// The node advertises itself where the file says so, in bridge mode and in
        /// controller mode, and nowhere by default.
        #[test]
        fn advertising_is_off_unless_the_file_asks_for_it() {
            let advertise = |text: &str| {
                let loaded = loaded(text);
                assert!(
                    warnings(&loaded)
                        .iter()
                        .all(|said| said.contains(NO_NETWORK)),
                    "{:?}",
                    warnings(&loaded)
                );
                loaded
                    .config
                    .bluetooth
                    .expect("the section is present")
                    .advertise
            };
            for mode in [MINIMAL, CONTROLLER] {
                assert!(advertise(&format!("{mode}[bluetooth]\nadvertise = true\n")));
                assert!(advertise(&format!(
                    "{mode}[bluetooth]\nadapter = \"hci1\"\nadvertise = true\n"
                )));
                // Switched off as a whole, nothing advertises.
                assert!(!advertise(&format!(
                    "{mode}[bluetooth]\nenabled = false\nadvertise = true\n"
                )));
            }
            assert!(!advertise(&format!("{CONTROLLER}[bluetooth]\n")));
            assert!(!advertise(&format!(
                "{CONTROLLER}[bluetooth]\nadvertise = false\n"
            )));
            // In bridge mode a section that advertises nothing still does nothing.
            let loaded = loaded(&format!("{MINIMAL}[bluetooth]\nadvertise = false\n"));
            let warnings = warnings(&loaded);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("advertise = true"), "{warnings:?}");
        }

        /// The Wi-Fi of the machine is set up where the file says so and the node
        /// advertises, with the backend it names, and by default it is left alone.
        #[test]
        fn the_wifi_of_the_machine_is_left_alone_unless_the_file_asks_for_it() {
            let host_wifi = |text: &str| {
                let loaded = loaded(text);
                assert!(
                    warnings(&loaded)
                        .iter()
                        .all(|said| said.contains(NO_NETWORK)),
                    "{:?}",
                    warnings(&loaded)
                );
                loaded
                    .config
                    .bluetooth
                    .expect("the section is present")
                    .host_wifi
            };
            for mode in [MINIMAL, CONTROLLER] {
                let section = format!("{mode}[bluetooth]\nadvertise = true\n");
                assert_eq!(host_wifi(&section), HostWifiBackend::Off);
                for (value, backend) in [
                    ("off", HostWifiBackend::Off),
                    ("auto", HostWifiBackend::Auto),
                    ("network-manager", HostWifiBackend::NetworkManager),
                    ("wpa-supplicant", HostWifiBackend::WpaSupplicant),
                ] {
                    assert_eq!(
                        host_wifi(&format!("{section}host_wifi = \"{value}\"\n")),
                        backend
                    );
                    assert_eq!(backend.name(), value);
                }
                // Switched off as a whole, nothing is set up, and nothing is said.
                assert_eq!(
                    host_wifi(&format!(
                        "{mode}[bluetooth]\nenabled = false\nadvertise = true\n\
                         host_wifi = \"auto\"\n"
                    )),
                    HostWifiBackend::Off
                );
            }
        }

        /// What the file is told about a node that advertises and offers no network.
        const NO_NETWORK: &str = "`bluetooth.advertise` without `bluetooth.host_wifi`";

        /// A node that advertises and does not set up the Wi-Fi of its machine is accepted,
        /// and the file is told what that leads to: a commissioner that finds the node by
        /// radio gives up. A node that sets it up, and one that does not advertise, hear
        /// nothing.
        #[test]
        fn advertising_without_a_network_to_offer_is_a_warning() {
            for mode in [MINIMAL, CONTROLLER] {
                for unset in ["", "host_wifi = \"off\"\n"] {
                    let loaded = loaded(&format!("{mode}[bluetooth]\nadvertise = true\n{unset}"));
                    let warnings = warnings(&loaded);
                    assert_eq!(warnings.len(), 1, "{warnings:?}");
                    assert!(warnings[0].contains(NO_NETWORK), "{warnings:?}");
                    assert!(warnings[0].contains("gives up"), "{warnings:?}");
                    assert!(warnings[0].contains("Set `host_wifi`"), "{warnings:?}");
                    assert!(loaded.config.bluetooth.is_some_and(|b| b.advertise));
                }
                for quiet in [
                    "advertise = true\nhost_wifi = \"auto\"\n",
                    "advertise = true\nhost_wifi = \"network-manager\"\n",
                    "enabled = false\nadvertise = true\n",
                ] {
                    let loaded = loaded(&format!("{mode}[bluetooth]\n{quiet}"));
                    assert!(
                        warnings(&loaded).is_empty(),
                        "{quiet}: {:?}",
                        warnings(&loaded)
                    );
                }
            }
        }

        /// A node that does not advertise is reached by no commissioner that could name a
        /// network: the setting does nothing, and the file is told.
        #[test]
        fn setting_up_wifi_without_advertising_is_a_warning() {
            let loaded = loaded(&format!(
                "{CONTROLLER}[bluetooth]\nhost_wifi = \"network-manager\"\n"
            ));
            let warnings = warnings(&loaded);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0]
                    .contains("`bluetooth.host_wifi` has no effect without `advertise = true`"),
                "{warnings:?}"
            );
            assert_eq!(
                loaded.config.bluetooth.expect("the section").host_wifi,
                HostWifiBackend::Off
            );
            // Asked not to, there is nothing to say.
            let quiet = super::loaded(&format!("{CONTROLLER}[bluetooth]\nhost_wifi = \"off\"\n"));
            assert!(super::warnings(&quiet).is_empty());
        }

        /// What is no backend is refused with the backends there are, and so is a value
        /// that is no text.
        #[test]
        fn a_backend_is_one_of_those_there_are() {
            for bad in [
                "\"\"",
                "\"wpa\"",
                "\"Auto\"",
                "\"network_manager\"",
                "true",
                "1",
            ] {
                let errors = errors(&format!(
                    "{CONTROLLER}[bluetooth]\nadvertise = true\nhost_wifi = {bad}\n"
                ));
                assert_eq!(errors.len(), 1, "{bad}: {errors:#?}");
                assert_eq!(errors[0].location, at(8, 13), "{bad}");
                assert!(
                    errors[0].message.contains("host_wifi"),
                    "{bad}: {}",
                    errors[0]
                );
            }
            let errors = errors(&format!(
                "{CONTROLLER}[bluetooth]\nadvertise = true\nhost_wifi = \"wpa\"\n"
            ));
            for backend in ["off", "auto", "network-manager", "wpa-supplicant"] {
                assert!(errors[0].message.contains(backend), "{}", errors[0]);
            }
        }

        /// A build that cannot set up Wi-Fi says so for every backend, whether or not the
        /// node advertises, and takes `"off"`.
        #[test]
        fn setting_up_wifi_without_the_feature_is_refused_by_its_name() {
            let without = Build {
                host_wifi: false,
                ..build()
            };
            for (advertise, value) in [
                (true, "auto"),
                (true, "network-manager"),
                (true, "wpa-supplicant"),
                (false, "auto"),
            ] {
                let text = format!(
                    "{CONTROLLER}[bluetooth]\nadvertise = {advertise}\nhost_wifi = \"{value}\"\n"
                );
                let errors = errors_with(&text, &environment(), &without);
                assert_eq!(errors.len(), 1, "{errors:#?}");
                assert_eq!(errors[0].location, at(8, 13));
                assert_eq!(
                    errors[0].message,
                    "`bluetooth.host_wifi` sets up the Wi-Fi of this machine, which needs the \
                     Cargo feature `host-wifi`, not compiled into this build"
                );
            }
            let text = format!("{CONTROLLER}[bluetooth]\nadvertise = true\nhost_wifi = \"off\"\n");
            let loaded = load_with_build(&source(&text), &environment(), &without).unwrap();
            assert_eq!(
                loaded.config.bluetooth.expect("the section").host_wifi,
                HostWifiBackend::Off
            );
        }

        /// A lent radio serves the controller only: beside a node that advertises in bridge
        /// mode it is named as doing nothing.
        #[test]
        fn a_lent_radio_beside_advertising_in_bridge_mode_is_a_warning() {
            let management = "[management]\nenabled = true\n";
            let text = |mode: &str| {
                format!(
                    "{mode}[bluetooth]\nadvertise = true\nhost_wifi = \"auto\"\n\
                     [bluetooth.proxy]\n{management}"
                )
            };
            let bridge = loaded(&text(MINIMAL));
            let warnings = warnings(&bridge);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].contains("`[bluetooth.proxy]` has no effect in bridge mode"),
                "{warnings:?}"
            );
            assert!(bridge.config.bluetooth.is_some_and(|b| b.advertise));
            let controller = loaded(&text(CONTROLLER));
            assert!(super::warnings(&controller).is_empty());
        }

        #[test]
        fn advertising_is_a_switch() {
            for bad in ["\"yes\"", "1", "\"hci0\"", "[true]"] {
                let errors = errors(&format!("{CONTROLLER}[bluetooth]\nadvertise = {bad}\n"));
                assert_eq!(errors.len(), 1, "{bad}: {errors:#?}");
                assert!(
                    errors[0].message.contains("bluetooth.advertise")
                        || errors[0].message.contains("advertise"),
                    "{bad}: {}",
                    errors[0]
                );
            }
            let errors = errors(&format!("{CONTROLLER}[bluetooth]\nadvertize = true\n"));
            assert_eq!(errors.len(), 1, "{errors:#?}");
            assert!(errors[0].message.contains("unknown key `advertize`"));
        }

        const MANAGEMENT: &str = "[management]\nenabled = true\n";

        /// A build that has only the one radio or only the other.
        fn only(ble: bool) -> Build {
            Build {
                ble,
                ble_proxy: !ble,
                ..build()
            }
        }

        #[test]
        fn lent_radios_are_accepted_by_their_table() {
            let proxy = |text: &str| {
                loaded(&format!("{CONTROLLER}[bluetooth]\n{text}{MANAGEMENT}"))
                    .config
                    .bluetooth
                    .expect("the section is present")
                    .proxy
            };
            assert_eq!(proxy(""), None);
            assert_eq!(
                proxy("[bluetooth.proxy]\n"),
                Some(BluetoothProxyConfig { url: None })
            );
            assert_eq!(proxy("[bluetooth.proxy]\nenabled = false\n"), None);
            // The address is kept without the slash the path begins with.
            for url in [
                "wss://matter.example:8443/lab",
                "wss://matter.example:8443/lab/",
            ] {
                assert_eq!(
                    proxy(&format!("[bluetooth.proxy]\nurl = \"{url}\"\n")),
                    Some(BluetoothProxyConfig {
                        url: Some(String::from("wss://matter.example:8443/lab"))
                    })
                );
            }
            let loaded = loaded(&format!(
                "{CONTROLLER}[bluetooth]\n[bluetooth.proxy]\n{MANAGEMENT}"
            ));
            assert!(warnings(&loaded).is_empty(), "{:?}", warnings(&loaded));
        }

        #[test]
        fn the_address_of_lent_radios_is_an_address() {
            for bad in [
                "\"\"",
                "\"matter.example\"",
                "\"https://matter.example\"",
                "\"wss://matter.example/?secret=1\"",
                "\"wss://someone:word@matter.example\"",
                "7",
            ] {
                let errors = errors(&format!(
                    "{CONTROLLER}[bluetooth]\n[bluetooth.proxy]\nurl = {bad}\n{MANAGEMENT}"
                ));
                assert_eq!(errors.len(), 1, "{bad}: {errors:#?}");
                assert!(
                    errors[0].message.contains("bluetooth.proxy.url"),
                    "{bad}: {}",
                    errors[0]
                );
            }
            let errors = errors(&format!(
                "{CONTROLLER}[bluetooth]\n[bluetooth.proxy]\nsecret = \"x\"\n{MANAGEMENT}"
            ));
            assert_eq!(errors.len(), 1, "{errors:#?}");
            assert!(errors[0].message.contains("unknown key `secret`"));
        }

        #[test]
        fn lent_radios_need_the_management_api() {
            for management in ["", "[management]\n", "[management]\nenabled = false\n"] {
                let errors = errors(&format!(
                    "{CONTROLLER}[bluetooth]\n[bluetooth.proxy]\n{management}"
                ));
                assert_eq!(errors.len(), 1, "{management:?}: {errors:#?}");
                assert_eq!(
                    errors[0].message,
                    "`[bluetooth.proxy]` is served by the management API, which is not \
                     switched on: add a `[management]` section with `enabled = true`"
                );
            }
            // A table that accepts nobody, or a radio that is off, needs nothing.
            for section in [
                "[bluetooth]\n[bluetooth.proxy]\nenabled = false\n",
                "[bluetooth]\nenabled = false\n[bluetooth.proxy]\n",
            ] {
                loaded(&format!("{CONTROLLER}{section}"));
            }
        }

        #[test]
        fn each_radio_is_refused_by_the_name_of_its_feature() {
            let load = |text: &str, build: &Build| {
                let text = format!("{CONTROLLER}{text}{MANAGEMENT}");
                load_with_build(&source(&text), &environment(), build)
            };
            // Only the radio of the machine: the table of lent ones is refused.
            let errors = errors_with(
                &format!("{CONTROLLER}[bluetooth]\n[bluetooth.proxy]\nx = 1\n{MANAGEMENT}"),
                &environment(),
                &only(true),
            );
            assert!(
                errors.iter().any(|error| error.message
                    == "`[bluetooth.proxy]` needs the Cargo feature `ble-proxy`, which is not \
                        compiled into this build"),
                "{errors:#?}"
            );
            load("[bluetooth]\nadapter = \"hci0\"\n", &only(true)).unwrap();
            // Only lent radios: the adapter is refused, and the section alone does nothing.
            let errors = errors_with(
                &format!(
                    "{CONTROLLER}[bluetooth]\nadapter = \"hci0\"\n[bluetooth.proxy]\n{MANAGEMENT}"
                ),
                &environment(),
                &only(false),
            );
            assert_eq!(errors.len(), 1, "{errors:#?}");
            assert_eq!(
                errors[0].message,
                "`bluetooth.adapter` names a radio of this machine, which needs the Cargo \
                 feature `ble`, not compiled into this build"
            );
            // Nor does a lent radio advertise the node: asked for, it is refused by name,
            // switched on or not; not asked for, the key is known.
            for section in [
                "[bluetooth]\nadvertise = true\n[bluetooth.proxy]\n",
                "[bluetooth]\nenabled = false\nadvertise = true\n[bluetooth.proxy]\n",
            ] {
                let errors = errors_with(
                    &format!("{CONTROLLER}{section}{MANAGEMENT}"),
                    &environment(),
                    &only(false),
                );
                assert_eq!(errors.len(), 1, "{errors:#?}");
                assert_eq!(
                    errors[0].message,
                    "`bluetooth.advertise` advertises with a radio of this machine, which \
                     needs the Cargo feature `ble`, not compiled into this build; a radio \
                     another machine lends (`[bluetooth.proxy]`) does not advertise"
                );
            }
            load(
                "[bluetooth]\nadvertise = false\n[bluetooth.proxy]\n",
                &only(false),
            )
            .unwrap();
            let advertising = load("[bluetooth]\nadvertise = true\n", &only(true)).unwrap();
            assert!(
                advertising
                    .config
                    .bluetooth
                    .is_some_and(|bluetooth| bluetooth.advertise)
            );
            let lent = load("[bluetooth]\n[bluetooth.proxy]\n", &only(false)).unwrap();
            assert!(warnings(&lent).is_empty(), "{:?}", warnings(&lent));
            for section in [
                "[bluetooth]\n",
                "[bluetooth]\n[bluetooth.proxy]\nenabled = false\n",
            ] {
                let alone = load(section, &only(false)).unwrap();
                let warnings = warnings(&alone);
                assert_eq!(warnings.len(), 1, "{warnings:?}");
                assert!(
                    warnings[0].contains("this build has no radio of its own"),
                    "{warnings:?}"
                );
            }
            // The default network is known with either radio.
            let network = "[bluetooth]\n[bluetooth.proxy]\n[controller.wifi]\nssid = \"home\"\n\
                           password = \"a-password-of-the-test\"\n";
            let loaded = load(network, &only(false)).unwrap();
            assert!(warnings(&loaded).is_empty(), "{:?}", warnings(&loaded));
        }

        fn wifi(text: &str, environment: &FakeEnvironment) -> Option<WifiConfig> {
            let text = format!("{CONTROLLER}[bluetooth]\n{text}");
            match load_with_build(&source(&text), environment, &build()) {
                Ok(loaded) => {
                    assert!(warnings(&loaded).is_empty(), "{:?}", warnings(&loaded));
                    loaded.config.controller.and_then(|c| c.wifi)
                }
                Err(error) => panic!("unexpected error: {error}"),
            }
        }

        #[test]
        fn the_default_network_is_read_with_its_password_from_all_three_sources() {
            let environment = environment()
                .with_var("WIFI_PASSWORD", " from-the-environment \n")
                .with_file("/run/secrets/wifi", "from-a-file\n");
            assert_eq!(wifi("", &environment), None);
            for (password, expected) in [
                ("\"written in place \"", "written in place "),
                ("{ env = \"WIFI_PASSWORD\" }", "from-the-environment"),
                ("{ file = \"/run/secrets/wifi\" }", "from-a-file"),
            ] {
                let network = wifi(
                    &format!("[controller.wifi]\nssid = \"home net\"\npassword = {password}\n"),
                    &environment,
                )
                .expect("the table is present");
                assert_eq!(network.ssid, "home net");
                assert_eq!(network.password.expose(), expected, "{password}");
            }
            // An open network has no password.
            let open = wifi("[controller.wifi]\nssid = \"open\"\n", &environment).unwrap();
            assert_eq!(open.password.expose(), "");
        }

        #[test]
        fn a_network_no_device_could_take_is_refused_without_naming_it() {
            let long_name = "n".repeat(33);
            // 32 characters, which the structure check lets pass, and more than 32 bytes.
            let wide_name = "ä".repeat(17);
            let long_password = "p".repeat(65);
            for (table, key) in [
                (String::from("ssid = \"\"\n"), "ssid"),
                (format!("ssid = \"{long_name}\"\n"), "ssid"),
                (format!("ssid = \"{wide_name}\"\n"), "ssid"),
                (
                    format!("ssid = \"home\"\npassword = \"{long_password}\"\n"),
                    "password",
                ),
                (String::from("password = \"x\"\n"), "ssid"),
                (
                    String::from("ssid = \"home\"\npassword = { env = \"NOT_SET\" }\n"),
                    "NOT_SET",
                ),
            ] {
                let errors = errors(&format!(
                    "{CONTROLLER}[bluetooth]\n[controller.wifi]\n{table}"
                ));
                assert_eq!(errors.len(), 1, "{table}: {errors:#?}");
                let message = errors[0].to_string();
                assert!(message.contains(key), "{table}: {message}");
                for secret in [&long_name, &wide_name, &long_password] {
                    assert!(!message.contains(secret.as_str()), "{message}");
                }
            }
        }

        #[test]
        fn a_password_in_a_file_others_can_read_is_a_warning() {
            let text = format!(
                "{CONTROLLER}[bluetooth]\n[controller.wifi]\nssid = \"home\"\n\
                 password = \"the-password-in-place\"\n"
            );
            let source = ConfigSource {
                mode: Some(0o644),
                ..source(&text)
            };
            let loaded = load_with_build(&source, &environment(), &build()).unwrap();
            let warnings: Vec<String> = warnings(&loaded)
                .into_iter()
                .filter(|warning| warning.contains("controller.wifi.password"))
                .collect();
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(!warnings[0].contains("the-password-in-place"));
        }

        #[test]
        fn a_default_network_without_bluetooth_is_a_warning() {
            for bluetooth in ["", "[bluetooth]\nenabled = false\n"] {
                let loaded = loaded(&format!(
                    "{CONTROLLER}{bluetooth}[controller.wifi]\nssid = \"home\"\n"
                ));
                let warnings = warnings(&loaded);
                assert_eq!(warnings.len(), 1, "{warnings:?}");
                assert!(
                    warnings[0].contains("Bluetooth is not switched on"),
                    "{warnings:?}"
                );
            }
        }

        #[test]
        fn debug_output_shows_neither_the_name_nor_the_password() {
            let loaded = loaded(&format!(
                "{CONTROLLER}[bluetooth]\n[controller.wifi]\nssid = \"the-name-of-home\"\n\
                 password = \"the-password-of-home\"\n"
            ));
            let output = format!("{:?}", loaded.config);
            assert!(!output.contains("the-name-of-home"), "{output}");
            assert!(!output.contains("the-password-of-home"), "{output}");
        }
    }
}

mod self_update {
    use super::*;
    use crate::load::SelfUpdateConfig;
    use crate::model::UpdateConfirmation;

    /// A build that cannot take updates of itself, whatever the features of this test build.
    fn without() -> Build {
        Build {
            self_update: false,
            ..build()
        }
    }

    #[test]
    fn without_the_section_everything_is_off() {
        let config = loaded(MINIMAL).config;
        assert_eq!(config.self_update, SelfUpdateConfig::default());
        assert!(!config.self_update.enabled);
        assert_eq!(
            config.self_update.confirm,
            UpdateConfirmation::Administrator
        );
        assert!(!config.self_update.mqtt_start);
        assert!(config.self_update.check);
        assert_eq!(config.self_update.max_image_size, 64_000_000);
    }

    #[test]
    fn the_section_alone_switches_nothing_on() {
        let loaded = loaded(&format!("{MINIMAL}[self_update]\n"));
        assert!(warnings(&loaded).is_empty());
        assert_eq!(loaded.config.self_update, SelfUpdateConfig::default());
    }

    #[test]
    fn every_key_is_read() {
        let loaded = loaded(&format!(
            "{MINIMAL}[self_update]\nenabled = true\nconfirm = \"local\"\ncheck = false\n\
             max_image_size = 10\n"
        ));
        assert!(warnings(&loaded).is_empty());
        assert_eq!(
            loaded.config.self_update,
            SelfUpdateConfig {
                enabled: true,
                confirm: UpdateConfirmation::Local,
                mqtt_start: false,
                check: false,
                max_image_size: 10_000_000,
            }
        );
    }

    #[test]
    fn what_the_schema_refuses() {
        for (text, names) in [
            ("confirm = \"nobody\"\n", "confirm"),
            ("confirm = true\n", "confirm"),
            ("enabled = \"yes\"\n", "enabled"),
            ("max_image_size = 0\n", "max_image_size"),
            ("max_image_size = 1025\n", "max_image_size"),
            ("helper = \"/tmp/status.json\"\n", "helper"),
        ] {
            let errors = errors(&format!("{MINIMAL}[self_update]\n{text}"));
            assert!(
                errors.iter().any(|error| error.to_string().contains(names)),
                "{text}: {errors:?}"
            );
        }
    }

    #[cfg(feature = "adapter-mqtt")]
    #[test]
    fn starting_over_mqtt_warns_only_where_it_starts_nothing() {
        let adapter = "[adapters.home]\nkind = \"mqtt\"\nurl = \"mqtt://b\"\n";
        for (section, adapters, why) in [
            ("", adapter, "`self_update.enabled`"),
            (
                "enabled = false\nconfirm = \"local\"\n",
                adapter,
                "`self_update.enabled`",
            ),
            ("enabled = true\n", adapter, "\"administrator\""),
            (
                "enabled = true\nconfirm = \"administrator\"\n",
                adapter,
                "\"administrator\"",
            ),
            (
                "enabled = true\nconfirm = \"local\"\n",
                "",
                "no adapter of the kind `mqtt`",
            ),
        ] {
            let loaded = loaded(&format!(
                "{MINIMAL}{adapters}[self_update]\nmqtt_start = true\n{section}"
            ));
            assert!(loaded.config.self_update.mqtt_start);
            let warnings: Vec<String> = warnings(&loaded)
                .into_iter()
                .filter(|warning| warning.contains("mqtt_start"))
                .collect();
            assert_eq!(warnings.len(), 1, "{section}: {warnings:?}");
            assert!(
                warnings[0].contains("has no effect") && warnings[0].contains(why),
                "{section}: {warnings:?}"
            );
        }
        let loaded = loaded(&format!(
            "{MINIMAL}{adapter}[self_update]\nenabled = true\nconfirm = \"local\"\n\
             mqtt_start = true\n"
        ));
        let warnings = warnings(&loaded);
        assert!(
            warnings
                .iter()
                .all(|warning| !warning.contains("mqtt_start")),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_build_without_the_feature_refuses_to_switch_it_on_by_its_name() {
        let errors = errors_with(
            &format!("{MINIMAL}[self_update]\nenabled = true\n"),
            &environment(),
            &without(),
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        let message = errors[0].to_string();
        assert!(message.contains("Cargo feature `self-update`"), "{message}");
        assert!(message.contains("self_update.enabled"), "{message}");
    }

    /// A file that keeps the section switched off is the same file for every build.
    #[test]
    fn a_build_without_the_feature_accepts_the_section_switched_off() {
        for text in [
            "[self_update]\n",
            "[self_update]\nenabled = false\nconfirm = \"local\"\n",
        ] {
            let loaded = load_with_build(
                &source(&format!("{MINIMAL}{text}")),
                &environment(),
                &without(),
            )
            .expect("the file loads");
            assert!(!loaded.config.self_update.enabled);
        }
    }

    #[test]
    fn this_build_says_what_it_can() {
        assert_eq!(
            super::Build::current().self_update,
            cfg!(feature = "self-update")
        );
    }
}
