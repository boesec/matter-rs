"""A device with two administrators: the controller of the service and chip-tool.

A Matter device keeps a list of its administrators, each with a fabric of its own on the
device. The logic of the service is tested against a fake engine in the binary's own tests;
what only a real device and a second, independent controller can show is here, on the
``chip-all-clusters-app`` of the certification image, in this order:

- chip-tool commissions the factory-new device and opens an enhanced commissioning window;
  the controller joins through it, and both see the device follow the other;
- the controller lists the device's administrators, with itself marked, and removes chip-tool
  after the refusals a removal has (its own fabric, no confirmation, another entry than the
  confirmed one); chip-tool has lost the device then;
- the other way round: the controller, now the only administrator, opens a window with a code
  of its own, through the command line and through the management API; a second window is
  refused while one is open, a window is closed early, and chip-tool joins with the code the
  controller gave out;
- the controller removes that administrator again, through the API, and in the end itself:
  the device has nobody left.

The controller has no command that changes a value on a device. That it controls the device
shows in what only an administrator may do there: open and close a commissioning window and
remove a fabric, both of which the device checks against its access control list.

The last scenario looks for the window codes: in the service's log at ``debug``, in its state
directory and in what the harness itself wrote.
"""

from __future__ import annotations

import logging
import re
import shutil
import tempfile
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import pytest

from conftest import start_dut
from harness.chiptool import ChipTool
from harness.config import (
    INTEROP_ROOT,
    SHARED_ALL_CLUSTERS_DISCRIMINATOR,
    SHARED_WINDOW_DISCRIMINATOR,
    ControlledDevice,
    HarnessConfig,
)
from harness.controllerservice import (
    ACCEPT_DEVELOPMENT_DEVICES,
    SUCCEEDED,
    ApiOperator,
    CliOperator,
    ControllerFailure,
    ControllerService,
    ControllerSettings,
    Operator,
    attribute,
    build_controller_binary,
    wait_current,
    wait_for,
    wait_named,
)
from harness.docker import docker_available, image_present, remove_volume
from harness.process import HarnessError, ManagedProcess
from harness.redact import Redactor
from harness.servicedut import ServiceBuild

# The build of the binary runs inside the first scenario's setup when no binary is named.
pytestmark = [pytest.mark.docker, pytest.mark.timeout(1800)]

# This service runs next to the others of the session.
ADMINS_CONTROLLER_PORT = 5568
ADMINS_CONTROLLER_DISCRIMINATOR = 3868
ADMINS_CONTROLLER_API_PORT = 5569
PAA_DIR = INTEROP_ROOT / "paa"
MAX_INTERVAL = 5
# The priming report of a wildcard subscription to the all-clusters app is a few thousand
# attributes in some hundred messages.
SUBSCRIBED_TIMEOUT = 180.0
REPORT_TIMEOUT = 60.0
ON_OFF_CLUSTER = 0x0006
ON_OFF_ATTRIBUTE = 0x0000
# The node ids the device has on chip-tool's fabric: at its first commissioning, and when
# chip-tool joins again through the controller's window.
CHIPTOOL_FIRST_NODE_ID = 71
CHIPTOOL_SECOND_NODE_ID = 72
MANUAL_CODE = re.compile(r"[0-9]{11}")


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


def hex_id(value: int) -> str:
    """A 64-bit id as the controller's answers carry it."""
    return f"{value:016X}"


@dataclass
class Shared:
    """The device, its chip-tool, and what the scenarios hand on to each other."""

    device: ControlledDevice
    process: ManagedProcess
    chiptool: ChipTool
    # The node the device is on the controller's fabric.
    node: int | None = None
    # Every manual pairing code and QR text the controller gave out for a window.
    codes: list[str] = field(default_factory=list)

    @property
    def light(self) -> int:
        return self.device.spec.endpoint

    def chiptool_nodes(self, node_id: int) -> list[int]:
        """The node id the device has on each of its fabrics, as chip-tool reads the list."""
        process = self.chiptool.run(
            "read-fabrics",
            ("operationalcredentials", "read", "fabrics", str(node_id), "0", "--fabric-filtered", "0"),
            60.0,
        )
        return [int(match.group(1)) for line in process.lines if (match := re.search(r"\bNodeID:\s*(\d+)", line))]

    def chiptool_reaches(self, node_id: int) -> bool:
        """Whether chip-tool still gets an answer from the device under ``node_id``."""
        try:
            self.chiptool.read_on_off(node_id, self.light, timeout=120.0)
        except (HarnessError, AssertionError):
            return False
        return True


@pytest.fixture(scope="module")
def controller_build(config: HarnessConfig, harness_logger: logging.Logger) -> ServiceBuild:
    try:
        return build_controller_binary(harness_logger)
    except HarnessError as error:
        unavailable(config, str(error))
        raise


@pytest.fixture(scope="module")
def service(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger, controller_build: ServiceBuild):
    """A service in controller mode of its own, which trusts the SDK's test roots."""
    work_dir = Path(tempfile.mkdtemp(prefix="interop-controller-admins-"))
    settings = ControllerSettings(
        port=ADMINS_CONTROLLER_PORT,
        discriminator=ADMINS_CONTROLLER_DISCRIMINATOR,
        api_port=ADMINS_CONTROLLER_API_PORT,
        max_nodes=2,
        report_interval=MAX_INTERVAL,
        trust_dir=PAA_DIR,
        accept=ACCEPT_DEVELOPMENT_DEVICES,
    )
    running = ControllerService(
        controller_build.binary,
        config,
        work_dir,
        config.logs_dir / "controller-admins",
        redactor,
        harness_logger,
        settings,
        name="controller-admins",
    ).start()
    yield running
    running.stop()
    shutil.rmtree(work_dir, ignore_errors=True)


@pytest.fixture(scope="module")
def shared(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger):
    """The all-clusters app, factory-new in its container, and a chip-tool with its own fabric."""
    if not docker_available():
        unavailable(config, "Docker is not available; the device and chip-tool run in containers")
    if not image_present(config.chip_image):
        unavailable(config, f"image not present locally, pull it first (see README): {config.chip_image}")
    device = config.shared_all_clusters()
    for volume in device.spec.volumes:
        remove_volume(volume)
    chiptool = ChipTool(
        config,
        redactor,
        harness_logger,
        config.logs_dir / "controller-admins-chip-tool",
        component="controller-admins-chip-tool",
        discriminator=SHARED_ALL_CLUSTERS_DISCRIMINATOR,
    )
    remove_volume(chiptool.volume)
    process = start_dut(device.spec, config.logs_dir / "controller-admins", redactor, harness_logger)
    try:
        yield Shared(device, process, chiptool)
    finally:
        process.stop()
        for volume in device.spec.volumes:
            remove_volume(volume)
        remove_volume(chiptool.volume)


def node_of(shared: Shared) -> int:
    if shared.node is None:
        pytest.skip("the controller did not join the device in the scenario before this one")
    return shared.node


def on_off(operator: Operator, node: int, endpoint: int) -> bool:
    value = attribute(operator.node(node), endpoint, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE)
    assert isinstance(value, bool), f"OnOff of node {node}, endpoint {endpoint} is {value!r}"
    return value


def ours_and_others(admins: list[dict[str, Any]]) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    """The controller's own entry and the entries of the other administrators."""
    ours = [admin for admin in admins if admin["ours"] is True]
    assert len(ours) == 1, f"exactly one entry is the controller's own: {admins}"
    indices = [admin["fabric_index"] for admin in admins]
    assert len(set(indices)) == len(indices), f"a fabric index is listed twice: {admins}"
    return ours[0], [admin for admin in admins if admin["ours"] is False]


def by_index(admins: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return sorted(admins, key=lambda admin: admin["fabric_index"])


def refused(call: Any) -> ControllerFailure:
    with pytest.raises(ControllerFailure) as failure:
        call()
    return failure.value


def check_window(answer: dict[str, Any], node: int, minutes: int) -> str:
    """What the answer to an opened window says; returns its manual pairing code."""
    assert (answer["node"], answer["minutes"]) == (node, minutes), f"the window is not as asked: {sorted(answer)}"
    manual, qr = answer["manual_code"], answer["qr_text"]
    assert MANUAL_CODE.fullmatch(manual), "the manual pairing code has not eleven digits"
    assert qr.startswith("MT:") and len(qr) > 10, "the QR text is no onboarding payload"
    return manual


def test_controller_joins_a_device_of_chip_tool(service: ControllerService, shared: Shared) -> None:
    """chip-tool has the device first and opens it; the controller becomes its second
    administrator, and each sees what the other does."""
    cli, api = CliOperator(service), ApiOperator(service)
    shared.chiptool.pair(CHIPTOOL_FIRST_NODE_ID)
    assert shared.chiptool_nodes(CHIPTOOL_FIRST_NODE_ID) == [CHIPTOOL_FIRST_NODE_ID]

    code = shared.chiptool.open_commissioning_window(CHIPTOOL_FIRST_NODE_ID, SHARED_WINDOW_DISCRIMINATOR)
    end = cli.commission(code, "shared")
    assert end["state"] == SUCCEEDED, f"the commissioning ended as {end}"
    node = int(end["node"])
    wait_current(cli, node, SUBSCRIBED_TIMEOUT)
    # Set before the lists are compared, so that it does not change between two reads.
    wait_named(cli, node, REPORT_TIMEOUT)
    shared.node = node

    # The device is on both fabrics, and says so to both.
    assert sorted(shared.chiptool_nodes(CHIPTOOL_FIRST_NODE_ID)) == sorted([CHIPTOOL_FIRST_NODE_ID, node])
    for operator in (cli, api):
        ours, others = ours_and_others(operator.admins(node))
        assert ours["node_id"] == hex_id(node), f"{operator.name}: our entry is {ours}"
        assert ours["fabric_id"] == operator.state()["fabric"]["fabric_id"]
        assert len(others) == 1, f"{operator.name}: the other administrators are {others}"
        assert others[0]["node_id"] == hex_id(CHIPTOOL_FIRST_NODE_ID), f"{operator.name}: chip-tool is {others[0]}"
        assert others[0]["fabric_index"] != ours["fabric_index"]
    assert cli.admins(node) == api.admins(node), "the two ways in list different administrators"

    # What chip-tool changes, the controller shows; what the controller shows, chip-tool reads.
    value = on_off(cli, node, shared.light)
    assert shared.chiptool.read_on_off(CHIPTOOL_FIRST_NODE_ID, shared.light) is value
    shared.chiptool.toggle(CHIPTOOL_FIRST_NODE_ID, shared.light)
    wait_for(
        "the controller shows the value chip-tool set",
        lambda: on_off(cli, node, shared.light) is (not value),
        REPORT_TIMEOUT,
    )
    assert shared.chiptool.read_on_off(CHIPTOOL_FIRST_NODE_ID, shared.light) is (not value)


def test_controller_removes_the_other_administrator(service: ControllerService, shared: Shared) -> None:
    """A removal needs the entry confirmed and is never the controller's own; the one that is
    confirmed takes chip-tool off the device and leaves the controller on it."""
    node = node_of(shared)
    cli, api = CliOperator(service), ApiOperator(service)
    ours, others = ours_and_others(cli.admins(node))
    other = others[0]
    index, vendor, fabric = other["fabric_index"], other["vendor_id"], other["fabric_id"]
    assert isinstance(vendor, int) and isinstance(fabric, str), f"the device does not describe the entry: {other}"

    # The controller's own fabric, also with the right confirmation, through both ways in.
    for operator in (cli, api):
        failure = refused(
            lambda operator=operator: operator.remove_admin(
                node, ours["fabric_index"], ours["vendor_id"], ours["fabric_id"]
            )
        )
        assert failure.code == "own_fabric", f"{operator.name}: refused otherwise: {failure}"
    # Without the confirmation the device is not even asked.
    for vendor_id, fabric_id in ((None, None), (vendor, None), (None, fabric)):
        failure = refused(lambda v=vendor_id, f=fabric_id: api.remove_admin(node, index, v, f))
        assert failure.code == "confirmation_missing", f"refused otherwise: {failure}"
    # A confirmation that names another administrator than the entry is.
    stale = hex_id(int(fabric, 16) + 1)
    for operator in (cli, api):
        failure = refused(lambda operator=operator: operator.remove_admin(node, index, vendor, stale))
        assert failure.code == "admin_changed", f"{operator.name}: refused otherwise: {failure}"
        failure = refused(lambda operator=operator: operator.remove_admin(node, index, (vendor + 1) % 0xFFFF, fabric))
        assert failure.code == "admin_changed", f"{operator.name}: refused otherwise: {failure}"
    # An index the device does not have.
    unused = next(i for i in range(1, 255) if i not in (index, ours["fabric_index"]))
    assert refused(lambda: api.remove_admin(node, unused, vendor, fabric)).code == "unknown_admin"
    # The command line asks before it removes. Here nobody can answer (standard input is no
    # terminal), and without `--yes` that is no confirmation.
    unasked = service.nodes("admins", "remove", str(node), str(index))
    assert unasked.code == 1, f"removed without a confirmation: {unasked.stdout} / {unasked.stderr}"
    assert unasked.json()["error"]["code"] == "confirmation_missing", unasked.stdout
    # Nothing of that removed anything.
    assert by_index(cli.admins(node)) == by_index([ours, other])
    assert shared.chiptool_reaches(CHIPTOOL_FIRST_NODE_ID), "chip-tool lost the device by a refused removal"

    # The command line confirms with what the device lists now.
    removed = cli.remove_admin(node, index)
    assert removed["node"] == node
    assert (removed["removed"]["fabric_index"], removed["removed"]["fabric_id"]) == (index, fabric)
    assert cli.admins(node) == [ours], "the controller is not the only administrator left"
    assert api.admins(node) == [ours]
    assert not shared.chiptool_reaches(CHIPTOOL_FIRST_NODE_ID), "chip-tool still controls the device"
    # The entry is gone: a second removal finds nothing at its index.
    assert refused(lambda: api.remove_admin(node, index, vendor, fabric)).code == "unknown_admin"
    # The controller keeps the device.
    wait_current(cli, node, SUBSCRIBED_TIMEOUT)


def test_chip_tool_joins_through_a_window_of_the_controller(service: ControllerService, shared: Shared) -> None:
    """The controller is the only administrator and opens the device for another one: with a
    code of its own per window, one window at a time, closed early on request."""
    node = node_of(shared)
    cli, api = CliOperator(service), ApiOperator(service)
    assert len(cli.admins(node)) == 1, "the device has another administrator already"

    # No window is open: there is none to close.
    for operator in (cli, api):
        assert refused(lambda operator=operator: operator.close_window(node)).code == "no_window_open"
    # Anything but 3 to 15 minutes is refused before the device is asked.
    for minutes in (2, 16):
        assert refused(lambda minutes=minutes: api.open_window(node, minutes)).code == "invalid_request"
        assert service.nodes("window", "open", str(node), "--minutes", str(minutes)).code == 2
    assert refused(lambda: api.close_window(node)).code == "no_window_open"

    # The command line opens a window for the default time and gets its codes.
    first = cli.open_window(node)
    first_code = check_window(first, node, 15)
    shared.codes += [first["manual_code"], first["qr_text"]]
    # One window at a time, whoever asks; the open one is not replaced.
    for operator in (cli, api):
        assert refused(lambda operator=operator: operator.open_window(node)).code == "window_already_open"
    # Closed early.
    assert api.close_window(node) == {"node": node, "closed": True}
    assert refused(lambda: cli.close_window(node)).code == "no_window_open"

    # The API opens the next one, for three minutes, with other codes.
    second = api.open_window(node, 3)
    second_code = check_window(second, node, 3)
    shared.codes += [second["manual_code"], second["qr_text"]]
    assert second_code != first_code, "two windows have the same manual pairing code"
    assert second["qr_text"] != first["qr_text"], "two windows have the same QR text"

    # chip-tool joins with the code the controller gave out. It takes the QR text: that names
    # the window by its whole discriminator, while the manual code carries four bits of it,
    # which another node of this run that waits to be commissioned may share.
    shared.chiptool.pair_code(CHIPTOOL_SECOND_NODE_ID, second["qr_text"])
    assert sorted(shared.chiptool_nodes(CHIPTOOL_SECOND_NODE_ID)) == sorted([CHIPTOOL_SECOND_NODE_ID, node])
    ours, others = ours_and_others(cli.admins(node))
    assert [admin["node_id"] for admin in others] == [hex_id(CHIPTOOL_SECOND_NODE_ID)], f"{others}"
    # The commissioning closed the window.
    assert refused(lambda: api.close_window(node)).code == "no_window_open"

    # Both have the device again.
    value = on_off(api, node, shared.light)
    assert shared.chiptool.read_on_off(CHIPTOOL_SECOND_NODE_ID, shared.light) is value
    shared.chiptool.toggle(CHIPTOOL_SECOND_NODE_ID, shared.light)
    wait_for(
        "the controller shows the value chip-tool set",
        lambda: on_off(api, node, shared.light) is (not value),
        REPORT_TIMEOUT,
    )

    # The code of the window that was closed early lets nobody in.
    with pytest.raises((HarnessError, AssertionError)):
        shared.chiptool.pair_code(CHIPTOOL_SECOND_NODE_ID + 1, first["qr_text"], timeout=90.0)
    assert len(cli.admins(node)) == 2

    # The API removes the administrator that joined, with the confirmation in its query.
    other = others[0]
    removed = api.remove_admin(node, other["fabric_index"], other["vendor_id"], other["fabric_id"])
    assert removed["removed"]["node_id"] == hex_id(CHIPTOOL_SECOND_NODE_ID)
    assert api.admins(node) == [ours]
    assert not shared.chiptool_reaches(CHIPTOOL_SECOND_NODE_ID), "chip-tool still controls the device"


def test_window_codes_are_nowhere_but_in_their_answers(service: ControllerService, shared: Shared) -> None:
    """The pairing codes of the windows the controller opened are in no line the service logged
    at ``debug``, in no file of its state directory and in nothing the harness stored."""
    node = node_of(shared)
    if not shared.codes:
        pytest.skip("the controller opened no window in the scenario before this one")
    cli = CliOperator(service)
    # What the service answers afterwards never repeats a code.
    later = [cli.state(), cli.nodes(), cli.node(node), cli.admins(node)]
    for code in shared.codes:
        assert all(code not in str(answer) for answer in later), "a later answer repeats a window code"

    # The registry writes its values when the service stops; look at the state after that.
    code, seconds, lines = service.terminate()
    assert code == 0, f"the service exited with {code} after {seconds:.1f} s:\n" + "\n".join(lines[-40:])
    try:
        assert service.logged_lines > 20, "the service logged next to nothing"
        assert service.secret_lines == [], f"the service printed a secret in lines {service.secret_lines[:10]}"
        manual_codes = [code for code in shared.codes if MANUAL_CODE.fullmatch(code)]
        assert len(manual_codes) == 2
        for manual in manual_codes:
            assert not service.printed(manual), "the service printed the manual pairing code of a window"

        files = [path for path in service.state_dir.rglob("*") if path.is_file()]
        assert files, "the controller has no state"
        for path in files:
            content = path.read_bytes()
            for secret in shared.codes:
                assert secret.encode() not in content, f"{path.name} in the state directory holds a window code"

        stored = [path for path in service.logs_root.rglob("*") if path.is_file()]
        assert stored, "the harness stored no log"
        for path in stored:
            content = path.read_bytes()
            for secret in shared.codes:
                assert secret.encode() not in content, f"the stored log {path.name} holds a window code"
    finally:
        service.start()

    # The controller that came back still has the device, and leaves it in the end.
    wait_current(cli, node, SUBSCRIBED_TIMEOUT)
    answer = cli.remove(node)
    assert (answer["removed"], answer["fabric"]) == (True, "removed"), f"the removal ended as {answer}"
    assert cli.nodes() == []
    shared.node = None
