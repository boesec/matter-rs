"""The service in controller mode finds a firmware update and installs it on request.

``matter-rs run`` in controller mode looks for updates of its devices in a folder of update
files and in a ledger, and installs one when it is asked to. The rules are tested in the
crates against a simulated device; what only a device of another stack can show is here, on
the matter.js light that takes updates (``containers/matterjs/updatable-light.mjs``), through
the real service with its command line and its management API. The ledger is a stand-in on
the loopback interface (``harness/ledger.py``); nothing talks to the public one. In file
order:

1. the light is commissioned; the ledger has no entry for it and the folder is empty, which
   is "no information" and not "up to date";
2. an update file is put into the folder: it is found without a restart, another version
   than the one found is refused, and ``matter-rs nodes update install`` installs it: the
   device fetches the file, applies it and comes back with the new version;
3. a vendor enters the next version in the ledger: it is found through the management API,
   its file is downloaded only when the installation is asked for, and the device comes back
   with that version; the service's own copy is gone afterwards and the folder is untouched;
4. the next version is installed over MQTT, with what the button of Home Assistant sends: the
   version found is announced on a broker of this module, a request that was retained while
   the service was down is ignored, another version, an address, and any request for a device
   that takes no ``set`` are refused with a warning, and the version found is installed.
"""

from __future__ import annotations

import json
import logging
import re
import shutil
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pytest

from conftest import start_dut
from harness.config import INTEROP_ROOT, ControlledDevice, HarnessConfig
from harness.controllerservice import (
    ACCEPT_DEVELOPMENT_DEVICES,
    SUCCEEDED,
    ApiOperator,
    CliOperator,
    ControllerFailure,
    ControllerService,
    ControllerSettings,
    build_controller_binary,
    wait_current,
    wait_for,
)
from harness.docker import docker_available, image_present, remove_volume
from harness.ledger import StandInLedger
from harness.mqtt import INSTANCE, MosquittoBroker
from harness.otaimage import OtaImage, pattern
from harness.pairing import manual_pairing_code
from harness.process import HarnessError, ManagedProcess
from harness.redact import Redactor
from harness.servicedut import ServiceBuild

# The build of the binary runs inside the first scenario's setup when no binary is named.
pytestmark = [pytest.mark.docker, pytest.mark.timeout(1800)]

# This service, its light and its ledger run next to the others of the session.
UPDATE_CONTROLLER_PORT = 5592
UPDATE_CONTROLLER_DISCRIMINATOR = 0xDDD
UPDATE_CONTROLLER_API_PORT = 5593
UPDATE_LIGHT_PORT = 5594
UPDATE_LEDGER_PORT = 5595
UPDATE_MQTT_PORT = 1888
# The name of the light in the topics.
UPDATE_TOPIC = "updatable_light"
UPDATE_STATUS = f"{INSTANCE}/status/nodes/{UPDATE_TOPIC}/update"
UPDATE_SET = f"{INSTANCE}/set/nodes/{UPDATE_TOPIC}/update"
PAA_DIR = INTEROP_ROOT / "paa"
MAX_INTERVAL = 5
SUBSCRIBED_TIMEOUT = 180.0
# The device starts again with its new version, and the controller finds it again.
BACK_TIMEOUT = 300.0
# An installation from its request to the device's answer after its restart.
INSTALL_TIMEOUT = 600.0
# More than a dozen blocks of a transfer.
PAYLOAD_SIZE = 20_000
APPLYING = r"interop-dut: applying software version {version}$"
ONLINE = r"interop-dut: node is online, .* software version {version}$"
# The service's own folder for the copy of the image it installs, in its state directory.
CACHE_DIR = "update-image.cache"


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


@dataclass
class Shared:
    """The light, the ledger, the folder, and what the scenarios hand on to each other."""

    device: ControlledDevice
    light: ManagedProcess
    ledger: StandInLedger
    folder: Path
    broker: MosquittoBroker
    # The node the light is on the controller's fabric.
    node: int | None = None

    def image(self, version: int) -> OtaImage:
        """The image of ``version`` for the light."""
        return OtaImage(
            vendor_id=self.device.vendor_id,
            product_id=self.device.product_id,
            software_version=version,
            payload=pattern(PAYLOAD_SIZE + version),
        )

    def published(self) -> dict[str, Any]:
        """What the broker holds about the light's firmware."""
        value = self.broker.read_retained_val(UPDATE_STATUS, 2.0)
        return value if isinstance(value, dict) else {}

    def entity(self) -> dict[str, Any]:
        """The firmware entity in the message Home Assistant discovers the light with."""
        topic = f"homeassistant/device/matter-rs_{INSTANCE}_node_{self.node}/config"
        payload = json.loads(self.broker.read_retained(topic, 2.0) or "{}")
        return payload.get("components", {}).get("update", {})

    def announced(self, since: int) -> list[str]:
        """What the light said since ``since`` about an update it was told of."""
        return [line for line in self.light.lines[since:] if "nnounceOtaProvider" in line]


@pytest.fixture(scope="module")
def controller_build(config: HarnessConfig, harness_logger: logging.Logger) -> ServiceBuild:
    try:
        return build_controller_binary(harness_logger)
    except HarnessError as error:
        unavailable(config, str(error))
        raise


@pytest.fixture(scope="module")
def shared(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger):
    """The matter.js light that takes updates, factory-new in its container, the stand-in
    ledger without an entry, an empty folder of update files, and an empty broker."""
    if not docker_available():
        unavailable(config, "Docker is not available; the light that takes updates runs in a container")
    if not image_present(config.matterjs_image):
        unavailable(config, f"image not present locally, build it first (see README): {config.matterjs_image}")
    device = config.controlled_updatable_light(UPDATE_LIGHT_PORT)
    logs = config.logs_dir / "controller-service-update"
    for volume in device.spec.volumes:
        remove_volume(volume)
    folder = Path(tempfile.mkdtemp(prefix="interop-update-folder-"))
    broker = MosquittoBroker(
        config, logs, redactor, harness_logger, port=UPDATE_MQTT_PORT, component="mosquitto-update"
    )
    ledger = StandInLedger(UPDATE_LEDGER_PORT).start()
    light = None
    try:
        try:
            broker.start()
        except HarnessError as error:
            unavailable(config, str(error))
        light = start_dut(device.spec, logs, redactor, harness_logger)
        yield Shared(device, light, ledger, folder, broker)
    finally:
        if light is not None:
            light.stop()
        ledger.stop()
        broker.remove()
        for volume in device.spec.volumes:
            remove_volume(volume)
        shutil.rmtree(folder, ignore_errors=True)


@pytest.fixture(scope="module")
def service(
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
    controller_build: ServiceBuild,
    shared: Shared,
):
    """A service in controller mode that looks for updates in the folder and asks the
    stand-in ledger, and shows its nodes on the broker and to Home Assistant; the light is
    its only device."""
    work_dir = Path(tempfile.mkdtemp(prefix="interop-controller-update-"))
    updates = "\n".join(
        [
            "[controller.updates]",
            "check = true",
            'refresh = "1h"',
            f'ledger_url = "{shared.ledger.url}"',
            f"dir = '{shared.folder}'",
            "",
            "[adapters.home]",
            'kind = "mqtt"',
            f'url = "mqtt://127.0.0.1:{UPDATE_MQTT_PORT}"',
            f'name = "{INSTANCE}"',
            "reconnect = { initial = 0.5, max = 2 }",
            "ha_discovery = true",
        ]
    )
    settings = ControllerSettings(
        port=UPDATE_CONTROLLER_PORT,
        discriminator=UPDATE_CONTROLLER_DISCRIMINATOR,
        api_port=UPDATE_CONTROLLER_API_PORT,
        max_nodes=2,
        report_interval=MAX_INTERVAL,
        trust_dir=PAA_DIR,
        accept=ACCEPT_DEVELOPMENT_DEVICES,
        extra=updates,
    )
    running = ControllerService(
        controller_build.binary,
        config,
        work_dir,
        config.logs_dir / "controller-service-update",
        redactor,
        harness_logger,
        settings,
        name="controller-update",
    )
    running.start()
    yield running
    running.stop()
    shutil.rmtree(work_dir, ignore_errors=True)


def node_of(shared: Shared) -> int:
    if shared.node is None:
        pytest.skip("the controller did not commission the light in the first scenario")
    return shared.node


def status(service: ControllerService, node: int) -> dict[str, Any]:
    """The update of the node, as ``matter-rs nodes update status`` prints it."""
    result = service.nodes("update", "status", str(node))
    assert result.code == 0, f"update status failed: {result.stdout} {result.stderr}"
    return result.json()


def wait_installed(service: ControllerService, node: int, version: int) -> dict[str, Any]:
    """Wait until the controller shows that the device runs ``version``."""

    def installed() -> dict[str, Any] | None:
        state = status(service, node)
        return state if state["installed"]["version"] == version else None

    return wait_for(f"node {node} is shown with software version {version}", installed, BACK_TIMEOUT)


def cache_files(service: ControllerService) -> list[str]:
    cache = service.state_dir / CACHE_DIR
    return sorted(entry.name for entry in cache.iterdir()) if cache.is_dir() else []


def test_a_device_without_an_entry_has_no_information(service: ControllerService, shared: Shared) -> None:
    """The light is commissioned; neither the ledger nor the folder has anything for it."""
    cli = CliOperator(service)
    code = manual_pairing_code(shared.device.passcode, shared.device.discriminator)
    commissioning = cli.commission(code, label="Updatable light", exposure={"topic": UPDATE_TOPIC})
    assert commissioning["state"] == SUCCEEDED, f"the commissioning ended as {commissioning}"
    node = commissioning["node"]
    wait_current(cli, node, SUBSCRIBED_TIMEOUT)
    shared.node = node

    result = service.nodes("update", "check", str(node))
    assert result.code == 0, f"update check failed: {result.stdout} {result.stderr}"
    state = result.json()

    assert state["installed"]["version"] == 1
    assert state["updatable"] is True
    assert state["vendor_id"] == shared.device.vendor_id
    assert state["product_id"] == shared.device.product_id
    assert state["availability"] == "no-information", f"not what a product without an entry is: {state}"
    assert state["found"] is None
    assert state["checked"]["error"] is None, f"the stand-in ledger could not be asked: {state}"
    asked = shared.ledger.asked()
    product = f"/dcl/model/versions/{shared.device.vendor_id}/{shared.device.product_id}"
    assert product in asked, f"the ledger was not asked for the product: {asked}"

    listed = service.nodes("update", "list").json()
    assert [entry["node"] for entry in listed["nodes"]] == [node]
    assert listed["ledger"]["check"] is True
    assert listed["folder"]["images"] == 0
    assert listed["in_progress"] is None

    # The broker says the same, and Home Assistant is offered nothing to press.
    published = wait_for(
        "the firmware of the light is on the broker",
        lambda: (value := shared.published()).get("availability") == "no-information" and value,
        60.0,
    )
    assert published["installed"]["version"] == 1
    assert published["found"] is None
    entity = wait_for("the light is announced to Home Assistant", shared.entity, 60.0)
    assert entity["platform"] == "update"
    assert "command_topic" not in entity and "payload_install" not in entity, f"a button without an update: {entity}"


def test_an_update_file_of_the_folder_is_installed_on_request(service: ControllerService, shared: Shared) -> None:
    """Found without a restart, installed only as the version that was found."""
    node = node_of(shared)
    file = shared.folder / "light-2.ota"
    file.write_bytes(shared.image(2).build())
    (shared.folder / "broken.ota").write_bytes(b"this is no image")
    before = {entry.name: entry.read_bytes() for entry in shared.folder.iterdir()}

    found = status(service, node)
    assert found["availability"] == "available", f"the file of the folder was not found: {found}"
    assert found["found"]["version"] == 2
    assert found["found"]["source"] == "folder"
    assert found["found"]["file"] == "light-2.ota"
    listed = service.nodes("update", "list").json()
    assert [problem["file"] for problem in listed["folder"]["problems"]] == ["broken.ota"]

    # Another version than the one found is refused, and the device hears nothing.
    light_since = shared.light.mark()
    refused = service.nodes("update", "install", str(node), "--version", "3")
    assert refused.code == 1, f"an installation of a version that was not found: {refused.stdout}"
    assert refused.json()["error"]["code"] == "update_not_found"
    announced = [line for line in shared.light.lines[light_since:] if "nnounceOtaProvider" in line]
    assert not announced, f"the device was told about an update: {announced}"

    installed = service.nodes("update", "install", str(node), "--version", "2", timeout=INSTALL_TIMEOUT)
    assert installed.code == 0, f"the installation failed: {installed.stdout} {installed.stderr}"
    state = installed.json()
    assert state["update"] is None
    assert state["last"]["end"] == "updated", f"the update ended as {state['last']}"
    assert state["last"]["version"] == 2
    assert state["last"]["from_version"] == 1
    assert state["last"]["source"] == "folder"
    # The device applied the image it was given and started again with it.
    shared.light.wait_for(APPLYING.format(version=2), 10.0, light_since)
    shared.light.wait_for(ONLINE.format(version=2), 60.0, light_since)

    now = wait_installed(service, node, 2)
    assert now["found"] is None, f"an update is still offered: {now}"
    # The owner's files are as they were, and the service kept no copy.
    assert {entry.name: entry.read_bytes() for entry in shared.folder.iterdir()} == before
    assert cache_files(service) == []


def test_an_update_of_the_ledger_is_downloaded_and_installed_on_request(
    service: ControllerService, shared: Shared
) -> None:
    """Found by asking the ledger; its file is fetched for the installation and not before."""
    node = node_of(shared)
    api = ApiOperator(service)
    wait_installed(service, node, 2)
    path = shared.ledger.enter(shared.image(3))
    size = len(shared.image(3).build())

    found = api._ask("POST", "/updates/check", {"node": node})
    assert found["availability"] == "available", f"the version of the ledger was not found: {found}"
    assert found["found"]["version"] == 3
    assert found["found"]["source"] == "ledger"
    assert found["found"]["size"] == size
    assert found["found"]["release_notes"] == "https://example.org/release-notes"
    assert path not in shared.ledger.asked(), "the file was downloaded before an installation was asked for"

    with pytest.raises(ControllerFailure) as refused:
        api._ask("POST", f"/nodes/{node}/update", {"version": 2}, expect=(202,))
    assert refused.value.code == "update_not_found", f"refused otherwise: {refused.value}"
    assert path not in shared.ledger.asked()

    light_since = shared.light.mark()
    begun = api._ask("POST", f"/nodes/{node}/update", {"version": 3}, expect=(202,))
    assert begun["update"]["version"] == 3
    assert begun["update"]["source"] == "ledger"

    def ended() -> dict[str, Any] | None:
        state = api._ask("GET", f"/nodes/{node}/update")
        return state if state["update"] is None else None

    state = wait_for(f"the update of node {node} has ended", ended, INSTALL_TIMEOUT)
    assert state["last"]["end"] == "updated", f"the update ended as {state['last']}"
    assert state["last"]["version"] == 3
    assert state["last"]["source"] == "ledger"
    assert shared.ledger.asked().count(path) == 1, f"the file was not fetched once: {shared.ledger.asked()}"
    shared.light.wait_for(APPLYING.format(version=3), 10.0, light_since)
    shared.light.wait_for(ONLINE.format(version=3), 60.0, light_since)

    now = wait_installed(service, node, 3)
    assert now["last"]["end"] == "updated"
    assert cache_files(service) == []
    listed = api._ask("GET", "/updates")
    assert listed["in_progress"] is None
    assert [entry["installed"]["version"] for entry in listed["nodes"]] == [3]


def test_an_update_is_installed_over_mqtt_only_as_the_version_that_was_found(
    service: ControllerService, shared: Shared
) -> None:
    """What the button of Home Assistant sends installs the version found, and nothing else
    on the broker installs anything."""
    node = node_of(shared)
    cli = CliOperator(service)
    wait_installed(service, node, 3)
    light_since = shared.light.mark()

    # Somebody retains a request while the service is down, and it is for the version the
    # service finds after its start: without the rule for retained messages it would install.
    code, _, _ = service.terminate()
    assert code == 0
    shared.broker.publish(UPDATE_SET, "4", retain=True)
    (shared.folder / "light-4.ota").write_bytes(shared.image(4).build())
    service.start()
    log = service.running()
    log.wait_for(rf"WARN.*ignored the retained set on {re.escape(UPDATE_SET)}", 60.0)
    shared.broker.publish(UPDATE_SET, "", retain=True)
    wait_current(cli, node, SUBSCRIBED_TIMEOUT)
    published = wait_for(
        "version 4 is announced on the broker",
        lambda: (value := shared.published()).get("availability") == "available" and value,
        120.0,
    )
    assert published["found"]["version"] == 4
    assert published["found"]["source"] == "folder"
    assert published["in_progress"] is None
    assert published["last"]["version"] == 3, f"the retained request was carried out: {published}"
    assert "light-4.ota" not in json.dumps(published), "the name of a file is on the broker"

    entity = wait_for(
        "the button of Home Assistant names version 4",
        lambda: (entity := shared.entity()).get("payload_install") == "4" and entity,
        60.0,
    )
    assert entity["command_topic"] == UPDATE_SET

    def refused(payload: str, reason: str) -> None:
        since = log.mark()
        shared.broker.publish(UPDATE_SET, payload)
        log.wait_for(rf"WARN.*{re.escape(UPDATE_SET)} was not carried out: .*{reason}", 30.0, since=since)

    refused("3", "version")
    refused("5", "version")
    refused(
        json.dumps({"val": {"version": 4, "url": f"{shared.ledger.url}/files/4.ota"}}), "not the number of a version"
    )
    refused("INSTALL", "not the number of a version")
    assert cli.expose(node, {"set": False})["set"] is False
    refused("4", "read-only")
    assert cli.expose(node, {"set": True})["set"] is True
    state = status(service, node)
    assert state["update"] is None and state["last"]["version"] == 3, f"a refused request began an update: {state}"
    assert not shared.announced(light_since), "the device was told about an update"

    # The button, as it is announced once the device takes `set` messages again.
    entity = wait_for(
        "the button of Home Assistant is back",
        lambda: (entity := shared.entity()).get("payload_install") == "4" and entity,
        60.0,
    )
    shared.broker.publish(entity["command_topic"], entity["payload_install"])
    ended = wait_for(
        "the broker says that version 4 is installed",
        lambda: (
            (value := shared.published()).get("in_progress") is None
            and (value.get("last") or {}).get("version") == 4
            and (value.get("installed") or {}).get("version") == 4
            and value
        ),
        INSTALL_TIMEOUT,
    )
    assert ended["last"]["end"] == "updated", f"the update ended as {ended['last']}"
    assert ended["last"]["from_version"] == 3
    assert ended["found"] is None
    shared.light.wait_for(APPLYING.format(version=4), 10.0, light_since)
    shared.light.wait_for(ONLINE.format(version=4), 60.0, light_since)
    wait_for(
        "the button of Home Assistant is gone",
        lambda: (entity := shared.entity()) and "payload_install" not in entity,
        60.0,
    )
    assert wait_installed(service, node, 4)["last"]["end"] == "updated"
    assert cache_files(service) == []
