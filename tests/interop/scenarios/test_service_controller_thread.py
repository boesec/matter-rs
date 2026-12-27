"""The service binary gives a device its Thread network over Bluetooth.

``matter-rs run`` in controller mode, built with the features ``ble`` and ``thread`` and
configured with a ``[bluetooth]`` and a ``[thread]`` section, keeps the datasets of Thread
networks and hands the right one to a device that asks for a Thread network when it is
commissioned over Bluetooth. Bluetooth is the BlueZ mock ``bluezoo`` on a private bus
(:mod:`harness.bluetooth`), so no Bluetooth hardware is needed and none is touched.

- The device is the engine's Bluetooth test lamp in its Thread form, hosted by a process of
  its own: an on/off light that is on no network, advertises on the adapter ``hci0``, asks for
  a Thread network and accepts exactly the dataset of its world. The dataset is imported into
  the service, once on the command line (on standard input, never as an argument) and once
  through the management API, and the lamp is commissioned once with the default network and
  once with a network that is named while another one is the default.
- A network the lamp does not find ends with ``network_refused`` for the kind ``thread`` and
  leaves the lamp advertising; a lamp that asks for a Thread network when none is known ends
  with ``network_credentials_missing``. (The mock cannot connect a second time to a device it
  was connected to, so each lamp is commissioned once.)
- The dataset, its key and the pairing code are in no line the service logs and in no answer.

**What this is not.** The lamp has no Thread radio and there is no border router here: once the
lamp was given its dataset it is reached over the network of this machine. So these scenarios
prove the way of a dataset from the import through the store and the engine over Bluetooth to
a device that checks it, and the commissioning to its end; they do not prove that a device on
a real Thread mesh is reached through a border router. That needs a simulated OpenThread
device and a border router beside it, which the pinned images of this harness do not have (see
the README).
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
    CONTROLLER_ADAPTER,
    LAMP_THREAD_DATASET,
    LAMP_THREAD_EXTENDED_PAN_ID,
    LAMP_THREAD_KEY,
    LAMP_THREAD_NAME,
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

THREAD_FEATURES = (*FEATURES, "ble", "thread")
# The service with Thread networks runs next to every other device under test.
PORT = 5572
DISCRIMINATOR = 3872
API_PORT = 5573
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
# Another Thread network, which the lamp does not find: the dataset of the chip-tool guide of
# the Matter SDK (docs/development_controllers/chip-tool/chip_tool_guide.md of
# connectedhomeip). Its keys are public.
OTHER_DATASET = (
    "0e080000000000010000000300001335060004001fffe002084fe76e9a8b5edaf50708fde46f999f0698e2"
    "0510d47f5027a414ffeebaefa92285cc84fa030f4f70656e5468726561642d653439630102e49c"
    "0410b92f8c7fbb4f9f3e08492ee3915fbd2f0c0402a0fff8"
)
OTHER_KEY = "d47f5027a414ffeebaefa92285cc84fa"
OTHER_NAME = "OpenThread-e49c"
OTHER_EXTENDED_PAN_ID = "4fe76e9a8b5edaf5"
# How the lamp gets its network: the way in, and whether the network is the default.
WAYS = ("cli-default-network", "api-named-network")


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


@pytest.fixture(scope="module")
def thread_build(config: HarnessConfig, harness_logger: logging.Logger) -> ServiceBuild:
    """The service binary with the controller, the management API, Bluetooth and Thread
    networks."""
    missing = missing_tools()
    if missing:
        unavailable(config, "the Bluetooth mock needs: " + ", ".join(missing))
    try:
        build = build_controller_binary(harness_logger, features=THREAD_FEATURES)
    except HarnessError as error:
        unavailable(config, str(error))
    if build.built:
        print(f"controller service with Thread networks: release build of matter-rs took {build.seconds:.1f} s")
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
        self.logs_dir = config.logs_dir / "controller-service-thread"

    def service(self, name: str, mock: MockBluetooth) -> ControllerService:
        """The service in controller mode with Bluetooth on the bus of ``mock`` and with
        Thread networks."""
        work_dir = Path(tempfile.mkdtemp(prefix="interop-controller-thread-"))
        self._directories.append(work_dir)
        settings = ControllerSettings(
            port=PORT,
            discriminator=DISCRIMINATOR,
            api_port=API_PORT,
            accept=ACCEPTED,
            extra=f'[bluetooth]\nadapter = "{CONTROLLER_ADAPTER}"\n\n[thread]',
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
    thread_build: ServiceBuild, config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger
) -> Iterator[Stage]:
    # A dataset is a secret like a pairing code, and so is the key in it: the service's log
    # and the answers of its command line are watched for both.
    for secret in (LAMP_THREAD_DATASET, LAMP_THREAD_KEY, OTHER_DATASET, OTHER_KEY):
        redactor.add_secret(secret)
        redactor.add_secret(secret.upper())
    stage = Stage(thread_build, config, redactor, harness_logger)
    yield stage
    stage.close()


def wait_bluetooth(service: ControllerService) -> None:
    wait_for(
        "Bluetooth is available",
        lambda: CliOperator(service).state()["bluetooth"]["available"] is True,
        STATE_TIMEOUT,
    )


def import_network(service: ControllerService, way: str, dataset: str, name: str | None = None) -> dict[str, Any]:
    """Import a dataset the given way and return the network as it is known afterwards. The
    dataset never becomes an argument."""
    if way.startswith("cli"):
        arguments = ("import",) if name is None else ("import", "--name", name)
        result = service.thread(*arguments, stdin=f"{dataset}\n")
        assert result.code == 0, result.stderr
        return result.json()
    body: dict[str, Any] = {"dataset": dataset}
    if name is not None:
        body["name"] = name
    status, _, network = service.http("POST", "/controller/thread/networks", body)
    assert status == 200, network
    return network


def networks(service: ControllerService, way: str) -> dict[str, Any]:
    if way.startswith("cli"):
        result = service.thread("list")
        assert result.code == 0, result.stderr
        return result.json()
    status, _, listed = service.http("GET", "/controller/thread/networks")
    assert status == 200, listed
    return listed


def commission(service: ControllerService, lamp: LampHost, way: str, network: str | None) -> dict[str, Any]:
    """Commission the lamp the given way, with the default network or the one that is named,
    and return the commissioning as it ended; raises :class:`ControllerFailure` when it did
    not succeed."""
    if way.startswith("cli"):
        named = () if network is None else ("--thread-network", network)
        result = service.nodes(
            "commission",
            "--label",
            "lamp",
            "--over",
            "bluetooth",
            *named,
            stdin=f"{lamp.code}\n",
            timeout=COMMISSION_TIMEOUT,
        )
        answer = result.json()
        if result.code != 0:
            raise ControllerFailure.from_error(answer["error"])
        return answer
    body: dict[str, Any] = {"code": lamp.code, "label": "lamp", "over": "bluetooth"}
    if network is not None:
        body["thread"] = network
    status, _, begun = service.http("POST", "/controller/commissioning", body)
    assert status == 202, begun
    end = ApiOperator(service).follow(begun["id"])
    if end["state"] != "succeeded":
        raise ControllerFailure.from_error(end["error"])
    return end


def shows_no_key(*answers: Any) -> None:
    for answer in answers:
        text = str(answer).lower()
        for secret in (LAMP_THREAD_DATASET, LAMP_THREAD_KEY, OTHER_DATASET, OTHER_KEY):
            assert secret not in text, "an answer holds a dataset or a key of one"


@pytest.mark.parametrize("way", WAYS)
def test_the_service_gives_a_lamp_its_thread_network_over_bluetooth(
    way: str, stage: Stage, redactor: Redactor, harness_logger: logging.Logger
) -> None:
    with MockBluetooth(stage.logs_dir, redactor, harness_logger, name=way) as mock:
        lamp = LampHost(mock, stage.logs_dir, redactor, harness_logger, name=f"lamp-{way}", network="thread")
        lamp.start(LAMP_START_TIMEOUT)
        try:
            service = stage.service(way, mock)
            operator = CliOperator(service) if way.startswith("cli") else ApiOperator(service)
            wait_bluetooth(service)
            assert operator.state()["thread"] == {"enabled": True, "networks": 0, "default": None, "error": None}
            assert networks(service, way) == {"networks": [], "default": None}

            named = way == "api-named-network"
            if named:
                # Another network is the default; the lamp's is the one the request names.
                other = import_network(service, way, OTHER_DATASET)
                assert (other["name"], other["default"]) == (OTHER_NAME, True), other
            imported = import_network(service, way, LAMP_THREAD_DATASET, name="lamp-net" if named else None)
            name = "lamp-net" if named else LAMP_THREAD_NAME
            assert imported["name"] == name, imported
            assert imported["default"] is (not named), imported
            assert imported["replaced"] is False, imported
            # What is shown of the network is what a border router would announce of it, and
            # of its key only that it is there.
            assert imported["network_name"] == LAMP_THREAD_NAME, imported
            assert imported["channel"] == 15, imported
            assert imported["pan_id"] == "2718", imported
            assert imported["extended_pan_id"] == LAMP_THREAD_EXTENDED_PAN_ID, imported
            assert imported["has_network_key"] is True, imported
            assert imported["has_pskc"] is False, imported

            listed = networks(service, way)
            assert [network["name"] for network in listed["networks"]] == ([OTHER_NAME, name] if named else [name])
            assert listed["default"] == (OTHER_NAME if named else name)
            state = operator.state()["thread"]
            assert (state["networks"], state["default"]) == (len(listed["networks"]), listed["default"]), state

            end = commission(service, lamp, way, name if named else None)
            assert end["state"] == "succeeded", end
            for step in BLUETOOTH_STEPS:
                assert step in end["steps"], end["steps"]
            node = end["node"]

            # From here on the lamp is a node like any other.
            wait_current(operator, node, SUBSCRIBED_TIMEOUT)
            assert attribute(operator.node(node), LAMP_ENDPOINT, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE) is False
            # The lamp checks at its end that it was given its own network and holds a fabric.
            lamp.finish()

            # Neither the pairing code nor a dataset was logged or answered.
            assert service.secret_lines == [], f"secrets in the lines {service.secret_lines} of the log"
            shows_no_key(imported, listed, end, operator.state(), operator.node(node))
            assert lamp.code not in str(end)
        finally:
            lamp.stop()


@pytest.mark.parametrize("way", WAYS)
def test_a_thread_network_the_lamp_does_not_find_is_refused_by_name(
    way: str, stage: Stage, redactor: Redactor, harness_logger: logging.Logger
) -> None:
    with MockBluetooth(stage.logs_dir, redactor, harness_logger, name=f"other-{way}") as mock:
        lamp = LampHost(mock, stage.logs_dir, redactor, harness_logger, name=f"lamp-other-{way}", network="thread")
        lamp.start(LAMP_START_TIMEOUT)
        try:
            service = stage.service(f"other-{way}", mock)
            operator = CliOperator(service) if way.startswith("cli") else ApiOperator(service)
            wait_bluetooth(service)

            # A network that is not known is refused before any device hears of it.
            if way.startswith("cli"):
                unknown = service.nodes("commission", "--thread-network", "attic", stdin=f"{lamp.code}\n")
                assert unknown.code == 1, unknown.stderr
                assert unknown.json()["error"]["code"] == "unknown_thread_network", unknown.stdout
            else:
                status, _, answer = service.http(
                    "POST", "/controller/commissioning", {"code": lamp.code, "thread": "attic"}
                )
                assert status == 404, answer
                assert answer["error"] == "unknown_thread_network", answer

            # The network of somebody else: the lamp does not find it and says so.
            other = import_network(service, way, OTHER_DATASET)
            assert other["extended_pan_id"] == OTHER_EXTENDED_PAN_ID, other
            with pytest.raises(ControllerFailure) as refused:
                commission(service, lamp, way, None if way.startswith("cli") else OTHER_NAME)
            assert refused.value.code == "network_refused", refused.value
            assert refused.value.details.get("kind") == "thread", refused.value.details
            assert operator.nodes() == []
            # The lamp is as it was: on no network, advertising over Bluetooth.
            found = service.nodes("discover", "--window", "5", "--over", "bluetooth").json()
            assert [device["medium"] for device in found["devices"]] == ["bluetooth"], found

            # A forgotten network is gone, and with it the default.
            if way.startswith("cli"):
                forgotten = service.thread("forget", OTHER_NAME)
                assert forgotten.code == 0, forgotten.stderr
                answer = forgotten.json()
            else:
                status, _, answer = service.http("DELETE", f"/controller/thread/networks/{OTHER_NAME}")
                assert status == 200, answer
            assert answer == {"name": OTHER_NAME, "forgotten": True, "default": None}, answer
            assert networks(service, way) == {"networks": [], "default": None}

            assert service.secret_lines == [], f"secrets in the lines {service.secret_lines} of the log"
            shows_no_key(other, refused.value.details, str(refused.value))
        finally:
            lamp.stop()


def test_a_lamp_that_asks_for_a_thread_network_when_none_is_known_is_told_so(
    stage: Stage, redactor: Redactor, harness_logger: logging.Logger
) -> None:
    with MockBluetooth(stage.logs_dir, redactor, harness_logger, name="none") as mock:
        lamp = LampHost(mock, stage.logs_dir, redactor, harness_logger, name="lamp-none", network="thread")
        lamp.start(LAMP_START_TIMEOUT)
        try:
            service = stage.service("none", mock)
            wait_bluetooth(service)
            with pytest.raises(ControllerFailure) as missing:
                commission(service, lamp, "cli", None)
            assert missing.value.code == "network_credentials_missing", missing.value
            assert missing.value.details.get("kind") == "thread", missing.value.details
            assert CliOperator(service).nodes() == []
            assert service.secret_lines == [], f"secrets in the lines {service.secret_lines} of the log"
        finally:
            lamp.stop()
