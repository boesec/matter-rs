"""The service binary commissions a device over Bluetooth, and lives with a Bluetooth that is
not there.

``matter-rs run`` in controller mode, built with the feature ``ble`` and configured with a
``[bluetooth]`` section, reaches devices through BlueZ, the Bluetooth service of Linux, on the
system's D-Bus. Here the system bus of the service is a private one with the BlueZ mock
``bluezoo`` on it (:mod:`harness.bluetooth`), so no Bluetooth hardware is needed and none is
touched.

- The device is the engine's Bluetooth test lamp, hosted by a process of its own: an on/off
  light that is on no network, advertises on the adapter ``hci0``, is told its Wi-Fi network
  over Bluetooth and is then reached over the network of this machine. The service finds it
  with the adapter ``hci1``, and commissions it once through the command line with the default
  network of the configuration, once through the command line with a network of the request
  (the password from a file) and once through the management API with the network in the
  request. A wrong password ends with ``network_refused`` and leaves the lamp advertising.
  (The mock cannot connect a second time to a device it was connected to, so the commissioning
  after a refusal is not part of this; the engine's own tests have it against their radio.)
- The Wi-Fi network and the pairing code are in no line the service logs and in no answer.
- A Bluetooth that cannot be used never stops the service. On a bus without a Bluetooth
  service the state says ``service-unreachable``, with a Bluetooth service that has no adapter
  ``no-adapter``, and on a bus whose policy refuses the service ``access-denied``. Devices on
  the network are searched all the while, Bluetooth alone is refused with the reason, and an
  adapter that is plugged in later is used without a restart.
"""

from __future__ import annotations

import logging
import shutil
import tempfile
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest

from harness.bluetooth import (
    ADAPTERS,
    CONTROLLER_ADAPTER,
    LAMP_WIFI_PASSWORD,
    LAMP_WIFI_SSID,
    LampHost,
    MockBluetooth,
    missing_tools,
)
from harness.config import HarnessConfig
from harness.controllerservice import (
    COMMISSION_TIMEOUT,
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
from harness.process import HarnessError
from harness.redact import Redactor
from harness.servicedut import ServiceBuild

# The builds of the binary and of the lamp run inside the first scenario's setup.
pytestmark = [pytest.mark.timeout(3600)]

BLUETOOTH_FEATURES = (*FEATURES, "ble")
# The service with Bluetooth runs next to every other device under test.
PORT = 5566
DISCRIMINATOR = 3866
API_PORT = 5567
# A cold build of the engine with its tests.
LAMP_START_TIMEOUT = 2700.0
SUBSCRIBED_TIMEOUT = 120.0
STATE_TIMEOUT = 60.0
# What the lamp's test credentials are found to have; the service is told to accept it.
ACCEPTED = ("unknown-root",)
BLUETOOTH_STEPS = ("connecting-bluetooth", "configuring-network", "joining-network")
LAMP_ENDPOINT = 1
ON_OFF_CLUSTER = 0x0006
ON_OFF_ATTRIBUTE = 0x0000
# How the lamp is commissioned: the way in, and where its network comes from.
WAYS = ("cli-default-network", "cli-own-network", "api-own-network")


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


@pytest.fixture(scope="module")
def bluetooth_build(config: HarnessConfig, harness_logger: logging.Logger) -> ServiceBuild:
    """The service binary with the controller, the management API and Bluetooth."""
    missing = missing_tools()
    if missing:
        unavailable(config, "the Bluetooth mock needs: " + ", ".join(missing))
    try:
        build = build_controller_binary(harness_logger, features=BLUETOOTH_FEATURES)
    except HarnessError as error:
        unavailable(config, str(error))
    if build.built:
        print(f"controller service with Bluetooth: release build of matter-rs took {build.seconds:.1f} s")
    return build


class Stage:
    """Starts the services of one scenario and stops them, with their directories, at its end."""

    def __init__(self, build: ServiceBuild, config: HarnessConfig, redactor: Redactor, logger: logging.Logger) -> None:
        self._build = build
        self._config = config
        self._redactor = redactor
        self._logger = logger
        self._services: list[ControllerService] = []
        self._directories: list[Path] = []
        self.logs_dir = config.logs_dir / "controller-service-bluetooth"

    def service(
        self, name: str, mock: MockBluetooth, *, adapter: str | None = None, default_network: bool = False
    ) -> ControllerService:
        """The service in controller mode with Bluetooth on the bus of ``mock``."""
        work_dir = Path(tempfile.mkdtemp(prefix="interop-controller-bluetooth-"))
        self._directories.append(work_dir)
        wifi = None
        if default_network:
            password_file = work_dir / "wifi-password"
            password_file.write_text(f"{LAMP_WIFI_PASSWORD}\n", encoding="utf-8")
            password_file.chmod(0o600)
            wifi = (LAMP_WIFI_SSID, password_file)
        bluetooth = "[bluetooth]" if adapter is None else f'[bluetooth]\nadapter = "{adapter}"'
        settings = ControllerSettings(
            port=PORT,
            discriminator=DISCRIMINATOR,
            api_port=API_PORT,
            accept=ACCEPTED,
            extra=bluetooth,
            wifi=wifi,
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
            environment=mock.environment(),
        )
        self._services.append(service)
        return service.start()

    def close(self) -> None:
        for service in self._services:
            service.stop()
        for directory in self._directories:
            shutil.rmtree(directory, ignore_errors=True)


@pytest.fixture
def stage(
    bluetooth_build: ServiceBuild, config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger
) -> Iterator[Stage]:
    # The Wi-Fi network of the lamp's world is a secret like a pairing code: the service's
    # log is watched for it.
    redactor.add_secret(LAMP_WIFI_PASSWORD)
    redactor.add_secret(LAMP_WIFI_SSID)
    stage = Stage(bluetooth_build, config, redactor, harness_logger)
    yield stage
    stage.close()


def bluetooth_of(service: ControllerService, way: str = "cli") -> dict[str, Any]:
    """What the state says about Bluetooth, through the command line or the API."""
    operator = CliOperator(service) if way == "cli" else ApiOperator(service)
    return operator.state()["bluetooth"]


def wait_reason(service: ControllerService, reason: str | None) -> None:
    """Wait until both ways in say that Bluetooth is unavailable for ``reason``, or, with
    ``None``, that it is available."""
    for way in ("cli", "api"):
        wait_for(
            f"Bluetooth is {'available' if reason is None else reason} ({way})",
            lambda way=way: bluetooth_of(service, way)["reason"] == reason,
            STATE_TIMEOUT,
        )
        state = bluetooth_of(service, way)
        assert state["enabled"] is True
        assert state["available"] is (reason is None), state
        assert (state["message"] is None) is (reason is None), state


def searches_the_network_and_refuses_bluetooth_alone(service: ControllerService, reason: str) -> None:
    """Without a radio a search goes on over the network, through both ways in, and
    Bluetooth alone is refused with the reason."""
    assert isinstance(CliOperator(service).discover(window=1), list)
    assert isinstance(ApiOperator(service).discover(window=1), list)
    refused = service.nodes("discover", "--window", "1", "--over", "bluetooth")
    assert refused.code == 1, refused.stderr
    error = refused.json()["error"]
    assert (error["code"], error["reason"]) == ("bluetooth_unavailable", reason), error
    status, _, answer = service.http("POST", "/controller/discover", {"window_s": 1, "over": "bluetooth"})
    assert status == 503, answer
    assert (answer["error"], answer["reason"]) == ("bluetooth_unavailable", reason), answer
    status, _, answer = service.http("POST", "/controller/commissioning", {"code": "34970112332", "over": "bluetooth"})
    assert status == 503, answer
    assert (answer["error"], answer["reason"]) == ("bluetooth_unavailable", reason), answer


def commission(service: ControllerService, lamp: LampHost, way: str, password: str) -> dict[str, Any]:
    """Commission the lamp the given way and return the commissioning as it ended; raises
    :class:`ControllerFailure` when it did not succeed. The pairing code and the password
    never become arguments."""
    if way == "cli-default-network":
        return CliOperator(service).commission(lamp.code, "lamp")
    if way == "cli-own-network":
        password_file = service.config_path.parent / "own-wifi-password"
        password_file.write_text(f"{password}\n", encoding="utf-8")
        password_file.chmod(0o600)
        result = service.nodes(
            "commission",
            "--label",
            "lamp",
            "--wifi-ssid",
            LAMP_WIFI_SSID,
            "--wifi-password-file",
            str(password_file),
            stdin=f"{lamp.code}\n",
            timeout=COMMISSION_TIMEOUT,
        )
        answer = result.json()
        if result.code != 0:
            raise ControllerFailure.from_error(answer["error"])
        return answer
    api = ApiOperator(service)
    status, _, begun = service.http(
        "POST",
        "/controller/commissioning",
        {"code": lamp.code, "label": "lamp", "wifi": {"ssid": LAMP_WIFI_SSID, "password": password}},
    )
    assert status == 202, begun
    end = api.follow(begun["id"])
    if end["state"] != "succeeded":
        raise ControllerFailure.from_error(end["error"])
    return end


@pytest.mark.parametrize("way", WAYS)
def test_the_service_commissions_a_lamp_over_bluetooth(
    way: str, stage: Stage, config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger
) -> None:
    with MockBluetooth(stage.logs_dir, redactor, harness_logger, name=way) as mock:
        lamp = LampHost(mock, stage.logs_dir, redactor, harness_logger, name=f"lamp-{way}")
        lamp.start(LAMP_START_TIMEOUT)
        try:
            service = stage.service(way, mock, adapter=CONTROLLER_ADAPTER, default_network=way == "cli-default-network")
            operator = CliOperator(service) if way.startswith("cli") else ApiOperator(service)
            wait_reason(service, None)
            state = bluetooth_of(service)
            assert state["adapter"] == CONTROLLER_ADAPTER
            assert state["default_wifi"] is (way == "cli-default-network")

            # The lamp is on no network: it is found over Bluetooth only.
            if way.startswith("cli"):
                found = service.nodes("discover", "--window", "5", "--over", "bluetooth").json()
            else:
                _, _, found = service.http("POST", "/controller/discover", {"window_s": 5, "over": "bluetooth"})
            assert found["over"] == "bluetooth", found
            assert [device["medium"] for device in found["devices"]] == ["bluetooth"], found

            end = commission(service, lamp, way, LAMP_WIFI_PASSWORD)
            assert end["state"] == "succeeded", end
            for step in BLUETOOTH_STEPS:
                assert step in end["steps"], end["steps"]
            node = end["node"]

            # From here on the lamp is a node like any other, reached over the network.
            wait_current(operator, node, SUBSCRIBED_TIMEOUT)
            assert attribute(operator.node(node), LAMP_ENDPOINT, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE) is False
            lamp.finish()

            # Neither the pairing code nor the Wi-Fi network was logged or answered.
            assert service.secret_lines == [], f"secrets in the lines {service.secret_lines} of the log"
            for answer in (end, operator.state(), operator.node(node)):
                text = str(answer)
                assert LAMP_WIFI_PASSWORD not in text and LAMP_WIFI_SSID not in text and lamp.code not in text
        finally:
            lamp.stop()


@pytest.mark.parametrize("way", WAYS[1:])
def test_a_wrong_wifi_password_is_refused_by_name(
    way: str, stage: Stage, redactor: Redactor, harness_logger: logging.Logger
) -> None:
    with MockBluetooth(stage.logs_dir, redactor, harness_logger, name=f"wrong-{way}") as mock:
        lamp = LampHost(mock, stage.logs_dir, redactor, harness_logger, name=f"lamp-wrong-{way}")
        lamp.start(LAMP_START_TIMEOUT)
        try:
            service = stage.service(f"wrong-{way}", mock, adapter=CONTROLLER_ADAPTER)
            operator = CliOperator(service) if way.startswith("cli") else ApiOperator(service)
            wait_reason(service, None)
            # A password the network does not have: the lamp says so.
            with pytest.raises(ControllerFailure) as refused:
                commission(service, lamp, way, "not-the-password-1618")
            assert refused.value.code == "network_refused", refused.value
            assert refused.value.details.get("kind") == "wifi", refused.value.details
            assert operator.nodes() == []
            # The lamp is as it was: on no network, advertising over Bluetooth.
            found = service.nodes("discover", "--window", "5", "--over", "bluetooth").json()
            assert [device["medium"] for device in found["devices"]] == ["bluetooth"], found
            assert service.secret_lines == [], f"secrets in the lines {service.secret_lines} of the log"
        finally:
            lamp.stop()


def test_bluetooth_that_is_not_there_is_named_and_used_when_it_comes(
    stage: Stage, redactor: Redactor, harness_logger: logging.Logger
) -> None:
    mock = MockBluetooth(stage.logs_dir, redactor, harness_logger, name="absent")
    mock.start_bus()
    try:
        # A system bus without a Bluetooth service: the service starts all the same.
        service = stage.service("absent", mock)
        wait_reason(service, "service-unreachable")
        service.running().wait_for(r"Bluetooth is not available", STATE_TIMEOUT)
        searches_the_network_and_refuses_bluetooth_alone(service, "service-unreachable")

        # The Bluetooth service starts, without an adapter.
        mock.start_mock(adapters=())
        wait_reason(service, "no-adapter")
        searches_the_network_and_refuses_bluetooth_alone(service, "no-adapter")

        # An adapter is plugged in: it is used, without a restart of the service.
        mock.add_adapter(1, ADAPTERS[1])
        wait_reason(service, None)
        for way in ("cli", "api"):
            if way == "cli":
                found = service.nodes("discover", "--window", "2", "--over", "bluetooth").json()
            else:
                _, _, found = service.http("POST", "/controller/discover", {"window_s": 2, "over": "bluetooth"})
            assert found["over"] == "bluetooth" and found["devices"] == [], found

        # It is pulled out again, and then the Bluetooth service stops.
        mock.remove_adapter(1)
        wait_reason(service, "no-adapter")
        mock.stop_mock()
        wait_reason(service, "service-unreachable")
        searches_the_network_and_refuses_bluetooth_alone(service, "service-unreachable")

        code, _, lines = service.terminate()
        assert code == 0, "\n".join(lines[-40:])
    finally:
        mock.stop()


def test_a_lamp_is_commissioned_after_bluetooth_and_the_bus_restarted(
    stage: Stage, redactor: Redactor, harness_logger: logging.Logger
) -> None:
    with MockBluetooth(stage.logs_dir, redactor, harness_logger, name="restarted") as mock:
        service = stage.service("restarted", mock, adapter=CONTROLLER_ADAPTER)
        wait_reason(service, None)

        # The Bluetooth service restarts; the connection of the service to the bus stays.
        mock.stop_mock()
        wait_reason(service, "service-unreachable")
        mock.start_mock()
        wait_reason(service, None)

        # The bus restarts, which ends that connection.
        mock.stop_bus()
        wait_reason(service, "service-unreachable")
        mock.restart_bus()
        mock.start_mock()
        wait_reason(service, None)

        lamp = LampHost(mock, stage.logs_dir, redactor, harness_logger, name="lamp-restarted")
        lamp.start(LAMP_START_TIMEOUT)
        try:
            end = commission(service, lamp, "cli-own-network", LAMP_WIFI_PASSWORD)
            assert end["state"] == "succeeded", end
            assert BLUETOOTH_STEPS[0] in end["steps"], end["steps"]
            wait_current(CliOperator(service), end["node"], SUBSCRIBED_TIMEOUT)
            lamp.finish()
            assert service.secret_lines == [], f"secrets in the lines {service.secret_lines} of the log"
        finally:
            lamp.stop()


def test_a_bus_that_refuses_the_service_is_named(
    stage: Stage, redactor: Redactor, harness_logger: logging.Logger
) -> None:
    with MockBluetooth(stage.logs_dir, redactor, harness_logger, name="refusing", refusing=True) as mock:
        service = stage.service("refused", mock)
        wait_reason(service, "access-denied")
        searches_the_network_and_refuses_bluetooth_alone(service, "access-denied")
        code, _, lines = service.terminate()
        assert code == 0, "\n".join(lines[-40:])
