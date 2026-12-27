"""The MQTT adapter end to end: ``matter-rs run`` with an ``mqtt`` adapter and two devices on a
Mosquitto broker, commissioned by chip-tool. The scenarios play the source adapter with the
broker's own clients and check both directions, the bridge's own topics, reachability and a
broker restart.

The fixtures are local to this module: the broker container, the service on its own port,
discriminator, chip-tool fabric and state directory, next to the other devices under test. The
binary is built here when ``INTEROP_SERVICE_DUT`` does not name one.
"""

from __future__ import annotations

import logging
import shutil
import tempfile
import time
from pathlib import Path

import pytest

from harness.chiptool import ChipTool, EventRecord
from harness.config import HarnessConfig
from harness.devices import BridgedDevices
from harness.docker import remove_volume
from harness.mqtt import (
    ADAPTER_CONNECTED,
    ADAPTER_LOST,
    BLIND,
    BLIND_SOURCE,
    BUTTON,
    INSTANCE,
    LAMP,
    REMOTE,
    REMOTE_BUTTONS,
    REMOTE_TOPIC,
    SOURCE,
    THERMOMETER,
    VALVE,
    VALVE_SETPOINT_MAX,
    VALVE_SETPOINT_MIN,
    VALVE_SOURCE,
    MosquittoBroker,
    MqttServiceDut,
    mqtt_port,
    mqtt_sections,
    mqtt_service_discriminator,
    mqtt_service_port,
    open_percent_to_position,
    percent_to_level,
)
from harness.process import HarnessError
from harness.redact import Redactor
from harness.servicedut import (
    CONTROLLER_MODE,
    SERVICE_MODES,
    ServiceBuild,
    build_service_binary,
    mode_missing,
    mode_suffix,
)

# The build of the binary runs inside the first scenario's setup.
pytestmark = [pytest.mark.docker, pytest.mark.timeout(1800)]

MQTT_CHIPTOOL_NODE_ID = 31
BUTTON_TOPIC = f"{SOURCE}/status/wall-button/action"
SWITCH_CLUSTER = 0x003B
# The events of the Switch cluster.
INITIAL_PRESS = 1
LONG_PRESS = 2
SHORT_RELEASE = 3
LONG_RELEASE = 4
MULTI_PRESS_ONGOING = 5
MULTI_PRESS_COMPLETE = 6
BLIND_POSITION_TOPIC = f"{SOURCE}/status/window-blind/position"
BLIND_SET = f"{SOURCE}/set/window-blind"
# What chip-tool prints when the node answers a command with a status.
COMMAND_FAILURE = r"Run command failure: (.*)"
# Lift and position aware lift.
BLIND_FEATURES = 0x05
# `OperationalStatus` while the lift closes: the covering as a whole and its lift, both closing.
LIFT_CLOSING = 0b1010
VALVE_STATUS = f"{SOURCE}/status/valve"
VALVE_SET = f"{SOURCE}/set/valve"
# Heating only.
VALVE_FEATURES = 0x01
# `ControlSequenceOfOperation` of a thermostat that only heats, and the system mode `Heat`.
HEATING_ONLY = 2
MODE_HEAT = 4
# What a single press reports on a button that counts presses: the event ids with their fields.
SINGLE_PRESS = [
    (INITIAL_PRESS, {"NewPosition": 1}),
    (SHORT_RELEASE, {"PreviousPosition": 1}),
    (MULTI_PRESS_COMPLETE, {"PreviousPosition": 1, "TotalNumberOfPressesCounted": 1}),
]
# What a press reports on a button that only presses: no count without multi-press.
PRESS_ONLY = [
    (INITIAL_PRESS, {"NewPosition": 1}),
    (SHORT_RELEASE, {"PreviousPosition": 1}),
]
# Switch feature maps: momentary (bit 1), release (bit 2), long press (bit 3), multi-press (bit 4).
EVERY_GESTURE = 0x1E
MULTI_PRESS_ONLY = 0x16
RELEASE_ONLY = 0x06


@pytest.fixture(scope="module")
def mqtt_broker(
    config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger, docker: bool, mqtt_mode: str
):
    """Mosquitto on the harness port, anonymous, without persistence; a new one for every mode
    of the service, so that nothing a service retained is there for the next."""
    broker = MosquittoBroker(config, config.logs_dir / "mosquitto", redactor, harness_logger, port=mqtt_port())
    try:
        broker.start()
    except HarnessError as error:
        if config.require_docker:
            pytest.fail(str(error))
        pytest.skip(str(error))
    yield broker
    broker.remove()


@pytest.fixture(scope="module")
def mqtt_service_build(config: HarnessConfig, harness_logger: logging.Logger, docker: bool) -> ServiceBuild:
    try:
        build = build_service_binary(harness_logger)
    except HarnessError as error:
        if config.require_docker:
            pytest.fail(str(error))
        pytest.skip(str(error))
    if build.built:
        print(f"MQTT service DUT: release build of matter-rs took {build.seconds:.1f} s")
    return build


@pytest.fixture(scope="module", params=SERVICE_MODES)
def mqtt_mode(request: pytest.FixtureRequest, config: HarnessConfig, mqtt_service_build: ServiceBuild) -> str:
    """The mode the service of this module runs in. Every scenario runs once in each: in
    controller mode the node is the bridge and a controller, and the bridge must not differ."""
    mode = request.param
    missing = mode_missing(mqtt_service_build.binary, mode)
    if missing:
        if config.require_docker:
            pytest.fail(missing)
        pytest.skip(missing)
    return mode


@pytest.fixture(scope="module")
def mqtt_service_dut(
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
    mqtt_broker: MosquittoBroker,
    mqtt_service_build: ServiceBuild,
    mqtt_mode: str,
):
    """``matter-rs run`` with the MQTT adapter, after the source's retained state is on the broker."""
    # The source adapter is up and the devices have values before the service starts, so that the
    # devices are reachable from the first moment.
    mqtt_broker.publish(f"{SOURCE}/connected", "2", retain=True)
    mqtt_broker.publish(f"{SOURCE}/status/lamp/on_off", "false", retain=True)
    mqtt_broker.publish(f"{SOURCE}/status/lamp/level", "50", retain=True)
    mqtt_broker.publish(f"{SOURCE}/status/thermometer/temperature", '{"val": 21.5, "ts": 1, "lc": 1}', retain=True)
    # A source that retains its action topic: the press happened before the service subscribed,
    # so it must never show up as an event.
    mqtt_broker.publish(BUTTON_TOPIC, "hold", retain=True)
    work_dir = Path(tempfile.mkdtemp(prefix="interop-mqtt-service-"))
    dut = MqttServiceDut(
        mqtt_service_build.binary,
        config,
        work_dir,
        config.logs_dir / "dut",
        redactor,
        harness_logger,
        broker_port=mqtt_broker.port,
        port=mqtt_service_port(),
        discriminator=mqtt_service_discriminator(),
        mode=mqtt_mode,
    ).start()
    yield dut
    dut.stop()
    shutil.rmtree(work_dir, ignore_errors=True)


@pytest.fixture(scope="module")
def mqtt_chiptool(
    config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger, mqtt_service_dut: MqttServiceDut
):
    """A chip-tool with its own fabric for the MQTT service, filtering on its discriminator."""
    component = "mqtt-chip-tool" + mode_suffix(mqtt_service_dut.mode)
    tool = ChipTool(
        config,
        redactor,
        harness_logger,
        config.logs_dir / component,
        component=component,
        discriminator=mqtt_service_dut.discriminator,
    )
    yield tool
    remove_volume(tool.volume)


@pytest.fixture(scope="module")
def mqtt_commissioned(mqtt_service_dut: MqttServiceDut, mqtt_chiptool: ChipTool) -> ChipTool:
    """The MQTT service on chip-tool's fabric."""
    mqtt_chiptool.pair(MQTT_CHIPTOOL_NODE_ID)
    mqtt_service_dut.running().wait_for(r"joined a fabric", 30.0)
    return mqtt_chiptool


@pytest.fixture(scope="module")
def mqtt_devices(mqtt_commissioned: ChipTool) -> BridgedDevices:
    """The endpoints of the bridged devices, looked up by device id once per commissioned node."""
    return BridgedDevices(mqtt_commissioned, MQTT_CHIPTOOL_NODE_ID)


def read_until(tool: ChipTool, cluster: str, attribute: str, label: str, endpoint: int, expected: str) -> str:
    """Reads an attribute up to three times until it shows ``expected``; returns the last value."""
    value = ""
    for _ in range(3):
        value = tool.read_value(cluster, attribute, label, MQTT_CHIPTOOL_NODE_ID, endpoint)
        if value == expected:
            return value
        time.sleep(1.0)
    return value


def test_mqtt_bridge_publishes_its_state(mqtt_service_dut: MqttServiceDut, mqtt_broker: MosquittoBroker) -> None:
    """The bridge is an mqtt-smarthome instance: `connected` 2, `info`, the commissioning items, no secret."""
    assert mqtt_broker.read_retained(f"{INSTANCE}/connected") == "2"
    info = mqtt_broker.read_retained_val(f"{INSTANCE}/info")
    assert isinstance(info, dict), info
    assert info["name"] == "matter-rs"
    assert info["spec"] == "2.0"
    assert info["maintenance"] is True
    assert info["matter"]["vendor_id"] == 0xFFF1
    assert isinstance(info["pid"], int)
    assert mqtt_broker.read_retained_val(f"{INSTANCE}/status/commissioning/commissioned") is False
    # An uncommissioned node has its basic commissioning window open.
    assert mqtt_broker.read_retained_val(f"{INSTANCE}/status/commissioning/window_open") is True
    assert mqtt_broker.read_retained_val(f"{INSTANCE}/status/commissioning/fabric_count") == 0
    assert mqtt_broker.read_retained_val(f"{INSTANCE}/status/devices/lamp/reachable") is True
    assert mqtt_broker.read_retained_val(f"{INSTANCE}/status/devices/thermometer/reachable") is True
    # The statistics of the service: numbers only, read from the real engine and from `/proc`.
    stats = mqtt_broker.read_retained_val(f"{INSTANCE}/maintenance/stats")
    assert isinstance(stats, dict), stats
    assert all(type(value) in (int, float) for value in stats.values()), stats
    assert stats["rss"] > 0, stats
    assert stats["endpoints"] >= 2 and stats["endpoints_max"] >= stats["endpoints"], stats
    assert stats["adapters"] == stats["adapters_healthy"] == 1, stats
    # Only a controller has nodes, and this one has none; until it has loaded them there is no count.
    if mqtt_service_dut.mode == CONTROLLER_MODE:
        assert stats.get("nodes", 0) == stats.get("nodes_reachable", 0) == 0, stats
    else:
        assert "nodes" not in stats and "nodes_reachable" not in stats, stats
    # Nothing under the instance carries a pairing code or an onboarding payload.
    for topic, payload in mqtt_broker.collect(f"{INSTANCE}/#", 2):
        assert "MT:" not in payload, f"{topic}: {payload}"
        assert "<redacted>" not in payload, f"{topic} carries a redacted secret"


def test_mqtt_status_reaches_the_controller(
    mqtt_commissioned: ChipTool, mqtt_devices: BridgedDevices, mqtt_broker: MosquittoBroker
) -> None:
    """A status published by the source shows up as the attribute chip-tool reads."""
    assert mqtt_broker.read_retained_val(f"{INSTANCE}/status/commissioning/commissioned") is True
    assert mqtt_broker.read_retained_val(f"{INSTANCE}/status/commissioning/window_open") is False
    assert mqtt_broker.read_retained_val(f"{INSTANCE}/status/commissioning/fabric_count") == 1

    level = mqtt_commissioned.read_value(
        "levelcontrol", "current-level", "CurrentLevel", MQTT_CHIPTOOL_NODE_ID, mqtt_devices.endpoint(LAMP)
    )
    assert level == str(percent_to_level(50)), f"CurrentLevel from the retained 50 %: {level}"
    mqtt_broker.publish(f"{SOURCE}/status/lamp/level", "75", retain=True)
    expected = str(percent_to_level(75))
    level = read_until(
        mqtt_commissioned, "levelcontrol", "current-level", "CurrentLevel", mqtt_devices.endpoint(LAMP), expected
    )
    assert level == str(percent_to_level(75)), f"CurrentLevel after 75 %: {level}"

    temperature = mqtt_commissioned.read_value(
        "temperaturemeasurement",
        "measured-value",
        "MeasuredValue",
        MQTT_CHIPTOOL_NODE_ID,
        mqtt_devices.endpoint(THERMOMETER),
    )
    assert temperature == "2150", f"MeasuredValue from 21.5 degrees: {temperature}"
    reachable = mqtt_commissioned.read_value(
        "bridgeddevicebasicinformation", "reachable", "Reachable", MQTT_CHIPTOOL_NODE_ID, mqtt_devices.endpoint(LAMP)
    )
    assert reachable == "TRUE"


def test_mqtt_command_becomes_a_set(
    mqtt_commissioned: ChipTool, mqtt_devices: BridgedDevices, mqtt_broker: MosquittoBroker
) -> None:
    """chip-tool's `on` is published as `set/lamp/on_off true`, plain and without a status echo."""
    watcher = mqtt_broker.subscribe(f"{SOURCE}/#", "set-watch")
    try:
        # The retained status items arrive first; everything after the mark is new traffic.
        time.sleep(2.0)
        mark = watcher.mark()
        mqtt_commissioned.run("on", ("onoff", "on", str(MQTT_CHIPTOOL_NODE_ID), str(mqtt_devices.endpoint(LAMP))), 60.0)
        watcher.wait_for(rf"^{SOURCE}/set/lamp/on_off true$", 30.0, since=mark)
        time.sleep(2.0)
        new_lines = watcher.lines[mark:]
        echoed = [line for line in new_lines if line.startswith(f"{SOURCE}/status/")]
        assert not echoed, f"the adapter echoed a status: {echoed}"
    finally:
        watcher.stop()
    # The bridge serves the target value to the controller meanwhile.
    on_off = mqtt_commissioned.read_on_off(MQTT_CHIPTOOL_NODE_ID, mqtt_devices.endpoint(LAMP))
    assert on_off is True


def test_mqtt_reachability_follows_the_source(
    mqtt_commissioned: ChipTool, mqtt_devices: BridgedDevices, mqtt_broker: MosquittoBroker
) -> None:
    """`source/connected` 0 makes the devices unreachable; 2 brings them back."""
    mqtt_broker.publish(f"{SOURCE}/connected", "0", retain=True)
    reachable = read_until(
        mqtt_commissioned,
        "bridgeddevicebasicinformation",
        "reachable",
        "Reachable",
        mqtt_devices.endpoint(LAMP),
        "FALSE",
    )
    assert reachable == "FALSE"
    assert mqtt_broker.read_retained_val(f"{INSTANCE}/status/devices/lamp/reachable") is False
    mqtt_broker.publish(f"{SOURCE}/connected", "2", retain=True)
    reachable = read_until(
        mqtt_commissioned,
        "bridgeddevicebasicinformation",
        "reachable",
        "Reachable",
        mqtt_devices.endpoint(THERMOMETER),
        "TRUE",
    )
    assert reachable == "TRUE"
    assert mqtt_broker.read_retained_val(f"{INSTANCE}/status/devices/thermometer/reachable") is True


def last_event_number(tool: ChipTool, endpoint: int) -> int:
    """The number of the newest switch event the node holds for ``endpoint``; 0 without one."""
    events = tool.read_events("switch", MQTT_CHIPTOOL_NODE_ID, endpoint)
    return max((record.number for record in events), default=0)


def events_after(tool: ChipTool, endpoint: int, after: int, count: int) -> list[EventRecord]:
    """The switch events of ``endpoint`` newer than ``after``, read until there are ``count`` of them."""
    events: list[EventRecord] = []
    for _ in range(5):
        events = [
            record for record in tool.read_events("switch", MQTT_CHIPTOOL_NODE_ID, endpoint) if record.number > after
        ]
        if len(events) >= count:
            break
        time.sleep(1.0)
    return events


def shape(events: list[EventRecord]) -> list[tuple[int, dict[str, int]]]:
    """Event id and fields of each event, for comparing with an expected sequence."""
    assert all(record.cluster == SWITCH_CLUSTER for record in events), events
    return [(record.event, dict(record.fields)) for record in events]


def test_mqtt_action_becomes_switch_events(
    mqtt_commissioned: ChipTool, mqtt_devices: BridgedDevices, mqtt_broker: MosquittoBroker
) -> None:
    """A published action value reaches the controller as the Switch cluster events of its button."""
    tool = mqtt_commissioned
    button = mqtt_devices.endpoint(BUTTON)
    first, second = (mqtt_devices.endpoint(REMOTE, part) for part in REMOTE_BUTTONS)
    node = MQTT_CHIPTOOL_NODE_ID
    # The features of each button follow its table: the wall button has every gesture, the
    # first button of the remote counts presses, the second only presses. The largest
    # multi-press of a table is its MultiPressMax.
    assert tool.read_value("switch", "feature-map", "FeatureMap", node, button) == str(EVERY_GESTURE)
    assert tool.read_value("switch", "feature-map", "FeatureMap", node, first) == str(MULTI_PRESS_ONLY)
    assert tool.read_value("switch", "feature-map", "FeatureMap", node, second) == str(RELEASE_ONLY)
    assert tool.read_value("switch", "number-of-positions", "NumberOfPositions", node, button) == "2"
    assert tool.read_value("switch", "multi-press-max", "MultiPressMax", node, button) == "2"
    assert tool.read_value("switch", "multi-press-max", "MultiPressMax", node, first) == "3"
    # The action the source retained before the service started is no event.
    assert tool.read_events("switch", node, button) == []
    assert tool.read_value("switch", "current-position", "CurrentPosition", node, button) == "0"

    mqtt_broker.publish(BUTTON_TOPIC, "single")
    events = events_after(tool, button, 0, 3)
    assert shape(events) == SINGLE_PRESS
    mark = events[-1].number

    mqtt_broker.publish(BUTTON_TOPIC, '{"val": "double", "ts": 1}')
    events = events_after(tool, button, mark, 6)
    assert shape(events) == [
        (INITIAL_PRESS, {"NewPosition": 1}),
        (SHORT_RELEASE, {"PreviousPosition": 1}),
        (INITIAL_PRESS, {"NewPosition": 1}),
        (MULTI_PRESS_ONGOING, {"NewPosition": 1, "CurrentNumberOfPressesCounted": 2}),
        (SHORT_RELEASE, {"PreviousPosition": 1}),
        (MULTI_PRESS_COMPLETE, {"PreviousPosition": 1, "TotalNumberOfPressesCounted": 2}),
    ]
    mark = events[-1].number

    # A long press holds the button until its release arrives.
    mqtt_broker.publish(BUTTON_TOPIC, "hold")
    events = events_after(tool, button, mark, 2)
    assert shape(events) == [(INITIAL_PRESS, {"NewPosition": 1}), (LONG_PRESS, {"NewPosition": 1})]
    assert tool.read_value("switch", "current-position", "CurrentPosition", node, button) == "1"
    mark = events[-1].number
    mqtt_broker.publish(BUTTON_TOPIC, "release")
    events = events_after(tool, button, mark, 1)
    assert shape(events) == [(LONG_RELEASE, {"PreviousPosition": 1})]
    assert tool.read_value("switch", "current-position", "CurrentPosition", node, button) == "0"
    mark = events[-1].number

    # An empty value, a value the table does not list and a release without a long press are
    # no events: the next press is followed by nothing but its own events.
    mqtt_broker.publish(BUTTON_TOPIC, "")
    mqtt_broker.publish(BUTTON_TOPIC, "shake")
    mqtt_broker.publish(BUTTON_TOPIC, "release")
    mqtt_broker.publish(BUTTON_TOPIC, "single")
    events = events_after(tool, button, mark, 3)
    assert shape(events) == SINGLE_PRESS

    # The remote: an action value belongs to the button whose table lists it.
    assert tool.read_events("switch", node, first) == []
    mqtt_broker.publish(REMOTE_TOPIC, '{"action": "2_single", "battery": 90}')
    events = events_after(tool, second, 0, 2)
    assert shape(events) == PRESS_ONLY
    assert tool.read_events("switch", node, first) == []
    # A document without an action (the device reported something else) is no event.
    mqtt_broker.publish(REMOTE_TOPIC, '{"battery": 89}')
    mqtt_broker.publish(REMOTE_TOPIC, '{"action": "1_triple", "battery": 89}')
    events = events_after(tool, first, 0, 9)
    assert shape(events) == [
        (INITIAL_PRESS, {"NewPosition": 1}),
        (SHORT_RELEASE, {"PreviousPosition": 1}),
        (INITIAL_PRESS, {"NewPosition": 1}),
        (MULTI_PRESS_ONGOING, {"NewPosition": 1, "CurrentNumberOfPressesCounted": 2}),
        (SHORT_RELEASE, {"PreviousPosition": 1}),
        (INITIAL_PRESS, {"NewPosition": 1}),
        (MULTI_PRESS_ONGOING, {"NewPosition": 1, "CurrentNumberOfPressesCounted": 3}),
        (SHORT_RELEASE, {"PreviousPosition": 1}),
        (MULTI_PRESS_COMPLETE, {"PreviousPosition": 1, "TotalNumberOfPressesCounted": 3}),
    ]
    assert shape(events_after(tool, second, 0, 2)) == PRESS_ONLY


def test_mqtt_window_covering(
    mqtt_commissioned: ChipTool, mqtt_devices: BridgedDevices, mqtt_broker: MosquittoBroker
) -> None:
    """A position on MQTT is the covering's position, and the covering's commands become `set` messages."""
    tool = mqtt_commissioned
    node = str(MQTT_CHIPTOOL_NODE_ID)
    blind = mqtt_devices.endpoint(BLIND)

    def read(attribute: str, label: str, expected: str) -> str:
        return read_until(tool, "windowcovering", attribute, label, blind, expected)

    # The mapping lists a position and no tilt: lift, position aware.
    assert read("feature-map", "FeatureMap", str(BLIND_FEATURES)) == str(BLIND_FEATURES)
    # The source has not said where the blind is, and no position is made up for it.
    current = read("current-position-lift-percent100ths", "CurrentPositionLiftPercent100ths", "null")
    assert current == "null", f"a position before the source reported one: {current}"

    # MQTT to Matter: 75 % open on the broker is 25 % closed for the controller.
    mqtt_broker.publish(BLIND_POSITION_TOPIC, "75", retain=True)
    expected = str(open_percent_to_position(75))
    current = read("current-position-lift-percent100ths", "CurrentPositionLiftPercent100ths", expected)
    assert current == expected, f"CurrentPositionLiftPercent100ths after 75 % open: {current}"
    # The blind is where it says it is: that is its target, and it stands still.
    assert read("target-position-lift-percent100ths", "TargetPositionLiftPercent100ths", expected) == expected
    assert read("operational-status", "OperationalStatus", "0") == "0"

    watcher = mqtt_broker.subscribe(f"{SOURCE}/#", "blind-watch")
    try:
        # The retained status items arrive first; everything after the mark is new traffic.
        time.sleep(2.0)
        mark = watcher.mark()
        # Matter to MQTT: 60 % closed is published in the source's terms, 40 % open.
        tool.run("blind-go-to-lift", ("windowcovering", "go-to-lift-percentage", "6000", node, str(blind)), 60.0)
        watcher.wait_for(rf"^{BLIND_SET}/position 40$", 30.0, since=mark)
        # The bridge serves the target and the direction until the source reports the position.
        assert read("target-position-lift-percent100ths", "TargetPositionLiftPercent100ths", "6000") == "6000"
        assert read("operational-status", "OperationalStatus", str(LIFT_CLOSING)) == str(LIFT_CLOSING)
        current = read("current-position-lift-percent100ths", "CurrentPositionLiftPercent100ths", expected)
        assert current == expected, f"the command changed the position the source reported: {current}"

        # The source arrives: the position follows and the movement ends.
        mqtt_broker.publish(BLIND_POSITION_TOPIC, "40", retain=True)
        current = read("current-position-lift-percent100ths", "CurrentPositionLiftPercent100ths", "6000")
        assert current == "6000", f"CurrentPositionLiftPercent100ths after 40 % open: {current}"
        assert read("operational-status", "OperationalStatus", "0") == "0"

        # Open and stop are words on the `command` item.
        mark = watcher.mark()
        tool.run("blind-up-or-open", ("windowcovering", "up-or-open", node, str(blind)), 60.0)
        watcher.wait_for(rf"^{BLIND_SET}/command open$", 30.0, since=mark)
        assert read("target-position-lift-percent100ths", "TargetPositionLiftPercent100ths", "0") == "0"
        mark = watcher.mark()
        tool.run("blind-stop-motion", ("windowcovering", "stop-motion", node, str(blind)), 60.0)
        watcher.wait_for(rf"^{BLIND_SET}/command stop$", 30.0, since=mark)
        # Stopped where the source saw it last.
        assert read("target-position-lift-percent100ths", "TargetPositionLiftPercent100ths", "6000") == "6000"
        assert read("operational-status", "OperationalStatus", "0") == "0"

        # More than 100 % is refused with the Matter status, and nothing is published for it.
        mark = watcher.mark()
        refused = tool.run(
            "blind-go-to-lift-out-of-range",
            ("windowcovering", "go-to-lift-percentage", "10001", node, str(blind)),
            60.0,
            expect_success=False,
        )
        # chip-tool reports the status of a refused command as the failure of its run.
        assert "CONSTRAINT_ERROR" in refused.expect_pattern(COMMAND_FAILURE).group(1)
        time.sleep(2.0)
        published = [line for line in watcher.lines[mark:] if line.startswith(f"{BLIND_SET}/")]
        assert not published, f"a refused command was published: {published}"
    finally:
        watcher.stop()


def test_mqtt_thermostat(
    mqtt_commissioned: ChipTool, mqtt_devices: BridgedDevices, mqtt_broker: MosquittoBroker
) -> None:
    """A temperature on MQTT is the thermostat's local temperature, and a written setpoint becomes a `set`."""
    tool = mqtt_commissioned
    valve = mqtt_devices.endpoint(VALVE)

    def read(attribute: str, label: str, expected: str) -> str:
        return read_until(tool, "thermostat", attribute, label, valve, expected)

    # The mapping lists a heating setpoint and no cooling setpoint: heating only.
    assert read("feature-map", "FeatureMap", str(VALVE_FEATURES)) == str(VALVE_FEATURES)
    sequence = read("control-sequence-of-operation", "ControlSequenceOfOperation", str(HEATING_ONLY))
    assert sequence == str(HEATING_ONLY), f"ControlSequenceOfOperation of a heater: {sequence}"
    # The limits are the fixed values of the mapping.
    low, high = str(VALVE_SETPOINT_MIN), str(VALVE_SETPOINT_MAX)
    assert read("abs-min-heat-setpoint-limit", "AbsMinHeatSetpointLimit", low) == low
    assert read("abs-max-heat-setpoint-limit", "AbsMaxHeatSetpointLimit", high) == high
    # The source has not said how warm it is, and no temperature is made up for it.
    local = read("local-temperature", "LocalTemperature", "null")
    assert local == "null", f"a local temperature before the source reported one: {local}"

    # MQTT to Matter: the source speaks degrees, Matter hundredths of a degree.
    mqtt_broker.publish(f"{VALVE_STATUS}/heating_setpoint", "20", retain=True)
    mqtt_broker.publish(f"{VALVE_STATUS}/system_mode", "heat", retain=True)
    mqtt_broker.publish(f"{VALVE_STATUS}/local_temperature", "21.5", retain=True)
    local = read("local-temperature", "LocalTemperature", "2150")
    assert local == "2150", f"LocalTemperature from 21.5 degrees: {local}"
    assert read("occupied-heating-setpoint", "OccupiedHeatingSetpoint", "2000") == "2000"
    assert read("system-mode", "SystemMode", str(MODE_HEAT)) == str(MODE_HEAT)
    # With its setpoint and its mode known the valve is reachable.
    reachable = read_until(tool, "bridgeddevicebasicinformation", "reachable", "Reachable", valve, "TRUE")
    assert reachable == "TRUE"

    watcher = mqtt_broker.subscribe(f"{SOURCE}/#", "valve-watch")
    try:
        # The retained status items arrive first; everything after the mark is new traffic.
        time.sleep(2.0)
        mark = watcher.mark()
        # Matter to MQTT: the setpoint a controller writes is published in degrees.
        tool.write("thermostat", "occupied-heating-setpoint", "2250", MQTT_CHIPTOOL_NODE_ID, valve)
        watcher.wait_for(rf"^{VALVE_SET}/heating_setpoint 22\.5$", 30.0, since=mark)
        assert read("occupied-heating-setpoint", "OccupiedHeatingSetpoint", "2250") == "2250"

        # Above the limit: refused with the Matter status, never clamped, and nothing is published.
        mark = watcher.mark()
        beyond = str(VALVE_SETPOINT_MAX + 50)
        refused = tool.write("thermostat", "occupied-heating-setpoint", beyond, MQTT_CHIPTOOL_NODE_ID, valve)
        refused.expect_pattern(r"CONSTRAINT_ERROR")
        time.sleep(2.0)
        published = [line for line in watcher.lines[mark:] if line.startswith(f"{VALVE_SET}/")]
        assert not published, f"a refused write was published: {published}"
        assert read("occupied-heating-setpoint", "OccupiedHeatingSetpoint", "2250") == "2250"

        # SetpointRaiseLower: the heating setpoint one degree down, in tenths.
        mark = watcher.mark()
        node = str(MQTT_CHIPTOOL_NODE_ID)
        tool.run("valve-setpoint-lower", ("thermostat", "setpoint-raise-lower", "0", "-10", node, str(valve)), 60.0)
        watcher.wait_for(rf"^{VALVE_SET}/heating_setpoint 21\.5$", 30.0, since=mark)
        assert read("occupied-heating-setpoint", "OccupiedHeatingSetpoint", "2150") == "2150"
    finally:
        watcher.stop()

    # The source has the last word: what it reports is what the controller reads.
    mqtt_broker.publish(f"{VALVE_STATUS}/local_temperature", "19", retain=True)
    assert read("local-temperature", "LocalTemperature", "1900") == "1900"


def test_mqtt_broker_restart_recovers(
    mqtt_commissioned: ChipTool,
    mqtt_devices: BridgedDevices,
    mqtt_broker: MosquittoBroker,
    mqtt_service_dut: MqttServiceDut,
) -> None:
    """Devices are unreachable while the broker is stopped; after the restart the adapter recovers fully."""
    service = mqtt_service_dut.running()
    mark = service.mark()
    mqtt_broker.stop_container()
    service.wait_for(ADAPTER_LOST.format(port=mqtt_broker.port), 30.0, since=mark)
    # Every device is unreachable while the broker is away: the availability state is unknown again.
    reachable = read_until(
        mqtt_commissioned,
        "bridgeddevicebasicinformation",
        "reachable",
        "Reachable",
        mqtt_devices.endpoint(LAMP),
        "FALSE",
    )
    assert reachable == "FALSE"

    mqtt_broker.start_container()
    service.wait_for(ADAPTER_CONNECTED.format(port=mqtt_broker.port), 60.0, since=mark)
    # The broker lost its retained state with the restart: `connected` and `info` are there
    # again only because the adapter published them anew.
    deadline = time.monotonic() + 30.0
    while mqtt_broker.read_retained(f"{INSTANCE}/connected", 2.0) != "2":
        assert time.monotonic() < deadline, "matter/connected was not published after the reconnect"
    assert mqtt_broker.read_retained_val(f"{INSTANCE}/info") is not None
    assert mqtt_broker.read_retained_val(f"{INSTANCE}/status/commissioning/commissioned") is True
    # Values flow again: the subscriptions were made anew. The restart also dropped the source's
    # retained `connected`, so the device is reachable again only once the source says so anew.
    mqtt_broker.publish(f"{SOURCE}/connected", "2", retain=True)
    mqtt_broker.publish(f"{SOURCE}/status/lamp/level", "10", retain=True)
    reachable = read_until(
        mqtt_commissioned,
        "bridgeddevicebasicinformation",
        "reachable",
        "Reachable",
        mqtt_devices.endpoint(LAMP),
        "TRUE",
    )
    assert reachable == "TRUE", f"Reachable after the restart: {reachable}"
    expected = str(percent_to_level(10))
    level = read_until(
        mqtt_commissioned, "levelcontrol", "current-level", "CurrentLevel", mqtt_devices.endpoint(LAMP), expected
    )
    assert level == str(percent_to_level(10)), f"CurrentLevel after the restart: {level}"


def test_mqtt_sections_are_complete() -> None:
    """The appended configuration names the adapter, the broker port and the devices (no Docker needed)."""
    import tomllib

    parsed = tomllib.loads(mqtt_sections(1884))
    assert parsed["adapters"]["home"]["kind"] == "mqtt"
    assert parsed["adapters"]["home"]["url"] == "mqtt://127.0.0.1:1884"
    assert parsed["adapters"]["home"]["name"] == INSTANCE
    assert parsed["devices"]["lamp"]["kind"] == "dimmable-light"
    assert parsed["devices"]["lamp"]["mapping"]["source"] == f"{SOURCE}/lamp"
    assert parsed["devices"]["lamp"]["mapping"]["items"]["level"]["scale"] == [0, 100]
    assert parsed["devices"]["thermometer"]["mapping"]["items"]["temperature"]["factor"] == 100
    button = parsed["devices"]["wall-button"]
    assert button["kind"] == "generic-switch"
    assert button["mapping"]["events"]["map"] == {
        "single": "press",
        "double": "multi-press-2",
        "hold": "long-press",
        "release": "long-release",
    }
    remote = parsed["devices"]["wall-remote"]
    assert [part["kind"] for part in remote["parts"]] == ["generic-switch", "generic-switch"]
    tables = [part["events"] for part in remote["mapping"]["parts"]]
    assert all(table["status"] == REMOTE_TOPIC and table["path"] == "/action" for table in tables)
    assert tables[0]["map"] == {"1_single": "press", "1_triple": "multi-press-3"}
    assert tables[1]["map"] == {"2_single": "press"}
    blind = parsed["devices"]["window-blind"]
    assert blind["kind"] == "window-covering"
    assert blind["mapping"]["source"] == BLIND_SOURCE
    assert blind["mapping"]["items"] == {"position": {"scale": [0, 100], "invert": True}}
    valve = parsed["devices"]["valve"]
    assert valve["kind"] == "thermostat"
    assert valve["mapping"]["source"] == VALVE_SOURCE
    assert valve["mapping"]["items"] == {
        "local-temperature": {"factor": 100},
        "heating-setpoint": {"factor": 100},
        "heating-setpoint-min": {"value": VALVE_SETPOINT_MIN},
        "heating-setpoint-max": {"value": VALVE_SETPOINT_MAX},
    }
    assert open_percent_to_position(100) == 0
    assert open_percent_to_position(75) == 2500
    assert open_percent_to_position(0) == 10000
    assert percent_to_level(0) == 1
    assert percent_to_level(100) == 254
    assert percent_to_level(50) == 128
    assert mqtt_port({}) == 1884
    assert mqtt_service_port({}) == 5543
    assert mqtt_service_discriminator({"INTEROP_MQTT_DISCRIMINATOR": "0xF04"}) == 0xF04
