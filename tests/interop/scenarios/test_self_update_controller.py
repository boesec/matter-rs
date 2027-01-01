"""One matter-rs updates another, and MQTT starts it.

The whole chain with the real helper, its packages and ``confirm = "administrator"`` is in
``packaging/deb/test-update.sh``. What it does not cover is here: the node asks its own
operator (``confirm = "local"``), who sees the offer on the broker under
``<name>/status/update`` and starts it with the version number on ``<name>/set/update``
(``mqtt_start = true``). And the order of the end: the controller ends the update as soon as
it sees the new version, while the node says that it is updated only once its helper is sure of
it. The controller takes that late word, and the node does not go on telling it.
"""

from __future__ import annotations

import json
import logging
import re
import shutil
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pytest

from harness.config import HarnessConfig
from harness.controllerservice import (
    ACCEPT_DEVELOPMENT_DEVICES,
    SUCCEEDED,
    CliOperator,
    ControllerService,
    ControllerSettings,
    build_controller_binary,
    wait_current,
    wait_for,
)
from harness.docker import docker_available
from harness.mqtt import INSTANCE, MosquittoBroker
from harness.pairing import manual_pairing_code
from harness.process import HarnessError
from harness.redact import Redactor
from harness.selfupdate import (
    NEXT_VERSION,
    THIS_VERSION,
    ImageMaker,
    UpdatingService,
    build_next_service,
    build_self_update_binary,
    self_update_section,
    software_version,
)

# The builds of the binaries run inside the scenario's setup when none is named.
pytestmark = [pytest.mark.docker, pytest.mark.timeout(3600)]

NODE_PORT = 5600
NODE_DISCRIMINATOR = 0x2E3
CONTROLLER_PORT = 5601
CONTROLLER_DISCRIMINATOR = 0x3E4
MQTT_PORT = 1890
STATUS = f"{INSTANCE}/status/update"
SET = f"{INSTANCE}/set/update"
SUBSCRIBED_TIMEOUT = 180.0
INSTALL_TIMEOUT = 300.0
# Three attempts to tell a provider that gives no answer take two minutes: an end within this
# time says that the first one was enough.
TOLD_TIMEOUT = 45.0


@dataclass
class Shared:
    service: UpdatingService
    controller: ControllerService
    broker: MosquittoBroker
    folder: Path
    image: Path
    next_binary: Path

    def published(self) -> dict[str, Any]:
        """What the broker holds about the updates of the node."""
        value = self.broker.read_retained_val(STATUS, 2.0)
        return value if isinstance(value, dict) else {}


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


@pytest.fixture(scope="module")
def shared(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger):
    if not docker_available():
        unavailable(config, "Docker is not available; the broker runs in a container")
    directory = Path(tempfile.mkdtemp(prefix="interop-self-update-mqtt-"))
    logs = config.logs_dir / "self-update-controller"
    folder = directory / "folder"
    folder.mkdir()
    broker = MosquittoBroker(config, logs, redactor, harness_logger, port=MQTT_PORT, component="mosquitto-self-update")
    running: list[UpdatingService | ControllerService] = []
    try:
        try:
            binary = build_self_update_binary(harness_logger).binary
            next_binary = build_next_service(binary, harness_logger)
            controller_binary = build_controller_binary(harness_logger).binary
            maker = ImageMaker(directory / "made", harness_logger)
            broker.start()
        except HarnessError as error:
            unavailable(config, str(error))
            raise
        key = maker.key("trusted")
        adapter = "\n".join(
            [
                "[adapters.home]",
                'kind = "mqtt"',
                f'url = "mqtt://127.0.0.1:{MQTT_PORT}"',
                f'name = "{INSTANCE}"',
                "reconnect = { initial = 0.5, max = 2 }",
                "",
            ]
        )
        service = UpdatingService(
            binary,
            config,
            directory / "node",
            logs,
            redactor,
            harness_logger,
            port=NODE_PORT,
            discriminator=NODE_DISCRIMINATOR,
            keys=(key.identifier,),
            sections=self_update_section("local", mqtt_start=True) + "\n" + adapter,
        )
        running.append(service)
        service.start()
        controller = ControllerService(
            controller_binary,
            config,
            directory / "controller",
            logs,
            redactor,
            harness_logger,
            ControllerSettings(
                port=CONTROLLER_PORT,
                discriminator=CONTROLLER_DISCRIMINATOR,
                api_port=None,
                max_nodes=2,
                accept=ACCEPT_DEVELOPMENT_DEVICES,
                extra=f"[controller.updates]\ncheck = false\ndir = '{folder}'\n",
            ),
            name="self-update-provider",
        )
        running.append(controller)
        controller.start()
        yield Shared(service, controller, broker, folder, maker.image(NEXT_VERSION, key), next_binary)
    finally:
        for process in reversed(running):
            process.stop()
        broker.remove()
        shutil.rmtree(directory, ignore_errors=True)


def test_an_offer_is_shown_and_installed_over_mqtt_and_the_late_word_is_heard(
    config: HarnessConfig, shared: Shared
) -> None:
    service, controller, number = shared.service, shared.controller, software_version(NEXT_VERSION)
    cli = CliOperator(controller)
    commissioning = cli.commission(manual_pairing_code(config.passcode, NODE_DISCRIMINATOR))
    assert commissioning["state"] == SUCCEEDED, f"the commissioning ended as {commissioning}"
    node = commissioning["node"]
    wait_current(cli, node, SUBSCRIBED_TIMEOUT)
    shown = wait_for("the state of the updates is on the broker", shared.published, 60.0)
    assert (shown["enabled"], shown["confirm"], shown["found"]) == (True, "local", None)
    assert shown["installed"]["version"] == software_version(THIS_VERSION)

    # Nothing is offered yet: a request installs nothing.
    log = service.running()

    def refused(payload: str) -> None:
        since = log.mark()
        shared.broker.publish(SET, payload)
        log.wait_for(rf"WARN.*{re.escape(SET)}", 30.0, since)
        assert not service.helper.handed_over()

    refused(str(number))

    shutil.copyfile(shared.image, shared.folder / "matter-rs.ota")
    controller_since = controller.running().mark()
    install = controller.start_nodes("update", "install", str(node), "--version", str(number))
    try:
        found = wait_for(
            "the offer is on the broker", lambda: (value := shared.published()).get("found") and value, INSTALL_TIMEOUT
        )
        assert found["found"] == {"version": number, "version_string": NEXT_VERSION}
        assert found["in_progress"] is None
        assert not service.helper.handed_over(), "handed over without a confirmation"
        refused(str(number + 1))
        refused(NEXT_VERSION)

        shared.broker.publish(SET, json.dumps({"val": number}))
        taken = service.helper.take(NEXT_VERSION, INSTALL_TIMEOUT)
        assert taken == shared.image.read_bytes(), "the image that was handed over is not the controller's"
        applying = wait_for(
            "the broker shows that it is applied",
            lambda: ((value := shared.published()).get("in_progress") or {}).get("step") == "applying" and value,
            30.0,
        )
        assert applying["in_progress"]["version"] == number
        assert applying["found"] is None

        service.helper.watches()
        service.start_next(shared.next_binary)
        service.helper.sign_of_life(60.0)
        # The controller sees the new version, and that is the end of the update for it.
        output, errors = install.communicate(timeout=INSTALL_TIMEOUT)
    finally:
        if install.poll() is None:
            install.kill()
            install.wait(30)
    assert install.returncode == 0, f"the installation failed: {output.decode()} {errors.decode()}"
    last = json.loads(output)["last"]
    assert (last["end"], last["version"]) == ("updated", number), f"the update ended as {last}"

    # Only now the helper is sure, and only now the node says so.
    service.helper.ends("installed", NEXT_VERSION)
    began = time.monotonic()
    ended = wait_for(
        "the broker shows the end",
        lambda: ((value := shared.published()).get("last") or {}).get("version") == number and value,
        TOLD_TIMEOUT,
    )
    assert time.monotonic() - began < TOLD_TIMEOUT
    assert ended["last"]["end"] == "updated"
    assert ended["installed"]["version"] == number
    assert ended["in_progress"] is None and ended["found"] is None and ended["failure"] is None
    controller.running().wait_for(rf"says that its update is applied: version {number}$", 10.0, controller_since)
    assert not [line for line in service.running().lines if "the provider was not told" in line]
    assert service.status()["state"] == "idle"
