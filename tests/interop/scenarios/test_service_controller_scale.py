"""The controller of the service binary with many devices at once.

A number of simulated devices, each the engine example ``onoff_node`` as a process of its own
with its own port, discriminator and state directory, are commissioned by one service in
controller mode through its management API. The scenario shows that

- every one of them is subscribed to at the same time, and a change on a device arrives;
- after a restart of the service all of them are served from disk at once and all of them are
  subscribed to again without a step from outside;
- after a restart of the service with two fifths of the devices gone, those that are there are
  subscribed to again within a bound that is far from one DNS-SD lookup for every absent
  device, and those that are gone are shown as not subscribed;
- what a node costs: the resident memory of the service with all devices subscribed, less its
  memory before the first one, per device, and the bytes of its records on disk.

The number of devices is ``INTEROP_CONTROLLER_NODES`` (50 unless set). The measurements are
printed and logged; they are not compared with a budget here.

Every party is a native process, so no Docker is needed. Where Docker is available the service
also gets an MQTT adapter on a Mosquitto of its own: every node is then mirrored to the broker,
which is how a controller usually runs, and the scenario also shows that the items of all
nodes are on the broker, before and after the restart. With ``INTEROP_CONTROLLER_BRIDGE_ALL=1``
every device is commissioned with all its parts bridged on, which adds a bridged device per
node to the service's own node.
"""

from __future__ import annotations

import logging
import os
import shutil
import tempfile
import time
from pathlib import Path

import pytest

from harness.config import ENGINE_ENDPOINT, ENGINE_READY_PATTERN, DutSpec, HarnessConfig
from harness.controllerservice import (
    ACCEPT_DEVELOPMENT_DEVICES,
    CURRENT,
    LAST_KNOWN,
    SUBSCRIBED,
    ApiOperator,
    ControllerService,
    ControllerSettings,
    attribute,
    build_controller_binary,
    wait_for,
)
from harness.docker import docker_available
from harness.enginedut import EngineDut
from harness.mqtt import INSTANCE, MosquittoBroker
from harness.pairing import qr_text
from harness.process import HarnessError
from harness.redact import Redactor
from harness.servicedut import STOP_TIMEOUT

pytestmark = [pytest.mark.timeout(3600)]

DEFAULT_NODES = 50
SCALE_CONTROLLER_PORT = 5566
SCALE_CONTROLLER_DISCRIMINATOR = 3866
SCALE_CONTROLLER_API_PORT = 5567
SCALE_MQTT_PORT = 1887
# The simulated devices take the ports and the discriminators from these on.
FIRST_DEVICE_PORT = 5600
FIRST_DEVICE_DISCRIMINATOR = 0x800
# The longest time without a report the controller asks for, in seconds. Long enough that the
# reports of many idle devices are no load, short enough that a lost device shows in the run.
MAX_INTERVAL = 30
ON_OFF_CLUSTER = 0x0006
ON_OFF_ATTRIBUTE = 0x0000
# One device: found, commissioned and subscribed to.
PER_DEVICE_TIMEOUT = 120.0
REPORT_TIMEOUT = 60.0
# All devices at once after a restart of the service. Far more than it takes: the limit is for
# a run that does not recover at all.
RECOVERY_PER_DEVICE = 20.0
RECOVERY_MARGIN = 300.0
# The part of the devices that is gone at the last start of the service, in fifths.
ABSENT_FIFTHS = 2
# How long the devices that are there may take to be subscribed to again while the others are
# gone. A lookup of a device that is gone lasts 5 s; one lookup after the other would take the
# controller 100 s for 20 absent devices, the ones it asks first. With all devices there the
# recovery takes a few seconds; it took 25 s while the controller waited for the reports its
# devices still sent for the subscriptions of the run before.
PRESENT_RECOVERY_BOUND = 40.0


def nodes_wanted(env: dict[str, str] | None = None) -> int:
    env = dict(os.environ if env is None else env)
    return int(env.get("INTEROP_CONTROLLER_NODES") or DEFAULT_NODES)


def device_spec(config: HarnessConfig, index: int, state_dir: Path) -> DutSpec:
    """The ``index``-th simulated device: ``onoff_node`` with a port and a discriminator of its own."""
    if config.engine_dut_binary is None:
        raise ValueError("INTEROP_ENGINE_DUT names the built onoff_node binary; it is not set")
    command: list[str] = [
        str(config.engine_dut_binary),
        "--state-dir",
        str(state_dir),
        "--port",
        str(FIRST_DEVICE_PORT + index),
        "--discriminator",
        str(FIRST_DEVICE_DISCRIMINATOR + index),
        "--passcode",
        str(config.passcode),
    ]
    if config.engine_interface:
        command += ["--interface", config.engine_interface]
    return DutSpec(
        name=f"simulated-{index:03d}",
        command=tuple(command),
        ready_pattern=ENGINE_READY_PATTERN,
        ready_timeout=config.ready_timeout,
        endpoint=ENGINE_ENDPOINT,
        stdin=True,
    )


def bridge_all(env: dict[str, str] | None = None) -> bool:
    env = dict(os.environ if env is None else env)
    return env.get("INTEROP_CONTROLLER_BRIDGE_ALL", "") not in ("", "0")


def reachable_nodes(broker: MosquittoBroker) -> int:
    """How many nodes the broker holds as reachable."""
    held = broker.collect(f"{INSTANCE}/status/nodes/+/reachable", 3)
    return sum(1 for _, payload in held if '"val":true' in payload.replace(" ", ""))


def loud_values(log: Path) -> list[str]:
    """The lines of a service log above ``debug`` that carry MQTT traffic or a status value."""
    lines = log.read_text(encoding="utf-8", errors="replace").splitlines()
    return [line for line in lines if "DEBUG" not in line and ("mqtt >" in line or '"val"' in line)]


def absent_wanted(nodes: int) -> int:
    """How many of ``nodes`` devices are gone at the last start of the service."""
    return nodes * ABSENT_FIFTHS // 5


def counts(api: ApiOperator) -> tuple[int, int]:
    """How many nodes the controller holds and how many of them are subscribed to."""
    nodes = api.state()["nodes"]
    return int(nodes["count"]), int(nodes["subscribed"])


def record_bytes(state_dir: Path) -> int:
    """The bytes of the controller's records about its nodes in the state directory."""
    return sum(path.stat().st_size for path in state_dir.iterdir() if path.name.startswith("controller%2Fnodes"))


def test_many_devices_are_subscribed_at_once_and_recover_after_a_restart(
    config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger
) -> None:
    wanted = nodes_wanted()
    if config.engine_dut_binary is None:
        message = "INTEROP_ENGINE_DUT does not name the built onoff_node example"
        if config.require_docker:
            pytest.fail(message)
        pytest.skip(message)
    try:
        build = build_controller_binary(harness_logger)
    except HarnessError as error:
        if config.require_docker:
            pytest.fail(str(error))
        pytest.skip(str(error))

    work_dir = Path(tempfile.mkdtemp(prefix="interop-controller-scale-"))
    logs_dir = config.logs_dir / "controller-scale"
    settings = ControllerSettings(
        port=SCALE_CONTROLLER_PORT,
        discriminator=SCALE_CONTROLLER_DISCRIMINATOR,
        api_port=SCALE_CONTROLLER_API_PORT,
        max_nodes=wanted,
        report_interval=MAX_INTERVAL,
        accept=ACCEPT_DEVELOPMENT_DEVICES,
        # The measurement is of a service as it runs in production, not of its debug output.
        log_level="info",
    )
    service = ControllerService(
        build.binary,
        config,
        work_dir / "service",
        logs_dir,
        redactor,
        harness_logger,
        settings,
        name="controller-scale",
    )
    devices: list[EngineDut] = []
    broker: MosquittoBroker | None = None
    exposure = {"bridged": "all"} if bridge_all() else None
    try:
        if docker_available():
            broker = MosquittoBroker(
                config, logs_dir, redactor, harness_logger, port=SCALE_MQTT_PORT, component="mosquitto-scale"
            ).start()
            adapter = "\n".join(
                [
                    "[adapters.home]",
                    'kind = "mqtt"',
                    f'url = "mqtt://127.0.0.1:{SCALE_MQTT_PORT}"',
                    f'name = "{INSTANCE}"',
                    "reconnect = { initial = 0.5, max = 2 }",
                    "",
                ]
            )
            text = service.config_path.read_text(encoding="utf-8") + "\n" + adapter
            service.config_path.write_text(text, encoding="utf-8")
        if exposure is not None:
            # Room on the service's own node for a bridged device per simulated device.
            text = service.config_path.read_text(encoding="utf-8")
            text = text.replace("[node]\n", f"[node]\nmax_endpoints = {wanted + 18}\n", 1)
            service.config_path.write_text(text, encoding="utf-8")
        service.start()
        api = ApiOperator(service)
        idle = service.rss_bytes()

        by_node: dict[int, EngineDut] = {}
        started = time.monotonic()
        for index in range(wanted):
            discriminator = FIRST_DEVICE_DISCRIMINATOR + index
            code = qr_text(config.passcode, discriminator, config.vendor_id, config.product_id)
            redactor.add_secret(code)
            device = EngineDut(
                device_spec(config, index, work_dir / f"device-{index:03d}"), logs_dir, redactor, harness_logger
            ).start()
            devices.append(device)
            end = api.commission(code, f"simulated {index}", exposure)
            by_node[int(end["node"])] = device
        commissioned = time.monotonic() - started
        assert len(by_node) == wanted, "two devices got the same node id"

        wait_for(
            f"all {wanted} nodes are subscribed",
            lambda: counts(api) == (wanted, wanted),
            PER_DEVICE_TIMEOUT + wanted * 5.0,
        )
        subscribed = time.monotonic() - started
        assert all((node["state"], node["freshness"]) == (SUBSCRIBED, CURRENT) for node in api.nodes())

        if broker is not None:
            wait_for(
                f"all {wanted} nodes are reachable on the broker",
                lambda: reachable_nodes(broker) == wanted,
                REPORT_TIMEOUT,
                poll=1.0,
            )
        if exposure is not None:
            assert all(part["bridged"] for node in by_node for part in api.exposure(node)["parts"])

        # Give the allocator's high-water mark of the commissionings time to settle, then
        # measure; the records are written at the latest with the stop below.
        loaded = service.rss_bytes()
        per_node = (loaded - idle) / wanted

        # A change on the last device and on the first one arrives while all are subscribed.
        for node in (max(by_node), min(by_node)):
            device = by_node[node]
            device.set(device.endpoint, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE, "true")
            wait_for(
                f"the controller shows the change on node {node}",
                lambda node=node, device=device: (
                    attribute(api.node(node), device.endpoint, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE) is True
                ),
                REPORT_TIMEOUT,
            )

        code_, seconds, lines = service.terminate()
        assert code_ == 0, f"the service exited with {code_}:\n" + "\n".join(lines[-40:])
        assert seconds < STOP_TIMEOUT, f"the stop took {seconds:.1f} s"
        on_disk = record_bytes(service.state_dir)

        restarted = time.monotonic()
        service.start()
        ready = time.monotonic() - restarted
        # Every node is there at once, from disk, before its device has answered again.
        listed = api.nodes()
        assert sorted(node["node"] for node in listed) == sorted(by_node), "the restarted service lost nodes"
        first = [node for node in listed if node["freshness"] == LAST_KNOWN]
        assert first, "no node was served as last known right after the restart"
        assert all(node["attributes"] > 0 for node in listed), "a node came back without its values"

        try:
            wait_for(
                f"all {wanted} nodes are subscribed again",
                lambda: counts(api) == (wanted, wanted),
                RECOVERY_MARGIN + wanted * RECOVERY_PER_DEVICE,
                poll=1.0,
            )
        except HarnessError:
            states = api.state()["nodes"]
            pytest.fail(f"after the restart only {states['subscribed']} of {wanted} nodes recovered: {states}")
        recovered = time.monotonic() - restarted
        assert all(node["freshness"] == CURRENT for node in api.nodes())
        # What changed before the restart is what every way in shows after it.
        for node in (max(by_node), min(by_node)):
            assert attribute(api.node(node), by_node[node].endpoint, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE) is True
        after = service.rss_bytes()
        mirrored = "not mirrored to a broker"
        if broker is not None:
            wait_for(
                f"all {wanted} nodes are reachable on the broker again",
                lambda: reachable_nodes(broker) == wanted,
                REPORT_TIMEOUT,
                poll=1.0,
            )
            topics = len(broker.collect(f"{INSTANCE}/status/nodes/#", 3))
            mirrored = f"mirrored to a broker with {topics} retained items"
            # At `info` the service says nothing of what it publishes.
            for log in sorted(logs_dir.glob("controller-scale-[0-9]*.log")):
                assert loud_values(log) == [], f"{log.name} holds values above debug"
        if exposure is not None:
            mirrored += ", every part bridged on"

        # The service starts once more, and this time some devices are gone: the ones with the
        # lowest node ids, which the controller asks first.
        code_, seconds, lines = service.terminate()
        assert code_ == 0, f"the service exited with {code_}:\n" + "\n".join(lines[-40:])
        gone = sorted(by_node)[: absent_wanted(wanted)]
        for node in gone:
            by_node[node].stop()
        there = wanted - len(gone)
        restarted = time.monotonic()
        service.start()
        try:
            wait_for(
                f"the {there} nodes whose devices are there are subscribed again",
                lambda: counts(api) == (wanted, there),
                PRESENT_RECOVERY_BOUND,
                poll=0.5,
            )
        except HarnessError:
            states = api.state()["nodes"]
            pytest.fail(
                f"with {len(gone)} devices gone only {states['subscribed']} of {there} nodes recovered "
                f"within {PRESENT_RECOVERY_BOUND:.0f} s: {states}"
            )
        with_absent = time.monotonic() - restarted
        subscribed_nodes = {node["node"] for node in api.nodes() if node["state"] == SUBSCRIBED}
        assert subscribed_nodes == set(by_node) - set(gone), "a device that is gone is shown as subscribed"

        report = (
            f"controller scale: {wanted} simulated devices commissioned in {commissioned:.0f} s, all subscribed "
            f"after {subscribed:.0f} s; RSS idle {idle} bytes, with all subscribed {loaded} bytes: "
            f"{per_node:.0f} bytes per node; records on disk {on_disk} bytes: {on_disk / wanted:.0f} bytes per "
            f"node; after a restart the service was ready in {ready:.1f} s and all {wanted} subscribed again "
            f"within {recovered:.0f} s ({len(first)} served as last known at once), RSS then {after} bytes; "
            f"after a restart with {len(gone)} devices gone the other {there} subscribed again within "
            f"{with_absent:.1f} s; the nodes were {mirrored}"
        )
        harness_logger.info(report)
        print(report)
        (logs_dir / "measurements.txt").write_text(report + "\n", encoding="utf-8")
    finally:
        service.stop()
        for device in devices:
            device.stop()
        if broker is not None:
            broker.remove()
        shutil.rmtree(work_dir, ignore_errors=True)


def test_device_specs_do_not_collide() -> None:
    """Every simulated device has a port and a discriminator of its own, apart from the others'."""
    config = HarnessConfig.from_env({"INTEROP_ENGINE_DUT": __file__})
    specs = [device_spec(config, index, Path("state")) for index in range(200)]
    ports = [spec.command[spec.command.index("--port") + 1] for spec in specs]
    discriminators = [int(spec.command[spec.command.index("--discriminator") + 1]) for spec in specs]
    assert len(set(ports)) == len(set(discriminators)) == 200
    assert max(discriminators) <= 0xFFF
    assert nodes_wanted({}) == DEFAULT_NODES
    assert nodes_wanted({"INTEROP_CONTROLLER_NODES": "7"}) == 7
    assert not bridge_all({}) and not bridge_all({"INTEROP_CONTROLLER_BRIDGE_ALL": "0"})
    assert bridge_all({"INTEROP_CONTROLLER_BRIDGE_ALL": "1"})
    assert [absent_wanted(nodes) for nodes in (50, 7, 2, 1)] == [20, 2, 0, 0]
