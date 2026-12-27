"""The power and energy readings of a controlled plug on the fabrics the node is paired with.

``matter-rs run`` in controller mode bridges a plug that measures on with its Electrical
Sensor: the device type and its three clusters on the endpoint the plug has anyway. The logic
is tested in the crates against a fake device; what only a real device and a second,
independent controller can show is here, on a matter.js plug (``measuring-plug.mjs``) and the
matter.js shell, in this order:

- the plug is commissioned with all parts bridged on; the controller holds its readings;
- the shell commissions the node of the service and finds one bridged device: a plug and an
  Electrical Sensor on one endpoint, with the three clusters, the features of the device and
  the power topology said for this node (the device lists a set of endpoints that is its
  plug alone, the bridged device says that it measures its own endpoint);
- the shell reads the readings: the values are the device's, above 32 bits without loss, the
  current that is not measured as a null, the accuracies with their ranges;
- the shell subscribes: a reading that changes on the device is reported with the event of
  the energy measurement, a reading that does not change is not reported;
- the bridged plug keeps its endpoint and its sensor over a restart of the service.

The plug's power grows by one milliwatt and its energy by one watt hour every two seconds, so
a reading read later is never below one read earlier.
"""

from __future__ import annotations

import logging
import re
import shutil
import tempfile
from dataclasses import dataclass
from pathlib import Path

import pytest

from conftest import start_dut
from harness.config import INTEROP_ROOT, ControlledDevice, HarnessConfig
from harness.controllerservice import (
    ACCEPT_DEVELOPMENT_DEVICES,
    SUCCEEDED,
    CliOperator,
    ControllerService,
    ControllerSettings,
    attribute,
    build_controller_binary,
    wait_current,
    wait_for,
)
from harness.docker import docker_available, image_present, remove_volume
from harness.pairing import manual_pairing_code
from harness.process import HarnessError, ManagedProcess
from harness.redact import Redactor
from harness.servicedut import ServiceBuild
from harness.shell import MatterShell

# The build of the binary runs inside the first scenario's setup when no binary is named.
pytestmark = [pytest.mark.docker, pytest.mark.timeout(1800)]

# This service and its plug run next to the others of the session.
READINGS_CONTROLLER_PORT = 5580
# The shell finds the node by a manual pairing code, which carries the upper four bits of the
# discriminator only: they differ from those of every other node of the run.
READINGS_CONTROLLER_DISCRIMINATOR = 0x999
READINGS_CONTROLLER_API_PORT = 5581
READINGS_PLUG_PORT = 5582
PAA_DIR = INTEROP_ROOT / "paa"
MAX_INTERVAL = 5
SUBSCRIBED_TIMEOUT = 180.0
RESUBSCRIBED_TIMEOUT = 300.0
REPORT_TIMEOUT = 90.0
PAIR_TIMEOUT = 300.0
# The node id of the service on the shell's fabric.
SHELL_NODE_ID = 91
AGGREGATOR = 1

DESCRIPTOR = 0x001D
POWER = 0x0090
ENERGY = 0x0091
TOPOLOGY = 0x009C
VOLTAGE = 0x0004
ACTIVE_POWER = 0x0008
CUMULATIVE_ENERGY_IMPORTED = 0x0001
PLUG_DEVICE_TYPE = 0x010A
ELECTRICAL_SENSOR = 0x0510
BRIDGED_NODE = 0x0013

# What ``measuring-plug.mjs`` starts with: neither fits 32 bits.
FIRST_POWER_MW = 4_300_000_123
FIRST_ENERGY_MWH = 9_000_000_000_123
VOLTAGE_MV = 230_100


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


@dataclass
class Shared:
    """The plug, the shell, and what the scenarios hand on to each other."""

    device: ControlledDevice
    process: ManagedProcess
    shell: MatterShell
    # The node the plug is on the controller's fabric.
    node: int | None = None
    # The endpoint the plug has on the node of the service, for the shell.
    bridged: int | None = None

    @property
    def plug(self) -> int:
        return self.device.spec.endpoint

    @property
    def code(self) -> str:
        return manual_pairing_code(self.device.passcode, self.device.discriminator)


@pytest.fixture(scope="module")
def controller_build(config: HarnessConfig, harness_logger: logging.Logger) -> ServiceBuild:
    try:
        return build_controller_binary(harness_logger)
    except HarnessError as error:
        unavailable(config, str(error))
        raise


@pytest.fixture(scope="module")
def shared(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger):
    """The matter.js plug, factory-new in its container, and a shell with a fabric of its own
    for the node of the service."""
    if not docker_available():
        unavailable(config, "Docker is not available; the plug and the shell run in containers")
    if not image_present(config.matterjs_image):
        unavailable(config, f"image not present locally, build it first (see README): {config.matterjs_image}")
    device = config.controlled_measuring_plug(READINGS_PLUG_PORT)
    logs = config.logs_dir / "controller-readings"
    shell = MatterShell(config, redactor, harness_logger, logs, node_num=3, component="readings-shell")
    for volume in (*device.spec.volumes, shell.volume):
        remove_volume(volume)
    process = None
    try:
        process = start_dut(device.spec, logs, redactor, harness_logger)
        yield Shared(device, process, shell)
    finally:
        shell.close()
        if process is not None:
            process.stop()
        for volume in (*device.spec.volumes, shell.volume):
            remove_volume(volume)


@pytest.fixture(scope="module")
def service(
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
    controller_build: ServiceBuild,
    shared: Shared,
):
    """A service in controller mode; the plug is its only device."""
    work_dir = Path(tempfile.mkdtemp(prefix="interop-controller-readings-"))
    settings = ControllerSettings(
        port=READINGS_CONTROLLER_PORT,
        discriminator=READINGS_CONTROLLER_DISCRIMINATOR,
        api_port=READINGS_CONTROLLER_API_PORT,
        max_nodes=2,
        report_interval=MAX_INTERVAL,
        trust_dir=PAA_DIR,
        accept=ACCEPT_DEVELOPMENT_DEVICES,
    )
    running = ControllerService(
        controller_build.binary,
        config,
        work_dir,
        config.logs_dir / "controller-readings",
        redactor,
        harness_logger,
        settings,
        name="controller-readings",
    )
    running.start()
    yield running
    running.stop()
    shutil.rmtree(work_dir, ignore_errors=True)


def node_of(shared: Shared) -> int:
    if shared.node is None:
        pytest.skip("the controller did not commission the plug in the first scenario")
    return shared.node


def bridged_of(shared: Shared) -> int:
    if shared.bridged is None:
        pytest.skip("the shell did not find the bridged plug in the scenario before this one")
    return shared.bridged


def held(service: ControllerService, node: int, endpoint: int, cluster: int, attribute_id: int) -> int:
    """The reading the controller holds of the device."""
    value = attribute(CliOperator(service).node(node), endpoint, cluster, attribute_id)
    if isinstance(value, dict):
        value = value.get("0", value.get("energy"))
    assert isinstance(value, int) and not isinstance(value, bool), f"the controller holds {value!r}"
    return value


def changes(shell: MatterShell, since: int, path: str) -> list[int]:
    """The values the shell was reported for the attribute ``path`` since ``since``, in order."""
    assert shell.process is not None
    pattern = re.compile(rf"Attribute {re.escape(path)} changed to (?:\{{\"energy\":)?\"?(-?\d+)")
    return [int(match.group(1)) for line in shell.process.lines[since:] if (match := pattern.search(line))]


def test_measuring_plug_is_commissioned_with_its_readings(service: ControllerService, shared: Shared) -> None:
    """One step commissions the plug and bridges all of it on; the controller holds readings
    that do not fit 32 bits as the numbers they are."""
    cli = CliOperator(service)
    end = cli.commission(shared.code, "Interop plug", {"bridged": "all"})
    assert end["state"] == SUCCEEDED, f"the commissioning ended as {end}"
    node = int(end["node"])
    wait_current(cli, node, SUBSCRIBED_TIMEOUT)
    shared.node = node

    exposure = cli.exposure(node)
    parts = {part["endpoint"]: part for part in exposure["parts"]}
    assert parts[shared.plug]["kind"] == "on-off-plug-in-unit", exposure["parts"]
    assert parts[shared.plug]["bridged"] is True
    assert held(service, node, shared.plug, POWER, ACTIVE_POWER) >= FIRST_POWER_MW
    assert held(service, node, shared.plug, POWER, VOLTAGE) == VOLTAGE_MV
    service.running().wait_for(r"part bridged on.*electrical_sensor=true", 30.0)


def test_shell_finds_the_plug_with_its_electrical_sensor(
    config: HarnessConfig, service: ControllerService, shared: Shared
) -> None:
    """The shell joins the node of the service: its one bridged device is a plug and an
    Electrical Sensor on one endpoint, with the sensor's clusters as the device has them."""
    node_of(shared)
    shell = shared.shell
    shell.start()
    shell.pair(
        SHELL_NODE_ID, manual_pairing_code(config.passcode, READINGS_CONTROLLER_DISCRIMINATOR), timeout=PAIR_TIMEOUT
    )
    parts = shell.read_attribute("descriptor", "partslist", SHELL_NODE_ID, AGGREGATOR)
    assert len(parts) == 1, f"the readings took endpoints of their own: {parts}"
    bridged = int(parts[0])

    device_types = {
        entry["deviceType"] for entry in shell.read_attribute("descriptor", "devicetypelist", SHELL_NODE_ID, bridged)
    }
    assert device_types == {PLUG_DEVICE_TYPE, ELECTRICAL_SENSOR, BRIDGED_NODE}, device_types
    servers = shell.read_attribute("descriptor", "serverlist", SHELL_NODE_ID, bridged)
    assert {POWER, ENERGY, TOPOLOGY} <= set(servers), servers
    assert shell.read_attribute("descriptor", "partslist", SHELL_NODE_ID, bridged) == []

    # The features of the measuring clusters are the device's.
    power = shell.read_attribute("electricalpowermeasurement", "featuremap", SHELL_NODE_ID, bridged)
    assert [name for name, on in power.items() if on] == ["alternatingCurrent"], power
    energy = shell.read_attribute("electricalenergymeasurement", "featuremap", SHELL_NODE_ID, bridged)
    assert sorted(name for name, on in energy.items() if on) == [
        "cumulativeEnergy",
        "exportedEnergy",
        "importedEnergy",
        "periodicEnergy",
    ], energy
    # The device measures a set of its endpoints, which is its plug alone. Its endpoint
    # numbers mean nothing on this node, so the sensor says the same in the one way that
    # needs none: it measures its own endpoint.
    topology = shell.read_attribute("powertopology", "featuremap", SHELL_NODE_ID, bridged)
    assert [name for name, on in topology.items() if on] == ["treeTopology"], topology
    shared.bridged = bridged


def test_shell_reads_the_readings_of_the_device(service: ControllerService, shared: Shared) -> None:
    """What the shell reads is what the device reported: 64 bits without loss, a null as a
    null, the structures whole."""
    node, bridged, shell = node_of(shared), bridged_of(shared), shared.shell

    def read(cluster: str, name: str) -> object:
        return shell.read_attribute(cluster, name, SHELL_NODE_ID, bridged)

    assert int(read("electricalpowermeasurement", "voltage")) == VOLTAGE_MV
    assert read("electricalpowermeasurement", "activecurrent") is None
    assert read("electricalpowermeasurement", "powermode") == 2
    assert read("electricalpowermeasurement", "numberofmeasurementtypes") == 3

    # The readings only grow: between two looks at the device lies what the shell reads.
    before = held(service, node, shared.plug, POWER, ACTIVE_POWER)
    power = int(read("electricalpowermeasurement", "activepower"))
    after = wait_for(
        "the controller holds a later reading",
        lambda: (value := held(service, node, shared.plug, POWER, ACTIVE_POWER)) >= power and value,
        REPORT_TIMEOUT,
    )
    assert FIRST_POWER_MW <= before <= power <= after, (before, power, after)

    energy = read("electricalenergymeasurement", "cumulativeenergyimported")
    assert isinstance(energy, dict) and set(energy) == {"energy"}, energy
    imported = int(energy["energy"])
    assert imported > FIRST_ENERGY_MWH and (imported - FIRST_ENERGY_MWH) % 1000 == 0, imported
    # The other energies of the device: nothing given out, and no period measured yet.
    exported = read("electricalenergymeasurement", "cumulativeenergyexported")
    assert isinstance(exported, dict) and set(exported) == {"energy"} and int(exported["energy"]) == 0, exported
    assert read("electricalenergymeasurement", "periodicenergyimported") is None
    assert read("electricalenergymeasurement", "periodicenergyexported") is None

    accuracy = read("electricalpowermeasurement", "accuracy")
    assert isinstance(accuracy, list)
    assert [entry["measurementType"] for entry in accuracy] == [1, 2, 5], accuracy
    for entry in accuracy:
        assert entry["measured"] is True
        assert int(entry["minMeasuredValue"]) == -(2**52) and int(entry["maxMeasuredValue"]) == 2**52, entry
        assert [
            (int(part["rangeMin"]), int(part["rangeMax"]), part["percentMax"]) for part in entry["accuracyRanges"]
        ] == [(-(2**52), 2**52, 100)], entry
    of_energy = read("electricalenergymeasurement", "accuracy")
    assert isinstance(of_energy, dict) and of_energy["measurementType"] == 14, of_energy


def test_shell_is_reported_what_changes_and_nothing_else(service: ControllerService, shared: Shared) -> None:
    """A subscriber gets every new reading with the event of the energy measurement, at the
    rate of the device; the voltage, which the device never changes, is not reported again."""
    node, bridged, shell = node_of(shared), bridged_of(shared), shared.shell
    since = shell.subscribe(SHELL_NODE_ID, timeout=SUBSCRIBED_TIMEOUT)
    power_path = f"{SHELL_NODE_ID}/{bridged}/{POWER}/activePower"
    energy_path = f"{SHELL_NODE_ID}/{bridged}/{ENERGY}/cumulativeEnergyImported"

    wait_for(
        "three new power readings are reported", lambda: len(changes(shell, since, power_path)) >= 3, REPORT_TIMEOUT
    )
    wait_for(
        "three new energy readings are reported", lambda: len(changes(shell, since, energy_path)) >= 3, REPORT_TIMEOUT
    )
    powers, energies = changes(shell, since, power_path), changes(shell, since, energy_path)
    assert powers == sorted(set(powers)) and powers[0] > FIRST_POWER_MW, powers
    assert energies == sorted(set(energies)) and energies[0] > FIRST_ENERGY_MWH, energies
    assert held(service, node, shared.plug, POWER, ACTIVE_POWER) >= powers[0]

    # The event carries the measurement, and its energy is a reading of the device.
    event = shell.wait_for(
        rf"Event {SHELL_NODE_ID}/{bridged}/{ENERGY}/cumulativeEnergyMeasured .*"
        r'triggered with \{"energyImported":\{"energy":"(\d+)"',
        REPORT_TIMEOUT,
        since,
    )
    measured = int(event.group(1))
    assert measured > FIRST_ENERGY_MWH and (measured - FIRST_ENERGY_MWH) % 1000 == 0, measured

    assert shell.process is not None
    again = [
        line
        for line in shell.process.lines[since:]
        if re.search(rf"Attribute {SHELL_NODE_ID}/{bridged}/{POWER}/(voltage|activeCurrent|accuracy) changed", line)
    ]
    assert again == [], f"readings that did not change were reported: {again}"


def test_bridged_plug_keeps_its_endpoint_and_its_sensor_over_a_restart(
    service: ControllerService, shared: Shared
) -> None:
    """The restarted service serves the plug under the endpoint it had, with the sensor, and
    the readings go on."""
    node, bridged, shell = node_of(shared), bridged_of(shared), shared.shell
    service.restart()
    wait_current(CliOperator(service), node, RESUBSCRIBED_TIMEOUT)

    def parts() -> list[int] | None:
        try:
            return [int(part) for part in shell.read_attribute("descriptor", "partslist", SHELL_NODE_ID, AGGREGATOR)]
        except HarnessError:
            return None

    assert wait_for("the shell reaches the node again", parts, RESUBSCRIBED_TIMEOUT, poll=2.0) == [bridged]
    device_types = {
        entry["deviceType"] for entry in shell.read_attribute("descriptor", "devicetypelist", SHELL_NODE_ID, bridged)
    }
    assert device_types == {PLUG_DEVICE_TYPE, ELECTRICAL_SENSOR, BRIDGED_NODE}, device_types
    power = int(shell.read_attribute("electricalpowermeasurement", "activepower", SHELL_NODE_ID, bridged))
    assert power > FIRST_POWER_MW, power
    wait_for(
        "the readings go on after the restart",
        lambda: int(shell.read_attribute("electricalpowermeasurement", "activepower", SHELL_NODE_ID, bridged)) > power,
        REPORT_TIMEOUT,
        poll=2.0,
    )


def test_service_logged_no_secret(service: ControllerService) -> None:
    assert service.secret_lines == [], "the service printed a secret"
