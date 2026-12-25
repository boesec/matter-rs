"""The MQTT adapter over TLS: ``matter-rs run`` with an ``mqtts://`` adapter on a Mosquitto broker
that listens with TLS only and requires a password.

The CA, the broker's certificate and an unrelated second CA are generated with ``openssl`` when
the module starts (:func:`harness.mqtt.generate_tls_material`) and removed with the broker;
nothing of it is committed. The scenarios need no controller: the round trip runs between the
broker and the bridge. One service trusts the right CA and connects; a second one trusts the
unrelated CA and must refuse the broker. The broker password is a test value that the redactor
does not know, so the last scenario finds it if any log carries it.
"""

from __future__ import annotations

import logging
import re
import shutil
import tempfile
import time
from pathlib import Path

import pytest

from harness.config import HarnessConfig
from harness.docker import docker_available
from harness.mqtt import (
    ADAPTER_TLS_FAILED,
    INSTANCE,
    SOURCE,
    TLS_HOST,
    BrokerLogin,
    MosquittoBroker,
    MqttServiceDut,
    TlsMaterial,
    generate_tls_material,
    mqtt_sections,
    mqtt_tls_port,
)
from harness.process import HarnessError
from harness.redact import Redactor
from harness.servicedut import SERVICE_MODES, ServiceBuild, build_service_binary, mode_missing

pytestmark = [pytest.mark.docker, pytest.mark.timeout(1800)]

# The services of this module run next to the other service DUTs (5542/3842, 5543/3843).
TLS_SERVICE_PORT = 5544
TLS_SERVICE_DISCRIMINATOR = 3844
WRONG_CA_SERVICE_PORT = 5545
WRONG_CA_SERVICE_DISCRIMINATOR = 3845
# A test password that no redactor masks: finding it in a log is a failure.
LOGIN = BrokerLogin("bridge", "tls-interop-pw-5f2c9a")


@pytest.fixture(scope="module")
def docker_daemon(config: HarnessConfig) -> bool:
    """A Docker daemon; unlike the session fixture ``docker``, the controller images are not needed."""
    if docker_available():
        return True
    if config.require_docker:
        pytest.fail("Docker is required for this run (INTEROP_REQUIRE_DOCKER is set) but no daemon answers")
    pytest.skip("Docker is not available; set INTEROP_REQUIRE_DOCKER=1 to make this a failure")


@pytest.fixture(scope="module")
def tls_material(docker_daemon: bool, tls_mode: str):
    """Throw-away certificates in a directory of their own, which is also the broker's and goes
    with it: new ones for every mode of the service."""
    directory = Path(tempfile.mkdtemp(prefix="interop-mqtt-tls-"))
    try:
        material = generate_tls_material(directory)
    except HarnessError as error:
        shutil.rmtree(directory, ignore_errors=True)
        pytest.fail(str(error))
    yield material
    shutil.rmtree(directory, ignore_errors=True)


@pytest.fixture(scope="module")
def tls_broker(
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
    tls_material: TlsMaterial,
    tls_mode: str,
):
    """Mosquitto with a TLS listener only, a certificate for ``localhost`` and a required password;
    a new one for every mode of the service."""
    broker = MosquittoBroker(
        config,
        config.logs_dir / "mosquitto-tls",
        redactor,
        harness_logger,
        port=mqtt_tls_port(),
        tls=tls_material,
        login=LOGIN,
        component="mosquitto-tls",
    )
    try:
        broker.start()
    except HarnessError as error:
        if config.require_docker:
            pytest.fail(str(error))
        pytest.skip(str(error))
    yield broker
    broker.remove()


@pytest.fixture(scope="module")
def tls_service_build(config: HarnessConfig, harness_logger: logging.Logger, docker_daemon: bool) -> ServiceBuild:
    try:
        return build_service_binary(harness_logger)
    except HarnessError as error:
        if config.require_docker:
            pytest.fail(str(error))
        pytest.skip(str(error))


@pytest.fixture(scope="module", params=SERVICE_MODES)
def tls_mode(request: pytest.FixtureRequest, config: HarnessConfig, tls_service_build: ServiceBuild) -> str:
    """The mode the service of this module runs in. Every scenario runs once in each: in
    controller mode the node is the bridge and a controller, and the bridge must not differ."""
    mode = request.param
    missing = mode_missing(tls_service_build.binary, mode)
    if missing:
        if config.require_docker:
            pytest.fail(missing)
        pytest.skip(missing)
    return mode


def start_service(
    build: ServiceBuild,
    config: HarnessConfig,
    redactor: Redactor,
    logger: logging.Logger,
    broker: MosquittoBroker,
    ca: Path,
    *,
    label: str,
    port: int,
    discriminator: int,
    wait_connected: bool,
    mode: str,
) -> tuple[MqttServiceDut, Path]:
    """The service with an `mqtts://` adapter trusting ``ca``; its logs go to ``logs/<label>/``."""
    work_dir = Path(tempfile.mkdtemp(prefix="interop-mqtt-tls-service-"))
    dut = MqttServiceDut(
        build.binary,
        config,
        work_dir,
        config.logs_dir / label,
        redactor,
        logger,
        broker_port=broker.port,
        port=port,
        discriminator=discriminator,
        tls_ca=ca,
        login=LOGIN,
        wait_connected=wait_connected,
        mode=mode,
    ).start()
    return dut, work_dir


def test_mqtt_tls_round_trip(
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
    tls_broker: MosquittoBroker,
    tls_material: TlsMaterial,
    tls_service_build: ServiceBuild,
    tls_mode: str,
) -> None:
    """Over `mqtts://` with the right CA the bridge publishes its state and reads the source's."""
    tls_broker.publish(f"{SOURCE}/connected", "2", retain=True)
    tls_broker.publish(f"{SOURCE}/status/lamp/on_off", "true", retain=True)
    tls_broker.publish(f"{SOURCE}/status/lamp/level", "40", retain=True)
    tls_broker.publish(f"{SOURCE}/status/thermometer/temperature", "19.5", retain=True)
    dut, work_dir = start_service(
        tls_service_build,
        config,
        redactor,
        harness_logger,
        tls_broker,
        tls_material.ca,
        label="dut-mqtt-tls",
        port=TLS_SERVICE_PORT,
        discriminator=TLS_SERVICE_DISCRIMINATOR,
        wait_connected=True,
        mode=tls_mode,
    )
    try:
        # Bridge to broker: the instance's own items arrive over TLS.
        assert tls_broker.read_retained(f"{INSTANCE}/connected") == "2"
        info = tls_broker.read_retained_val(f"{INSTANCE}/info")
        assert isinstance(info, dict), info
        assert info["name"] == "matter-rs"
        # Broker to bridge: the source's retained items made both devices reachable, which the
        # bridge publishes back.
        deadline = time.monotonic() + 30.0
        while tls_broker.read_retained_val(f"{INSTANCE}/status/devices/lamp/reachable", 2.0) is not True:
            assert time.monotonic() < deadline, "the lamp did not become reachable over TLS"
        assert tls_broker.read_retained_val(f"{INSTANCE}/status/devices/thermometer/reachable") is True
        # A value published now flows too: the source going away makes the devices unreachable.
        tls_broker.publish(f"{SOURCE}/connected", "0", retain=True)
        deadline = time.monotonic() + 30.0
        while tls_broker.read_retained_val(f"{INSTANCE}/status/devices/lamp/reachable", 2.0) is not False:
            assert time.monotonic() < deadline, "the lamp did not follow the source over TLS"
        tls_broker.publish(f"{SOURCE}/connected", "2", retain=True)
    finally:
        code, _, _ = dut.terminate()
        shutil.rmtree(work_dir, ignore_errors=True)
    assert code == 0, f"the service did not stop cleanly: {code}"


def test_mqtt_tls_wrong_ca_is_refused(
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
    tls_broker: MosquittoBroker,
    tls_material: TlsMaterial,
    tls_service_build: ServiceBuild,
    tls_mode: str,
) -> None:
    """With a CA that did not sign the broker's certificate the adapter never connects and says why."""
    dut, work_dir = start_service(
        tls_service_build,
        config,
        redactor,
        harness_logger,
        tls_broker,
        tls_material.wrong_ca,
        label="dut-mqtt-tls-wrong-ca",
        port=WRONG_CA_SERVICE_PORT,
        discriminator=WRONG_CA_SERVICE_DISCRIMINATOR,
        wait_connected=False,
        mode=tls_mode,
    )
    try:
        service = dut.running()
        first = service.wait_for(ADAPTER_TLS_FAILED.format(port=tls_broker.port), 60.0)
        line = first.string
        # The message names the broker and the certificate problem (rustls: UnknownIssuer).
        assert TLS_HOST in line, line
        assert "UnknownIssuer" in line or "invalid peer certificate" in line, line
        # Every attempt is logged at warn level, not only the first.
        service.wait_for(ADAPTER_TLS_FAILED.format(port=tls_broker.port), 30.0, since=service.mark())
        connected = re.compile(dut.connected_pattern)
        assert not any(connected.search(text) for text in service.lines), "the adapter connected with the wrong CA"
    finally:
        code, _, _ = dut.terminate()
        shutil.rmtree(work_dir, ignore_errors=True)
    assert code == 0, f"the service did not stop cleanly: {code}"


def test_mqtt_tls_logs_carry_no_password(config: HarnessConfig, tls_broker: MosquittoBroker) -> None:
    """No collected log, the service's included, contains the broker password."""
    files = [path for path in config.logs_dir.rglob("*") if path.is_file() and not path.is_symlink()]
    assert files, f"no logs were collected under {config.logs_dir}"
    offenders = []
    for path in files:
        try:
            text = path.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue
        if LOGIN.password in text:
            offenders.append(str(path.relative_to(config.logs_dir)))
    assert not offenders, f"the broker password appears in: {offenders}"


def test_mqtt_tls_sections_are_complete() -> None:
    """The TLS adapter table names `mqtts://localhost`, the CA file and the login (no Docker needed)."""
    import tomllib

    ca = Path(tempfile.gettempdir()) / "ca.pem"
    parsed = tomllib.loads(mqtt_sections(8884, tls_ca=ca, login=LOGIN))
    adapter = parsed["adapters"]["home"]
    assert adapter["url"] == "mqtts://localhost:8884"
    assert Path(adapter["tls_ca"]) == ca.resolve()
    assert Path(adapter["tls_ca"]).is_absolute()
    assert adapter["username"] == LOGIN.username
    assert adapter["password"] == LOGIN.password
    assert mqtt_tls_port({}) == 8884
    plain = tomllib.loads(mqtt_sections(1884))["adapters"]["home"]
    assert plain["url"] == "mqtt://127.0.0.1:1884"
    assert "tls_ca" not in plain
