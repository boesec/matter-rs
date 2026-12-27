"""The service commissions a device with a Bluetooth radio that another machine lends it.

``matter-rs run`` in controller mode, built with the feature ``ble-proxy`` and configured with
``[bluetooth.proxy]``, has no radio of its own here. The machine that lends one is the
unchanged program ``matter-ble-proxy`` of matterjs-server, as PyPI has it: it connects to the
service over a WebSocket and carries out on its adapter what the service asks for
(:class:`harness.bluetooth.RadioClient`). Its Bluetooth is the BlueZ mock ``bluezoo`` on a
private bus, so no Bluetooth hardware is needed and none is touched; the service itself is
pointed at a bus that does not exist.

- The operator opens the way in, on the command line or through the API, and gets the address
  with its secret once. The client connects with it, without the token of the API. The
  service finds the engine's Bluetooth test lamp through the client, commissions it over the
  lent radio with a Wi-Fi network, and reaches it over the network of this machine afterwards.
- Without the secret nobody is let in: before the way in is open, with a guess, after it was
  closed and after a restart of the service the client is turned away exactly like at a path
  the API does not have.
- A client that vanishes in the middle of a commissioning ends that commissioning with an
  error that names the radio, and leaves no node and no connection behind.
- The secret, the pairing code and the Wi-Fi network are in no line the service logs.
"""

from __future__ import annotations

import logging
import shutil
import subprocess
import tempfile
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest

from harness.bluetooth import (
    LAMP_WIFI_PASSWORD,
    LAMP_WIFI_SSID,
    LampHost,
    MockBluetooth,
    RadioClient,
    find_radio_client,
    missing_tools,
)
from harness.config import HarnessConfig
from harness.controllerservice import (
    FEATURES,
    ApiOperator,
    CliOperator,
    ControllerFailure,
    ControllerService,
    ControllerSettings,
    attribute,
    build_controller_binary,
    wait_current,
    wait_for,
)
from harness.process import HarnessError, HarnessTimeout
from harness.redact import Redactor
from harness.servicedut import ServiceBuild

# The builds of the binary and of the lamp run inside the first scenario's setup.
pytestmark = [pytest.mark.timeout(3600)]

LENT_RADIO_FEATURES = (*FEATURES, "ble-proxy")
# The service with a lent radio runs next to every other device under test.
PORT = 5568
DISCRIMINATOR = 3868
API_PORT = 5569
ROUTE = "/controller/bluetooth/proxy"
# A cold build of the engine with its tests.
LAMP_START_TIMEOUT = 2700.0
SUBSCRIBED_TIMEOUT = 120.0
STATE_TIMEOUT = 60.0
CLIENT_EXIT_TIMEOUT = 60.0
# What the lamp's test credentials are found to have; the service is told to accept it.
ACCEPTED = ("unknown-root",)
BLUETOOTH_STEPS = ("connecting-bluetooth", "configuring-network", "joining-network")
LAMP_ENDPOINT = 1
ON_OFF_CLUSTER = 0x0006
ON_OFF_ATTRIBUTE = 0x0000
# How the way in is opened and the lamp commissioned.
WAYS = ("cli", "api")


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


@pytest.fixture(scope="module")
def lent_radio_build(config: HarnessConfig, harness_logger: logging.Logger) -> ServiceBuild:
    """The service binary with the controller, the management API and lent radios."""
    missing = missing_tools()
    if find_radio_client() is None:
        missing.append("matter-ble-proxy (pip install -r requirements.txt, Python 3.12 or newer)")
    if missing:
        unavailable(config, "a lent radio needs: " + ", ".join(missing))
    try:
        build = build_controller_binary(harness_logger, features=LENT_RADIO_FEATURES)
    except HarnessError as error:
        unavailable(config, str(error))
    if build.built:
        print(f"controller service with lent radios: release build of matter-rs took {build.seconds:.1f} s")
    return build


class Stage:
    """Starts the service of one scenario and stops it, with its directory, at its end."""

    def __init__(self, build: ServiceBuild, config: HarnessConfig, redactor: Redactor, logger: logging.Logger) -> None:
        self._build = build
        self._config = config
        self._redactor = redactor
        self._logger = logger
        self._services: list[ControllerService] = []
        self._clients: list[RadioClient] = []
        self._directories: list[Path] = []
        self.logs_dir = config.logs_dir / "controller-service-lent-radio"

    def service(self, name: str) -> ControllerService:
        """The service in controller mode that accepts lent radios and has none of its own:
        a binary that also has the feature ``ble`` is given a system bus that does not exist,
        so the Bluetooth of this machine is never touched."""
        work_dir = Path(tempfile.mkdtemp(prefix="interop-controller-lent-radio-"))
        self._directories.append(work_dir)
        settings = ControllerSettings(
            port=PORT,
            discriminator=DISCRIMINATOR,
            api_port=API_PORT,
            accept=ACCEPTED,
            extra="[bluetooth.proxy]",
        )
        service = ControllerService(
            self._build.binary,
            self._config,
            work_dir,
            self.logs_dir,
            self._redactor,
            self._logger,
            settings,
            name=f"controller-service-{name}",
            environment={"DBUS_SYSTEM_BUS_ADDRESS": f"unix:path={work_dir / 'no-such-bus'}"},
        )
        self._services.append(service)
        return service.start()

    def client(self, name: str, mock: MockBluetooth, path: str) -> RadioClient:
        """The lending machine, not started yet, for the path with its secret."""
        client = RadioClient(
            mock, f"ws://127.0.0.1:{API_PORT}{path}", self.logs_dir, self._redactor, self._logger, name=name
        )
        self._clients.append(client)
        return client

    def close(self) -> None:
        for client in self._clients:
            client.stop()
        for service in self._services:
            service.stop()
        for directory in self._directories:
            shutil.rmtree(directory, ignore_errors=True)


@pytest.fixture
def stage(
    lent_radio_build: ServiceBuild, config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger
) -> Iterator[Stage]:
    redactor.add_secret(LAMP_WIFI_PASSWORD)
    redactor.add_secret(LAMP_WIFI_SSID)
    stage = Stage(lent_radio_build, config, redactor, harness_logger)
    yield stage
    stage.close()


def lent(service: ControllerService, way: str = "cli") -> dict[str, Any]:
    """What the state says about Bluetooth, through the command line or the API."""
    operator = CliOperator(service) if way == "cli" else ApiOperator(service)
    return operator.state()["bluetooth"]


def reason_without_a_radio(service: ControllerService) -> str:
    """Why Bluetooth cannot be used while no machine lends a radio: that, in a build with
    lent radios only; a build that also has a radio of its own (the one CI builds) names what
    is wrong with that one, here the system bus that does not exist."""
    listed = subprocess.run([str(service.binary), "features"], capture_output=True, text=True, check=True)
    return "service-unreachable" if "ble" in listed.stdout.split() else "no-remote-radio"


def open_way_in(service: ControllerService, redactor: Redactor, way: str) -> str:
    """Open the way in and return the path with its secret, which is a secret of the
    redactor from the moment it is known. The answer is read without the redaction: it is
    the one place the secret is given out."""
    if way == "cli":
        completed = service.nodes("radio", "open", "--minutes", "10", reveal=True)
        assert completed.code == 0, completed.stderr
        answer = completed.revealed
    else:
        status, _, answer = service.http("POST", ROUTE, {"minutes": 10}, reveal=True)
        assert status == 200, status
    path = answer["path"]
    redactor.add_secret(path.rsplit("/", 1)[-1])
    assert path.startswith(f"/api/v1{ROUTE}/") and len(path.rsplit("/", 1)[-1]) >= 43
    assert answer["minutes"] == 10 and answer["url"] is None
    return path


def turned_away(stage: Stage, mock: MockBluetooth, name: str, path: str) -> None:
    """The client is not let in at ``path``: it ends by itself, and the service has nobody."""
    client = stage.client(name, mock, path)
    with pytest.raises(HarnessTimeout):
        client.start()
    assert client.wait_exit(CLIENT_EXIT_TIMEOUT) != 0, client.tail()


def no_secret_in(service: ControllerService) -> None:
    assert service.secret_lines == [], f"secrets in the lines {service.secret_lines} of the log"


@pytest.mark.parametrize("way", WAYS)
def test_the_service_commissions_a_lamp_over_a_lent_radio(
    way: str, stage: Stage, redactor: Redactor, harness_logger: logging.Logger
) -> None:
    with MockBluetooth(stage.logs_dir, redactor, harness_logger, name=way) as mock:
        lamp = LampHost(mock, stage.logs_dir, redactor, harness_logger, name=f"lamp-{way}")
        lamp.start(LAMP_START_TIMEOUT)
        try:
            service = stage.service(way)
            operator = CliOperator(service) if way == "cli" else ApiOperator(service)

            # Nobody lends a radio yet: Bluetooth is on, cannot be used, and the state says why.
            state = lent(service, way)
            expected = (True, False, reason_without_a_radio(service))
            assert (state["enabled"], state["available"], state["reason"]) == expected, state
            assert state["lent"]["open"] is False and state["lent"]["radios"] == 0, state

            path = open_way_in(service, redactor, way)
            stage.client(f"radio-client-{way}", mock, path).start()
            wait_for("the radio is there", lambda: lent(service, way)["available"] is True, STATE_TIMEOUT)
            state = lent(service, way)
            assert state["lent"]["open"] is True and state["lent"]["radios"] == 1, state

            # The lamp is on no network: it is found over the lent radio only.
            if way == "cli":
                found = service.nodes("discover", "--window", "5", "--over", "bluetooth").json()
            else:
                _, _, found = service.http("POST", "/controller/discover", {"window_s": 5, "over": "bluetooth"})
            assert found["over"] == "bluetooth", found
            assert [device["medium"] for device in found["devices"]] == ["bluetooth"], found

            status, _, begun = service.http(
                "POST",
                "/controller/commissioning",
                {"code": lamp.code, "label": "lamp", "wifi": {"ssid": LAMP_WIFI_SSID, "password": LAMP_WIFI_PASSWORD}},
            )
            assert status == 202, begun
            end = ApiOperator(service).follow(begun["id"])
            assert end["state"] == "succeeded", end
            for step in BLUETOOTH_STEPS:
                assert step in end["steps"], end["steps"]
            node = end["node"]

            # From here on the lamp is a node like any other, reached over the network.
            wait_current(operator, node, SUBSCRIBED_TIMEOUT)
            assert attribute(operator.node(node), LAMP_ENDPOINT, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE) is False
            lamp.finish()

            # Closing the way in ends the connection of the lending machine; the node stays.
            if way == "cli":
                closed = service.nodes("radio", "close").json()
            else:
                status, _, closed = service.http("DELETE", ROUTE)
                assert status == 200, closed
            assert (closed["was_open"], closed["disconnected"]) == (True, 1), closed
            wait_for("the radio is gone", lambda: lent(service, way)["lent"]["radios"] == 0, STATE_TIMEOUT)
            assert [entry["node"] for entry in operator.nodes()] == [node]

            # Nothing of it was logged or answered: not the address, the code or the network.
            no_secret_in(service)
            for answer in (end, operator.state(), operator.node(node)):
                text = str(answer)
                assert LAMP_WIFI_PASSWORD not in text and LAMP_WIFI_SSID not in text and lamp.code not in text
                assert path.rsplit("/", 1)[-1] not in text
        finally:
            lamp.stop()


def test_nobody_connects_without_the_secret_after_its_time_or_after_a_restart(
    stage: Stage, redactor: Redactor, harness_logger: logging.Logger
) -> None:
    with MockBluetooth(stage.logs_dir, redactor, harness_logger, name="admission") as mock:
        service = stage.service("admission")
        guess = f"/api/v1{ROUTE}/a-guess-that-is-not-the-secret-0123456789abcdef"

        # Not open yet: nobody is let in, whatever is presented.
        turned_away(stage, mock, "client-before-open", guess)
        path = open_way_in(service, redactor, "cli")
        # Open: a guess and the path without a secret are turned away, the secret lets in.
        turned_away(stage, mock, "client-guess", guess)
        turned_away(stage, mock, "client-no-secret", f"/api/v1{ROUTE}")
        client = stage.client("client-let-in", mock, path).start()
        wait_for("the radio is there", lambda: lent(service)["lent"]["radios"] == 1, STATE_TIMEOUT)

        # Closed, which is what the end of its time does: the machine that was in is
        # disconnected and ends, and the secret of a moment ago opens nothing.
        assert service.nodes("radio", "close").json()["disconnected"] == 1
        assert client.wait_exit(CLIENT_EXIT_TIMEOUT) is not None
        turned_away(stage, mock, "client-after-close", path)

        # A restart: a way in that was open is not open afterwards, and its secret is void.
        path = open_way_in(service, redactor, "api")
        service.restart()
        assert lent(service)["lent"]["open"] is False
        turned_away(stage, mock, "client-after-restart", path)
        assert lent(service)["lent"]["radios"] == 0
        no_secret_in(service)
        code, _, lines = service.terminate()
        assert code == 0, "\n".join(lines[-40:])


def test_a_lending_machine_that_vanishes_ends_its_commissioning_by_name(
    stage: Stage, redactor: Redactor, harness_logger: logging.Logger
) -> None:
    with MockBluetooth(stage.logs_dir, redactor, harness_logger, name="vanish") as mock:
        lamp = LampHost(mock, stage.logs_dir, redactor, harness_logger, name="lamp-vanish")
        lamp.start(LAMP_START_TIMEOUT)
        try:
            service = stage.service("vanish")
            api = ApiOperator(service)
            path = open_way_in(service, redactor, "cli")
            client = stage.client("radio-client-vanish", mock, path).start()
            wait_for("the radio is there", lambda: lent(service)["available"] is True, STATE_TIMEOUT)

            status, _, begun = service.http(
                "POST",
                "/controller/commissioning",
                {"code": lamp.code, "wifi": {"ssid": LAMP_WIFI_SSID, "password": LAMP_WIFI_PASSWORD}},
            )
            assert status == 202, begun
            # The machine is gone the moment it is told to connect to the lamp: long before
            # the lamp could have been given its network.
            client.wait_told_to_connect(STATE_TIMEOUT)
            client.vanish()

            end = api.follow(begun["id"])
            assert end["state"] == "failed", end
            failure = ControllerFailure.from_error(end["error"])
            assert failure.code == "commissioning_failed", failure
            assert "the Bluetooth radio went away" in failure.message, failure
            assert failure.details.get("step") in ("connecting-bluetooth", "establishing-pase"), failure.details

            # Nothing is left: no node, no connection, and the state names what is missing.
            assert api.nodes() == []
            wait_for("the radio is gone", lambda: lent(service)["lent"]["radios"] == 0, STATE_TIMEOUT)
            state = lent(service)
            assert (state["available"], state["reason"]) == (False, reason_without_a_radio(service)), state
            assert state["lent"]["links"] == 0, state
            # The service goes on: it searches the network and stops cleanly.
            assert isinstance(api.discover(window=1), list)
            no_secret_in(service)
            code, _, lines = service.terminate()
            assert code == 0, "\n".join(lines[-40:])
        finally:
            lamp.stop()
