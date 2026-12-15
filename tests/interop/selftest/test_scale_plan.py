"""The scale plan, the scale DUT's command line and the scanner for chip-tool's report output."""

from __future__ import annotations

import logging
import sys
from pathlib import Path

import pytest

from harness.chiptool import ReportScanner
from harness.config import DutSpec, HarnessConfig
from harness.enginedut import EngineDut
from harness.redact import Redactor
from harness.scale import (
    PROBES,
    ScalePlan,
    scale_devices,
    scale_discriminator,
    scale_dut,
    scale_port,
)

LOGGER = logging.getLogger("interop.selftest")

# A stand-in for the example that echoes every command and then answers it `ok`.
RECORDING_DUT = """
import sys
print('onoff_node: ready', flush=True)
for line in sys.stdin:
    print('seen ' + line.strip(), flush=True)
    print('ok', flush=True)
    if line.split()[:1] == ['quit']:
        print('event Stopped Requested', flush=True)
        break
"""


def test_default_plan_has_250_devices_on_350_endpoints() -> None:
    plan = ScalePlan.mixed(250)
    assert len(plan.devices) == 250
    assert len(plan.composed) == 50 and len(plan.singles) == 200
    assert len(plan.endpoints) == 200 + 50 * 3
    # Consecutive ids from 2 on, so the highest lies far beyond one byte.
    assert plan.endpoint_ids == tuple(range(2, 352))
    assert plan.next_endpoint == 352


def test_plan_mixes_device_types_and_composes_every_fifth() -> None:
    plan = ScalePlan.mixed(10)
    assert [device.device_type for device in plan.devices] == [
        "on-off-light",
        "dimmable-light",
        "contact-sensor",
        "temperature-sensor",
        "bridged-node",
        "dimmable-light",
        "contact-sensor",
        "temperature-sensor",
        "on-off-light",
        "bridged-node",
    ]
    composed = plan.devices[4]
    assert composed.endpoint == 6 and composed.parts == (7, 8) and composed.endpoints == (6, 7, 8)
    parent, first, second = (plan.planned(endpoint) for endpoint in composed.endpoints)
    assert parent.parent is None and parent.tags == () and parent.probe is None
    assert (first.parent, first.tags, first.device_type) == (6, ("7:1",), "on-off-light")
    assert (second.parent, second.tags) == (6, ("7:2",))
    # A parent is planned before its parts.
    order = plan.endpoint_ids
    assert order.index(6) < order.index(7) < order.index(8)


def test_empty_plan_and_unknown_endpoint() -> None:
    plan = ScalePlan.mixed(0)
    assert plan.devices == () and plan.endpoints == () and plan.next_endpoint == 2
    assert plan.spread(5) == ()
    with pytest.raises(KeyError):
        plan.planned(2)
    with pytest.raises(ValueError):
        ScalePlan.mixed(-1)


def test_spread_picks_distinct_probed_endpoints_without_the_excluded() -> None:
    plan = ScalePlan.mixed(250)
    excluded = {plan.singles[-1].endpoint, plan.singles[-2].endpoint}
    chosen = plan.spread(40, exclude=excluded)
    ids = [planned.endpoint for planned in chosen]
    assert len(ids) == 40 and len(set(ids)) == 40
    assert not set(ids) & excluded
    assert all(planned.probe is not None for planned in chosen)
    # Parts of composed devices and every single device type take part.
    assert any(planned.parent is not None for planned in chosen)
    assert {planned.device_type for planned in chosen} == set(PROBES)
    # A small plan gives what it has.
    assert len(ScalePlan.mixed(3).spread(40)) == 3


def test_scale_settings_follow_the_environment() -> None:
    assert (scale_port({}), scale_discriminator({}), scale_devices({})) == (5546, 3846, 250)
    env = {"INTEROP_SCALE_DUT_PORT": "5600", "INTEROP_SCALE_DISCRIMINATOR": "0xF10", "INTEROP_SCALE_DEVICES": "150"}
    assert (scale_port(env), scale_discriminator(env), scale_devices(env)) == (5600, 0xF10, 150)
    with pytest.raises(ValueError):
        scale_devices({"INTEROP_SCALE_DEVICES": "0"})


def test_scale_dut_starts_without_a_light_and_with_the_capacity(tmp_path: Path) -> None:
    config = HarnessConfig.from_env({"INTEROP_ENGINE_DUT": "/opt/onoff_node", "INTEROP_ENGINE_INTERFACE": "eth7"})
    spec = scale_dut(config, tmp_path, 354)
    command = list(spec.command)
    assert command[0] == "/opt/onoff_node"
    assert command[command.index("--endpoint-capacity") + 1] == "354"
    assert command[command.index("--port") + 1] == "5546"
    assert command[command.index("--discriminator") + 1] == "3846"
    assert command[command.index("--interface") + 1] == "eth7"
    assert "--no-initial-device" in command and "--heap-stats" in command
    # The pairing code is never asked for: nothing may print it.
    assert "--print-pairing" not in command
    assert spec.stdin and spec.name == "engine-scale-node"

    with pytest.raises(ValueError):
        scale_dut(HarnessConfig.from_env({}), tmp_path, 10)


def test_plan_is_applied_in_order_with_parents_and_tags(tmp_path: Path) -> None:
    spec = DutSpec(
        name="recording-dut",
        command=(sys.executable, "-u", "-c", RECORDING_DUT),
        ready_pattern=r"onoff_node: ready",
        ready_timeout=30.0,
        endpoint=2,
        stdin=True,
    )
    dut = EngineDut(spec, tmp_path, Redactor([]), LOGGER).start()
    try:
        ScalePlan.mixed(5).apply(dut)
        assert dut.process is not None
        assert dut.process.pid is not None
        seen = [line[5:] for line in dut.process.lines if line.startswith("seen ")]
    finally:
        dut.stop()
    assert seen == [
        "add 2 on-off-light",
        "add 3 dimmable-light",
        "add 4 contact-sensor",
        "add 5 temperature-sensor",
        "add 6 bridged-node",
        "add 7 on-off-light parent=6 tag=7:1",
        "add 8 on-off-light parent=6 tag=7:2",
    ]


REPORT = """\
[1765800000.000] [7:9] [TOO] Endpoint: 300 Cluster: 0x0000_0006 Attribute 0x0000_0000 DataVersion: 12
[1765800000.001] [7:9] [TOO]   OnOff: FALSE
[1765800000.002] [7:9] [TOO] Endpoint: 301 Cluster: 0x0000_0006 Attribute 0x0000_0000 DataVersion: 7
[1765800000.003] [7:9] [TOO]   OnOff: TRUE
[1765800000.004] [7:9] [TOO] Endpoint: 301 Cluster: 0x0000_001D Attribute 0x0000_0003 DataVersion: 3
[1765800000.005] [7:9] [TOO]   PartsList: 0 entries
[1765800000.006] [7:9] [TOO] Endpoint: 5 Cluster: 0x0000_0402 Attribute 0x0000_0000 DataVersion: 3
[1765800000.007] [7:9] [TOO]   MeasuredValue: 1875
""".splitlines()


def test_report_scanner_ties_a_value_to_its_attribute() -> None:
    on = r"OnOff:\s*TRUE"
    scanner = ReportScanner({(300, 0x0006, 0): on, (301, 0x0006, 0): on, (5, 0x0402, 0): r"MeasuredValue:\s*1875\b"})
    scanner.feed(REPORT)
    # Endpoint 300 reported FALSE; the TRUE of endpoint 301 does not count for it.
    assert scanner.pending == ((300, 0x0006, 0),)
    assert scanner.endpoints == {5, 300, 301}


def test_report_scanner_keeps_its_place_between_feeds() -> None:
    scanner = ReportScanner({(301, 0x0006, 0): r"OnOff:\s*TRUE"})
    # The header arrives in one read of the output, the value in the next.
    scanner.feed(REPORT[:3])
    assert scanner.pending == ((301, 0x0006, 0),)
    scanner.feed(REPORT[3:])
    assert scanner.pending == ()


def test_report_scanner_without_expectations_collects_endpoints() -> None:
    scanner = ReportScanner()
    scanner.feed([*REPORT, "unrelated line", "  OnOff: TRUE"])
    assert scanner.pending == ()
    assert scanner.endpoints == {5, 300, 301}
