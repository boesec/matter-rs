"""The controller of the service binary against real devices, through both ways in.

``matter-rs run`` with ``mode = "controller"`` is operated with the command line
``matter-rs nodes`` and with the management API. The logic behind both is tested against a fake
engine in the binary's own tests. What only real devices and the real binary can show is here:

- a bridge that another administrator (chip-tool) commissioned first is found, commissioned
  through a commissioning window, listed, shown with values that follow the device, labelled
  and removed, once through the command line and once through the API; chip-tool reads the
  bridge's fabric list and finds the controller's fabric there and gone again;
- a commissioning beyond ``max_nodes`` is refused before the device is touched;
- a factory-new matter.js light and the ``chip-all-clusters-app`` go the same way, again through
  both ways in; a removed device confirms that the fabric is gone by being commissionable again;
- a commissioning that fails (wrong pairing code, rejected attestation, cancelled, abandoned by
  its client, started while another one runs) fails with an error of its own and leaves the
  device commissionable;
- a restarted service serves its node at once from disk, marked last known, and turns current
  when the device answers; the node's subscription survives a restart of the device and a
  silence beyond the liveness window;
- a service that is stopped while a removal is in flight stops in time and has no entry left.

The service runs with ``max_nodes = 1``: the scenarios hold one node at a time, which makes the
limit observable with one further device. It asks its devices for a short maximum interval so
that a silent device is noticed within seconds. Nothing here changes a value on a device
through the controller: it has no command for that. Values change because chip-tool changes
them (the bridge) or because the device counts on its own (its uptime and its reboot counter).
"""

from __future__ import annotations

import contextlib
import json
import logging
import os
import re
import shutil
import signal
import stat
import subprocess
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pytest

from conftest import start_dut
from harness.chiptool import ChipTool
from harness.config import (
    INTEROP_ROOT,
    REGISTRY_BRIDGE_DISCRIMINATOR,
    REGISTRY_WINDOW_DISCRIMINATOR,
    ControlledDevice,
    HarnessConfig,
)
from harness.controllerservice import (
    ACCEPT_DEVELOPMENT_DEVICES,
    CANCELLED,
    COMMAND_TIMEOUT,
    COMMISSION_TIMEOUT,
    CURRENT,
    FAILED,
    LAST_KNOWN,
    RUNNING,
    STRICT_CONTROLLER_DISCRIMINATOR,
    STRICT_CONTROLLER_PORT,
    SUBSCRIBED,
    SUCCEEDED,
    ApiOperator,
    CliOperator,
    ControllerFailure,
    ControllerService,
    ControllerSettings,
    Operator,
    attribute,
    build_controller_binary,
    summary,
    wait_current,
    wait_for,
    wait_named,
)
from harness.docker import docker_available, image_present, remove_volume, signal_container
from harness.enginedut import EngineDut
from harness.pairing import manual_pairing_code, qr_text
from harness.process import HarnessError, ManagedProcess
from harness.redact import Redactor
from harness.servicedut import STOP_TIMEOUT, ServiceBuild

# The build of the binary runs inside the first scenario's setup.
pytestmark = [pytest.mark.docker, pytest.mark.timeout(1800)]

OPERATORS = ("cli", "api")
DEVICES = ("matterjs", "all-clusters")
# The test roots of the Matter SDK (see paa/README.md).
PAA_DIR = INTEROP_ROOT / "paa"
# The maximum interval the controller asks its devices for, in seconds.
MAX_INTERVAL = 5
# How long after the agreed maximum interval the engine gives a subscription up, in seconds.
LIVENESS_ALLOWANCE = 10
# What a slow runner may add to anything that is waited for, in seconds.
MARGIN = 60.0
# A device may agree to a longer interval than it was asked for.
LOSS_TIMEOUT = 120.0 + LIVENESS_ALLOWANCE + MARGIN
# The priming report of a wildcard subscription to the all-clusters app is a few thousand
# attributes in some hundred messages.
SUBSCRIBED_TIMEOUT = 180.0
# The subscription manager tries again with growing waits.
RESUBSCRIBED_TIMEOUT = 300.0
REPORT_TIMEOUT = 60.0
# A device whose last fabric was removed announces itself as commissionable again.
COMMISSIONABLE_TIMEOUT = 90.0
NOT_SUBSCRIBED = ("subscribing", "unreachable")
ROOT = 0
AGGREGATOR = 1
ON_OFF_CLUSTER = 0x0006
ON_OFF_ATTRIBUTE = 0x0000
BASIC_INFORMATION_CLUSTER = 0x0028
VENDOR_ID_ATTRIBUTE = 0x0002
PRODUCT_ID_ATTRIBUTE = 0x0004
GENERAL_DIAGNOSTICS_CLUSTER = 0x0033
REBOOT_COUNT_ATTRIBUTE = 0x0001
UP_TIME_ATTRIBUTE = 0x0002
# The node id of the bridge on its chip-tool's fabric.
BRIDGE_CHIPTOOL_NODE_ID = 61
# The user that is not the service's: present on every Linux, owner of nothing.
OTHER_USER = "nobody"


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


# -- the service -----------------------------------------------------------------------------


@pytest.fixture(scope="module")
def controller_build(config: HarnessConfig, harness_logger: logging.Logger) -> ServiceBuild:
    """The service binary with the controller, built if ``INTEROP_SERVICE_DUT`` names none."""
    try:
        build = build_controller_binary(harness_logger)
    except HarnessError as error:
        unavailable(config, str(error))
    if build.built:
        print(f"controller service: release build of matter-rs took {build.seconds:.1f} s")
    return build


@pytest.fixture(scope="module")
def service(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger, controller_build: ServiceBuild):
    """The service in controller mode: it trusts the SDK's test roots and accepts what a
    development device may have, holds one node at most and serves the management API."""
    work_dir = Path(tempfile.mkdtemp(prefix="interop-controller-service-"))
    settings = ControllerSettings(
        max_nodes=1,
        report_interval=MAX_INTERVAL,
        trust_dir=PAA_DIR,
        accept=ACCEPT_DEVELOPMENT_DEVICES,
    )
    running = ControllerService(
        controller_build.binary,
        config,
        work_dir,
        config.logs_dir / "controller-service",
        redactor,
        harness_logger,
        settings,
    ).start()
    yield running
    running.stop()
    shutil.rmtree(work_dir, ignore_errors=True)


@pytest.fixture(scope="module")
def strict_service(
    config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger, controller_build: ServiceBuild
):
    """A second service in controller mode that trusts no root and accepts no finding."""
    work_dir = Path(tempfile.mkdtemp(prefix="interop-controller-strict-"))
    settings = ControllerSettings(
        port=STRICT_CONTROLLER_PORT,
        discriminator=STRICT_CONTROLLER_DISCRIMINATOR,
        api_port=None,
        report_interval=MAX_INTERVAL,
    )
    running = ControllerService(
        controller_build.binary,
        config,
        work_dir,
        config.logs_dir / "controller-service",
        redactor,
        harness_logger,
        settings,
        name="controller-service-strict",
    ).start()
    yield running
    running.stop()
    shutil.rmtree(work_dir, ignore_errors=True)


def operator_of(service: ControllerService, name: str) -> Operator:
    return CliOperator(service) if name == "cli" else ApiOperator(service)


@pytest.fixture(params=OPERATORS)
def operator(request: pytest.FixtureRequest, service: ControllerService) -> Operator:
    """The way into the controller: the command line, then the management API."""
    return operator_of(service, request.param)


def on_off(operator: Operator, node: int, endpoint: int) -> bool:
    value = attribute(operator.node(node), endpoint, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE)
    assert isinstance(value, bool), f"OnOff of node {node}, endpoint {endpoint} is {value!r}"
    return value


def found(operator: Operator, discriminator: int) -> list[dict[str, Any]]:
    """The commissionable devices with ``discriminator`` that a discovery finds."""
    return [device for device in operator.discover(discriminator) if device["discriminator"] == discriminator]


def check_commissioned(end: dict[str, Any], label: str | None) -> int:
    """What a commissioning that succeeded says; returns the node id."""
    assert end["state"] == SUCCEEDED, f"the commissioning ended as {end}"
    assert end["steps"], "the commissioning names no step"
    assert end["step"] == end["steps"][-1]
    assert end["label"] == label
    assert "error" not in end
    return int(end["node"])


def lifecycle(
    operator: Operator,
    code: str,
    discriminator: int,
    light: int,
    label: str,
) -> int:
    """Discover, commission, list and label a device; returns its node id once it is current."""
    devices = found(operator, discriminator)
    assert devices, f"the discovery did not find a device with discriminator {discriminator}"
    assert all(device["addresses"] for device in devices), f"a device without an address: {devices}"

    node = check_commissioned(operator.commission(code, label), label)
    listed = summary(operator, node)
    assert listed is not None and listed["label"] == label, f"the node is not listed as commissioned: {listed}"
    entry = wait_current(operator, node, SUBSCRIBED_TIMEOUT)
    assert entry["endpoints"] >= 2 and entry["attributes"] > 0

    shown = operator.node(node)
    assert (shown["state"], shown["freshness"]) == (SUBSCRIBED, CURRENT)
    assert shown["subscription"] is not None
    endpoints = {entry["endpoint"]: entry for entry in shown["endpoints"]}
    assert {ROOT, light} <= set(endpoints)
    assert ON_OFF_CLUSTER in {cluster["cluster"] for cluster in endpoints[light]["clusters"]}
    assert isinstance(on_off(operator, node, light), bool)

    # The label is the controller's own: set, read back, cleared, set again.
    assert operator.label(node, "hall")["label"] == "hall"
    assert summary(operator, node)["label"] == "hall"
    assert operator.label(node, None)["label"] is None
    assert operator.node(node)["label"] is None
    assert operator.label(node, label)["label"] == label

    state = operator.state()
    assert state["state"] == "running"
    assert state["nodes"]["count"] == 1 and state["nodes"]["subscribed"] == 1
    assert state["commissioning"]["state"] == SUCCEEDED
    return node


def check_removed(operator: Operator, node: int, answer: dict[str, Any]) -> None:
    """A removal that reached the device, and what is left of the node: nothing."""
    assert answer["removed"] is True, f"the removal did not end: {answer}"
    assert answer["fabric"] == "removed", f"the device was not told: {answer}"
    assert operator.nodes() == []
    with pytest.raises(ControllerFailure) as unknown:
        operator.node(node)
    assert unknown.value.code == "unknown_node"
    assert operator.state()["nodes"]["count"] == 0


# -- a bridge another administrator commissioned first ------------------------------------------


@dataclass
class Bridge:
    """The engine example as a bridge, on its chip-tool's fabric."""

    dut: EngineDut
    chiptool: ChipTool

    @property
    def light(self) -> int:
        return self.dut.endpoint

    def fabric_nodes(self) -> list[int]:
        """The node id the bridge has on each of its fabrics, as chip-tool reads the list."""
        process = self.chiptool.run(
            "read-fabrics",
            ("operationalcredentials", "read", "fabrics", str(BRIDGE_CHIPTOOL_NODE_ID), "0", "--fabric-filtered", "0"),
            60.0,
        )
        return [int(match.group(1)) for line in process.lines if (match := re.search(r"\bNodeID:\s*(\d+)", line))]

    def window(self) -> str:
        """Open a commissioning window on the bridge; returns its pairing code."""
        return self.chiptool.open_commissioning_window(BRIDGE_CHIPTOOL_NODE_ID, REGISTRY_WINDOW_DISCRIMINATOR)


@pytest.fixture(scope="module")
def bridge(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger, docker: bool):
    """The engine example as a node of its own, commissioned by a chip-tool of its own."""
    if config.engine_dut_binary is None:
        unavailable(config, "INTEROP_ENGINE_DUT does not name the built onoff_node example")
    redactor.add_secret(manual_pairing_code(config.passcode, REGISTRY_BRIDGE_DISCRIMINATOR))
    state_dir = Path(tempfile.mkdtemp(prefix="interop-controller-bridge-state-"))
    dut = EngineDut(
        config.registry_bridge(state_dir), config.logs_dir / "controller-service", redactor, harness_logger
    ).start()
    chiptool = ChipTool(
        config,
        redactor,
        harness_logger,
        config.logs_dir / "controller-service-chip-tool",
        component="controller-service-chip-tool",
        discriminator=REGISTRY_BRIDGE_DISCRIMINATOR,
    )
    try:
        chiptool.pair(BRIDGE_CHIPTOOL_NODE_ID)
        yield Bridge(dut, chiptool)
    finally:
        dut.stop()
        remove_volume(chiptool.volume)
        shutil.rmtree(state_dir, ignore_errors=True)


def test_bridge_is_commissioned_shown_and_removed(operator: Operator, bridge: Bridge) -> None:
    """The whole life of a node, with chip-tool as the witness on the device's side."""
    assert bridge.fabric_nodes() == [BRIDGE_CHIPTOOL_NODE_ID]
    node = lifecycle(operator, bridge.window(), REGISTRY_WINDOW_DISCRIMINATOR, bridge.light, "bridge")
    assert node != BRIDGE_CHIPTOOL_NODE_ID
    assert sorted(bridge.fabric_nodes()) == sorted([BRIDGE_CHIPTOOL_NODE_ID, node])

    shown = operator.node(node)
    endpoints = {entry["endpoint"]: entry for entry in shown["endpoints"]}
    assert set(endpoints) == {ROOT, AGGREGATOR, bridge.light}
    assert endpoints[AGGREGATOR]["parts"] == [bridge.light]

    # What the controller shows is what the device has, and follows it.
    value = on_off(operator, node, bridge.light)
    assert bridge.chiptool.read_on_off(BRIDGE_CHIPTOOL_NODE_ID, bridge.light) is value
    bridge.chiptool.toggle(BRIDGE_CHIPTOOL_NODE_ID, bridge.light)
    wait_for(
        "the controller shows the value chip-tool set",
        lambda: on_off(operator, node, bridge.light) is (not value),
        REPORT_TIMEOUT,
    )
    assert summary(operator, node)["freshness"] == CURRENT

    # The controller holds one node at most. A second device is refused at once, and nothing
    # reached it: the window stays as chip-tool opened it and no fabric was added.
    code = bridge.window()
    started = time.monotonic()
    with pytest.raises(ControllerFailure) as full:
        operator.commission(code)
    assert full.value.code == "too_many_nodes", f"refused otherwise: {full.value}"
    assert (full.value.details["nodes"], full.value.details["max_nodes"]) == (1, 1)
    assert time.monotonic() - started < 10.0, "the refusal took as long as a discovery"
    assert sorted(bridge.fabric_nodes()) == sorted([BRIDGE_CHIPTOOL_NODE_ID, node])
    assert found(operator, REGISTRY_WINDOW_DISCRIMINATOR), "the window of the refused device is gone"
    assert [entry["node"] for entry in operator.nodes()] == [node]

    check_removed(operator, node, operator.remove(node))
    # The other administrator sees its own fabric only.
    assert bridge.fabric_nodes() == [BRIDGE_CHIPTOOL_NODE_ID]


# -- devices in containers -------------------------------------------------------------------


@dataclass
class Device:
    """A running device in its container."""

    kind: str
    device: ControlledDevice
    process: ManagedProcess
    _config: HarnessConfig
    _redactor: Redactor
    _logger: logging.Logger
    # The node the device is on the controller's fabric, once a scenario commissioned it to stay.
    node: int | None = None

    @property
    def light(self) -> int:
        return self.device.spec.endpoint

    @property
    def manual_code(self) -> str:
        return manual_pairing_code(self.device.passcode, self.device.discriminator)

    @property
    def qr_text(self) -> str:
        device = self.device
        return qr_text(device.passcode, device.discriminator, device.vendor_id, device.product_id)

    @property
    def wrong_code(self) -> str:
        """A pairing code of the right form for this device with another passcode."""
        return manual_pairing_code(self.device.passcode + 1, self.device.discriminator)

    def factory_new(self) -> None:
        """Stop the device, drop its state and start it again: no fabric, window open."""
        self.stop()
        self.process = start_dut(
            self.device.spec, self._config.logs_dir / "controller-service", self._redactor, self._logger
        )

    def restart(self) -> None:
        """Stop the container and start it again on the same state."""
        self.process.stop()
        self.process = start_dut(
            self.device.spec, self._config.logs_dir / "controller-service", self._redactor, self._logger
        )

    def freeze(self) -> None:
        """Stop the device's process where it stands (``SIGSTOP``); it answers nothing."""
        self._signal("SIGSTOP")

    def thaw(self) -> None:
        self._signal("SIGCONT")

    def _signal(self, name: str) -> None:
        container = self.device.spec.container_name
        assert container is not None, "the device runs in a container"
        self._logger.info("%s: %s", container, name)
        signal_container(container, name)

    def stop(self) -> None:
        self.process.stop()
        for volume in self.device.spec.volumes:
            remove_volume(volume)


@pytest.fixture(scope="module", params=DEVICES)
def device(request: pytest.FixtureRequest, config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger):
    """One device, factory-new in its container."""
    kind: str = request.param
    controlled, image = {
        "matterjs": (config.controlled_matterjs(), config.matterjs_image),
        "all-clusters": (config.controlled_all_clusters(), config.chip_image),
    }[kind]
    if not docker_available():
        unavailable(config, "Docker is not available; the devices for the controller run in containers")
    if not image_present(image):
        unavailable(config, f"image not present locally, pull or build it first (see README): {image}")
    for volume in controlled.spec.volumes:
        remove_volume(volume)
    process = start_dut(controlled.spec, config.logs_dir / "controller-service", redactor, harness_logger)
    running = Device(kind, controlled, process, config, redactor, harness_logger)
    redactor.add_secret(running.wrong_code)
    try:
        yield running
    finally:
        # A device that was left frozen cannot be stopped gracefully.
        with contextlib.suppress(RuntimeError):
            running.thaw()
        running.stop()


def last_commissioning(service: ControllerService) -> dict[str, Any]:
    commissioning = CliOperator(service).state()["commissioning"]
    assert commissioning is not None, "the controller knows no commissioning"
    return commissioning


def wait_commissioning(service: ControllerService, state: str, timeout: float = COMMISSION_TIMEOUT) -> dict[str, Any]:
    """Wait until the controller's last commissioning is in ``state``."""

    def reached() -> dict[str, Any] | None:
        commissioning = last_commissioning(service)
        return commissioning if commissioning["state"] == state else None

    return wait_for(f"the commissioning is {state}", reached, timeout, poll=0.1)


def test_failed_commissionings_leave_the_device_commissionable(
    service: ControllerService, strict_service: ControllerService, device: Device
) -> None:
    """Each way a commissioning fails has an error of its own, and none of them keeps the
    device: the scenario after this one commissions it without a wait."""
    cli, api = CliOperator(service), ApiOperator(service)

    # A wrong pairing code: the device refuses the passcode.
    with pytest.raises(ControllerFailure) as wrong:
        cli.commission(device.wrong_code)
    assert wrong.value.code == "commissioning_failed", f"failed otherwise: {wrong.value}"
    assert wrong.value.details.get("step"), f"the failure names no step: {wrong.value.details}"
    assert last_commissioning(service)["state"] == FAILED

    # A text that is no pairing code is refused by name, through both ways in.
    for operator in (cli, api):
        with pytest.raises(ControllerFailure) as invalid:
            operator.commission("1234")
        assert invalid.value.code == "invalid_pairing_code"

    # A controller that does not trust the device's root refuses it and names the finding.
    with pytest.raises(ControllerFailure) as rejected:
        CliOperator(strict_service).commission(device.manual_code)
    assert rejected.value.code == "attestation_rejected", f"refused otherwise: {rejected.value}"
    kinds = rejected.value.details["findings"]
    assert "unknown-root" in kinds, f"the refusal names {kinds}"
    # The commissioning itself says which finding it was and that it was not accepted.
    findings = last_commissioning(strict_service)["findings"]
    assert [finding["kind"] for finding in findings if not finding["accepted"]] == kinds
    assert CliOperator(strict_service).nodes() == []

    # A second commissioning while one runs is refused; the one that runs is cancelled at
    # its address and ends as cancelled.
    first = api.begin(device.qr_text, "first")
    assert first["state"] == RUNNING
    with pytest.raises(ControllerFailure) as busy:
        api.begin(device.manual_code)
    assert busy.value.code == "commissioning_in_progress"
    assert busy.value.details["commissioning"] == first["id"]
    with pytest.raises(ControllerFailure) as busy:
        cli.commission(device.manual_code)
    assert busy.value.code == "commissioning_in_progress"
    api.cancel(first["id"])
    end = api.follow(first["id"])
    assert end["state"] == CANCELLED, f"the cancelled commissioning ended as {end}"
    assert (end["error"]["code"], end["error"]["reason"]) == ("cancelled", "requested")

    # A command line that dies takes its commissioning with it.
    command = service.start_nodes("commission")
    assert command.stdin is not None
    command.stdin.write(f"{device.manual_code}\n".encode())
    command.stdin.close()
    running = wait_commissioning(service, RUNNING)
    assert running["id"] != first["id"]
    command.kill()
    command.wait(30)
    abandoned = wait_commissioning(service, CANCELLED)
    assert abandoned["id"] == running["id"]
    assert (abandoned["error"]["code"], abandoned["error"]["reason"]) == ("cancelled", "client-gone")

    # Ctrl-C on the command line cancels as well, and the command says so.
    command = service.start_nodes("commission")
    assert command.stdin is not None
    command.stdin.write(f"{device.manual_code}\n".encode())
    command.stdin.close()
    wait_commissioning(service, RUNNING)
    command.send_signal(signal.SIGINT)
    assert command.wait(60) == 1
    interrupted = last_commissioning(service)
    assert (interrupted["state"], interrupted["error"]["reason"]) == (CANCELLED, "requested")

    assert cli.nodes() == []


def test_device_lives_its_whole_life_through_the_command_line(service: ControllerService, device: Device) -> None:
    """Found, commissioned, listed, shown, labelled and removed with ``matter-rs nodes``; the
    device confirms that the fabric is gone by being commissionable again."""
    cli = CliOperator(service)
    node = lifecycle(cli, device.manual_code, device.device.discriminator, device.light, "light")
    shown = cli.node(node)
    assert attribute(shown, ROOT, BASIC_INFORMATION_CLUSTER, VENDOR_ID_ATTRIBUTE) == device.device.vendor_id
    assert attribute(shown, ROOT, BASIC_INFORMATION_CLUSTER, PRODUCT_ID_ATTRIBUTE) == device.device.product_id

    # The device lists our fabric with the label of the configuration, not without a name.
    wait_named(cli, node, REPORT_TIMEOUT)

    since = device.process.mark()
    check_removed(cli, node, cli.remove(node))
    confirmed = wait_for(
        "the device confirms that its only fabric is gone",
        lambda: fabric_gone(cli, device, since),
        COMMISSIONABLE_TIMEOUT,
    )
    print(f"controller service: {device.kind} confirmed the removal: {confirmed}")


# What a device prints when a fabric was removed from it.
FABRIC_REMOVED_LINE = re.compile(r"(?i)fabric\b.*\b(removed|deleted|left)\b|\bremov\w+ fabric|last fabric")


def fabric_gone(operator: Operator, device: Device, since: int) -> str | None:
    """How the device shows that the controller's fabric is gone: it announces itself as
    commissionable again, which a device does that has no fabric left, or its log says so."""
    if found(operator, device.device.discriminator):
        return "it is commissionable again"
    said = next((line for line in device.process.lines[since:] if FABRIC_REMOVED_LINE.search(line)), None)
    return None if said is None else f"its log says {said!r}"


def test_device_is_commissioned_and_shown_through_the_api(service: ControllerService, device: Device) -> None:
    """The same through the management API, with the QR text; the node stays for what follows."""
    api = ApiOperator(service)
    if not found(api, device.device.discriminator):
        # A device that does not open a window by itself after its last fabric was removed.
        device.factory_new()
    node = lifecycle(api, device.qr_text, device.device.discriminator, device.light, "light")
    shown = api.node(node)
    assert attribute(shown, ROOT, BASIC_INFORMATION_CLUSTER, VENDOR_ID_ATTRIBUTE) == device.device.vendor_id
    # Both ways in show the same node.
    assert on_off(CliOperator(service), node, device.light) is on_off(api, node, device.light)
    assert summary(CliOperator(service), node) == summary(api, node)
    device.node = node

    # This service has a token, so nothing of the controller is answered without it.
    for path in ("/controller", "/controller/nodes", f"/controller/nodes/{node}"):
        status, _, refused = service.http("GET", path, token=False)
        assert status == 401, f"{path} was answered without the token: {refused}"


def commissioned(device: Device) -> int:
    if device.node is None:
        pytest.skip("the device was not commissioned by the scenario before this one")
    return device.node


def up_time(operator: Operator, node: int) -> int:
    value = attribute(operator.node(node), ROOT, GENERAL_DIAGNOSTICS_CLUSTER, UP_TIME_ATTRIBUTE)
    assert isinstance(value, int), f"UpTime of node {node} is {value!r}"
    return value


def test_restarted_service_serves_last_known_then_current(service: ControllerService, device: Device) -> None:
    """After a restart the node is served from disk at once, and subscribed to again by itself."""
    node, api = commissioned(device), ApiOperator(service)
    before = summary(api, node)
    assert before is not None and (before["state"], before["freshness"]) == (SUBSCRIBED, CURRENT)
    value = on_off(api, node, device.light)
    fabric = api.state()["fabric"]

    # The device is stopped where it stands before the service starts, so nothing the service
    # serves until the device goes on can have come from the device.
    device.freeze()
    try:
        service.restart()
        after = summary(api, node)
        assert after is not None, "the restarted service lost its node"
        assert after["state"] in NOT_SUBSCRIBED, f"a node whose device is silent is {after['state']}"
        assert after["freshness"] == LAST_KNOWN
        assert (after["endpoints"], after["attributes"], after["label"]) == (
            before["endpoints"],
            before["attributes"],
            before["label"],
        )
        assert on_off(api, node, device.light) is value
        assert api.state()["fabric"] == fabric, "the restarted service is on another fabric"
    finally:
        device.thaw()

    # Nobody tells the service to subscribe again: it does.
    wait_current(api, node, RESUBSCRIBED_TIMEOUT)
    assert on_off(CliOperator(service), node, device.light) is value


def test_mode_changes_keep_the_controller_and_its_nodes(service: ControllerService, device: Device) -> None:
    """The service runs in bridge mode on the state of the controller and then in controller
    mode again. As a bridge it is commissioned by nobody, whatever the controller holds, and
    serves no controller; the controller that comes back has its fabric and its node."""
    node, api = commissioned(device), ApiOperator(service)
    wait_current(api, node, RESUBSCRIBED_TIMEOUT)
    before = summary(api, node)
    assert before is not None
    fabric = api.state()["fabric"]

    def bridge_state() -> dict[str, Any]:
        code, _, status = service.http("GET", "/status")
        assert code == 200, status
        return status

    code, seconds, lines = service.terminate()
    assert code == 0, f"the service exited with {code} after {seconds:.1f} s:\n" + "\n".join(lines[-40:])
    service.set_mode("bridge")
    try:
        service.start()
        # The controller's fabric is in the node's table; the bridge does not count it.
        status = wait_for(
            "the bridge on the controller's state reports its node as running",
            lambda: current if (current := bridge_state())["node"]["running"] else None,
            REPORT_TIMEOUT,
        )
        assert status["mode"] == "bridge", status
        assert status["controller"] is None, status
        assert status["node"]["commissioned"] is False, status
        assert status["node"]["fabric_count"] == 0, status
        wait_for(
            "the bridge that nobody commissioned has its window open",
            lambda: bridge_state()["node"]["window_open"],
            REPORT_TIMEOUT,
        )
        code, _, refused = service.http("GET", "/controller/nodes")
        assert (code, refused["error"]) == (409, "not_controller_mode"), refused
        assert not (service.state_dir / "control.sock").exists(), "a control socket in bridge mode"
        assert service.nodes("list").code == 1, "the command line reached a controller in bridge mode"
        code, seconds, lines = service.terminate()
        assert code == 0, f"the bridge exited with {code} after {seconds:.1f} s:\n" + "\n".join(lines[-40:])
    finally:
        service.stop()
        service.set_mode("controller")
        service.start()

    assert api.state()["fabric"] == fabric, "the controller is on another fabric after bridge mode"
    after = summary(api, node)
    assert after is not None, "the controller lost its node in bridge mode"
    assert (after["endpoints"], after["attributes"], after["label"]) == (
        before["endpoints"],
        before["attributes"],
        before["label"],
    )
    wait_current(api, node, RESUBSCRIBED_TIMEOUT)


def test_subscription_survives_a_restart_of_the_device(service: ControllerService, device: Device) -> None:
    """A device that restarts is subscribed to as before, and what it then reports arrives."""
    node, api = commissioned(device), ApiOperator(service)
    shown = api.node(node)
    subscription = shown["subscription"]
    reboots = attribute(shown, ROOT, GENERAL_DIAGNOSTICS_CLUSTER, REBOOT_COUNT_ATTRIBUTE)
    events = shown["event_watermark"] or 0

    device.restart()

    # What only the restarted device can have sent: a higher count of its starts, or the events
    # of a start, which carry numbers beyond the last one seen. The all-clusters app keeps its
    # count of starts in the temporary directory of its container, which the restarted
    # container does not have, so its count stays; its event numbers go on.
    def started_again() -> bool:
        current = api.node(node)
        if (current["state"], current["freshness"]) != (SUBSCRIBED, CURRENT):
            return False
        counted = attribute(current, ROOT, GENERAL_DIAGNOSTICS_CLUSTER, REBOOT_COUNT_ATTRIBUTE) > reboots
        return counted or (current["event_watermark"] or 0) > events

    wait_for("the controller shows what the restarted device reported, as current", started_again, RESUBSCRIBED_TIMEOUT)
    assert api.node(node)["subscription"] == subscription, "the subscription changed its handle"


def test_subscription_survives_a_silence_beyond_the_liveness_window(service: ControllerService, device: Device) -> None:
    """A device that is silent for too long turns last known; when it is back, current again."""
    node, api = commissioned(device), ApiOperator(service)
    before = api.node(node)
    assert (before["state"], before["freshness"]) == (SUBSCRIBED, CURRENT)
    listed = summary(api, node)
    assert listed is not None
    value = on_off(api, node, device.light)
    seconds = up_time(api, node)
    frozen = time.monotonic()

    device.freeze()
    try:
        # The engine gives the subscription up when no report came within the liveness window.
        silent = wait_for(
            "the node of a silent device is not subscribed",
            lambda: entry if (entry := summary(api, node)) is not None and entry["state"] in NOT_SUBSCRIBED else None,
            LOSS_TIMEOUT,
        )
        assert silent["freshness"] == LAST_KNOWN
        # Everything the controller had is still served, marked as what it is.
        assert (silent["endpoints"], silent["attributes"]) == (listed["endpoints"], listed["attributes"])
        assert on_off(api, node, device.light) is value
    finally:
        device.thaw()
    silence = time.monotonic() - frozen

    wait_current(api, node, RESUBSCRIBED_TIMEOUT)
    after = api.node(node)
    assert after["subscription"] == before["subscription"], "the subscription changed its handle"
    assert on_off(api, node, device.light) is value
    # The device counted on while it was served as last known: its uptime is a new report.
    assert up_time(api, node) > seconds, f"the uptime is still the one from before the {silence:.0f} s of silence"


def test_stopping_during_a_removal_leaves_no_entry(service: ControllerService, device: Device) -> None:
    """The service is stopped while it tells a silent device to drop the fabric: it stops in
    time, and the node is gone when it is back."""
    node, api = commissioned(device), ApiOperator(service)
    wait_current(api, node, RESUBSCRIBED_TIMEOUT)
    device.freeze()
    try:
        # The device does not answer, so telling it takes longer than this request waits.
        answer = api.remove(node, wait=0)
        assert answer["removed"] is False, f"a silent device was told within no time: {answer}"
        assert answer["state"] == "removing"

        code, seconds, lines = service.terminate()
        output = "\n".join(lines)
        assert code == 0, f"the service exited with {code}:\n{output[-3000:]}"
        assert seconds < STOP_TIMEOUT, f"the stop took {seconds:.1f} s"
        assert "matter-rs stopped" in output

        service.start()
        assert api.nodes() == [], "the removed node is back after the restart"
        assert api.state()["nodes"]["count"] == 0
        records = sorted(path.name for path in service.state_dir.iterdir() if f"{node:016x}" in path.name.lower())
        assert records == [], f"records of the removed node are left: {records}"
    finally:
        device.thaw()
    device.node = None


def other_user() -> str:
    """The user the socket is tried as: ``nobody``, reached with ``sudo`` without a password.
    Skips where that is not possible; ``INTEROP_REQUIRE_SUDO=1`` makes it a failure."""
    try:
        probe = subprocess.run(["sudo", "-n", "-u", OTHER_USER, "true"], capture_output=True, timeout=30, check=False)
        reason = "" if probe.returncode == 0 else probe.stderr.decode("utf-8", errors="replace").strip()
    except (OSError, subprocess.TimeoutExpired) as error:
        reason = str(error)
    if reason:
        message = f"no command can be run as {OTHER_USER} with `sudo -n` ({reason})"
        if os.environ.get("INTEROP_REQUIRE_SUDO", "") not in ("", "0", "false"):
            pytest.fail(f"{message}, and INTEROP_REQUIRE_SUDO is set")
        pytest.skip(f"{message}; set INTEROP_REQUIRE_SUDO=1 to make this a failure")
    return OTHER_USER


def test_control_socket_refuses_another_user(strict_service: ControllerService) -> None:
    """Another user of the machine does not reach the controller: the socket's mode keeps
    them out, and a socket whose mode was loosened by hand still answers them with a refusal,
    because the service asks the kernel who is on the other end."""
    user = other_user()
    state = strict_service.state_dir
    work = state.parent
    socket_path = state / "control.sock"
    own = strict_service.nodes("status")
    assert own.code == 0, own.stderr

    # The other user needs a program it can run and a way to the socket: a copy of the binary
    # in a directory open to all, and the two directories above the socket opened for the
    # time of the test. The files in the state directory keep their mode.
    stage = Path(tempfile.mkdtemp(prefix="interop-controller-other-user-"))
    modes = {path: stat.S_IMODE(path.stat().st_mode) for path in (work, state, socket_path)}
    assert modes[socket_path] == 0o600, f"the socket has mode {modes[socket_path]:o}"
    try:
        stage.chmod(0o755)
        client = stage / "matter-rs"
        shutil.copy2(strict_service.binary, client)
        client.chmod(0o755)
        work.chmod(0o755)
        state.chmod(0o755)

        def as_other() -> subprocess.CompletedProcess[str]:
            command = ["sudo", "-n", "-u", user, str(client), "nodes", "--state-dir", str(state), "--json", "status"]
            return subprocess.run(command, capture_output=True, text=True, timeout=COMMAND_TIMEOUT, check=False)

        # Mode 0600: the kernel does not let the other user connect.
        closed = as_other()
        assert closed.returncode == 1, f"{closed.stdout} / {closed.stderr}"
        assert "is for the user of the service and for root" in closed.stderr, closed.stderr
        assert "running" not in closed.stdout, closed.stdout

        # The mode loosened on purpose: the connection comes about and the service refuses it.
        socket_path.chmod(0o666)
        refused = as_other()
        assert refused.returncode == 1, f"{refused.stdout} / {refused.stderr}"
        answer = json.loads(refused.stdout)
        assert answer["error"]["code"] == "forbidden", answer
        assert "fabric" not in refused.stdout, refused.stdout
        strict_service.running().wait_for(r"a connection to the control socket was refused", COMMAND_TIMEOUT)
    finally:
        for path, mode in modes.items():
            path.chmod(mode)
        shutil.rmtree(stage, ignore_errors=True)

    # The service's own user is served as before.
    again = strict_service.nodes("status")
    assert again.code == 0, again.stderr


def test_service_logged_no_secret(service: ControllerService, strict_service: ControllerService) -> None:
    """Nothing the services printed at ``debug`` while all of the above happened carries a
    passcode, a pairing code, an onboarding payload or the token of the API."""
    for running in (service, strict_service):
        assert running.logged_lines > 20, f"{running.name} logged next to nothing"
        assert running.secret_lines == [], f"{running.name} printed a secret in lines {running.secret_lines[:10]}"
