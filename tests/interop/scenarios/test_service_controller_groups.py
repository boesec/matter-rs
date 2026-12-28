"""Groups of the controller on real devices of two makes.

``matter-rs run`` in controller mode keeps groups of the devices it commissioned: it gives every
member device the key of the group, the right of the group to operate the member endpoint and
the membership, and switches the members with one message nobody answers. The logic is tested
in the crates against a fake engine and fake devices. What only real devices can show is here,
on a matter.js light and the ``chip-all-clusters-app`` that are members of the same groups.

**One port.** A message for a group goes to the multicast address of the group and to the
Matter port, 5540, whatever port a member answers on: the port is not part of what a group is.
A device joins the address on the socket of its own port, so on one machine exactly one device
can hear group messages, the one on 5540. The scenarios therefore run twice, once with each
make on that port ("the listener"); the other device is a member all the same, takes
everything the controller writes, and is not expected to switch. In this order:

- both devices take what the controller writes (key set, key map, access entry, membership)
  and are ``done``; ``on``, ``off`` and ``toggle`` for the group switch the listener, through
  the command line ``matter-rs groups`` and through the management API; what the light did is
  read from what it reports, the answer only says ``sent``;
- an endpoint without the Groups cluster is refused with a reason and the group stays as it was;
- the listener is off when it is made a member of a second group: it is ``pending`` with a
  reason and a command names it as not ready; the service is restarted meanwhile; the device
  comes back, is given the change without anybody asking, and the next command switches it;
- the listener is taken out of the first group, which gets a new key: it does not follow that
  group any more and still follows the second one; the device that stays has the new key;
- the other device is removed from the controller and is in no group afterwards; the group it
  shared with the listener got a new key, which the listener was given: it still switches;
- the log of the service holds no secret the harness knows.

Nothing here reads a key of a group: no answer carries one.
"""

from __future__ import annotations

import json
import logging
import shutil
import subprocess
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pytest

from conftest import start_dut
from harness.config import INTEROP_ROOT, ControlledDevice, HarnessConfig
from harness.controllerservice import (
    ACCEPT_DEVELOPMENT_DEVICES,
    COMMAND_TIMEOUT,
    FEATURES,
    SUCCEEDED,
    CliOperator,
    ControllerFailure,
    ControllerService,
    ControllerSettings,
    attribute,
    build_controller_binary,
    summary,
    wait_current,
    wait_for,
)
from harness.docker import docker_available, image_present, remove_volume
from harness.pairing import manual_pairing_code
from harness.process import HarnessError, ManagedProcess
from harness.redact import Redactor
from harness.servicedut import ServiceBuild

# The build of the binary runs inside the first scenario's setup when no binary is named.
pytestmark = [pytest.mark.docker, pytest.mark.timeout(1800)]

# This service and its two devices run next to the others of the session.
GROUPS_CONTROLLER_PORT = 5584
GROUPS_CONTROLLER_DISCRIMINATOR = 3876
GROUPS_CONTROLLER_API_PORT = 5585
# The port every message for a group goes to: the device on it hears the groups.
MATTER_PORT = 5540
# The port of the device that is a member and cannot hear them.
OTHER_PORT = 5586
GROUPS_ALL_CLUSTERS_DISCRIMINATOR = 0xCCC
PAA_DIR = INTEROP_ROOT / "paa"
MAX_INTERVAL = 5
# The priming report of the all-clusters app is a few thousand attributes.
SUBSCRIBED_TIMEOUT = 180.0
# The subscription manager tries again with growing waits; the change follows the subscription.
CAUGHT_UP_TIMEOUT = 420.0
REPORT_TIMEOUT = 60.0
# How long the controller is given to ask a device before the answer is returned, in seconds.
WAIT = 60
# What a light that must not follow a command is watched for: several reports.
QUIET = 3 * MAX_INTERVAL

GROUPS_CLUSTER = 0x0004
ON_OFF_CLUSTER = 0x0006
ON_OFF_ATTRIBUTE = 0x0000

DONE = "done"
PENDING = "pending"

MATTERJS = "matterjs"
ALL_CLUSTERS = "all-clusters"
MAKES = (MATTERJS, ALL_CLUSTERS)


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


@dataclass
class Member:
    """One device of the groups: its container and the node it is on the controller's fabric."""

    kind: str
    device: ControlledDevice
    process: ManagedProcess
    node: int | None = None

    @property
    def light(self) -> int:
        return self.device.spec.endpoint

    @property
    def code(self) -> str:
        return manual_pairing_code(self.device.passcode, self.device.discriminator)


class World:
    """The service, its two devices and the ways to its groups."""

    def __init__(
        self,
        service: ControllerService,
        listener: Member,
        other: Member,
        logs: Path,
        redactor: Redactor,
        logger: logging.Logger,
    ) -> None:
        self.service = service
        # The device on the Matter port, which hears the groups, and the one that cannot.
        self.listener = listener
        self.other = other
        self.operator = CliOperator(service)
        self._logs = logs
        self._redactor = redactor
        self._logger = logger
        # The groups the scenarios hand on to each other.
        self.both: int | None = None
        self.later: int | None = None

    @property
    def members(self) -> tuple[Member, Member]:
        return (self.listener, self.other)

    # -- the two ways in ---------------------------------------------------------------------

    def cli(self, *arguments: str) -> Any:
        """``matter-rs groups --json`` with ``arguments``; the answer, or the failure it names."""
        command = [
            str(self.service.binary),
            "groups",
            "--state-dir",
            str(self.service.state_dir),
            "--json",
            *arguments,
        ]
        self._logger.info("%s: groups %s", self.service.name, " ".join(arguments))
        completed = subprocess.run(command, input=b"", capture_output=True, timeout=WAIT + COMMAND_TIMEOUT, check=False)
        stdout = self._redactor.redact(completed.stdout.decode("utf-8", errors="replace"))
        stderr = self._redactor.redact(completed.stderr.decode("utf-8", errors="replace"))
        with (self._logs / f"{self.service.name}-groups.log").open("a", encoding="utf-8") as file:
            file.write(f"$ groups {' '.join(arguments)}\n{stdout}{stderr}exit {completed.returncode}\n")
        try:
            answer = json.loads(stdout) if stdout.strip() else None
        except ValueError as error:
            raise HarnessError(f"groups {' '.join(arguments)} printed no JSON ({error}): {stdout!r}") from error
        if completed.returncode != 0:
            if completed.returncode != 1 or not isinstance(answer, dict) or "error" not in answer:
                raise HarnessError(f"groups {' '.join(arguments)} exited with {completed.returncode}: {stderr}")
            raise ControllerFailure.from_error(answer["error"])
        return answer

    def api(self, method: str, path: str, body: dict[str, Any] | None = None) -> Any:
        """One request to the group routes of the management API; the answer, or the failure."""
        status, _, answer = self.service.http(method, f"/controller/groups{path}", body, timeout=WAIT + COMMAND_TIMEOUT)
        if status >= 400 and isinstance(answer, dict) and "error" in answer:
            # The API names the code as `error`, beside the message.
            details = {key: value for key, value in answer.items() if key not in ("error", "message")}
            raise ControllerFailure(str(answer["error"]), str(answer.get("message", "")), details)
        assert status == 200, f"{method} /controller/groups{path} answered {status}: {answer}"
        return answer

    # -- what the scenarios look at ----------------------------------------------------------

    def group(self, group: int) -> dict[str, Any]:
        return self.cli("show", str(group))

    def member(self, group: int, member: Member) -> dict[str, Any] | None:
        """How ``member`` stands in ``group``; ``None`` when it is no member."""
        for entry in self.group(group)["members"]:
            if (entry["node"], entry["endpoint"]) == (member.node, member.light):
                return entry
        return None

    def wait_done(self, group: int, member: Member, timeout: float = REPORT_TIMEOUT) -> None:
        def done() -> bool:
            entry = self.member(group, member)
            assert entry is not None, f"node {member.node} is no member of group {group} any more"
            assert entry["state"] != "refused", f"the {member.kind} device refused group {group}: {entry}"
            return entry["state"] == DONE

        wait_for(f"the {member.kind} device has group {group}", done, timeout)

    def on_off(self, member: Member) -> bool:
        assert member.node is not None
        value = attribute(self.operator.node(member.node), member.light, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE)
        assert isinstance(value, bool), f"OnOff of the {member.kind} light is {value!r}"
        return value

    def wait_light(self, state: bool, timeout: float = REPORT_TIMEOUT) -> None:
        """Wait until the listener reports the state a command for a group asked for."""
        word = "on" if state else "off"
        wait_for(
            f"the {self.listener.kind} light reports that it is {word}",
            lambda: self.on_off(self.listener) is state,
            timeout,
        )

    def start_again(self, member: Member) -> None:
        """Start the container of ``member`` again on the state it has."""
        member.process = start_dut(member.device.spec, self._logs, self._redactor, self._logger)


def sent(answer: dict[str, Any], group: int, command: str, not_ready: list[tuple[int | None, int]]) -> None:
    """What the answer of a command for a group says: that it was sent, never what it did."""
    assert answer["group"] == group and answer["command"] == command, answer
    assert answer["result"] == "sent", answer
    assert [(entry["node"], entry["endpoint"]) for entry in answer["not_ready"]] == not_ready, answer


@pytest.fixture(scope="module")
def controller_build(config: HarnessConfig, harness_logger: logging.Logger) -> ServiceBuild:
    try:
        return build_controller_binary(harness_logger, features=(*FEATURES, "groups"))
    except HarnessError as error:
        unavailable(config, str(error))
        raise


@pytest.fixture(scope="module", params=MAKES)
def world(
    request: pytest.FixtureRequest,
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
    controller_build: ServiceBuild,
):
    """A service in controller mode and two factory-new lights of different make; the make of
    the parameter is on the Matter port."""
    if not docker_available():
        unavailable(config, "Docker is not available; the devices of the groups run in containers")
    for image in (config.matterjs_image, config.chip_image):
        if not image_present(image):
            unavailable(config, f"image not present locally, pull or build it first (see README): {image}")
    listening: str = request.param
    port = {make: MATTER_PORT if make == listening else OTHER_PORT for make in MAKES}
    devices = {
        MATTERJS: config.controlled_matterjs(port[MATTERJS]),
        ALL_CLUSTERS: config.controlled_all_clusters(
            "groups-all-clusters", port[ALL_CLUSTERS], GROUPS_ALL_CLUSTERS_DISCRIMINATOR
        ),
    }
    name = f"controller-groups-{listening}"
    logs = config.logs_dir / name
    logs.mkdir(parents=True, exist_ok=True)
    work_dir = Path(tempfile.mkdtemp(prefix="interop-controller-groups-"))
    settings = ControllerSettings(
        port=GROUPS_CONTROLLER_PORT,
        discriminator=GROUPS_CONTROLLER_DISCRIMINATOR,
        api_port=GROUPS_CONTROLLER_API_PORT,
        max_nodes=2,
        report_interval=MAX_INTERVAL,
        trust_dir=PAA_DIR,
        accept=ACCEPT_DEVELOPMENT_DEVICES,
    )
    service = ControllerService(
        controller_build.binary, config, work_dir, logs, redactor, harness_logger, settings, name=name
    )
    members: dict[str, Member] = {}
    volumes = [volume for device in devices.values() for volume in device.spec.volumes]
    for volume in volumes:
        remove_volume(volume)
    try:
        for kind, device in devices.items():
            members[kind] = Member(kind, device, start_dut(device.spec, logs, redactor, harness_logger))
        service.start()
        other = next(member for kind, member in members.items() if kind != listening)
        yield World(service, members[listening], other, logs, redactor, harness_logger)
    finally:
        service.stop()
        for member in members.values():
            member.process.stop()
        for volume in volumes:
            remove_volume(volume)
        shutil.rmtree(work_dir, ignore_errors=True)


def group_of(group: int | None) -> int:
    if group is None:
        pytest.skip("the scenario that makes this group did not pass")
    return group


def test_both_makes_take_a_group_and_one_command_switches_it(world: World) -> None:
    """Both devices take the group from the controller; `on`, `off` and `toggle` reach the
    listener with one message each, through the command line and through the management API."""
    for member in world.members:
        end = world.operator.commission(member.code, member.kind)
        assert end["state"] == SUCCEEDED, f"the commissioning of the {member.kind} device ended as {end}"
        member.node = int(end["node"])
    for member in world.members:
        wait_current(world.operator, member.node, SUBSCRIBED_TIMEOUT)

    created = world.cli("create", "Both makes")
    group = int(created["group"])
    assert created["name"] == "Both makes" and created["members"] == []
    assert created["topic"] and created["set"] is True

    # One member through the command line, the other through the management API.
    listener, other = world.listener, world.other
    world.cli("add", str(group), str(listener.node), "--endpoint", str(listener.light), "--wait", str(WAIT))
    world.api("POST", f"/{group}/members", {"node": other.node, "endpoint": other.light, "wait_s": WAIT})
    for member in world.members:
        world.wait_done(group, member)
    shown = world.group(group)
    assert (shown["done"], shown["pending"], shown["refused"]) == (2, 0, 0), shown
    assert shown["leaving"] == []
    assert [entry["group"] for entry in world.api("GET", "")["groups"]] == [group]
    world.both = group

    sent(world.cli("on", str(group)), group, "on", [])
    world.wait_light(True)
    sent(world.api("POST", f"/{group}/send", {"command": "off"}), group, "off", [])
    world.wait_light(False)
    sent(world.api("POST", f"/{group}/send", {"command": "toggle"}), group, "toggle", [])
    world.wait_light(True)
    sent(world.cli("toggle", created["topic"]), group, "toggle", [])
    world.wait_light(False)

    # Doing it again is harmless: the members stay as they are and the group still switches.
    again = world.cli("add", str(group), str(listener.node), "--endpoint", str(listener.light), "--wait", str(WAIT))
    assert (again["done"], again["pending"], again["refused"]) == (2, 0, 0), again
    sent(world.cli("on", str(group)), group, "on", [])
    world.wait_light(True)


def without_groups(world: World, member: Member) -> int:
    """An endpoint of the device that does not serve the Groups cluster. Which one that is
    differs: the root endpoint of the matter.js light, not that of the all-clusters app."""
    assert member.node is not None
    for entry in world.operator.node(member.node)["endpoints"]:
        if GROUPS_CLUSTER not in {cluster["cluster"] for cluster in entry["clusters"]}:
            return int(entry["endpoint"])
    pytest.fail(f"every endpoint of the {member.kind} device serves the Groups cluster")


def test_an_endpoint_without_groups_is_refused_with_a_reason(world: World) -> None:
    """An endpoint that serves no groups is refused, the reason says why, and the group is as
    it was: once on each device, once through each way in."""
    group = group_of(world.both)
    before = world.group(group)
    listener, other = world.listener, world.other
    with pytest.raises(ControllerFailure) as by_cli:
        world.cli("add", str(group), str(listener.node), "--endpoint", str(without_groups(world, listener)))
    with pytest.raises(ControllerFailure) as by_api:
        world.api("POST", f"/{group}/members", {"node": other.node, "endpoint": without_groups(world, other)})
    for refused in (by_cli.value, by_api.value):
        assert refused.code == "no_groups_cluster", refused
        assert "Groups" in refused.message, f"the reason does not name the cluster: {refused.message}"
    assert world.group(group) == before


def test_a_device_that_was_off_gets_the_group_when_it_is_back(world: World) -> None:
    """The listener is off while it is made a member of a second group, and the service is
    restarted before it is back: the member is pending with a reason, a command names it, and
    the device has the group soon after it is back and follows it."""
    both = group_of(world.both)
    listener, other = world.listener, world.other
    group = int(world.api("POST", "", {"name": "Later"})["group"])
    world.cli("add", str(group), str(other.node), "--endpoint", str(other.light), "--wait", str(WAIT))
    world.wait_done(group, other)
    sent(world.cli("off", str(both)), both, "off", [])
    world.wait_light(False)

    listener.process.stop()
    answer = world.cli("add", str(group), str(listener.node), "--endpoint", str(listener.light), "--wait", "5")
    entry = next(entry for entry in answer["members"] if entry["node"] == listener.node)
    assert entry["state"] == PENDING and entry["reason"], f"the answer does not say that the device is behind: {entry}"
    assert (answer["done"], answer["pending"]) == (1, 1), answer
    state = world.operator.state()["groups"]
    assert state["enabled"] is True and state["pending_members"] == 1, state

    # The group is usable for the member that has it; the answer names the one that has not.
    sent(world.cli("on", str(group)), group, "on", [(listener.node, listener.light)])

    # What is owed is kept in the state directory, not in the running service.
    world.service.restart()
    entry = world.member(group, listener)
    assert entry is not None and entry["state"] == PENDING and entry["reason"], entry

    world.start_again(listener)
    world.wait_done(group, listener, CAUGHT_UP_TIMEOUT)
    world.wait_done(group, other)
    wait_current(world.operator, listener.node, SUBSCRIBED_TIMEOUT)
    # Whatever the light came back as: the second group now switches it both ways.
    sent(world.cli("off", str(group)), group, "off", [])
    world.wait_light(False)
    sent(world.api("POST", f"/{group}/send", {"command": "on"}), group, "on", [])
    world.wait_light(True)
    world.later = group


def test_a_member_that_left_does_not_follow_the_group_any_more(world: World) -> None:
    """The listener is taken out of the first group: the device that stays is given the new
    key, the listener is deaf to that group and still follows the second one."""
    both, later = group_of(world.both), group_of(world.later)
    listener, other = world.listener, world.other
    answer = world.cli("remove", str(both), str(listener.node), "--endpoint", str(listener.light), "--wait", str(WAIT))
    left = (listener.node, listener.light)
    assert all((entry["node"], entry["endpoint"]) != left for entry in answer["members"]), answer
    world.wait_done(both, other)
    wait_for("the device that left has dropped the group", lambda: world.group(both)["leaving"] == [], REPORT_TIMEOUT)

    assert world.on_off(listener) is True
    sent(world.cli("off", str(both)), both, "off", [])
    time.sleep(QUIET)
    assert world.on_off(listener) is True, "the light followed a group it had left"
    # It is not deaf: the group it is still in switches it.
    sent(world.cli("off", str(later)), later, "off", [])
    world.wait_light(False)


def test_a_removed_node_is_in_no_group(world: World) -> None:
    """Removing the other device from the controller takes it out of its groups; the group it
    shared with the listener gets a new key, the listener is given it and still switches."""
    both, later = group_of(world.both), group_of(world.later)
    listener, other = world.listener, world.other
    world.operator.remove(other.node)
    assert summary(world.operator, other.node) is None
    for group in (both, later):
        assert world.member(group, other) is None, f"the removed node is still a member of group {group}"
    world.wait_done(later, listener)
    sent(world.cli("on", str(later)), later, "on", [])
    world.wait_light(True)

    with pytest.raises(ControllerFailure) as unconfirmed:
        world.api("DELETE", f"/{both}")
    assert unconfirmed.value.code == "confirmation_missing"
    assert world.api("DELETE", f"/{both}?confirm=true")["deleted"] is True
    assert [entry["group"] for entry in world.cli("list")["groups"]] == [later]


def test_service_logged_no_secret(world: World) -> None:
    """Nothing the service printed at ``debug`` while all of the above happened carries a
    passcode, a pairing code or the token of the API."""
    assert world.service.logged_lines > 20, "the service logged next to nothing"
    assert world.service.secret_lines == [], f"a secret in lines {world.service.secret_lines[:10]}"
