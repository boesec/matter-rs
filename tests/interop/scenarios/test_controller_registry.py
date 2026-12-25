"""The controller's node registry against real devices.

The registry keeps what the controller knows about its commissioned nodes: their structure and
the last value of every attribute, on disk and current through one subscription per node that
the controller's subscription manager keeps alive. Its logic is tested against the fake engine
in ``crates/controller``. What only real devices can show is checked here, with the probe
``registry_probe`` (the registry on the real engine):

- a bridge under control adds and removes an endpoint, and the registry follows;
- a restarted registry serves every node at once, marked last known, before any device has
  answered, and turns current when the device answers;
- removing a node removes the controller's fabric from a device that can be reached (another
  administrator reads the device's fabric list), and forgets a device that cannot be reached,
  saying that the fabric may remain;
- the subscription of a node keeps its handle and comes back by itself when the device
  restarts and when it falls silent for longer than the liveness window.

The bridge is the engine example ``onoff_node`` as a node of its own, commissioned by a
chip-tool first; the registry probe joins as a second administrator through a commissioning
window. The other devices are a matter.js light and the ``chip-all-clusters-app`` of the
certification image, each factory-new and commissioned by the probe. The registry asks for a
short maximum interval so that a silent device is noticed within seconds.
"""

from __future__ import annotations

import contextlib
import logging
import os
import re
import shutil
import signal
import tempfile
import time
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

import pytest

from conftest import start_dut
from harness.chiptool import ChipTool
from harness.config import (
    REGISTRY_BRIDGE_DISCRIMINATOR,
    REGISTRY_WINDOW_DISCRIMINATOR,
    ControlledDevice,
    HarnessConfig,
)
from harness.controllerprobe import ON_OFF_ATTRIBUTE, ON_OFF_CLUSTER, ProbeRefusal
from harness.docker import docker_available, image_present, remove_volume, signal_container
from harness.enginedut import EngineDut
from harness.pairing import manual_pairing_code
from harness.process import ManagedProcess
from harness.redact import Redactor
from harness.registryprobe import CURRENT, LAST_KNOWN, NOT_SUBSCRIBED, SUBSCRIBED, RegistryProbe

pytestmark = [pytest.mark.docker, pytest.mark.timeout(900)]

DEVICES = ("matterjs", "all-clusters")
# The maximum interval the registry asks its devices for, in seconds.
MAX_INTERVAL = 5
# How long after the agreed maximum interval the engine gives a subscription up
# (`LIVENESS_ALLOWANCE` of the engine), in seconds.
LIVENESS_ALLOWANCE = 10
# What a slow runner may add to anything that is waited for, in seconds.
MARGIN = 60.0
# A device may agree to a longer interval than it was asked for; this bounds the wait for the
# loss of a silent device's subscription.
LOSS_TIMEOUT = 120.0 + LIVENESS_ALLOWANCE + MARGIN
# The priming report of a wildcard subscription to the all-clusters app is a few thousand
# attributes in some hundred messages.
SUBSCRIBED_TIMEOUT = 120.0
# The subscription manager tries again with growing waits; a device that was silent for a
# minute is tried again within this time after it is back.
RESUBSCRIBED_TIMEOUT = 300.0
REPORT_TIMEOUT = 30.0
POLL = 0.5
ROOT = 0
AGGREGATOR = 1
DESCRIPTOR_CLUSTER = 0x001D
ON_OFF_LIGHT = 0x0100
# The node id of the bridge on its chip-tool's fabric, and the endpoint the bridge adds.
BRIDGE_CHIPTOOL_NODE_ID = 51
ADDED_ENDPOINT = 7


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


def wait_until(what: str, condition: Callable[[], bool], timeout: float) -> None:
    """Poll ``condition`` until it holds; fail with ``what`` when it does not in time."""
    deadline = time.monotonic() + timeout
    while not condition():
        assert time.monotonic() < deadline, f"not within {timeout:.0f} s: {what}"
        time.sleep(POLL)


@dataclass
class Registry:
    """The running registry probe and its state directory."""

    probe: RegistryProbe
    state_dir: Path

    def records(self) -> list[str]:
        """The files of the state directory, relative to it."""
        return sorted(str(path.relative_to(self.state_dir)) for path in self.state_dir.rglob("*") if path.is_file())

    def record_bytes(self, node: int) -> dict[str, int]:
        """The size of every file whose name carries the node id as the registry writes it."""
        name = f"{node:016x}"
        return {
            str(path.relative_to(self.state_dir)): path.stat().st_size
            for path in self.state_dir.rglob("*")
            if path.is_file() and name in str(path).lower()
        }


@pytest.fixture(scope="module")
def registry(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger):
    """The registry probe as a native process on a temporary state directory."""
    if config.registry_probe_binary is None:
        unavailable(config, "INTEROP_REGISTRY_PROBE does not name the built registry_probe example")
    if not config.registry_probe_binary.is_file():
        pytest.fail(f"INTEROP_REGISTRY_PROBE names {config.registry_probe_binary}, which is not a file")
    state_dir = Path(tempfile.mkdtemp(prefix="interop-registry-state-"))
    spec = config.registry_probe(state_dir, MAX_INTERVAL)
    probe = RegistryProbe(spec, config.logs_dir / "registry", redactor, harness_logger).start()
    yield Registry(probe, state_dir)
    probe.stop()
    shutil.rmtree(state_dir, ignore_errors=True)


def serve_last_known_then_current(
    registry: Registry,
    node: int,
    light: int,
    freeze: Callable[[], None],
    thaw: Callable[[], None],
) -> None:
    """Restart the registry while the device is silent, then let the device answer.

    The device is stopped where it stands before the registry starts, so nothing the registry
    serves until the device goes on can have come from the device.
    """
    probe = registry.probe
    before = probe.node(node)
    on, freshness = probe.held_on_off(node, light)
    assert (before.state, before.freshness, freshness) == (SUBSCRIBED, CURRENT, CURRENT)

    freeze()
    try:
        probe.restart()
        assert probe.loaded_nodes == 1, "the restarted registry did not load its node"
        after = probe.node(node)
        assert after.state in NOT_SUBSCRIBED, f"a node whose device is silent is {after.state}"
        assert after.freshness == LAST_KNOWN
        assert after.endpoints == before.endpoints, "the structure did not survive the restart"
        assert after.attributes == before.attributes, "values did not survive the restart"
        assert probe.held_on_off(node, light) == (on, LAST_KNOWN)
        assert probe.endpoint(node, light) is not None
    finally:
        thaw()

    # Nobody tells the registry to subscribe again: it does.
    probe.wait_state(node, SUBSCRIBED, RESUBSCRIBED_TIMEOUT)
    assert probe.node(node).freshness == CURRENT
    assert probe.held_on_off(node, light) == (on, CURRENT)
    toggle_and_follow(probe, node, light)


def toggle_and_follow(probe: RegistryProbe, node: int, light: int) -> bool:
    """Toggle the light and require the registry to follow; returns the new value."""
    on, _ = probe.held_on_off(node, light)
    since = probe.mark()
    probe.toggle(node, light)
    probe.wait_value(node, light, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE, REPORT_TIMEOUT, since)
    assert probe.held_on_off(node, light) == (not on, CURRENT)
    return not on


# -- a bridge under control ------------------------------------------------------------------


@dataclass
class Bridge:
    """The engine example as a bridge, on its chip-tool's fabric."""

    dut: EngineDut
    chiptool: ChipTool

    @property
    def light(self) -> int:
        return self.dut.endpoint

    def signal(self, number: signal.Signals) -> None:
        process = self.dut.process
        assert process is not None and process.pid is not None, "the bridge is not running"
        os.kill(process.pid, number)

    def fabric_nodes(self) -> list[int]:
        """The node id the bridge has on each of its fabrics, as chip-tool reads the list."""
        process = self.chiptool.run(
            "read-fabrics",
            ("operationalcredentials", "read", "fabrics", str(BRIDGE_CHIPTOOL_NODE_ID), "0", "--fabric-filtered", "0"),
            60.0,
        )
        return [int(match.group(1)) for line in process.lines if (match := re.search(r"\bNodeID:\s*(\d+)", line))]


@pytest.fixture(scope="module")
def bridge(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger, docker: bool):
    """The engine example as a node of its own, commissioned by a chip-tool of its own."""
    if config.engine_dut_binary is None:
        unavailable(config, "INTEROP_ENGINE_DUT does not name the built onoff_node example")
    redactor.add_secret(manual_pairing_code(config.passcode, REGISTRY_BRIDGE_DISCRIMINATOR))
    state_dir = Path(tempfile.mkdtemp(prefix="interop-registry-bridge-state-"))
    dut = EngineDut(config.registry_bridge(state_dir), config.logs_dir / "registry", redactor, harness_logger).start()
    chiptool = ChipTool(
        config,
        redactor,
        harness_logger,
        config.logs_dir / "registry-chip-tool",
        component="registry-chip-tool",
        discriminator=REGISTRY_BRIDGE_DISCRIMINATOR,
    )
    running = Bridge(dut, chiptool)
    try:
        chiptool.pair(BRIDGE_CHIPTOOL_NODE_ID)
        yield running
    finally:
        # A bridge that was left stopped where it stood cannot be asked to quit.
        with contextlib.suppress(OSError, AssertionError):
            running.signal(signal.SIGCONT)
        dut.stop()
        remove_volume(chiptool.volume)
        shutil.rmtree(state_dir, ignore_errors=True)


@pytest.fixture(scope="module")
def bridge_node(registry: Registry, bridge: Bridge) -> int:
    """The bridge in the registry, joined as a second administrator; returns its node id there."""
    code = bridge.chiptool.open_commissioning_window(BRIDGE_CHIPTOOL_NODE_ID, REGISTRY_WINDOW_DISCRIMINATOR)
    node = registry.probe.commission(code)
    registry.probe.wait_state(node, SUBSCRIBED, SUBSCRIBED_TIMEOUT)
    return node


def test_registry_holds_the_structure_and_the_values_of_a_bridge(
    registry: Registry, bridge: Bridge, bridge_node: int
) -> None:
    """A commissioned bridge is subscribed to without a further step and served as it is."""
    probe, node = registry.probe, bridge_node
    info = probe.node(node)
    assert (info.state, info.freshness) == (SUBSCRIBED, CURRENT)
    assert info.handle is not None
    assert set(info.endpoints) == {ROOT, AGGREGATOR, bridge.light}
    assert probe.nodes() == {node: (SUBSCRIBED, CURRENT)}

    aggregator = probe.endpoint(node, AGGREGATOR)
    assert aggregator is not None and aggregator.parts == (bridge.light,)
    light = probe.endpoint(node, bridge.light)
    assert light is not None and ON_OFF_LIGHT in light.device_types
    assert {DESCRIPTOR_CLUSTER, ON_OFF_CLUSTER} <= set(light.clusters)

    # What the registry holds is what the device answers when it is asked.
    held, freshness = probe.held_on_off(node, bridge.light)
    assert freshness == CURRENT
    assert probe.read_on_off(node, bridge.light) is held
    toggle_and_follow(probe, node, bridge.light)


def test_registry_follows_a_bridge_that_adds_and_removes_an_endpoint(
    registry: Registry, bridge: Bridge, bridge_node: int
) -> None:
    """An endpoint the bridge adds appears with its content; one it removes is gone with its values."""
    probe, node = registry.probe, bridge_node

    since = probe.mark()
    bridge.dut.add(ADDED_ENDPOINT, "on-off-light")
    change = probe.wait_structure(node, REPORT_TIMEOUT, since)
    assert ADDED_ENDPOINT in change["added"], f"the first change of the structure was {change}"
    assert AGGREGATOR in change["changed"]

    def served() -> bool:
        added = probe.endpoint(node, ADDED_ENDPOINT)
        return (
            added is not None
            and ON_OFF_CLUSTER in added.clusters
            and probe.get(node, ADDED_ENDPOINT, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE) is not None
        )

    wait_until("the registry serves the content of the added endpoint", served, REPORT_TIMEOUT)
    added = probe.endpoint(node, ADDED_ENDPOINT)
    assert added is not None and ON_OFF_LIGHT in added.device_types
    aggregator = probe.endpoint(node, AGGREGATOR)
    assert aggregator is not None and set(aggregator.parts) == {bridge.light, ADDED_ENDPOINT}
    assert probe.held_on_off(node, ADDED_ENDPOINT) == (False, CURRENT)
    # The new endpoint is part of the node's one subscription: its changes arrive.
    assert toggle_and_follow(probe, node, ADDED_ENDPOINT) is True

    since = probe.mark()
    bridge.dut.remove(ADDED_ENDPOINT)
    change = probe.wait_structure(node, REPORT_TIMEOUT, since)
    assert change["removed"] == [ADDED_ENDPOINT], f"the change of the structure was {change}"
    assert probe.endpoint(node, ADDED_ENDPOINT) is None
    assert probe.get(node, ADDED_ENDPOINT, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE) is None
    assert set(probe.node(node).endpoints) == {ROOT, AGGREGATOR, bridge.light}


def test_restarted_registry_serves_the_bridge_as_last_known_then_current(
    registry: Registry, bridge: Bridge, bridge_node: int
) -> None:
    """After a restart the bridge is served from disk at once and subscribed to again by itself."""
    serve_last_known_then_current(
        registry,
        bridge_node,
        bridge.light,
        lambda: bridge.signal(signal.SIGSTOP),
        lambda: bridge.signal(signal.SIGCONT),
    )
    # The endpoint that was removed before the restart did not come back from the disk.
    assert registry.probe.endpoint(bridge_node, ADDED_ENDPOINT) is None


def test_removing_a_reachable_bridge_removes_the_fabric_from_it(
    registry: Registry, bridge: Bridge, bridge_node: int
) -> None:
    """The bridge drops the controller's fabric, the registry its node, and the id stays used."""
    probe, node = registry.probe, bridge_node
    assert node != BRIDGE_CHIPTOOL_NODE_ID
    assert sorted(bridge.fabric_nodes()) == sorted([BRIDGE_CHIPTOOL_NODE_ID, node])
    assert registry.record_bytes(node), f"the node has no record on disk: {registry.records()}"

    answer = probe.remove(node)
    assert answer == {"fabric": "removed"}, f"the removal ended with {answer}"

    # The other administrator sees its own fabric only.
    assert bridge.fabric_nodes() == [BRIDGE_CHIPTOOL_NODE_ID]
    assert probe.nodes() == {}
    with pytest.raises(ProbeRefusal) as unknown:
        probe.node(node)
    assert unknown.value.kind == "unknown-node"
    assert registry.record_bytes(node) == {}, "a record of the removed node is left"

    # Nor does a restart bring it back, and the next device gets another id.
    probe.restart()
    assert probe.loaded_nodes == 0
    code = bridge.chiptool.open_commissioning_window(BRIDGE_CHIPTOOL_NODE_ID, REGISTRY_WINDOW_DISCRIMINATOR)
    again = probe.commission(code)
    assert again != node, "the id of a removed node was given out again"
    probe.wait_state(again, SUBSCRIBED, SUBSCRIBED_TIMEOUT)
    assert probe.remove(again) == {"fabric": "removed"}
    assert bridge.fabric_nodes() == [BRIDGE_CHIPTOOL_NODE_ID]


# -- devices in containers -------------------------------------------------------------------


@dataclass
class Device:
    """A running device in its container, in the registry as ``node``."""

    kind: str
    device: ControlledDevice
    process: ManagedProcess
    node: int
    _config: HarnessConfig
    _redactor: Redactor
    _logger: logging.Logger

    @property
    def light(self) -> int:
        return self.device.spec.endpoint

    def restart(self) -> None:
        """Stop the container and start it again on the same state: the device keeps its fabric
        and forgets its sessions."""
        self.process.stop()
        self.process = start_dut(self.device.spec, self._config.logs_dir / "registry", self._redactor, self._logger)

    def freeze(self) -> None:
        """Stop the device's process where it stands (``SIGSTOP``); it answers nothing."""
        self._signal("SIGSTOP")

    def thaw(self) -> None:
        """Let the frozen process go on (``SIGCONT``), with the sessions it had."""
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
def device(
    request: pytest.FixtureRequest,
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
    registry: Registry,
):
    """One device, factory-new in its container, commissioned by the probe and subscribed to."""
    kind: str = request.param
    controlled, image = {
        "matterjs": (config.controlled_matterjs(), config.matterjs_image),
        "all-clusters": (config.controlled_all_clusters(), config.chip_image),
    }[kind]
    if not docker_available():
        unavailable(config, "Docker is not available; the devices for the registry run in containers")
    if not image_present(image):
        unavailable(config, f"image not present locally, pull or build it first (see README): {image}")
    for volume in controlled.spec.volumes:
        remove_volume(volume)
    process = start_dut(controlled.spec, config.logs_dir / "registry", redactor, harness_logger)
    running = Device(kind, controlled, process, 0, config, redactor, harness_logger)
    try:
        code = manual_pairing_code(controlled.passcode, controlled.discriminator)
        running.node = registry.probe.commission(code)
        registry.probe.wait_state(running.node, SUBSCRIBED, SUBSCRIBED_TIMEOUT)
        yield running
    finally:
        # A device that was left frozen cannot be stopped gracefully.
        with contextlib.suppress(RuntimeError):
            running.thaw()
        running.stop()


def test_registry_serves_a_commissioned_device(
    registry: Registry, device: Device, harness_logger: logging.Logger
) -> None:
    """The whole device is in the registry, current, and what it holds follows the device."""
    probe, node = registry.probe, device.node
    info = probe.node(node)
    assert (info.state, info.freshness) == (SUBSCRIBED, CURRENT)
    assert {ROOT, device.light} <= set(info.endpoints)
    root = probe.endpoint(node, ROOT)
    assert root is not None and DESCRIPTOR_CLUSTER in root.clusters
    assert set(root.parts) == set(info.endpoints) - {ROOT}
    light = probe.endpoint(node, device.light)
    assert light is not None and ON_OFF_CLUSTER in light.clusters

    held, _ = probe.held_on_off(node, device.light)
    assert probe.read_on_off(node, device.light) is held
    toggle_and_follow(probe, node, device.light)

    # What the node costs on disk, for the record of the run.
    probe.flush()
    sizes = registry.record_bytes(node)
    assert sizes, f"the node has no record on disk: {registry.records()}"
    harness_logger.info(
        "registry: %s is node %d with %d endpoints and %d attributes; records on disk: %s",
        device.kind,
        node,
        len(info.endpoints),
        info.attributes,
        sizes,
    )
    print(f"registry: {device.kind}: {len(info.endpoints)} endpoints, {info.attributes} attributes, records {sizes}")


def test_restarted_registry_serves_last_known_then_current(registry: Registry, device: Device) -> None:
    """After a restart the device is served from disk at once and subscribed to again by itself."""
    serve_last_known_then_current(registry, device.node, device.light, device.freeze, device.thaw)


def test_subscription_keeps_its_handle_over_a_device_restart(registry: Registry, device: Device) -> None:
    """A device that restarts is subscribed to as before, under the same handle, without a step."""
    probe, node = registry.probe, device.node
    handle = probe.node(node).handle
    assert handle is not None
    on, _ = probe.held_on_off(node, device.light)

    since = probe.mark()
    device.restart()

    # The device keeps its subscription over the restart and resumes it, or it does not and
    # the registry notices the loss and subscribes again; either way the node ends subscribed
    # and a change made after the restart arrives.
    def follows() -> bool:
        if probe.node(node).state != SUBSCRIBED:
            return False
        try:
            probe.toggle(node, device.light, MARGIN)
        except ProbeRefusal as refusal:
            # The session from before the restart is dead and is given up with this request.
            assert refusal.kind == "unreachable", f"the toggle failed otherwise: {refusal}"
            return False
        return True

    wait_until("the restarted device takes a command while its node is subscribed", follows, RESUBSCRIBED_TIMEOUT)
    probe.wait_value(node, device.light, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE, RESUBSCRIBED_TIMEOUT, since)
    wait_until(
        "the registry holds the value the device has after its restart, as current",
        lambda: probe.held_on_off(node, device.light) == (not on, CURRENT),
        RESUBSCRIBED_TIMEOUT,
    )
    assert probe.node(node).handle == handle, "the subscription changed its handle"
    toggle_and_follow(probe, node, device.light)


def test_subscription_keeps_its_handle_over_a_silence_beyond_the_liveness_window(
    registry: Registry, device: Device
) -> None:
    """A device that is silent for too long turns last known; when it is back, current again."""
    probe, node = registry.probe, device.node
    before = probe.node(node)
    assert before.state == SUBSCRIBED and before.handle is not None
    on, _ = probe.held_on_off(node, device.light)

    since = probe.mark()
    device.freeze()
    try:
        # The engine gives the subscription up when no report came within the liveness window.
        probe.wait_state(node, NOT_SUBSCRIBED, LOSS_TIMEOUT, since)
        silent = probe.node(node)
        assert silent.freshness == LAST_KNOWN
        assert silent.handle == before.handle
        # Everything the registry had is still served, marked as what it is.
        assert silent.attributes == before.attributes
        assert probe.held_on_off(node, device.light) == (on, LAST_KNOWN)
    finally:
        back = probe.mark()
        device.thaw()

    probe.wait_state(node, SUBSCRIBED, RESUBSCRIBED_TIMEOUT, back)
    after = probe.node(node)
    assert after.freshness == CURRENT
    assert after.handle == before.handle, "the subscription changed its handle"
    assert probe.held_on_off(node, device.light) == (on, CURRENT)
    toggle_and_follow(probe, node, device.light)


def test_removing_a_silent_device_forgets_it_and_says_the_fabric_may_remain(registry: Registry, device: Device) -> None:
    """A device that cannot be told is removed all the same; the answer says what is left."""
    probe, node = registry.probe, device.node
    device.freeze()
    answer = probe.remove(node)
    assert answer["fabric"] == "may-remain", f"the removal of a silent device ended with {answer}"
    assert answer.get("reason"), "the answer does not say why the fabric may remain"

    assert probe.nodes() == {}
    assert registry.record_bytes(node) == {}, "a record of the removed node is left"
    probe.restart()
    assert probe.loaded_nodes == 0
