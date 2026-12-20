//! Thermostats against an in-process broker: what a source publishes becomes the attributes of
//! the Thermostat cluster, in hundredths of a degree, and what a controller writes becomes
//! `set` messages in the source's own terms, or the Matter status when the device would not
//! take it.
//!
//! Every test starts its own broker, bridge and adapter. A test client plays the source and a
//! second one watches what the adapter publishes.

#![cfg(feature = "role-bridge")]

mod support;

use std::time::Duration;

use matter_rs_bridge::DeviceKind;
use matter_rs_engine::{AttributeId, ClusterId, CommandId, EndpointId, Status, Value};
use serde_json::json;

use support::{
    BRIDGED_DEVICE, Harness, REACHABLE, TestClient, config, device, fields, start_broker,
};

const THERMOSTAT: ClusterId = ClusterId::new(0x0201);
const LOCAL_TEMPERATURE: AttributeId = AttributeId::new(0x0000);
const ABS_MIN_HEAT: AttributeId = AttributeId::new(0x0003);
const ABS_MAX_HEAT: AttributeId = AttributeId::new(0x0004);
const COOLING_SETPOINT: AttributeId = AttributeId::new(0x0011);
const HEATING_SETPOINT: AttributeId = AttributeId::new(0x0012);
const MIN_HEAT: AttributeId = AttributeId::new(0x0015);
const MAX_HEAT: AttributeId = AttributeId::new(0x0016);
const DEAD_BAND: AttributeId = AttributeId::new(0x0019);
const CONTROL_SEQUENCE: AttributeId = AttributeId::new(0x001B);
const SYSTEM_MODE: AttributeId = AttributeId::new(0x001C);
const RUNNING_STATE: AttributeId = AttributeId::new(0x0029);
const SETPOINT_RAISE_LOWER: CommandId = CommandId::new(0x00);

/// The endpoint of a single device that is the only one of its adapter.
const VALVE: u16 = 2;

/// Starts the broker, a source `<name>` with `<name>/connected` = 2 retained, the adapter with
/// one thermostat of this mapping, and a watcher on `filter`. Returns once the thermostat is
/// served.
async fn start(name: &str, mapping: &str, filter: &str) -> (TestClient, TestClient, Harness) {
    let port = start_broker();
    let source = TestClient::connect(port, name).await;
    source
        .publish(&format!("{name}/connected"), "2", true)
        .await;
    let harness = Harness::start(
        config(port, ""),
        vec![device("valve", DeviceKind::Thermostat, mapping)],
    )
    .await;
    // The adapter adds its devices once it runs: what a test reads first is there by then.
    harness
        .wait_for(|| {
            harness
                .fake
                .read(EndpointId::new(VALVE), THERMOSTAT, CONTROL_SEQUENCE)
                .is_some()
        })
        .await;
    let mut watcher = TestClient::connect(port, "watcher").await;
    watcher.subscribe(filter).await;
    (source, watcher, harness)
}

fn read(harness: &Harness, attribute: AttributeId) -> Option<Value> {
    harness
        .fake
        .read(EndpointId::new(VALVE), THERMOSTAT, attribute)
}

async fn wait(harness: &Harness, attribute: AttributeId, expected: Value) {
    harness
        .wait_value(VALVE, THERMOSTAT, attribute, &expected)
        .await;
}

async fn wait_reachable(harness: &Harness) {
    harness
        .wait_value(VALVE, BRIDGED_DEVICE, REACHABLE, &Value::Bool(true))
        .await;
}

async fn write(harness: &Harness, attribute: AttributeId, value: Value) -> Status {
    harness
        .fake
        .write(EndpointId::new(VALVE), THERMOSTAT, attribute, value)
        .await
        .expect("the write is answered")
        .status
}

fn feature_map(harness: &Harness) -> u32 {
    harness
        .fake
        .endpoints()
        .into_iter()
        .find(|endpoint| endpoint.id == EndpointId::new(VALVE))
        .and_then(|endpoint| endpoint.cluster(THERMOSTAT).map(|c| c.feature_map))
        .expect("the thermostat has the Thermostat cluster")
}

/// A radiator valve of an mqtt-smarthome source that speaks degrees Celsius and knows the
/// range of its setpoint only from its data sheet.
const VALVE_MAPPING: &str = "
source = \"hm/valve\"
[items]
local-temperature = { factor = 100 }
heating-setpoint = { factor = 100 }
heating-setpoint-min = { value = 500 }
heating-setpoint-max = { value = 3000 }
";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_radiator_valve_reports_its_temperature_and_takes_a_setpoint() {
    let (source, mut watcher, harness) = start("hm", VALVE_MAPPING, "hm/set/#").await;
    // Heating only: the feature, and the sequence of operation that follows from it.
    assert_eq!(feature_map(&harness), 0x01);
    assert_eq!(read(&harness, CONTROL_SEQUENCE), Some(Value::U8(2)));
    assert_eq!(read(&harness, COOLING_SETPOINT), None);
    assert_eq!(read(&harness, DEAD_BAND), None);
    assert_eq!(read(&harness, RUNNING_STATE), None);
    // The limits are fixed in the mapping: the absolute ones and those a user could narrow.
    for (attribute, limit) in [
        (ABS_MIN_HEAT, 500),
        (MIN_HEAT, 500),
        (ABS_MAX_HEAT, 3000),
        (MAX_HEAT, 3000),
    ] {
        assert_eq!(read(&harness, attribute), Some(Value::I16(limit)));
    }
    // Nothing is known of the valve yet: no temperature, and it is not reachable.
    assert_eq!(read(&harness, LOCAL_TEMPERATURE), Some(Value::Null));
    assert_eq!(harness.reachable(VALVE), Some(Value::Bool(false)));

    // The temperature, in degrees at the source and in hundredths in Matter.
    source
        .publish("hm/status/valve/local_temperature", "21.5", true)
        .await;
    wait(&harness, LOCAL_TEMPERATURE, Value::I16(2150)).await;
    // The setpoint and the mode are still missing: no value is made up for them, and the
    // valve stays unreachable until its source has said them.
    source
        .publish("hm/status/valve/heating_setpoint", "19", true)
        .await;
    wait(&harness, HEATING_SETPOINT, Value::I16(1900)).await;
    assert_eq!(harness.reachable(VALVE), Some(Value::Bool(false)));
    source
        .publish(
            "hm/status/valve/system_mode",
            "{\"val\":\"heat\",\"ts\":1}",
            true,
        )
        .await;
    wait(&harness, SYSTEM_MODE, Value::U8(4)).await;
    wait_reachable(&harness).await;

    // A controller writes the heating setpoint: the source is told, in degrees.
    assert_eq!(
        write(&harness, HEATING_SETPOINT, Value::I16(2250)).await,
        Status::Success
    );
    let set = watcher.expect("hm/set/valve/heating_setpoint").await;
    assert_eq!(set.text(), "22.5");
    assert!(!set.retain, "a set is never retained");
    assert_eq!(read(&harness, HEATING_SETPOINT), Some(Value::I16(2250)));

    // Beyond the limits: the Matter status, the value stays, the source hears nothing.
    for value in [450, 3050, -27315] {
        assert_eq!(
            write(&harness, HEATING_SETPOINT, Value::I16(value)).await,
            Status::ConstraintError,
            "{value}"
        );
    }
    assert_eq!(read(&harness, HEATING_SETPOINT), Some(Value::I16(2250)));

    // The modes of a heater, as words; one it does not have is refused.
    assert_eq!(
        write(&harness, SYSTEM_MODE, Value::U8(0)).await,
        Status::Success
    );
    assert_eq!(
        watcher.expect("hm/set/valve/system_mode").await.text(),
        "off"
    );
    for mode in [1, 3, 7] {
        assert_eq!(
            write(&harness, SYSTEM_MODE, Value::U8(mode)).await,
            Status::ConstraintError,
            "{mode}"
        );
    }
    assert_eq!(read(&harness, SYSTEM_MODE), Some(Value::U8(0)));

    // SetpointRaiseLower: half a degree down.
    let lowered = harness
        .fake
        .invoke(
            EndpointId::new(VALVE),
            THERMOSTAT,
            SETPOINT_RAISE_LOWER,
            fields(&[(0, Value::U8(0)), (1, Value::I8(-5))]),
        )
        .await
        .expect("the command is answered");
    assert_eq!(lowered.status, Status::Success);
    assert_eq!(
        watcher.expect("hm/set/valve/heating_setpoint").await.text(),
        "22"
    );
    let rest = watcher.collect(Duration::from_millis(300)).await;
    assert!(rest.is_empty(), "{rest:?}");

    // What the source says afterwards is what counts, also a mode the valve cannot be set
    // to from here; a temperature it does not know is null, never a number.
    source
        .publish("hm/status/valve/heating_setpoint", "17.5", false)
        .await;
    wait(&harness, HEATING_SETPOINT, Value::I16(1750)).await;
    source
        .publish("hm/status/valve/local_temperature", "", false)
        .await;
    wait(&harness, LOCAL_TEMPERATURE, Value::Null).await;
    // A mode that needs cooling is not taken from a heater, and a word that is no mode
    // changes nothing.
    for word in ["cool", "boost"] {
        source
            .publish("hm/status/valve/system_mode", word, false)
            .await;
    }
    source
        .publish("hm/status/valve/local_temperature", "20", false)
        .await;
    wait(&harness, LOCAL_TEMPERATURE, Value::I16(2000)).await;
    assert_eq!(read(&harness, SYSTEM_MODE), Some(Value::U8(0)));
    harness.shutdown().await;
}

/// A thermostat that heats and cools, as `Zigbee2MQTT` publishes one: a JSON object per
/// device, with the source's own words for its modes and for what it does right now.
const CLIMATE_MAPPING: &str = "
source = \"z2m/0x02\"
[items]
local-temperature = { status = \"z2m/Climate\", path = \"/local_temperature\", factor = 100 }
heating-setpoint = { status = \"z2m/Climate\", set = \"z2m/Climate/set\", path = \"/occupied_heating_setpoint\", factor = 100 }
heating-setpoint-min = { value = 700 }
heating-setpoint-max = { value = 3000 }
cooling-setpoint = { status = \"z2m/Climate\", set = \"z2m/Climate/set\", path = \"/occupied_cooling_setpoint\", factor = 100 }
cooling-setpoint-min = { value = 1600 }
cooling-setpoint-max = { value = 3200 }
dead-band = { status = \"z2m/Climate\", path = \"/min_setpoint_deadband\", factor = 10 }
running-state = { status = \"z2m/Climate\", path = \"/running_state\", map = { idle = \"idle\", heat = \"heating\", cool = \"cooling\" } }
[items.system-mode]
status = \"z2m/Climate\"
set = \"z2m/Climate/set\"
path = \"/system_mode\"
map = { off = \"off\", heat = \"heat\", cool = \"cool\", auto = \"auto\" }
";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_thermostat_that_heats_and_cools_keeps_its_dead_band() {
    let (source, mut watcher, harness) = start("z2m", CLIMATE_MAPPING, "z2m/Climate/set").await;
    // Heating, cooling and the auto mode.
    assert_eq!(feature_map(&harness), 0x23);
    assert_eq!(read(&harness, CONTROL_SEQUENCE), Some(Value::U8(4)));
    source
        .publish(
            "z2m/Climate",
            r#"{"local_temperature":23.4,"occupied_heating_setpoint":20,"occupied_cooling_setpoint":25,"min_setpoint_deadband":2,"system_mode":"auto","running_state":"idle","linkquality":80}"#,
            // Retained, as a source keeps its state: the adapter may subscribe after this.
            true,
        )
        .await;
    wait(&harness, LOCAL_TEMPERATURE, Value::I16(2340)).await;
    wait(&harness, HEATING_SETPOINT, Value::I16(2000)).await;
    wait(&harness, COOLING_SETPOINT, Value::I16(2500)).await;
    wait(&harness, DEAD_BAND, Value::I8(20)).await;
    wait(&harness, SYSTEM_MODE, Value::U8(1)).await;
    wait(&harness, RUNNING_STATE, Value::U16(0)).await;
    wait_reachable(&harness).await;

    // Heating within the dead band of cooling: only the heating setpoint is told.
    assert_eq!(
        write(&harness, HEATING_SETPOINT, Value::I16(2300)).await,
        Status::Success
    );
    assert_eq!(
        watcher.expect("z2m/Climate/set").await.json(),
        json!({ "occupied_heating_setpoint": 23 })
    );
    // Closer than the dead band: cooling makes room, and the source hears both.
    assert_eq!(
        write(&harness, HEATING_SETPOINT, Value::I16(2350)).await,
        Status::Success
    );
    assert_eq!(
        watcher.expect("z2m/Climate/set").await.json(),
        json!({ "occupied_heating_setpoint": 23.5 })
    );
    assert_eq!(
        watcher.expect("z2m/Climate/set").await.json(),
        json!({ "occupied_cooling_setpoint": 25.5 })
    );
    assert_eq!(read(&harness, COOLING_SETPOINT), Some(Value::I16(2550)));
    // The other direction.
    assert_eq!(
        write(&harness, COOLING_SETPOINT, Value::I16(2400)).await,
        Status::Success
    );
    assert_eq!(
        watcher.expect("z2m/Climate/set").await.json(),
        json!({ "occupied_cooling_setpoint": 24 })
    );
    assert_eq!(
        watcher.expect("z2m/Climate/set").await.json(),
        json!({ "occupied_heating_setpoint": 22 })
    );
    assert_eq!(read(&harness, HEATING_SETPOINT), Some(Value::I16(2200)));
    // A cooling setpoint below its limit is refused whatever the dead band says.
    assert_eq!(
        write(&harness, COOLING_SETPOINT, Value::I16(1500)).await,
        Status::ConstraintError
    );

    // Every mode of the map, in the source's words.
    for (mode, word) in [(4, "heat"), (3, "cool"), (0, "off"), (1, "auto")] {
        assert_eq!(
            write(&harness, SYSTEM_MODE, Value::U8(mode)).await,
            Status::Success
        );
        assert_eq!(
            watcher.expect("z2m/Climate/set").await.json(),
            json!({ "system_mode": word })
        );
    }
    let rest = watcher.collect(Duration::from_millis(300)).await;
    assert!(rest.is_empty(), "{rest:?}");

    // What the thermostat does right now, and a state the map does not know.
    source
        .publish("z2m/Climate", r#"{"running_state":"cool"}"#, false)
        .await;
    wait(&harness, RUNNING_STATE, Value::U16(2)).await;
    source
        .publish(
            "z2m/Climate",
            r#"{"running_state":"fan_only","local_temperature":24.1}"#,
            false,
        )
        .await;
    wait(&harness, LOCAL_TEMPERATURE, Value::I16(2410)).await;
    assert_eq!(read(&harness, RUNNING_STATE), Some(Value::U16(2)));
    source
        .publish("z2m/Climate", r#"{"running_state":"heat"}"#, false)
        .await;
    wait(&harness, RUNNING_STATE, Value::U16(1)).await;
    harness.shutdown().await;
}
