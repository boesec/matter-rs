"""Groups on the bridge: ``matter-rs run`` with an MQTT adapter and a handful of lights and a
plug, commissioned by chip-tool. chip-tool writes a group key, puts two lights and the plug into
a group and switches the group with one multicast message; the scenarios watch what arrives at
the source on the broker.

A message for a group goes to an IPv6 multicast address made of the fabric and the group, and
always to UDP port 5540: a controller does not know the members, so it cannot know their ports.
The node of this module therefore runs on 5540, which no other device of a run uses.

The fixtures are local to this module: the broker, the service with its own discriminator,
chip-tool fabric and state directory. The scenarios run in file order: the group is formed
first, then used, then the node restarts; the certification scripts come last, because the
framework's cleanup removes every fabric that was not there when it started.
"""

from __future__ import annotations

import json
import logging
import re
import secrets
import shutil
import tempfile
import time
from collections.abc import Iterator
from pathlib import Path

import pytest

from harness.chiptool import ChipTool
from harness.config import INTEROP_ROOT, HarnessConfig
from harness.devices import BridgedDevices
from harness.docker import remove_volume, run_command
from harness.mqtt import INSTANCE, SOURCE, MosquittoBroker, MqttServiceDut
from harness.process import HarnessError, HarnessTimeout, ManagedProcess
from harness.pythontc import PythonTestRunner
from harness.redact import Redactor
from harness.servicedut import ServiceBuild, binary_features, build_service_binary

# The build of the binary runs inside the first scenario's setup.
pytestmark = [pytest.mark.docker, pytest.mark.timeout(1800)]

# The port every group message is sent to.
GROUPS_PORT = 5540
GROUPS_DISCRIMINATOR = 3852
GROUPS_BROKER_PORT = 1889
NODE_ID = 51
# chip-tool's own node id in its fabric: the subject of the administrator entry it wrote when
# it commissioned the node, which a write of the access control list has to keep.
CHIP_TOOL_NODE_ID = 112233

# chip-tool starts every run with the group data of the SDK's tests and forgets what
# `groupsettings` changed in the run before: group 0x0101 is bound to key set 0x01A1, whose three
# epoch keys are the public test values below
# (https://github.com/project-chip/connectedhomeip/blob/master/src/lib/support/TestGroupData.h).
# A group that chip-tool is to send to therefore has these ids, and the node is given this key
# set. The keys are no secrets: everybody has them.
GROUP = 0x0101
GROUP_NAME = "Evening"
KEY_SET = 0x01A1
CHIP_TOOL_EPOCH_KEYS = tuple(
    (1110000 + index, bytes(range(first, first + 16)).hex()) for index, first in enumerate((0xA0, 0xB0, 0xC0))
)
# The node id a controller addresses a group with.
GROUP_NODE_ID = f"0x{0xFFFF_FFFF_FFFF_0000 | GROUP:016x}"

GROUPS_CLUSTER = 0x0004
# Group names are supported: the one feature and the one attribute of the cluster.
GROUP_NAMES = 1
NAME_SUPPORT = 0x80

HALL = "hall"
DESK = "desk"
PORCH = "porch"
HEATER = "heater"
THERMOMETER = "thermometer"
# The members of the group, and the light that stays out of it.
MEMBERS = (HALL, DESK, HEATER)
OUTSIDER = PORCH
LIGHTS_AND_PLUGS = (HALL, DESK, PORCH, HEATER)

# The group the matter.js controller forms on its own fabric: other members, another key.
MATTERJS_GROUP = 0x0102
MATTERJS_GROUP_NAME = "Morning"
MATTERJS_KEY_SET = 0x01A2
MATTERJS_MEMBERS = (PORCH, HEATER)
# Why a group message of chip-tool, of the certification framework or of matter.js does not reach
# the members: all three send every group message privacy-enhanced (the P flag of the message
# header, with the message counter and the node ids obfuscated), and the Matter engine neither
# sends nor reads such messages.
NO_MESSAGE_PRIVACY = (
    "rs-matter does not read privacy-enhanced messages, and the controllers send every group message with the "
    "privacy flag: the node drops the message before it knows the group"
)
# Where `TC_SC_5_2` stops for that reason: the group it added with a group message is not there.
SC_5_2_STOPS_AT = "ViewGroup 0x0201 failed"

PICS_FILE = INTEROP_ROOT / "pics" / "service-bridge-groups.pics"


def group_sections(broker_port: int) -> str:
    """The adapter and the devices of this module: three lights, a plug and a sensor."""
    lines = [
        "[adapters.home]",
        'kind = "mqtt"',
        f'url = "mqtt://127.0.0.1:{broker_port}"',
        f'name = "{INSTANCE}"',
        "reconnect = { initial = 0.5, max = 2 }",
        "",
    ]
    devices = (
        (HALL, "on-off-light", ""),
        (DESK, "dimmable-light", ", items = { level = { scale = [0, 100] } }"),
        (PORCH, "on-off-light", ""),
        (HEATER, "on-off-plug-in-unit", ""),
        (THERMOMETER, "temperature-sensor", ", items = { temperature = { factor = 100 } }"),
    )
    for device, kind, items in devices:
        lines += [
            f"[devices.{device}]",
            f'kind = "{kind}"',
            'adapter = "home"',
            f'mapping = {{ source = "{SOURCE}/{device}"{items} }}',
            "",
        ]
    return "\n".join(lines)


class World:
    """The commissioned node of this module with everything a scenario needs around it."""

    def __init__(
        self,
        dut: MqttServiceDut,
        broker: MosquittoBroker,
        tool: ChipTool,
        config: HarnessConfig,
        redactor: Redactor,
        logger: logging.Logger,
    ) -> None:
        self.dut = dut
        self.broker = broker
        self.tool = tool
        self.config = config
        self.redactor = redactor
        self.logger = logger
        self.devices = BridgedDevices(tool, NODE_ID)
        # The key of matter.js's group is a secret like every key: made for this run, and
        # registered with the redactor before any command line that carries it is logged.
        self.matterjs_epoch_key = secrets.token_hex(16)
        redactor.add_secret(self.matterjs_epoch_key)
        self.matterjs_volume = config.volume_name("groups-matterjs")
        self.matterjs_runs = 0

    def endpoint(self, device: str) -> int:
        return self.devices.endpoint(device)

    def chip(self, label: str, *args: object, timeout: float = 60.0) -> ManagedProcess:
        return self.tool.run(label, tuple(str(arg) for arg in args), timeout)

    def send_to_group(self, command: str) -> None:
        """One On/Off command for the group: a single multicast message without an answer."""
        self.chip(f"group-{command}", "onoff", command, GROUP_NODE_ID, 1)

    def on_off(self, device: str) -> bool:
        return self.tool.read_on_off(NODE_ID, self.endpoint(device))

    def matterjs(self, step: str, *options: str, timeout: float = 300.0) -> ManagedProcess:
        """One step of the matter.js group controller (``containers/matterjs/group-controller.mjs``)
        on its own fabric, which lives in a volume for the steps of this module."""
        self.matterjs_runs += 1
        name = self.config.container_name(f"groups-matterjs-{self.matterjs_runs}")
        command = run_command(
            self.config.matterjs_image,
            (
                "node",
                "group-controller.mjs",
                f"--step={step}",
                f"--group={MATTERJS_GROUP}",
                f"--key-set={MATTERJS_KEY_SET}",
                f"--epoch-key={self.matterjs_epoch_key}",
                "--storage-path=/state",
                *options,
            ),
            name=name,
            mounts=((self.matterjs_volume, "/state", False),),
            env={"MATTER_LOG_FORMAT": "plain"},
        )
        process = ManagedProcess(
            f"matter.js group controller {step}",
            command,
            self.config.logs_dir / "groups-matterjs" / f"{self.matterjs_runs:02d}-{step}.log",
            self.redactor,
            self.logger,
            container_name=name,
        )
        process.run(timeout)
        process.expect_pattern(rf"^group-controller: {step} done$")
        return process


def publish_states(broker: MosquittoBroker) -> None:
    """The retained state of the source: it is connected and every device is off."""
    broker.publish(f"{SOURCE}/connected", "2", retain=True)
    for device in LIGHTS_AND_PLUGS:
        broker.publish(f"{SOURCE}/status/{device}/on_off", "false", retain=True)
    broker.publish(f"{SOURCE}/status/{DESK}/level", "50", retain=True)
    broker.publish(f"{SOURCE}/status/{THERMOMETER}/temperature", "21.5", retain=True)


@pytest.fixture(scope="module")
def world(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger, docker: bool) -> Iterator[World]:
    try:
        # `groups` is off by default: the binary of the other scenarios does not have it.
        build: ServiceBuild = build_service_binary(harness_logger)
        if "groups" not in binary_features(build.binary):
            build = build_service_binary(harness_logger, features=("groups",))
    except HarnessError as error:
        if config.require_docker:
            pytest.fail(str(error))
        pytest.skip(str(error))

    broker = MosquittoBroker(
        config,
        config.logs_dir / "groups-mosquitto",
        redactor,
        harness_logger,
        port=GROUPS_BROKER_PORT,
        component="groups-mosquitto",
    )
    try:
        broker.start()
    except HarnessError as error:
        if config.require_docker:
            pytest.fail(str(error))
        pytest.skip(str(error))
    work_dir = Path(tempfile.mkdtemp(prefix="interop-groups-service-"))
    tool = ChipTool(
        config,
        redactor,
        harness_logger,
        config.logs_dir / "groups-chip-tool",
        component="groups-chip-tool",
        discriminator=GROUPS_DISCRIMINATOR,
    )
    dut: MqttServiceDut | None = None
    try:
        publish_states(broker)
        dut = MqttServiceDut(
            build.binary,
            config,
            work_dir,
            config.logs_dir / "dut-groups",
            redactor,
            harness_logger,
            broker_port=broker.port,
            port=GROUPS_PORT,
            discriminator=GROUPS_DISCRIMINATOR,
            sections=group_sections(broker.port),
        ).start()
        tool.pair(NODE_ID)
        dut.running().wait_for(r"joined a fabric", 30.0)
        yield World(dut, broker, tool, config, redactor, harness_logger)
    finally:
        if dut is not None:
            dut.stop()
        remove_volume(tool.volume)
        remove_volume(config.volume_name("groups-matterjs"))
        broker.remove()
        shutil.rmtree(work_dir, ignore_errors=True)


def group_table_endpoints(lines: list[str]) -> set[int]:
    """The endpoints chip-tool printed for the group table: the plain numbers among its list
    entries (an entry of the table itself opens a structure)."""
    entry = re.compile(r"\[\d+\]:\s*(\d+)\s*$")
    return {int(match.group(1)) for line in lines if (match := entry.search(line))}


def set_topic(device: str) -> str:
    return f"{SOURCE}/set/{device}/on_off"


def switched(world: World, watcher: ManagedProcess, since: int, value: str) -> None:
    """Every member got ``value`` from the group message, and the light outside it nothing."""
    started = time.monotonic()
    for device in MEMBERS:
        watcher.wait_for(rf"^{set_topic(device)} {value}$", 30.0, since=since)
    world.logger.info("group message: every member switched after %.2f s", time.monotonic() - started)
    print(f"group timing: {len(MEMBERS)} members switched {time.monotonic() - started:.2f} s after chip-tool returned")
    # The message is one packet that was handled as a whole: what it did not do by now it
    # never does. A moment more is given all the same before the outsider is looked at.
    try:
        watcher.wait_for(rf"^{set_topic(OUTSIDER)} ", 3.0, since=since)
    except HarnessTimeout:
        return
    raise AssertionError(f"{OUTSIDER} is no member of the group and was switched:\n{watcher.tail()}")


def server_list(world: World, endpoint: int) -> list[int]:
    entries = world.tool.read_list("descriptor", "server-list", "ServerList", NODE_ID, endpoint)
    return [int(value, 0) for value in entries]


def test_groups_cluster_is_on_the_lights_and_the_plug(world: World) -> None:
    """The lights and the plug list the Groups cluster with group names; the sensor does not."""
    for device in LIGHTS_AND_PLUGS:
        endpoint = world.endpoint(device)
        servers = server_list(world, endpoint)
        assert GROUPS_CLUSTER in servers, f"{device} (endpoint {endpoint}) serves {servers}"
        features = int(world.tool.read_value("groups", "feature-map", "FeatureMap", NODE_ID, endpoint))
        assert features == GROUP_NAMES, f"{device}: FeatureMap {features}"
        support = int(world.tool.read_value("groups", "name-support", "NameSupport", NODE_ID, endpoint))
        assert support == NAME_SUPPORT, f"{device}: NameSupport {support}"
    endpoint = world.endpoint(THERMOMETER)
    servers = server_list(world, endpoint)
    assert GROUPS_CLUSTER not in servers, f"the sensor (endpoint {endpoint}) serves {servers}"


def test_groups_chiptool_forms_a_group(world: World) -> None:
    """chip-tool gives the node its group key set, adds two lights and the plug to a group and
    lets the group operate them; the node lists the group with its members and its name."""
    key_set: dict[str, object] = {"groupKeySetID": KEY_SET, "groupKeySecurityPolicy": 0}
    for index, (start, key) in enumerate(CHIP_TOOL_EPOCH_KEYS):
        key_set[f"epochKey{index}"] = f"hex:{key}"
        key_set[f"epochStartTime{index}"] = start
    world.chip("key-set-write", "groupkeymanagement", "key-set-write", json.dumps(key_set), NODE_ID, 0)
    key_map = [{"fabricIndex": 1, "groupId": GROUP, "groupKeySetID": KEY_SET}]
    world.chip("group-key-map", "groupkeymanagement", "write", "group-key-map", json.dumps(key_map), NODE_ID, 0)
    for device in MEMBERS:
        process = world.chip("add-group", "groups", "add-group", GROUP, GROUP_NAME, NODE_ID, world.endpoint(device))
        process.expect_pattern(r"status: 0\b")
    # The group may operate its members; chip-tool stays the administrator.
    acl = [
        {"fabricIndex": 1, "privilege": 5, "authMode": 2, "subjects": [CHIP_TOOL_NODE_ID], "targets": None},
        {"fabricIndex": 1, "privilege": 3, "authMode": 3, "subjects": [GROUP], "targets": None},
    ]
    world.chip("acl", "accesscontrol", "write", "acl", json.dumps(acl), NODE_ID, 0)

    view = world.chip("view-group", "groups", "view-group", GROUP, NODE_ID, world.endpoint(HALL))
    view.expect_pattern(r"status: 0\b")
    view.expect_pattern(rf"groupName: \"?{GROUP_NAME}\b")
    table = world.chip("group-table", "groupkeymanagement", "read", "group-table", NODE_ID, 0)
    assert group_table_endpoints(table.lines) == {world.endpoint(device) for device in MEMBERS}, table.tail()
    table.expect_pattern(rf"GroupName: \"?{GROUP_NAME}\b")


@pytest.mark.xfail(strict=True, raises=HarnessTimeout, reason=NO_MESSAGE_PRIVACY)
def test_groups_chiptool_switches_its_group(world: World) -> None:
    """chip-tool switches its group with one message, as it sends it."""
    watcher = world.broker.subscribe(f"{SOURCE}/set/#", "group-on")
    try:
        since = watcher.mark()
        world.send_to_group("on")
        switched(world, watcher, since, "true")
    finally:
        watcher.stop()


def matterjs_switched(
    world: World, label: str, members: tuple[str, ...] = MATTERJS_MEMBERS, *, privacy: bool = False
) -> None:
    """The matter.js controller sends `on` to its group: `members` get it, nobody else. Without
    `privacy` the message goes out without the privacy flag, which the node can read."""
    for device in LIGHTS_AND_PLUGS:
        world.broker.publish(f"{SOURCE}/status/{device}/on_off", "false", retain=True)
    watcher = world.broker.subscribe(f"{SOURCE}/set/#", label)
    try:
        since = watcher.mark()
        world.matterjs("send", "--command=on", *(() if privacy else ("--privacy=off",)))
        for device in members:
            watcher.wait_for(rf"^{set_topic(device)} true$", 15.0, since=since)
        for device in LIGHTS_AND_PLUGS:
            if device not in members:
                with pytest.raises(HarnessTimeout):
                    watcher.wait_for(rf"^{set_topic(device)} ", 2.0, since=since)
    finally:
        watcher.stop()


def matterjs_members(world: World, devices: tuple[str, ...]) -> str:
    return "--members=" + ",".join(str(world.endpoint(device)) for device in devices)


def test_groups_matterjs_forms_a_group(world: World) -> None:
    """A matter.js controller joins as a second fabric and forms a group of its own there: it
    writes a key set and the key map, lets the group operate the node and adds a light and the
    plug; the node keeps the membership and the name for that fabric."""
    code = world.tool.open_commissioning_window(NODE_ID, (GROUPS_DISCRIMINATOR + 1) & 0xFFF)
    members = matterjs_members(world, MATTERJS_MEMBERS)
    formed = world.matterjs("form", f"--pairing-code={code}", f"--label={MATTERJS_GROUP_NAME}", members, timeout=600.0)
    for device in MATTERJS_MEMBERS:
        formed.expect_pattern(rf"^group-controller: add-group endpoint {world.endpoint(device)} status 0$")
    viewed = world.matterjs("view", members)
    for device in MATTERJS_MEMBERS:
        viewed.expect_pattern(
            rf'^group-controller: view-group endpoint {world.endpoint(device)} status 0 name "{MATTERJS_GROUP_NAME}"$'
        )
    # The groups of a fabric are its own: chip-tool's fabric still sees its group and no other.
    table = world.chip("group-table", "groupkeymanagement", "read", "group-table", NODE_ID, 0)
    assert group_table_endpoints(table.lines) == {world.endpoint(device) for device in MEMBERS}, table.tail()


@pytest.mark.xfail(strict=True, raises=HarnessTimeout, reason=NO_MESSAGE_PRIVACY)
def test_groups_matterjs_switches_its_group(world: World) -> None:
    """matter.js switches its group with one message, as it sends it."""
    matterjs_switched(world, "matterjs-group-on", privacy=True)


def test_groups_a_message_without_privacy_switches_the_group(world: World) -> None:
    """The same message without the privacy flag switches the members of the matter.js group
    and nobody else: everything but the privacy of the message header works between a
    controller and the node, through the adapter to the devices."""
    matterjs_switched(world, "matterjs-group-on-plain")


def test_groups_a_restart_keeps_the_groups(world: World) -> None:
    """The node stops and starts again on its state: the groups of both fabrics, their names
    and their keys are there, and the next message for a group switches its members."""
    world.dut.stop()
    world.dut.start()

    view = world.chip("view-group", "groups", "view-group", GROUP, NODE_ID, world.endpoint(HALL))
    view.expect_pattern(r"status: 0\b")
    view.expect_pattern(rf"groupName: \"?{GROUP_NAME}\b")
    table = world.chip("group-table", "groupkeymanagement", "read", "group-table", NODE_ID, 0)
    assert group_table_endpoints(table.lines) == {world.endpoint(device) for device in MEMBERS}, table.tail()
    viewed = world.matterjs("view", matterjs_members(world, MATTERJS_MEMBERS))
    for device in MATTERJS_MEMBERS:
        viewed.expect_pattern(
            rf'^group-controller: view-group endpoint {world.endpoint(device)} status 0 name "{MATTERJS_GROUP_NAME}"$'
        )
    matterjs_switched(world, "matterjs-group-after-restart")


def test_groups_a_removed_member_is_left_alone(world: World) -> None:
    """An endpoint that leaves a group is not in its table and is not switched with it any
    more."""
    process = world.chip("remove-group", "groups", "remove-group", GROUP, NODE_ID, world.endpoint(HALL))
    process.expect_pattern(r"status: 0\b")
    table = world.chip("group-table", "groupkeymanagement", "read", "group-table", NODE_ID, 0)
    assert group_table_endpoints(table.lines) == {world.endpoint(DESK), world.endpoint(HEATER)}, table.tail()

    world.matterjs("leave", matterjs_members(world, (PORCH,)))
    matterjs_switched(world, "matterjs-group-after-leave", (HEATER,))


@pytest.mark.timeout(3000)
def test_groups_certification_scripts(world: World) -> None:
    """The connectedhomeip scripts for the Groups cluster pass against the bridge: `TC_G_2_2`
    (the commands of the cluster on one light) and `TC_SC_5_1` (adding a member, once for
    every endpoint with the cluster). `TC_SC_5_2` (receiving group messages) stops where its
    first group message should have taken effect, because the engine does not read
    privacy-enhanced messages; the day it passes, this test fails and the exception goes.
    The framework commissions the node as a fabric of its own."""
    assert PICS_FILE.is_file(), f"PICS file missing: {PICS_FILE}"
    # The scripts compare what a subscription without a fabric filter holds with what they
    # read as their own fabric, so the other fabrics leave their groups first.
    for device in (DESK, HEATER):
        world.chip("remove-all-groups", "groups", "remove-all-groups", NODE_ID, world.endpoint(device))
    world.matterjs("leave", matterjs_members(world, (HEATER,)))
    code = world.tool.open_commissioning_window(NODE_ID, (GROUPS_DISCRIMINATOR + 2) & 0xFFF)
    runner = PythonTestRunner(
        world.config,
        world.redactor,
        world.logger,
        world.config.logs_dir / "groups-python-tc",
        component="groups-python-tc",
    )
    scripts = (
        ("TC_G_2_2.py", "test_TC_G_2_2", ("--endpoint", str(world.endpoint(HALL))), None),
        ("TC_SC_5_1.py", "test_TC_SC_5_1", (), None),
        ("TC_SC_5_2.py", "test_TC_SC_5_2", (), SC_5_2_STOPS_AT),
    )
    problems: list[str] = []
    try:
        for index, (script, case, extra_args, stops_at) in enumerate(scripts):
            process, result = runner.run(
                script, code if index == 0 else None, PICS_FILE, extra_args=extra_args, timeout=900.0
            )
            for record in result.records:
                if record.result == "SKIP":
                    world.logger.info("framework skip: %s: %s skipped: %s", script, record.name, record.details)
            if stops_at is not None:
                record = result.record(case)
                if record.result == "PASS":
                    problems.append(f"{script}: passed, although {NO_MESSAGE_PRIVACY}: remove the exception")
                elif stops_at not in (record.details or ""):
                    problems.append(f"{script}: stopped elsewhere than at `{stops_at}`: {result.describe()}")
                else:
                    world.logger.info("%s stops as expected: %s", script, record.details)
                continue
            if result.failed or result.errors:
                problems.append(f"{script}: {result.describe()}\nexit code {process.returncode}\n{process.tail()}")
                continue
            record = result.record(case)
            if record.result != "PASS":
                problems.append(f"{script}: {case} is {record.result}: {record.details}")
            elif process.returncode != 0:
                problems.append(f"{script}: framework exit code {process.returncode}\n{process.tail()}")
    finally:
        remove_volume(runner.volume)
    assert not problems, "\n\n".join(problems)
