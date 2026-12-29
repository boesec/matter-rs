"""The engine's controller gives a firmware update to a device of another stack.

The controller runs in the probe ``controller_probe``, the device is the matter.js light that
takes updates (``containers/matterjs/updatable-light.mjs``): an on/off light with matter.js's
OTA Requestor, which asks the provider that announced itself, fetches the image over BDX,
checks it, and starts again with the software version of the image. The image files are built
by the harness (``harness/otaimage.py``), not by the code under test. In file order:

1. an image for another product is refused before the device hears of it;
2. an image for the device is announced, asked for, fetched, applied, and the device comes
   back with the new version, which the controller reads from it;
3. the controller is restarted and reads the version again, and a second image, for the
   version after, goes the same way: an update leaves nothing behind that keeps the next
   one from working.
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
from harness.controllerprobe import ControllerProbe
from harness.docker import docker_available, image_present, remove_volume
from harness.otaimage import OtaImage, pattern
from harness.pairing import manual_pairing_code
from harness.process import ManagedProcess
from harness.redact import Redactor

pytestmark = [pytest.mark.docker, pytest.mark.timeout(600)]

NODE = 0x3001
# More than a dozen blocks of a transfer.
PAYLOAD_SIZE = 20_000
STEPS = ["Checking", "Announcing", "WaitingForQuery", "Offered", "Transferring", "Transferred", "Applying"]
APPLYING = r"interop-dut: applying software version {version}$"
ONLINE = r"interop-dut: node is online, .* software version {version}$"


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


@dataclass
class World:
    """The controller, the light, and where the image files are written."""

    probe: ControllerProbe
    device: ControlledDevice
    light: ManagedProcess
    images: Path

    def image(self, version: int, *, product_id: int | None = None) -> Path:
        """Write the image file of ``version`` for the light, or for another product."""
        image = OtaImage(
            vendor_id=self.device.vendor_id,
            product_id=self.device.product_id if product_id is None else product_id,
            software_version=version,
            payload=pattern(PAYLOAD_SIZE),
        )
        path = self.images / f"light-{product_id or self.device.product_id:04x}-{version}.ota"
        path.write_bytes(image.build())
        return path


@pytest.fixture(scope="module")
def world(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger):
    """The controller probe on a temporary state directory and the light, factory-new in its
    container and commissioned by the controller."""
    if config.controller_probe_binary is None:
        unavailable(config, "INTEROP_CONTROLLER_PROBE does not name the built controller_probe example")
    if not config.controller_probe_binary.is_file():
        pytest.fail(f"INTEROP_CONTROLLER_PROBE names {config.controller_probe_binary}, which is not a file")
    if not docker_available():
        unavailable(config, "Docker is not available; the light that takes updates runs in a container")
    if not image_present(config.matterjs_image):
        unavailable(config, f"image not present locally, build it first (see README): {config.matterjs_image}")

    logs = config.logs_dir / "controller-update"
    device = config.controlled_updatable_light()
    for volume in device.spec.volumes:
        remove_volume(volume)
    state_dir = Path(tempfile.mkdtemp(prefix="interop-update-state-"))
    images = Path(tempfile.mkdtemp(prefix="interop-update-images-"))
    light = start_dut(device.spec, logs, redactor, harness_logger)
    probe = None
    try:
        probe = ControllerProbe(config.controller_probe(state_dir), logs, redactor, harness_logger).start()
        code = manual_pairing_code(device.passcode, device.discriminator)
        assert probe.commission(NODE, code) == f"vendor={device.vendor_id} product={device.product_id}"
        yield World(probe, device, light, images)
    finally:
        if probe is not None:
            probe.stop()
        light.stop()
        for volume in device.spec.volumes:
            remove_volume(volume)
        shutil.rmtree(state_dir, ignore_errors=True)
        shutil.rmtree(images, ignore_errors=True)


def update_and_check(world: World, version: int) -> None:
    """Give the light the image of ``version`` and require the whole way of an update."""
    probe, light = world.probe, world.light
    image = world.image(version)
    size = image.stat().st_size
    since, light_since = probe.mark(), light.mark()

    name, end = probe.update(NODE, version, image)

    assert name == "updated", f"the update ended as {end}"
    assert end == f"Updated {{ version: {version} }}"
    assert probe.update_steps(NODE, since) == STEPS
    progress = probe.update_progress(NODE, since)
    assert progress, "the controller reported no progress of the transfer"
    assert progress == sorted(progress), f"the progress went backwards: {progress}"
    assert progress[-1] == (size, size), f"the transfer did not end at the size of the file: {progress[-1]}"
    # The device applied the image it was given and started again with it.
    light.wait_for(APPLYING.format(version=version), 10.0, light_since)
    light.wait_for(ONLINE.format(version=version), 60.0, light_since)
    assert probe.read_software_version(NODE) == version


def test_image_for_another_product_is_refused_before_the_device_hears_of_it(world: World) -> None:
    """The header of the file is compared with what the device says it is."""
    probe = world.probe
    assert probe.read_software_version(NODE) == 1
    since, light_since = probe.mark(), world.light.mark()

    name, end = probe.update(NODE, 2, world.image(2, product_id=world.device.product_id + 1))

    assert name == "image-refused", f"the update ended as {end}"
    assert "WrongProduct" in end, f"the refusal does not name its reason: {end}"
    assert probe.update_steps(NODE, since) == ["Checking"]
    announced = [line for line in world.light.lines[light_since:] if "nnounceOtaProvider" in line]
    assert not announced, f"the device was told about an update: {announced}"
    assert probe.read_software_version(NODE) == 1


def test_device_fetches_the_image_and_comes_back_with_the_new_version(world: World) -> None:
    """Announcement, question, transfer, apply, restart: the device runs the version asked for."""
    update_and_check(world, 2)


def test_restarted_controller_updates_the_device_again(world: World) -> None:
    """The restarted controller finds the device on its new version and updates it once more."""
    world.probe.restart()
    assert world.probe.read_software_version(NODE) == 2

    update_and_check(world, 3)
