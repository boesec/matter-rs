"""One command for a group, two devices of different make that both follow it.

On the host network only one device can have the Matter port, where every message for a group
goes, so in ``test_service_controller_groups.py`` one member hears the group and the other one
does not. Here every device is what it is in a home: a machine with an address of its own and
the Matter port. Both containers are on a bridge network of Docker, and the service, which runs
on the host, serves the host's end of that bridge. The controller sends one multicast; the
matter.js light and the ``chip-all-clusters-app`` both report what it asked for.
"""

from __future__ import annotations

import logging
import shutil
import subprocess
import tempfile
from dataclasses import replace
from pathlib import Path

import pytest

from conftest import start_dut
from harness.config import INTEROP_ROOT, HarnessConfig
from harness.controllergroups import WAIT, Member, World, sent
from harness.controllerservice import (
    ACCEPT_DEVELOPMENT_DEVICES,
    FEATURES,
    SUCCEEDED,
    ControllerService,
    ControllerSettings,
    build_controller_binary,
    wait_current,
)
from harness.docker import create_network, docker_available, image_present, remove_network, remove_volume
from harness.process import HarnessError
from harness.redact import Redactor

pytestmark = [pytest.mark.docker, pytest.mark.timeout(1800)]

CONTROLLER_PORT = 5587
CONTROLLER_DISCRIMINATOR = 3877
CONTROLLER_API_PORT = 5588
MATTER_PORT = 5540
ALL_CLUSTERS_DISCRIMINATOR = 0xCCC
SUBNET = "fd12:3456:789b::/64"
PAA_DIR = INTEROP_ROOT / "paa"
MAX_INTERVAL = 5
# The priming report of the all-clusters app is a few thousand attributes.
SUBSCRIBED_TIMEOUT = 180.0


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


def ipv6_address(member: Member) -> str:
    """The address of the device's container on its network."""
    template = "{{range .NetworkSettings.Networks}}{{.GlobalIPv6Address}}{{end}}"
    command = ["docker", "inspect", "--format", template, str(member.device.spec.container_name)]
    return subprocess.run(command, capture_output=True, text=True, timeout=60, check=True).stdout.strip()


@pytest.fixture
def world(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger):
    """The service on the host's end of a bridge network and two factory-new lights of
    different make on it, each on the Matter port of an address of its own."""
    if not docker_available():
        unavailable(config, "Docker is not available; the devices of the group run in containers")
    for image in (config.matterjs_image, config.chip_image):
        if not image_present(image):
            unavailable(config, f"image not present locally, pull or build it first (see README): {image}")
    try:
        build = build_controller_binary(harness_logger, features=(*FEATURES, "groups"))
    except HarnessError as error:
        unavailable(config, str(error))
        raise
    network = config.container_name("group-addresses")
    # The name of an interface has 15 characters at most.
    interface = f"mrs{config.run_id}"[:15]
    devices = {
        "matterjs": config.controlled_matterjs(MATTER_PORT, network=network),
        "all-clusters": config.controlled_all_clusters(
            "group-addresses-all-clusters", MATTER_PORT, ALL_CLUSTERS_DISCRIMINATOR, network=network
        ),
    }
    name = "controller-group-addresses"
    logs = config.logs_dir / name
    logs.mkdir(parents=True, exist_ok=True)
    work_dir = Path(tempfile.mkdtemp(prefix="interop-controller-group-addresses-"))
    settings = ControllerSettings(
        port=CONTROLLER_PORT,
        discriminator=CONTROLLER_DISCRIMINATOR,
        api_port=CONTROLLER_API_PORT,
        max_nodes=2,
        report_interval=MAX_INTERVAL,
        trust_dir=PAA_DIR,
        accept=ACCEPT_DEVELOPMENT_DEVICES,
    )
    on_the_bridge = replace(config, engine_interface=interface)
    service = ControllerService(
        build.binary, on_the_bridge, work_dir, logs, redactor, harness_logger, settings, name=name
    )
    members: list[Member] = []
    volumes = [volume for device in devices.values() for volume in device.spec.volumes]
    for volume in volumes:
        remove_volume(volume)
    create_network(network, interface, SUBNET)
    try:
        for kind, device in devices.items():
            members.append(Member(kind, device, start_dut(device.spec, logs, redactor, harness_logger)))
        # The bridge is up, with its addresses, once a container is on it.
        service.start()
        yield World(service, members[0], members[1], logs, redactor, harness_logger)
    finally:
        service.stop()
        for member in members:
            member.process.stop()
        for volume in volumes:
            remove_volume(volume)
        remove_network(network)
        shutil.rmtree(work_dir, ignore_errors=True)


def test_one_group_command_switches_two_makes_on_addresses_of_their_own(world: World) -> None:
    """Both devices are commissioned and made members; one command each time, through the
    command line and through the management API, and both lights report the new state."""
    addresses = {ipv6_address(member) for member in world.members}
    assert len(addresses) == 2 and "" not in addresses, addresses
    for member in world.members:
        end = world.operator.commission(member.code, member.kind)
        assert end["state"] == SUCCEEDED, f"the commissioning of the {member.kind} device ended as {end}"
        member.node = int(end["node"])
    for member in world.members:
        wait_current(world.operator, member.node, SUBSCRIBED_TIMEOUT)

    group = int(world.cli("create", "Both hear it")["group"])
    for member in world.members:
        world.cli("add", str(group), str(member.node), "--endpoint", str(member.light), "--wait", str(WAIT))
        world.wait_done(group, member)

    def both_are(state: bool) -> None:
        for member in world.members:
            world.wait_light(state, member=member)

    sent(world.cli("on", str(group)), group, "on", [])
    both_are(True)
    sent(world.api("POST", f"/{group}/send", {"command": "off"}), group, "off", [])
    both_are(False)
    sent(world.cli("toggle", str(group)), group, "toggle", [])
    both_are(True)

    assert world.service.secret_lines == [], f"a secret in lines {world.service.secret_lines[:10]}"
