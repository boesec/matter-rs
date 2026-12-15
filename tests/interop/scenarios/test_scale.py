"""A node with several hundred bridged devices: commissioning, wildcard subscriptions, reports
for changes, and devices added and removed while it runs, against chip-tool and matter.js.

The engine example runs a second time as its own device under test (module fixtures): without
its initial light, with ``INTEROP_SCALE_DEVICES`` mixed devices (250 by default, every fifth one
composed of a bridged node and two lights) and an endpoint capacity that leaves room for exactly
what the scenarios add at run time. The scenarios run in file order on one chip-tool fabric; the
matter.js shell joins as a second fabric. The last scenario stops the node and prints its memory
use, which is where the numbers for the footprint budgets of a large bridge come from.
"""

from __future__ import annotations

import logging
import re
import shutil
import tempfile
from dataclasses import dataclass
from pathlib import Path

import pytest

from harness.chiptool import UNSUPPORTED_ENDPOINT, ChipTool, ChipToolInteractive
from harness.config import HarnessConfig
from harness.docker import remove_volume
from harness.enginedut import EngineDut
from harness.pairing import manual_pairing_code
from harness.redact import Redactor
from harness.scale import ScalePlan, scale_devices, scale_discriminator, scale_dut
from harness.shell import MatterShell

pytestmark = [pytest.mark.docker, pytest.mark.timeout(900)]

SCALE_CHIPTOOL_NODE_ID = 41
SCALE_SHELL_NODE_ID = 42
ROOT = 0
AGGREGATOR = 1
DESCRIPTOR_CLUSTER = 0x001D
PARTS_LIST = 0x0003
BOOLEAN_STATE_CLUSTER = 0x0045
ON_OFF_CLUSTER = 0x0006
# What the scenarios add at run time: one single device and one composed device with two parts.
RUNTIME_ENDPOINTS = 4
# More changes at once than the engine tracks one by one, so that it falls back to reporting
# whole endpoints or the whole node; every change must still arrive.
BURST_CHANGES = 40
# Commissioning and the priming report of a wildcard subscription grow with the node.
PAIR_TIMEOUT = 300.0
SUBSCRIBE_TIMEOUT = 300.0
# A report after a change: the subscriptions ask for a maximum interval of 10 seconds, and a
# report of the whole node takes a few hundred messages.
REPORT_TIMEOUT = 60.0


@dataclass
class ScaleNode:
    """The running scale node, its plan and the endpoints the scenarios add at run time."""

    dut: EngineDut
    plan: ScalePlan

    @property
    def added_single(self) -> int:
        return self.plan.next_endpoint

    @property
    def added_parent(self) -> int:
        return self.plan.next_endpoint + 1

    @property
    def added_parts(self) -> tuple[int, int]:
        return (self.plan.next_endpoint + 2, self.plan.next_endpoint + 3)

    @property
    def beyond_capacity(self) -> int:
        return self.plan.next_endpoint + RUNTIME_ENDPOINTS

    @property
    def bridged(self) -> set[int]:
        """Every endpoint of the plan: what the aggregator lists before anything is added."""
        return set(self.plan.endpoint_ids)


@pytest.fixture(scope="module")
def scale_node(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger, docker: bool):
    """The engine example with the planned devices, added before any controller connects."""
    if config.engine_dut_binary is None:
        message = "INTEROP_ENGINE_DUT does not name the built onoff_node example; the scale scenarios need it"
        if config.require_docker:
            pytest.fail(message)
        pytest.skip(message)
    # The node announces a manual pairing code of its own; it is a secret like the others.
    redactor.add_secret(manual_pairing_code(config.passcode, scale_discriminator()))
    plan = ScalePlan.mixed(scale_devices())
    state_dir = Path(tempfile.mkdtemp(prefix="interop-scale-state-"))
    spec = scale_dut(config, state_dir, len(plan.endpoints) + RUNTIME_ENDPOINTS)
    dut = EngineDut(spec, config.logs_dir / "dut", redactor, harness_logger).start()
    try:
        plan.apply(dut)
    except BaseException:
        dut.stop()
        shutil.rmtree(state_dir, ignore_errors=True)
        raise
    print(f"scale DUT: {len(plan.devices)} devices on {len(plan.endpoints)} endpoints")
    yield ScaleNode(dut, plan)
    dut.stop()
    shutil.rmtree(state_dir, ignore_errors=True)


@pytest.fixture(scope="module")
def scale_chiptool(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger, scale_node: ScaleNode):
    """A chip-tool with its own fabric for the scale node, filtering on its discriminator."""
    tool = ChipTool(
        config,
        redactor,
        harness_logger,
        config.logs_dir / "scale-chip-tool",
        component="scale-chip-tool",
        discriminator=scale_discriminator(),
    )
    yield tool
    remove_volume(tool.volume)


@pytest.fixture(scope="module")
def scale_commissioned(scale_node: ScaleNode, scale_chiptool: ChipTool) -> int:
    """The scale node on its chip-tool's fabric; returns chip-tool's node id for it."""
    scale_chiptool.pair(SCALE_CHIPTOOL_NODE_ID, timeout=PAIR_TIMEOUT)
    return SCALE_CHIPTOOL_NODE_ID


def test_scale_chiptool_commissions_and_reads_every_device(
    scale_node: ScaleNode, scale_chiptool: ChipTool, scale_commissioned: int
) -> None:
    """chip-tool commissions the node; the aggregator and the root list every planned endpoint."""
    node, plan = scale_commissioned, scale_node.plan

    aggregator_parts = scale_chiptool.read_parts_list(node, AGGREGATOR)
    assert len(aggregator_parts) == len(set(aggregator_parts)), "the aggregator lists an endpoint twice"
    assert set(aggregator_parts) == scale_node.bridged, (
        f"aggregator PartsList has {len(aggregator_parts)} entries, the plan {len(plan.endpoints)}"
    )
    root_parts = scale_chiptool.read_parts_list(node, ROOT)
    assert set(root_parts) == scale_node.bridged | {AGGREGATOR}, f"root PartsList has {len(root_parts)} entries"

    # A composed device in the middle of the plan lists its two parts, and nothing else does.
    composed = plan.composed[len(plan.composed) // 2]
    assert scale_chiptool.read_parts_list(node, composed.endpoint) == list(composed.parts)
    # The last device sits at the highest endpoint id, far beyond one byte.
    last_light = next(p for p in reversed(plan.endpoints) if p.device_type == "on-off-light")
    assert scale_chiptool.read_on_off(node, last_light.endpoint) is False


def test_scale_chiptool_wildcard_subscription_reports_changes_adds_and_removals(
    scale_node: ScaleNode,
    scale_chiptool: ChipTool,
    scale_commissioned: int,
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
) -> None:
    """One wildcard subscription sees the whole node, single changes, a burst, an add and a removal.

    The priming report must name every endpoint. A burst of more changes than the engine tracks
    one by one must still deliver every new value. A device added at run time is reported and
    listed; one more than the capacity allows is refused without disturbing the node; a removed
    device answers UnsupportedEndpoint and leaves the lists.

    While the session holds the subscription, nothing else talks to the node as chip-tool: every
    one-shot command opens a session of the same controller node and leaves it behind unclosed,
    and the node sends reports on the peer's most recently used session. Everything is therefore
    checked from the reports first and read back after the session ended.
    """
    node, plan, dut = scale_commissioned, scale_node.plan, scale_node.dut
    single, parent, parts = scale_node.added_single, scale_node.added_parent, scale_node.added_parts
    parts_list = (AGGREGATOR, DESCRIPTOR_CLUSTER, PARTS_LIST)
    version_before = scale_chiptool.read_configuration_version(node)

    session = ChipToolInteractive(
        scale_chiptool, config, redactor, harness_logger, config.logs_dir / "scale-chip-tool", label="wildcard"
    )
    try:
        session.start()
        before = session.mark()
        since = session.subscribe_all(node, timeout=SUBSCRIBE_TIMEOUT)
        primed = session.reported_endpoints(before, since)
        expected = scale_node.bridged | {ROOT, AGGREGATOR}
        assert primed == expected, (
            f"the priming report names {len(primed)} endpoints, expected {len(expected)}; "
            f"missing {sorted(expected - primed)[:20]}, unexpected {sorted(primed - expected)[:20]}"
        )

        # One change on the last single device.
        probe_endpoint = plan.planned(plan.singles[-1].endpoint)
        probe = probe_endpoint.probe
        assert probe is not None
        dut.set(probe_endpoint.endpoint, probe.cluster, probe.attribute, probe.value)
        session.wait_for_values(
            {(probe_endpoint.endpoint, probe.cluster, probe.attribute): probe.chip_tool_value}, REPORT_TIMEOUT, since
        )

        # A burst of changes all over the node, single devices and parts of composed ones.
        burst = plan.spread(BURST_CHANGES, exclude={probe_endpoint.endpoint, plan.singles[-2].endpoint})
        assert burst, "the plan has no endpoint left for a burst"
        since = session.mark()
        for planned in burst:
            assert planned.probe is not None
            dut.set(planned.endpoint, planned.probe.cluster, planned.probe.attribute, planned.probe.value)
        session.wait_for_values(
            {
                (planned.endpoint, planned.probe.cluster, planned.probe.attribute): planned.probe.chip_tool_value
                for planned in burst
                if planned.probe is not None
            },
            2 * REPORT_TIMEOUT,
            since,
        )

        # A single and a composed device added while subscribed: the new endpoints are reported
        # with their values, the aggregator's list grows by all four and the parent lists its parts.
        since = session.mark()
        dut.add(single, "contact-sensor")
        dut.add(parent, "bridged-node")
        dut.add(parts[0], "on-off-light", parent=parent, tags=["7:1"])
        dut.add(parts[1], "on-off-light", parent=parent, tags=["7:2"])
        session.wait_for_values(
            {
                (single, BOOLEAN_STATE_CLUSTER, 0x0000): r"StateValue:\s*FALSE",
                (parts[0], ON_OFF_CLUSTER, 0x0000): r"OnOff:\s*FALSE",
                (parts[1], ON_OFF_CLUSTER, 0x0000): r"OnOff:\s*FALSE",
                (parent, DESCRIPTOR_CLUSTER, PARTS_LIST): r"PartsList:\s*2 entries",
                parts_list: rf"PartsList:\s*{len(plan.endpoints) + 4} entries",
            },
            REPORT_TIMEOUT,
            since,
        )

        # The node is full now: one more device is refused, and only that device. The
        # subscription keeps reporting.
        reason = dut.err(f"add {scale_node.beyond_capacity} on-off-light")
        assert "capacity" in reason, reason
        since = session.mark()
        dut.set(parts[1], ON_OFF_CLUSTER, 0x0000, "true")
        session.wait_for_values({(parts[1], ON_OFF_CLUSTER, 0x0000): r"OnOff:\s*TRUE"}, REPORT_TIMEOUT, since)

        # Removing the composed device takes its parts along; the subscriber learns the shorter
        # list. The single device stays for the matter.js scenario to remove.
        since = session.mark()
        dut.remove(parent)
        session.wait_for_values({parts_list: rf"PartsList:\s*{len(plan.endpoints) + 1} entries"}, REPORT_TIMEOUT, since)
        # The freed capacity is usable again, and the subscriber follows.
        since = session.mark()
        dut.add(parent, "bridged-node")
        session.wait_for_values({parts_list: rf"PartsList:\s*{len(plan.endpoints) + 2} entries"}, REPORT_TIMEOUT, since)
        since = session.mark()
        dut.remove(parent)
        session.wait_for_values({parts_list: rf"PartsList:\s*{len(plan.endpoints) + 1} entries"}, REPORT_TIMEOUT, since)
    finally:
        session.close()

    # Read back what the reports said.
    assert set(scale_chiptool.read_parts_list(node, AGGREGATOR)) == scale_node.bridged | {single}
    assert scale_chiptool.read_value("booleanstate", "state-value", "StateValue", node, single) == "FALSE"
    for gone in (parts[0], scale_node.beyond_capacity):
        failure = scale_chiptool.read_failure("onoff", "on-off", node, gone)
        assert UNSUPPORTED_ENDPOINT in failure, failure
    assert scale_chiptool.read_configuration_version(node) > version_before


def test_scale_matterjs_subscribes_and_follows_changes(
    scale_node: ScaleNode,
    scale_chiptool: ChipTool,
    scale_commissioned: int,
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
) -> None:
    """The matter.js shell joins as a second fabric, subscribes to everything and follows the node.

    matter.js reads the whole node when it commissions and again when it subscribes; it must
    know every endpoint afterwards, see a changed value, a device added at run time and the
    removal of one.
    """
    node, plan, dut = scale_commissioned, scale_node.plan, scale_node.dut
    shell_node = SCALE_SHELL_NODE_ID
    single = scale_node.added_single
    added = scale_node.added_parent

    code = scale_chiptool.open_commissioning_window(node, (scale_discriminator() + 1) & 0xFFF)
    shell = MatterShell(
        config, redactor, harness_logger, config.logs_dir / "scale-matterjs-shell", component="scale-shell"
    )
    try:
        shell.start()
        shell.pair(shell_node, code, timeout=PAIR_TIMEOUT)
        since = shell.subscribe(shell_node, timeout=SUBSCRIBE_TIMEOUT)

        assert shell.process is not None
        known = {
            int(match.group(1))
            for line in shell.process.lines
            if (match := re.search(r"\.ep\d+ ready endpoint#: (\d+)\b", line))
        }
        expected = scale_node.bridged | {AGGREGATOR, single}
        assert known >= expected, f"matter.js knows {len(known)} endpoints, missing {sorted(expected - known)[:20]}"

        # A change on a single device the chip-tool scenario left alone.
        probe_endpoint = plan.planned(plan.singles[-2].endpoint)
        probe = probe_endpoint.probe
        assert probe is not None
        dut.set(probe_endpoint.endpoint, probe.cluster, probe.attribute, probe.value)
        shell.wait_for(
            rf"Attribute {shell_node}/{probe_endpoint.endpoint}/{probe.cluster}/{probe.shell_attribute} "
            rf"changed to {probe.shell_value}\b",
            REPORT_TIMEOUT,
            since,
        )

        # A device added at run time appears in the reported lists and is usable.
        since = shell.mark()
        dut.add(added, "on-off-light")
        shell.wait_for(rf"partsList changed to \[[^\]]*(?<![0-9]){added}(?![0-9])", REPORT_TIMEOUT, since)
        shell.wait_for(rf"\.ep{added} ready endpoint#: {added}\b", REPORT_TIMEOUT, since)
        since = shell.mark()
        dut.set(added, ON_OFF_CLUSTER, 0x0000, "true")
        shell.wait_for(
            rf"Attribute {shell_node}/{added}/{ON_OFF_CLUSTER}/onOff changed to true\b", REPORT_TIMEOUT, since
        )

        # Removals: the one added here and the one the chip-tool scenario left.
        for endpoint in (added, single):
            since = shell.mark()
            dut.remove(endpoint)
            shell.wait_for(
                rf"partsList changed to \[(?![^\]]*(?<![0-9]){endpoint}(?![0-9]))[^\]]*\]", REPORT_TIMEOUT, since
            )
    finally:
        shell.close()
        remove_volume(shell.volume)

    # chip-tool's fabric sees the node as planned again.
    assert set(scale_chiptool.read_parts_list(node, AGGREGATOR)) == scale_node.bridged


def test_scale_node_reports_its_memory_use(scale_node: ScaleNode, harness_logger: logging.Logger) -> None:
    """The node stops cleanly after everything above and prints its memory use.

    The resident set comes from the kernel while the node still runs, the heap peak from the
    example's own counting allocator when it exits. Both are recorded, not judged: budgets for a
    large bridge are derived from them.
    """
    dut, plan = scale_node.dut, scale_node.plan
    process = dut.process
    assert process is not None and process.pid is not None

    status = Path(f"/proc/{process.pid}/status").read_text(encoding="utf-8")
    memory = {
        match.group(1): int(match.group(2)) for match in re.finditer(r"^(VmRSS|VmHWM):\s*(\d+) kB$", status, re.M)
    }
    assert set(memory) == {"VmRSS", "VmHWM"}, status

    since = process.mark()
    dut.ok("quit")
    heap_peak = int(process.wait_for(r"^heap peak: (\d+)$", 30.0, since).group(1))
    heap_current = int(process.wait_for(r"^heap current: (\d+)$", 30.0, since).group(1))
    assert process.wait(30.0) == 0
    assert heap_peak > 0 and heap_peak >= heap_current

    summary = (
        f"scale DUT memory with {len(plan.devices)} devices on {len(plan.endpoints)} endpoints: "
        f"VmRSS {memory['VmRSS']} kB, VmHWM {memory['VmHWM']} kB, "
        f"heap peak {heap_peak} bytes, heap current at exit {heap_current} bytes"
    )
    harness_logger.info(summary)
    print(summary)
