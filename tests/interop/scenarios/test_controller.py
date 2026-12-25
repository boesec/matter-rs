"""The engine's controller as the party under test: it commissions real devices and talks to them.

The controller runs in the probe ``controller_probe`` of this repository, a node of the engine
with the controller on its own fabric, started natively like the engine DUT. Two devices are
started for it alone, each factory-new: a matter.js light and the ``chip-all-clusters-app`` of
the certification image. The scenarios run once per device, in file order:

1. the strict attestation policy refuses the device and names the finding, and the device is
   commissioned by its manual pairing code right after, then toggled and read back;
2. the controller is restarted on its state directory and reaches the device over CASE,
   without commissioning it again;
3. a commissioning of the device, factory-new again, is cancelled after the fail-safe was
   armed, and the device is commissioned by its QR text right after.

Both devices carry test attestation certificates, and the probe of these scenarios trusts no
attestation root: the controller reports the finding ``unknown-root`` for both, and only a
policy that accepts the findings of test devices lets a device in. The attestation check with a
trusted root is in ``test_controller_attestation.py``.
"""

from __future__ import annotations

import logging
import shutil
import tempfile
from dataclasses import dataclass
from pathlib import Path

import pytest

from conftest import start_dut
from harness.config import ControlledDevice, HarnessConfig
from harness.controllerprobe import COMMISSION_TIMEOUT, ControllerProbe, ProbeRefusal
from harness.docker import docker_available, image_present, remove_volume
from harness.pairing import manual_pairing_code, qr_text
from harness.process import ManagedProcess
from harness.redact import Redactor

pytestmark = [pytest.mark.docker, pytest.mark.timeout(600)]

# The node ids the devices get on the controller's fabric: one for the commissioning by manual
# code, one for the commissioning by QR text of the device made factory-new in between.
NODE_IDS = {"matterjs": (0x1001, 0x1002), "all-clusters": (0x2001, 0x2002)}
STEP = r"^event CommissioningStep \{{ node: NodeId\({node}\), step: {step} \}}"


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


@dataclass
class Device:
    """A running device for the controller, which can be made factory-new again."""

    kind: str
    device: ControlledDevice
    process: ManagedProcess
    _config: HarnessConfig
    _redactor: Redactor
    _logger: logging.Logger

    @property
    def endpoint(self) -> int:
        return self.device.spec.endpoint

    @property
    def manual_code(self) -> str:
        return manual_pairing_code(self.device.passcode, self.device.discriminator)

    @property
    def qr_text(self) -> str:
        device = self.device
        return qr_text(device.passcode, device.discriminator, device.vendor_id, device.product_id)

    @property
    def identity(self) -> str:
        """What the probe answers for a commissioned device: its vendor and product id."""
        return f"vendor={self.device.vendor_id} product={self.device.product_id}"

    def stop(self) -> None:
        self.process.stop()
        for volume in self.device.spec.volumes:
            remove_volume(volume)

    def factory_new(self) -> None:
        """Stop the device, drop its state and start it again: no fabric, window open."""
        self.stop()
        self.process = start_dut(self.device.spec, self._config.logs_dir / "controller", self._redactor, self._logger)


@pytest.fixture(scope="module")
def probe(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger):
    """The controller probe as a native process on a temporary state directory."""
    if config.controller_probe_binary is None:
        unavailable(config, "INTEROP_CONTROLLER_PROBE does not name the built controller_probe example")
    if not config.controller_probe_binary.is_file():
        pytest.fail(f"INTEROP_CONTROLLER_PROBE names {config.controller_probe_binary}, which is not a file")
    state_dir = Path(tempfile.mkdtemp(prefix="interop-controller-state-"))
    spec = config.controller_probe(state_dir)
    controller = ControllerProbe(spec, config.logs_dir / "controller", redactor, harness_logger).start()
    yield controller
    controller.stop()
    shutil.rmtree(state_dir, ignore_errors=True)


@pytest.fixture(scope="module", params=sorted(NODE_IDS))
def device(request: pytest.FixtureRequest, config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger):
    """One device for the controller, factory-new, in its container."""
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
    process = start_dut(controlled.spec, config.logs_dir / "controller", redactor, harness_logger)
    running = Device(kind, controlled, process, config, redactor, harness_logger)
    yield running
    running.stop()


def toggle_and_read_back(probe: ControllerProbe, node: int, endpoint: int) -> bool:
    """Toggle the light and require the device to report the other state; returns it."""
    before = probe.read_on_off(node, endpoint)
    probe.toggle(node, endpoint)
    after = probe.read_on_off(node, endpoint)
    assert after is (not before), f"OnOff did not change on toggle: before={before}, after={after}"
    return after


def test_strict_policy_refuses_then_manual_code_commissions(probe: ControllerProbe, device: Device) -> None:
    """The default policy refuses a device with test certificates; the device stays commissionable."""
    node = NODE_IDS[device.kind][0]

    refusal = probe.refusal(
        f"commission {node} strict",
        COMMISSION_TIMEOUT,
        secret=device.manual_code,
    )
    assert refusal.kind == "attestation-rejected", f"refused for another reason: {refusal}"
    assert "unknown-root" in refusal.reason, f"the refusal does not name its finding: {refusal.reason}"

    # No wait in between: the refused commissioning has given the device back.
    since = probe.mark()
    assert probe.commission(node, device.manual_code) == device.identity
    probe.wait_event(STEP.format(node=node, step="Completing"), 10.0, since)

    toggle_and_read_back(probe, node, device.endpoint)


def test_restarted_controller_reaches_the_device_over_case(probe: ControllerProbe, device: Device) -> None:
    """The restarted controller is the same fabric and talks to the device without commissioning."""
    node = NODE_IDS[device.kind][0]
    fabric = probe.fabric
    state = probe.read_on_off(node, device.endpoint)

    probe.restart()

    assert probe.fabric == fabric, "the restarted controller is on another fabric"
    assert probe.read_on_off(node, device.endpoint) is state
    assert toggle_and_read_back(probe, node, device.endpoint) is (not state)
    steps = [line for line in probe.process.lines if line.startswith("event CommissioningStep")]
    assert not steps, f"the restarted controller commissioned again: {steps}"


def test_cancelled_commissioning_then_qr_text_commissions(probe: ControllerProbe, device: Device) -> None:
    """A commissioning cancelled with the fail-safe armed leaves the device commissionable."""
    node = NODE_IDS[device.kind][1]
    device.factory_new()

    # The cancel is sent when the fail-safe is being armed. The controller lets the exchanges
    # on the passcode session end and then disarms the fail-safe, so the device has seen
    # credentials by then. What follows the reported step (the certificate signing request,
    # the credentials, finding the device again and CASE) takes two orders of magnitude
    # longer than sending the cancel, so the cancel does not come too late.
    since = probe.mark()
    pending = probe.begin_commission(node, device.qr_text, accept_test_attestation=True)
    probe.wait_event(STEP.format(node=node, step="ArmingFailSafe"), COMMISSION_TIMEOUT, since)
    probe.cancel(node)
    with pytest.raises(ProbeRefusal) as cancelled:
        probe.finish(pending, COMMISSION_TIMEOUT)
    assert cancelled.value.kind == "cancelled", f"the commissioning ended otherwise: {cancelled.value}"

    # No wait in between: the cancelled commissioning has given the device back.
    assert probe.commission(node, device.qr_text) == device.identity

    toggle_and_read_back(probe, node, device.endpoint)
