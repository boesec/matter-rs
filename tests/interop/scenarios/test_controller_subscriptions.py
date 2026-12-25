"""What keeping a subscription alive relies on, checked against real devices.

The controller role keeps subscriptions alive behind a stable handle: when the engine reports a
subscription lost, it subscribes again. That logic is tested against the fake engine in
``crates/controller``. It rests on a few things the engine must do with a real device, and
those are checked here, with the probe ``controller_probe`` and a device in a container:

- a subscription whose device was stopped for longer than the liveness window is reported
  lost exactly once;
- the subscription of a restarted device either goes on (a device that keeps its
  subscriptions over a restart resumes them itself, as matter.js and the all-clusters app
  do) or is reported lost exactly once;
- a restarted device is announced;
- while the device does not answer, a new subscription fails as unreachable instead of hanging;
- once the device is back, a new subscription is established, primes and reports changes.

**The harness plays the resubscriber here**: it sends the second ``subscribe`` itself when it
has seen the loss, and it tries again while the device cannot be reached. The probe is an
example of the engine crate and speaks the engine facade only, so it does not run the
controller role's subscription manager; that end-to-end check belongs to the binary that
carries both.

The scenarios run once per device, in file order: a matter.js light and the
``chip-all-clusters-app`` of the certification image, each commissioned once by a probe of
this module. The subscriptions ask for a short maximum interval so that the liveness window
(the agreed interval plus the engine's allowance for a report on its way) is seconds, not
minutes; the window is computed from the interval the device agreed to.
"""

from __future__ import annotations

import contextlib
import logging
import shutil
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

import pytest

from conftest import start_dut
from harness.config import ControlledDevice, HarnessConfig
from harness.controllerprobe import ANNOUNCED, LOST, REPORT, ControllerProbe, ProbeRefusal
from harness.docker import docker_available, image_present, remove_volume, signal_container
from harness.pairing import manual_pairing_code
from harness.process import ManagedProcess
from harness.redact import Redactor

pytestmark = [pytest.mark.docker, pytest.mark.timeout(900)]

# The node ids the devices get on the controller's fabric.
NODE_IDS = {"matterjs": 0x3001, "all-clusters": 0x4001}
# The maximum interval the subscriptions ask for, in seconds.
MAX_INTERVAL = 5
# How long after the agreed maximum interval the engine gives a subscription up
# (`LIVENESS_ALLOWANCE` of the engine), in seconds.
LIVENESS_ALLOWANCE = 10
# What a slow runner may add to anything that is waited for, in seconds.
MARGIN = 60.0
REPORT_TIMEOUT = 30.0
ANNOUNCEMENT_TIMEOUT = 30.0
# The pause between two attempts to reach a device that did not answer, in seconds.
RETRY_PAUSE = 1.0


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


@dataclass
class Device:
    """A running device for the controller that can be restarted and frozen with its state."""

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
    def node(self) -> int:
        return NODE_IDS[self.kind]

    @property
    def manual_code(self) -> str:
        return manual_pairing_code(self.device.passcode, self.device.discriminator)

    def restart(self) -> None:
        """Stop the container and start it again on the same state: the device keeps its fabric
        and forgets its sessions and subscriptions."""
        self.process.stop()
        self.process = start_dut(
            self.device.spec, self._config.logs_dir / "subscriptions", self._redactor, self._logger
        )

    def freeze(self) -> None:
        """Stop the device's process where it stands (``SIGSTOP``); it answers nothing."""
        self._signal("SIGSTOP")

    def thaw(self) -> None:
        """Let the frozen process go on (``SIGCONT``), with the sessions it had."""
        self._signal("SIGCONT")

    def _signal(self, signal: str) -> None:
        container = self.device.spec.container_name
        assert container is not None, "the device runs in a container"
        self._logger.info("%s: %s", container, signal)
        signal_container(container, signal)

    def stop(self) -> None:
        self.process.stop()
        for volume in self.device.spec.volumes:
            remove_volume(volume)


@pytest.fixture(scope="module")
def probe(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger):
    """The controller probe as a native process on a temporary state directory."""
    if config.controller_probe_binary is None:
        unavailable(config, "INTEROP_CONTROLLER_PROBE does not name the built controller_probe example")
    if not config.controller_probe_binary.is_file():
        pytest.fail(f"INTEROP_CONTROLLER_PROBE names {config.controller_probe_binary}, which is not a file")
    state_dir = Path(tempfile.mkdtemp(prefix="interop-subscriptions-state-"))
    spec = config.controller_probe(state_dir)
    controller = ControllerProbe(spec, config.logs_dir / "subscriptions", redactor, harness_logger).start()
    yield controller
    controller.stop()
    shutil.rmtree(state_dir, ignore_errors=True)


@pytest.fixture(scope="module", params=sorted(NODE_IDS))
def device(
    request: pytest.FixtureRequest,
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
    probe: ControllerProbe,
):
    """One device, factory-new in its container and commissioned by the probe."""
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
    process = start_dut(controlled.spec, config.logs_dir / "subscriptions", redactor, harness_logger)
    running = Device(kind, controlled, process, config, redactor, harness_logger)
    try:
        probe.commission(running.node, running.manual_code)
        yield running
    finally:
        # A device that was left frozen cannot be stopped gracefully.
        with contextlib.suppress(RuntimeError):
            running.thaw()
        running.stop()


@dataclass
class Subscription:
    """An established subscription to ``OnOff`` of a device."""

    id: int
    max_interval: int
    # The value the device reported last.
    on: bool

    @property
    def liveness_window(self) -> float:
        """How long after the last report the engine gives the subscription up, in seconds."""
        return float(self.max_interval + LIVENESS_ALLOWANCE)


def subscribe(probe: ControllerProbe, device: Device) -> Subscription:
    """Subscribe to the light and require the primed report and the establishment."""
    since = probe.mark()
    on = probe.read_on_off(device.node, device.endpoint)
    subscription = probe.subscribe_on_off(device.node, device.endpoint, MAX_INTERVAL)
    # Both are printed before the answer to the command.
    probe.wait_report(subscription, on, REPORT_TIMEOUT, since)
    max_interval = probe.wait_established(subscription, REPORT_TIMEOUT, since)
    return Subscription(subscription, max_interval, on)


def toggle_and_expect_report(probe: ControllerProbe, device: Device, subscription: Subscription) -> None:
    """Toggle the light and require the subscription to report the new value."""
    since = probe.mark()
    probe.toggle(device.node, device.endpoint)
    subscription.on = not subscription.on
    probe.wait_report(subscription.id, subscription.on, REPORT_TIMEOUT, since)


def wait_reachable(probe: ControllerProbe, device: Device) -> bool:
    """Read the light until the device answers, and return its value.

    This is the resubscriber's patience, played by the harness: the first attempts after a
    restart or a stop may end as unreachable. The device may not be up yet, the session the
    controller held is dead and is replaced only when a request on it timed out, and a device
    that answered a lookup a moment ago does not answer the next one at once.
    """
    deadline = time.monotonic() + MARGIN
    while True:
        try:
            return probe.read_on_off(device.node, device.endpoint)
        except ProbeRefusal as refusal:
            if refusal.kind != "unreachable" or time.monotonic() >= deadline:
                raise
        # An attempt that fails takes seconds by itself; this only bounds the rate if not.
        time.sleep(RETRY_PAUSE)


def test_restarted_device_reports_again(probe: ControllerProbe, device: Device) -> None:
    """After a restart the device reports again: on the subscription it resumed, or on a new one
    after exactly one loss."""
    first = subscribe(probe, device)
    toggle_and_expect_report(probe, device, first)

    since = probe.mark()
    device.restart()
    assert wait_reachable(probe, device) is first.on, "the device lost its state over the restart"

    # What happened to the subscription is the device's and the engine's affair. A device
    # that keeps its subscriptions over a restart resumes this one on a session of its own.
    # The engine either goes on with it, or, when its request on the session from before the
    # restart timed out, gives up every session to the device and the subscription with them.
    # A device that forgot the subscription leaves it to the same end. So change the light:
    # the subscription reports the change, or it was reported lost.
    probe.toggle(device.node, device.endpoint)
    first.on = not first.on
    report = REPORT.format(subscription=first.id, value="true" if first.on else "false")
    lost = LOST.format(subscription=first.id)
    outcome = probe.wait_event(f"(?P<report>{report})|{lost}", first.liveness_window + MARGIN, since)

    if outcome.group("report"):
        # The same subscription goes on, without a loss.
        toggle_and_expect_report(probe, device, first)
        assert probe.losses(first.id) == [], f"a resumed subscription was lost: {probe.losses(first.id)}"
        probe.unsubscribe(first.id)
        return

    # The resubscriber's part, played by the harness: subscribe again.
    second = subscribe(probe, device)
    assert second.id != first.id, "the engine handed out the id of the lost subscription again"
    assert second.on is first.on, "the new subscription primed with another value than the light has"
    toggle_and_expect_report(probe, device, second)

    assert len(probe.losses(first.id)) == 1, f"lost more than once: {probe.losses(first.id)}"
    assert probe.losses(second.id) == [], "the new subscription was lost"
    probe.unsubscribe(second.id)


def test_frozen_device_is_lost_once_unreachable_and_subscribed_again(probe: ControllerProbe, device: Device) -> None:
    """A device stopped beyond the liveness window costs one loss; after it, all is as before."""
    first = subscribe(probe, device)
    toggle_and_expect_report(probe, device, first)

    since = probe.mark()
    device.freeze()
    cause = probe.wait_lost(first.id, first.liveness_window + MARGIN, since)
    assert cause == "LivenessTimeout", f"the subscription of a silent device was lost by {cause}"

    # While the device is frozen, an attempt ends as unreachable instead of hanging.
    with pytest.raises(ProbeRefusal) as refused:
        probe.subscribe_on_off(device.node, device.endpoint, MAX_INTERVAL)
    assert refused.value.kind == "unreachable", f"the attempt failed otherwise: {refused.value}"

    device.thaw()

    # The device goes on with the sessions it had; the controller starts over.
    assert wait_reachable(probe, device) is first.on
    second = subscribe(probe, device)
    assert second.on is first.on
    toggle_and_expect_report(probe, device, second)

    assert len(probe.losses(first.id)) == 1, f"lost more than once: {probe.losses(first.id)}"
    assert probe.losses(second.id) == [], "the new subscription was lost"
    probe.unsubscribe(second.id)


def test_restarted_device_is_announced(probe: ControllerProbe, device: Device) -> None:
    """A device that starts announces itself, and the engine passes the announcement on.

    The engine takes announcements of one node that are less than three seconds apart for one.
    The scenario before this one ends without an announcement of the device, so the one the
    restart brings is far enough from the last.
    """
    since = probe.mark()
    device.restart()
    # A starting device announces itself within its first seconds.
    probe.wait_event(ANNOUNCED.format(node=device.node), ANNOUNCEMENT_TIMEOUT, since)
