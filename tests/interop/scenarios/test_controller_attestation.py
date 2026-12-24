"""The engine's controller attests a real device before it commissions it.

The device is the ``chip-all-clusters-app`` of the certification image, factory-new for each
scenario. It attests with the example credentials of the Matter SDK: a certificate chain that
ends at the SDK's test root for the vendor id ``0xFFF1`` and the SDK's example certification
declaration. That root is one of the two in ``paa/``.

1. With ``paa/`` as the controller's trust directory the attestation has no finding: the
   default policy, which accepts none, commissions the device.
2. Without a trust directory the same device has the finding ``unknown-root``: the default
   policy refuses it and names the finding, and the device is commissionable again at once,
   which the commissioning right after shows.

The controller runs in the probe ``controller_probe``, once per scenario, because what it trusts
is given when it starts.
"""

from __future__ import annotations

import logging
import shutil
import tempfile
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path

import pytest

from conftest import start_dut
from harness.config import INTEROP_ROOT, ControlledDevice, HarnessConfig
from harness.controllerprobe import COMMISSION_TIMEOUT, ControllerProbe
from harness.docker import docker_available, image_present, remove_volume
from harness.pairing import manual_pairing_code
from harness.process import ManagedProcess
from harness.redact import Redactor

pytestmark = [pytest.mark.docker, pytest.mark.timeout(600)]

# The test roots of the Matter SDK (see paa/README.md).
PAA_DIR = INTEROP_ROOT / "paa"
# The node ids the device gets on the controller's fabric, one per scenario.
TRUSTED_NODE = 0x3001
UNTRUSTED_NODE = 0x3002
STEP = r"^event CommissioningStep \{{ node: NodeId\({node}\), step: {step} \}}"
FINDINGS = "event AttestationFindings"


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


@contextmanager
def running_probe(
    config: HarnessConfig, redactor: Redactor, logger: logging.Logger, name: str, paa_dir: Path | None
) -> Iterator[ControllerProbe]:
    """The controller probe on a fresh state directory, trusting the roots in ``paa_dir``."""
    if config.controller_probe_binary is None:
        unavailable(config, "INTEROP_CONTROLLER_PROBE does not name the built controller_probe example")
    if not config.controller_probe_binary.is_file():
        pytest.fail(f"INTEROP_CONTROLLER_PROBE names {config.controller_probe_binary}, which is not a file")
    state_dir = Path(tempfile.mkdtemp(prefix="interop-attestation-state-"))
    spec = config.controller_probe(state_dir, paa_dir)
    probe = ControllerProbe(spec, config.logs_dir / "attestation" / name, redactor, logger).start()
    try:
        yield probe
    finally:
        probe.stop()
        shutil.rmtree(state_dir, ignore_errors=True)


@pytest.fixture
def device(
    config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger
) -> Iterator[tuple[ControlledDevice, ManagedProcess]]:
    """The ``chip-all-clusters-app``, factory-new, in its container."""
    controlled = config.controlled_all_clusters()
    if not docker_available():
        unavailable(config, "Docker is not available; the device for the controller runs in a container")
    if not image_present(config.chip_image):
        unavailable(config, f"image not present locally, pull it first (see README): {config.chip_image}")
    for volume in controlled.spec.volumes:
        remove_volume(volume)
    process = start_dut(controlled.spec, config.logs_dir / "attestation", redactor, harness_logger)
    yield controlled, process
    process.stop()
    for volume in controlled.spec.volumes:
        remove_volume(volume)


def identity(device: ControlledDevice) -> str:
    """What the probe answers for a commissioned device: its vendor and product id."""
    return f"vendor={device.vendor_id} product={device.product_id}"


def events(probe: ControllerProbe, since: int, prefix: str) -> list[str]:
    """The lines the probe printed after ``since`` that start with ``prefix``."""
    assert probe.process is not None
    return [line for line in probe.process.lines[since:] if line.startswith(prefix)]


def test_trusted_root_commissions_without_findings(
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
    device: tuple[ControlledDevice, ManagedProcess],
) -> None:
    """With the device's root trusted, the default policy commissions the device."""
    controlled, _ = device
    code = manual_pairing_code(controlled.passcode, controlled.discriminator)
    with running_probe(config, redactor, harness_logger, "trusted", PAA_DIR) as probe:
        since = probe.mark()
        result = probe.commission(TRUSTED_NODE, code, accept_test_attestation=False)
        assert result == identity(controlled)
        probe.wait_event(STEP.format(node=TRUSTED_NODE, step="Completing"), 10.0, since)

        # The attestation was asked for and checked, and found nothing.
        for step in ("RequestingAttestation", "VerifyingAttestation"):
            probe.wait_event(STEP.format(node=TRUSTED_NODE, step=step), 10.0, since)
        findings = events(probe, since, FINDINGS)
        assert not findings, f"a device of a trusted root has findings: {findings}"

        # The commissioned device answers.
        before = probe.read_on_off(TRUSTED_NODE, controlled.spec.endpoint)
        probe.toggle(TRUSTED_NODE, controlled.spec.endpoint)
        assert probe.read_on_off(TRUSTED_NODE, controlled.spec.endpoint) is (not before)


def test_untrusted_root_is_refused_and_the_device_stays_commissionable(
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
    device: tuple[ControlledDevice, ManagedProcess],
) -> None:
    """Without the device's root the default policy refuses it; the next commissioning succeeds."""
    controlled, _ = device
    code = manual_pairing_code(controlled.passcode, controlled.discriminator)
    with running_probe(config, redactor, harness_logger, "untrusted", None) as probe:
        since = probe.mark()
        refusal = probe.refusal(f"commission {UNTRUSTED_NODE} strict", COMMISSION_TIMEOUT, secret=code)
        assert refusal.kind == "attestation-rejected", f"refused for another reason: {refusal}"
        assert refusal.reason.endswith("was rejected: unknown-root"), (
            f"the refusal does not name exactly its finding: {refusal.reason}"
        )
        findings = events(probe, since, FINDINGS)
        assert len(findings) == 1, f"one findings event: {findings}"
        assert findings[0].count("kind: ") == 1 and "kind: UnknownRoot" in findings[0], findings[0]
        # Nothing of the fabric reached the device: the commissioning ended at the attestation.
        steps = events(probe, since, "event CommissioningStep")
        assert steps, "the refused commissioning reported no step"
        assert "step: VerifyingAttestation" in steps[-1], f"steps after the attestation: {steps}"

        # No wait in between: the refused commissioning has given the device back.
        since = probe.mark()
        assert probe.commission(UNTRUSTED_NODE, code, accept_test_attestation=True) == identity(controlled)
        probe.wait_event(STEP.format(node=UNTRUSTED_NODE, step="Completing"), 10.0, since)

        before = probe.read_on_off(UNTRUSTED_NODE, controlled.spec.endpoint)
        probe.toggle(UNTRUSTED_NODE, controlled.spec.endpoint)
        assert probe.read_on_off(UNTRUSTED_NODE, controlled.spec.endpoint) is (not before)
