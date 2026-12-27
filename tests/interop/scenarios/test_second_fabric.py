"""An administrator adds a second fabric over the operational session it already has.

That is what an ecosystem does that keeps its accessories on a fabric of their own: right after
the commissioning it arms the fail-safe over its operational session, asks for a certificate
signing request, sends its root certificate and, when everything it was told is in order, the
node's certificate. The probe of ``harness/secondfabric.py`` goes that way with connectedhomeip's
controller and judges every answer and what can be read in between; an ecosystem that finds
something wrong there gives up without telling the device.

Every device runs all variants: a first join on the session of the commissioning with a chain
without an intermediate certificate; one that is given up after the root certificate, until the
fail-safe of 30 seconds ends; and one on a new session with an intermediate certificate, while
the second administrator tries to interfere. A wildcard subscription of the first administrator
runs all the time. A defect that is known has an expected failure of its own.
"""

from __future__ import annotations

import logging
import shutil
import tempfile
from pathlib import Path

import pytest

from harness.config import INTEROP_ROOT, HarnessConfig
from harness.enginedut import EngineDut
from harness.pairing import manual_pairing_code
from harness.process import HarnessError
from harness.pythontc import PythonTestRunner
from harness.redact import Redactor
from harness.scale import ScalePlan, scale_discriminator, scale_dut
from harness.secondfabric import (
    KNOWN_DEFECTS,
    SERVICE_DISCRIMINATOR,
    SERVICE_PORT,
    KnownDefect,
    SecondFabricProbe,
    SecondFabricReport,
    native_python,
)
from harness.servicedut import ServiceDut, build_service_binary, mode_missing

# The build of the service binary may run inside the first scenario's setup.
pytestmark = [pytest.mark.docker, pytest.mark.timeout(1800)]

# 121 devices, every fifth composed of three endpoints: 169 endpoints below the aggregator.
LARGE_BRIDGE_DEVICES = 121
LARGE_BRIDGE_ENDPOINTS = 171
# A node without devices: the root and the aggregator.
SERVICE_ENDPOINTS = 2
DEVICES = ("bridge", "controller", "large-bridge")
# Fewer checks than this mean that a part of the probe did not run.
FEWEST_CHECKS = 200

TEST_SCRIPT = "TC_OPCREDS_3_2.py"
TEST_CASE = "test_TC_OPCREDS_3_2"
PICS_FILE = INTEROP_ROOT / "pics" / "engine-onoff-node.pics"


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skips the scenario, or fails it when the run requires everything."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


@pytest.fixture(scope="module")
def controller_stack(request: pytest.FixtureRequest) -> None:
    """connectedhomeip's Python controller: from the certification image, or a local one."""
    if native_python() is None:
        request.getfixturevalue("docker")


@pytest.fixture(scope="module")
def start_service(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger):
    """Starts a factory-new service in a given mode; every one is stopped at the end."""
    started: list[tuple[ServiceDut, Path]] = []

    def start(mode: str) -> ServiceDut:
        while started:
            stop()
        try:
            build = build_service_binary(harness_logger)
        except HarnessError as error:
            unavailable(config, str(error))
        missing = mode_missing(build.binary, mode)
        if missing:
            unavailable(config, missing)
        redactor.add_secret(manual_pairing_code(config.passcode, SERVICE_DISCRIMINATOR))
        work_dir = Path(tempfile.mkdtemp(prefix="interop-second-fabric-"))
        dut = ServiceDut(
            build.binary,
            config,
            work_dir,
            config.logs_dir / "second-fabric" / "dut",
            redactor,
            harness_logger,
            port=SERVICE_PORT,
            discriminator=SERVICE_DISCRIMINATOR,
            mode=mode,
        )
        started.append((dut, work_dir))
        return dut.start()

    def stop() -> None:
        dut, work_dir = started.pop()
        dut.stop()
        shutil.rmtree(work_dir, ignore_errors=True)

    yield start
    while started:
        stop()


def large_bridge_report(
    config: HarnessConfig, redactor: Redactor, logger: logging.Logger, probe: SecondFabricProbe
) -> SecondFabricReport:
    """The probe against the engine example with a house full of devices."""
    if config.engine_dut_binary is None:
        unavailable(config, "INTEROP_ENGINE_DUT does not name the built onoff_node example")
    redactor.add_secret(manual_pairing_code(config.passcode, scale_discriminator()))
    plan = ScalePlan.mixed(LARGE_BRIDGE_DEVICES)
    state_dir = Path(tempfile.mkdtemp(prefix="interop-second-fabric-"))
    dut = EngineDut(
        scale_dut(config, state_dir, len(plan.endpoints)),
        config.logs_dir / "second-fabric" / "dut",
        redactor,
        logger,
    )
    try:
        dut.start()
        plan.apply(dut)
        return probe.run(scale_discriminator(), LARGE_BRIDGE_ENDPOINTS)
    finally:
        dut.stop()
        shutil.rmtree(state_dir, ignore_errors=True)


@pytest.fixture(scope="module", params=DEVICES)
def report(
    request: pytest.FixtureRequest,
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
    controller_stack: None,
    start_service,
) -> SecondFabricReport:
    """What the probe found on one device; the scenarios below read it."""
    device = request.param
    probe = SecondFabricProbe(config, redactor, harness_logger, device)
    if device == "large-bridge":
        found = large_bridge_report(config, redactor, harness_logger, probe)
    else:
        start_service(device)
        found = probe.run(SERVICE_DISCRIMINATOR, SERVICE_ENDPOINTS)
    print(f"second fabric on {device}: {len(found.checks)} checks, {found.endpoints} endpoints, {found.seconds}")
    return found


def test_second_fabric_over_the_first_ones_session(report: SecondFabricReport) -> None:
    """Both fabrics are added and every answer on the way is right, known defects aside."""
    failed = "\n".join(str(check) for check in report.unexpected())
    assert report.error is None, f"{report.error}\n{failed}"
    assert not failed, failed
    assert len(report.checks) >= FEWEST_CHECKS, len(report.checks)
    assert not report.missing(), f"known defects that nothing checks: {report.missing()}"


@pytest.mark.parametrize(
    "defect",
    [
        pytest.param(defect, id=defect.name, marks=pytest.mark.xfail(strict=True, reason=defect.reason))
        for defect in KNOWN_DEFECTS
    ],
)
def test_second_fabric_known_defect(report: SecondFabricReport, defect: KnownDefect) -> None:
    """Fails as long as the defect is there; when it is gone, the entry goes too."""
    failed = [str(check) for check in report.of(defect) if not check.passed]
    assert not failed, "\n".join(failed)


def test_python_tc_opcreds_3_2(
    config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger, docker: bool, start_service
) -> None:
    """The certification test of AddNOC and AddTrustedRootCertificate over two fabrics."""
    start_service("bridge")
    runner = PythonTestRunner(
        config, redactor, harness_logger, config.logs_dir / "python-tc-second-fabric", component="python-tc-opcreds"
    )
    code = manual_pairing_code(config.passcode, SERVICE_DISCRIMINATOR)
    process, result = runner.run(TEST_SCRIPT, code, PICS_FILE)

    assert result.failed == 0 and result.errors == 0, result.describe()
    assert result.record(TEST_CASE).result == "PASS", result.describe()
    assert process.returncode == 0, f"framework exit code {process.returncode}\n{process.tail()}"
