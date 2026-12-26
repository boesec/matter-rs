"""A device of the controller on the broker and on the fabrics the node is paired with.

``matter-rs run`` in controller mode with an MQTT adapter shows every device it commissioned
on the broker, and bridges the parts that are switched on to the controllers its own node is
paired with. The logic is tested in the crates against a fake device and an in-process broker;
what only a real device, a real broker and a second, independent controller can show is here,
on a matter.js light, Mosquitto and chip-tool, in this order:

- the light is commissioned with a topic name and all parts bridged on in one step; its items
  appear on the broker, retained, with what the device reported;
- a ``set`` message changes the device and the status follows the device's report; a ``set``
  that is no value of the item and one for a node that is read-only change nothing, publish
  nothing and leave a warning;
- chip-tool commissions the node of the service and finds the light as a bridged device; a
  command of chip-tool changes the light and the broker follows; a ``set`` on the broker is what
  chip-tool then reads; the configured MQTT devices of the same instance work beside it;
- the bridged device keeps its endpoint over a restart of the service;
- a new topic name moves the items; a node that is not mirrored has none;
- the device is stopped: the broker says ``reachable`` ``false``, chip-tool reads the same and
  gets a failure for its command; the device comes back and everything follows;
- bridging switched off takes the bridged device away;
- items that an earlier run left on the broker are deleted at the next start, and the node's
  own are deleted when it is removed.

The broker of the harness keeps nothing over its own restart, so the scenarios do not stop it:
that items are deleted when the broker was away during a removal is shown with a broker that
keeps its retained messages, in the adapter's own tests.

The last scenario looks at the service's log: no secret, and above ``debug`` no value of a
device.
"""

from __future__ import annotations

import json
import logging
import re
import shutil
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

import pytest

from conftest import start_dut
from harness.chiptool import ChipTool
from harness.config import INTEROP_ROOT, ControlledDevice, HarnessConfig
from harness.controllerservice import (
    ACCEPT_DEVELOPMENT_DEVICES,
    SUCCEEDED,
    ApiOperator,
    CliOperator,
    ControllerFailure,
    ControllerService,
    ControllerSettings,
    attribute,
    build_controller_binary,
    wait_current,
    wait_for,
)
from harness.devices import BridgedDevices
from harness.docker import docker_available, image_present, remove_volume
from harness.mqtt import INSTANCE, LAMP, SOURCE, MosquittoBroker, mqtt_sections, percent_to_level
from harness.pairing import manual_pairing_code
from harness.process import HarnessError, ManagedProcess
from harness.redact import Redactor
from harness.servicedut import ServiceBuild

# The build of the binary runs inside the first scenario's setup when no binary is named.
pytestmark = [pytest.mark.docker, pytest.mark.timeout(1800)]

# This service and its broker run next to the others of the session.
ADAPTERS_CONTROLLER_PORT = 5574
ADAPTERS_CONTROLLER_DISCRIMINATOR = 3874
ADAPTERS_CONTROLLER_API_PORT = 5575
ADAPTERS_MQTT_PORT = 1886
# The light, away from the port chip-tool binds as a commissioner (5550).
ADAPTERS_LIGHT_PORT = 5576
PAA_DIR = INTEROP_ROOT / "paa"
MAX_INTERVAL = 5
SUBSCRIBED_TIMEOUT = 180.0
# The subscription manager tries again with growing waits.
RESUBSCRIBED_TIMEOUT = 300.0
# A device that does not answer is noticed when its reports stop: the agreed interval and
# what the engine allows on top, on a slow runner.
LOSS_TIMEOUT = 200.0
REPORT_TIMEOUT = 60.0
ON_OFF_CLUSTER = 0x0006
ON_OFF_ATTRIBUTE = 0x0000
# The node id of the service on chip-tool's fabric.
CHIPTOOL_NODE_ID = 81
# What chip-tool prints when the node answers a command with a status.
COMMAND_FAILURE = r"Run command failure: (.*)"
ADAPTER_CONNECTED = rf"connected to mqtt://127\.0\.0\.1:{ADAPTERS_MQTT_PORT}"
NODES = f"{INSTANCE}/status/nodes"
SETS = f"{INSTANCE}/set/nodes"


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


@dataclass
class Shared:
    """The light, the broker, chip-tool, and what the scenarios hand on to each other."""

    device: ControlledDevice
    process: ManagedProcess
    broker: MosquittoBroker
    chiptool: ChipTool
    _config: HarnessConfig
    _redactor: Redactor
    _logger: logging.Logger
    # The node the light is on the controller's fabric.
    node: int | None = None
    # The name of the node in topics.
    topic: str = "lamp"
    # The endpoint the light has on the node of the service, for chip-tool.
    bridged: int | None = None
    paired: bool = False

    @property
    def light(self) -> int:
        return self.device.spec.endpoint

    @property
    def code(self) -> str:
        return manual_pairing_code(self.device.passcode, self.device.discriminator)

    def item(self, name: str) -> str:
        return f"{NODES}/{self.topic}/{self.light}/{name}"

    def set_topic(self, name: str) -> str:
        return f"{SETS}/{self.topic}/{self.light}/{name}"

    @property
    def reachable(self) -> str:
        return f"{NODES}/{self.topic}/reachable"

    def stop_device(self) -> None:
        """Stop the light's container; its state stays in its volume."""
        self.process.stop()

    def start_device(self) -> None:
        self.process = start_dut(
            self.device.spec, self._config.logs_dir / "controller-adapters", self._redactor, self._logger
        )

    def retained(self) -> dict[str, str]:
        """Every retained item of the nodes the broker holds, by topic."""
        return dict(self.broker.collect(f"{NODES}/#", 2))


@pytest.fixture(scope="module")
def controller_build(config: HarnessConfig, harness_logger: logging.Logger) -> ServiceBuild:
    try:
        return build_controller_binary(harness_logger)
    except HarnessError as error:
        unavailable(config, str(error))
        raise


@pytest.fixture(scope="module")
def shared(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger):
    """The matter.js light, factory-new in its container, Mosquitto, and a chip-tool with a
    fabric of its own for the node of the service."""
    if not docker_available():
        unavailable(config, "Docker is not available; the device, the broker and chip-tool run in containers")
    for image in (config.matterjs_image, config.chip_image):
        if not image_present(image):
            unavailable(config, f"image not present locally, pull or build it first (see README): {image}")
    device = config.controlled_matterjs(ADAPTERS_LIGHT_PORT)
    for volume in device.spec.volumes:
        remove_volume(volume)
    broker = MosquittoBroker(
        config,
        config.logs_dir / "controller-adapters",
        redactor,
        harness_logger,
        port=ADAPTERS_MQTT_PORT,
        component="mosquitto-nodes",
    )
    try:
        broker.start()
    except HarnessError as error:
        unavailable(config, str(error))
        raise
    chiptool = ChipTool(
        config,
        redactor,
        harness_logger,
        config.logs_dir / "controller-adapters-chip-tool",
        component="controller-adapters-chip-tool",
        discriminator=ADAPTERS_CONTROLLER_DISCRIMINATOR,
    )
    remove_volume(chiptool.volume)
    process = None
    try:
        process = start_dut(device.spec, config.logs_dir / "controller-adapters", redactor, harness_logger)
        running = Shared(device, process, broker, chiptool, config, redactor, harness_logger)
        yield running
        process = running.process
    finally:
        if process is not None:
            process.stop()
        for volume in device.spec.volumes:
            remove_volume(volume)
        remove_volume(chiptool.volume)
        broker.remove()


@pytest.fixture(scope="module")
def service(
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
    controller_build: ServiceBuild,
    shared: Shared,
):
    """A service in controller mode with the MQTT adapter and the configured devices of the
    MQTT scenarios, on the broker of this module."""
    work_dir = Path(tempfile.mkdtemp(prefix="interop-controller-adapters-"))
    settings = ControllerSettings(
        port=ADAPTERS_CONTROLLER_PORT,
        discriminator=ADAPTERS_CONTROLLER_DISCRIMINATOR,
        api_port=ADAPTERS_CONTROLLER_API_PORT,
        max_nodes=2,
        report_interval=MAX_INTERVAL,
        trust_dir=PAA_DIR,
        accept=ACCEPT_DEVELOPMENT_DEVICES,
    )
    # The source of the configured devices is up before the service starts.
    shared.broker.publish(f"{SOURCE}/connected", "2", retain=True)
    shared.broker.publish(f"{SOURCE}/status/lamp/on_off", "false", retain=True)
    shared.broker.publish(f"{SOURCE}/status/lamp/level", "50", retain=True)
    running = ControllerService(
        controller_build.binary,
        config,
        work_dir,
        config.logs_dir / "controller-adapters",
        redactor,
        harness_logger,
        settings,
        name="controller-adapters",
    )
    text = running.config_path.read_text(encoding="utf-8") + "\n" + mqtt_sections(ADAPTERS_MQTT_PORT)
    running.config_path.write_text(text, encoding="utf-8")
    running.start()
    running.running().wait_for(ADAPTER_CONNECTED, 60.0)
    yield running
    running.stop()
    shutil.rmtree(work_dir, ignore_errors=True)


def node_of(shared: Shared) -> int:
    if shared.node is None:
        pytest.skip("the controller did not commission the light in the first scenario")
    return shared.node


def bridged_of(shared: Shared) -> int:
    if shared.bridged is None or not shared.paired:
        pytest.skip("chip-tool did not find the bridged light in the scenario before this one")
    return shared.bridged


def on_off(service: ControllerService, node: int, endpoint: int) -> bool:
    value = attribute(CliOperator(service).node(node), endpoint, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE)
    assert isinstance(value, bool), f"OnOff of node {node}, endpoint {endpoint} is {value!r}"
    return value


def wait_item(shared: Shared, topic: str, expected: object, timeout: float = REPORT_TIMEOUT) -> None:
    """Wait until the broker holds ``expected`` as the value of the retained item ``topic``."""
    wait_for(
        f"{topic} is {expected!r} on the broker",
        lambda: shared.broker.read_retained_val(topic, 2.0) == expected,
        timeout,
    )


def wait_gone(shared: Shared, topic: str, timeout: float = REPORT_TIMEOUT) -> None:
    """Wait until the broker holds nothing on ``topic``."""
    wait_for(f"{topic} is gone from the broker", lambda: shared.broker.read_retained(topic, 2.0) is None, timeout)


def test_commissioned_light_appears_on_the_broker(service: ControllerService, shared: Shared) -> None:
    """One step commissions the light, names it on the broker and bridges all of it on."""
    cli, api = CliOperator(service), ApiOperator(service)
    end = cli.commission(shared.code, "Interop light", {"topic": shared.topic, "bridged": "all"})
    assert end["state"] == SUCCEEDED, f"the commissioning ended as {end}"
    node = int(end["node"])
    wait_current(cli, node, SUBSCRIBED_TIMEOUT)
    shared.node = node

    # Both ways in show the same settings and the light as a part.
    for operator in (cli, api):
        exposure = operator.exposure(node)
        assert (exposure["topic"], exposure["mirrored"], exposure["set"], exposure["bridged"]) == (
            shared.topic,
            True,
            True,
            "all",
        ), f"{operator.name}: {exposure}"
        parts = {part["endpoint"]: part for part in exposure["parts"]}
        assert parts[shared.light]["kind"] == "on-off-light", f"{operator.name}: {exposure['parts']}"
        assert parts[shared.light]["bridged"] is True
        assert cli.node(node)["exposure"]["topic"] == shared.topic

    # The items are there, retained, with what the device reported.
    wait_item(shared, shared.reachable, True)
    wait_item(shared, shared.item("on_off"), on_off(service, node, shared.light))
    payload = json.loads(shared.broker.read_retained(shared.item("on_off")) or "null")
    assert set(payload) == {"val", "ts", "lc"}, f"the status is no status object: {payload}"
    # The instance says nothing about its nodes in its own info.
    info = shared.broker.read_retained(f"{INSTANCE}/info") or ""
    assert shared.topic not in info and "nodes" not in json.loads(info), info
    # Nothing is announced to Home Assistant unless the configuration asks for it.
    assert shared.broker.collect("homeassistant/#", 2) == []

    # A name another node has is refused; so is one that is no topic level.
    for bad in ("a/b", "a+b", ""):
        with pytest.raises((ControllerFailure, HarnessError)):
            cli.expose(node, {"topic": bad})
    assert cli.exposure(node)["topic"] == shared.topic


def test_set_changes_the_device_and_the_status_follows(service: ControllerService, shared: Shared) -> None:
    """A ``set`` reaches the device; what is published is what the device then reports."""
    node = node_of(shared)
    for form in ("plain", "object"):
        wanted = not on_off(service, node, shared.light)
        text = "true" if wanted else "false"
        shared.broker.publish(shared.set_topic("on_off"), text if form == "plain" else f'{{"val": {text}}}')
        wait_for(
            f"the device took the {form} set",
            lambda wanted=wanted: on_off(service, node, shared.light) is wanted,
            REPORT_TIMEOUT,
        )
        wait_item(shared, shared.item("on_off"), wanted)


def test_refused_sets_warn_and_publish_nothing(service: ControllerService, shared: Shared) -> None:
    """What is no value of the item, no item of the part, or for a read-only node changes
    nothing, is not published and leaves a warning that names the topic and the reason."""
    node, cli = node_of(shared), CliOperator(service)
    log = service.running()
    before = on_off(service, node, shared.light)
    status = shared.broker.read_retained(shared.item("on_off"))

    def refused(topic: str, payload: str, reason: str) -> None:
        since = log.mark()
        shared.broker.publish(topic, payload)
        line = log.wait_for(rf"WARN.*{re.escape(topic)}.*{reason}", 30.0, since=since).string
        assert payload not in line, "the warning repeats the payload"

    refused(shared.set_topic("on_off"), "perhaps-4711", "not a boolean")
    refused(shared.set_topic("level"), "4711", "no such item")
    refused(f"{SETS}/{shared.topic}/77/on_off", "true", "no part on this endpoint")
    refused(f"{SETS}/nobody/{shared.light}/on_off", "true", "no node has this topic name")

    # Read-only: mirrored as before, but a set is not taken.
    assert cli.expose(node, {"set": False})["set"] is False
    refused(shared.set_topic("on_off"), "false" if before else "true", "read-only")
    assert cli.expose(node, {"set": True})["set"] is True

    assert on_off(service, node, shared.light) is before, "a refused set changed the device"
    assert shared.broker.read_retained(shared.item("on_off")) == status, "a refused set was published"


def test_chip_tool_finds_the_light_as_a_bridged_device(service: ControllerService, shared: Shared) -> None:
    """chip-tool joins the node of the service; the light is one of its bridged devices, and
    the configured MQTT devices are there beside it."""
    node = node_of(shared)
    shared.chiptool.pair(CHIPTOOL_NODE_ID)
    service.running().wait_for(r"joined a fabric", 30.0)
    shared.paired = True
    devices = BridgedDevices(shared.chiptool, CHIPTOOL_NODE_ID)
    shared.bridged = devices.endpoint(f"node:{node}:{shared.light}")
    name = shared.chiptool.read(
        "bridgeddevicebasicinformation", "node-label", CHIPTOOL_NODE_ID, shared.bridged
    ).expect_pattern(r'NodeLabel:\s*"?(.*?)"?\s*$')
    assert name.group(1) == "Interop light", f"the bridged light is named {name.group(1)!r}"
    assert shared.chiptool.read_on_off(CHIPTOOL_NODE_ID, shared.bridged) is on_off(service, node, shared.light)
    assert (
        shared.chiptool.read_value(
            "bridgeddevicebasicinformation", "reachable", "Reachable", CHIPTOOL_NODE_ID, shared.bridged
        )
        == "TRUE"
    )

    # The superset: a configured device of the same instance, from its source on the broker.
    lamp = devices.endpoint(LAMP)
    assert lamp != shared.bridged
    assert shared.chiptool.read_on_off(CHIPTOOL_NODE_ID, lamp) is False
    assert shared.chiptool.read_value("levelcontrol", "current-level", "CurrentLevel", CHIPTOOL_NODE_ID, lamp) == str(
        percent_to_level(50)
    )


def test_commands_go_both_ways(service: ControllerService, shared: Shared) -> None:
    """A command of chip-tool changes the light, and the broker follows; a ``set`` on the
    broker is what chip-tool reads afterwards."""
    node, bridged = node_of(shared), bridged_of(shared)
    before = on_off(service, node, shared.light)
    shared.chiptool.toggle(CHIPTOOL_NODE_ID, bridged)
    wait_for("the light took chip-tool's command", lambda: on_off(service, node, shared.light) is not before, 60.0)
    wait_item(shared, shared.item("on_off"), not before)
    assert shared.chiptool.read_on_off(CHIPTOOL_NODE_ID, bridged) is (not before)

    shared.broker.publish(shared.set_topic("on_off"), "true" if before else "false")
    wait_item(shared, shared.item("on_off"), before)
    wait_for(
        "chip-tool reads what was set on the broker",
        lambda: shared.chiptool.read_on_off(CHIPTOOL_NODE_ID, bridged) is before,
        60.0,
        poll=1.0,
    )


def test_bridged_light_keeps_its_endpoint_over_a_restart(service: ControllerService, shared: Shared) -> None:
    """The restarted service serves the light under the endpoint it had, and its items are on
    the broker again."""
    node, bridged = node_of(shared), bridged_of(shared)
    value = on_off(service, node, shared.light)
    service.restart()
    service.running().wait_for(ADAPTER_CONNECTED, 60.0)
    wait_current(CliOperator(service), node, RESUBSCRIBED_TIMEOUT)
    assert BridgedDevices(shared.chiptool, CHIPTOOL_NODE_ID).endpoint(f"node:{node}:{shared.light}") == bridged
    wait_item(shared, shared.reachable, True)
    wait_item(shared, shared.item("on_off"), value)
    wait_for(
        "chip-tool reaches the light again",
        lambda: (
            shared.chiptool.read_value(
                "bridgeddevicebasicinformation", "reachable", "Reachable", CHIPTOOL_NODE_ID, bridged
            )
            == "TRUE"
        ),
        60.0,
        poll=1.0,
    )
    assert shared.chiptool.read_on_off(CHIPTOOL_NODE_ID, bridged) is value


def test_a_new_topic_name_moves_the_items(service: ControllerService, shared: Shared) -> None:
    """Renamed through the API: the old items are deleted, the new ones are there. Not
    mirrored: none; mirrored again: there again."""
    node, api = node_of(shared), ApiOperator(service)
    old = (shared.reachable, shared.item("on_off"))
    assert api.expose(node, {"topic": "flur"})["topic"] == "flur"
    shared.topic = "flur"
    for topic in old:
        wait_gone(shared, topic)
    wait_item(shared, shared.reachable, True)
    wait_item(shared, shared.item("on_off"), on_off(service, node, shared.light))
    # A new label is no new name.
    api.label(node, "Hallway")
    assert api.exposure(node)["topic"] == "flur"
    # It is another name for the bridged device, which stays on its endpoint.
    if shared.paired:

        def renamed() -> bool:
            try:
                name = shared.chiptool.read_value(
                    "bridgeddevicebasicinformation", "node-label", "NodeLabel", CHIPTOOL_NODE_ID, shared.bridged
                )
            except HarnessError:
                return False
            return name.strip('"') == "Hallway"

        wait_for("chip-tool reads the new name on the endpoint of the bridged light", renamed, 60.0, poll=1.0)

    assert api.expose(node, {"mirrored": False})["mirrored"] is False
    wait_gone(shared, shared.reachable)
    wait_gone(shared, shared.item("on_off"))
    assert shared.retained() == {}, "a node that is not mirrored has items on the broker"
    before = on_off(service, node, shared.light)
    shared.broker.publish(shared.set_topic("on_off"), "false" if before else "true")
    time.sleep(3.0)
    assert on_off(service, node, shared.light) is before, "a node that is not mirrored took a set"

    assert api.expose(node, {"mirrored": True})["mirrored"] is True
    wait_item(shared, shared.reachable, True)
    wait_item(shared, shared.item("on_off"), before)


def test_a_device_that_is_off_is_unreachable_everywhere(service: ControllerService, shared: Shared) -> None:
    """The stopped device: ``reachable`` ``false`` on the broker and for chip-tool, whose
    command gets a failure. The device comes back: everything follows."""
    node, bridged = node_of(shared), bridged_of(shared)
    value = on_off(service, node, shared.light)
    shared.stop_device()
    try:
        wait_item(shared, shared.reachable, False, LOSS_TIMEOUT)
        # The last value stays: it is what was known last.
        assert shared.broker.read_retained_val(shared.item("on_off")) is value
        assert (
            shared.chiptool.read_value(
                "bridgeddevicebasicinformation", "reachable", "Reachable", CHIPTOOL_NODE_ID, bridged
            )
            == "FALSE"
        )
        refused = shared.chiptool.run(
            "toggle-unreachable", ("onoff", "toggle", str(CHIPTOOL_NODE_ID), str(bridged)), 90.0, expect_success=False
        )
        refused.expect_pattern(COMMAND_FAILURE)
        # A set for it is not carried out, and says so.
        log = service.running()
        since = log.mark()
        shared.broker.publish(shared.set_topic("on_off"), "false" if value else "true")
        log.wait_for(rf"WARN.*{re.escape(shared.set_topic('on_off'))}.*not carried out", 90.0, since=since)
    finally:
        shared.start_device()
    wait_current(CliOperator(service), node, RESUBSCRIBED_TIMEOUT)
    wait_item(shared, shared.reachable, True)
    wait_for(
        "chip-tool reaches the light again",
        lambda: (
            shared.chiptool.read_value(
                "bridgeddevicebasicinformation", "reachable", "Reachable", CHIPTOOL_NODE_ID, bridged
            )
            == "TRUE"
        ),
        60.0,
        poll=1.0,
    )
    wait_item(shared, shared.item("on_off"), on_off(service, node, shared.light))


def test_bridging_switched_off_takes_the_bridged_device_away(service: ControllerService, shared: Shared) -> None:
    node, bridged, cli = node_of(shared), bridged_of(shared), CliOperator(service)
    assert bridged in shared.chiptool.read_parts_list(CHIPTOOL_NODE_ID, 1)
    assert cli.expose(node, {"bridged": "none"})["bridged"] == "none"
    wait_for(
        "the bridged light is gone from the node",
        lambda: bridged not in shared.chiptool.read_parts_list(CHIPTOOL_NODE_ID, 1),
        60.0,
        poll=1.0,
    )
    # Switched on again by its endpoint: the bridged device is back.
    exposure = cli.expose(node, {"bridged": [shared.light]})
    assert exposure["bridged"] == [shared.light]

    def back() -> int | None:
        try:
            return BridgedDevices(shared.chiptool, CHIPTOOL_NODE_ID).endpoint(f"node:{node}:{shared.light}")
        except HarnessError:
            return None

    shared.bridged = wait_for("the bridged light is back", back, 60.0, poll=1.0)
    # An endpoint that is no part cannot be bridged on.
    with pytest.raises(ControllerFailure):
        cli.expose(node, {"bridged": [77]})
    # The mirror was not touched by any of it.
    assert shared.broker.read_retained_val(shared.reachable) is True


def test_leftovers_are_deleted_at_the_start_and_the_items_with_the_node(
    service: ControllerService, shared: Shared
) -> None:
    """Items of a node that an earlier run left are deleted when the service connects;
    whatever is not below the nodes of this instance stays. Removing the node deletes its
    items and its bridged device."""
    node, bridged, cli = node_of(shared), bridged_of(shared), CliOperator(service)
    before = on_off(service, node, shared.light)
    service.terminate()
    leftovers = (f"{NODES}/ghost/reachable", f"{NODES}/ghost/1/on_off", f"{NODES}/{shared.topic}/9/level")
    foreign = (f"{INSTANCE}/status/other/ghost", "other/status/nodes/ghost/reachable")
    for topic in (*leftovers, *foreign):
        shared.broker.publish(topic, '{"val": true, "ts": 1, "lc": 1}', retain=True)
    # A set the broker kept is the request of another moment: the service meets it as a
    # retained message when it subscribes, and does not carry it out.
    shared.broker.publish(shared.set_topic("on_off"), "false" if before else "true", retain=True)
    service.start()
    service.running().wait_for(ADAPTER_CONNECTED, 60.0)
    for topic in leftovers:
        wait_gone(shared, topic)
    wait_current(cli, node, RESUBSCRIBED_TIMEOUT)
    wait_item(shared, shared.reachable, True)
    wait_item(shared, shared.item("on_off"), before)
    assert on_off(service, node, shared.light) is before, "a retained set was carried out"
    shared.broker.publish(shared.set_topic("on_off"), "", retain=True)
    for topic in foreign:
        assert shared.broker.read_retained(topic) is not None, f"{topic} was deleted"
        shared.broker.publish(topic, "", retain=True)

    cli.remove(node)
    shared.node = None
    wait_gone(shared, shared.reachable)
    wait_gone(shared, shared.item("on_off"))
    assert shared.retained() == {}, "the removed node left items on the broker"
    wait_for(
        "the bridged light is gone with its node",
        lambda: bridged not in shared.chiptool.read_parts_list(CHIPTOOL_NODE_ID, 1),
        60.0,
        poll=1.0,
    )


def test_service_logged_no_secret_and_no_value(service: ControllerService, shared: Shared) -> None:
    """The log at ``debug`` holds no pairing code; above ``debug`` it holds no value of a
    device: the lines about the nodes' topics name the topic and nothing of its payload."""
    assert service.secret_lines == [], "the service printed a secret"
    logs = sorted((service.logs_root / "controller-adapters").glob("controller-adapters-[0-9]*.log"))
    assert logs, "the service wrote no log"
    value = re.compile(r'"val"|\b(true|false)\b')
    for log in logs:
        for line in log.read_text(encoding="utf-8", errors="replace").splitlines():
            if "/nodes/" in line and re.search(r"\b(INFO|WARN|ERROR)\b", line):
                assert not value.search(line), f"{log.name}: a value above debug: {line}"
            assert "mqtt >" not in line or "DEBUG" in line, f"{log.name}: traffic above debug: {line}"
