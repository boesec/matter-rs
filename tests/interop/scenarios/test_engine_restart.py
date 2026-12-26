"""What a controller sees of a node that restarts: chip-tool keeps a session, with or without a
subscription, the engine example is stopped or killed and started again on the same state
directory, and chip-tool sends a command at once.

A node that restarts has lost every session, and a message on a session the receiver does not
know is dropped without an answer. A controller that still holds its session therefore loses
the first command after the restart and learns it when its retransmissions have run out, about
ten seconds later with chip-tool. The node prevents that in two ways. When it stops it tells
every peer that the session is closed, so the next command sets up a new one. When it starts
it comes back to its subscribers over sessions of its own, with the subscriptions they had, so
a subscriber has a session the node knows before it sends anything, even after a kill.

A killed node cannot say anything, and a controller that only held a session, without a
subscription, is not known to the restarted node. Its first command is lost; the scenario
measures how long chip-tool takes to notice and shows that the second command gets through.

The scenarios run on a node and a chip-tool fabric of their own, once without and once with the
engine's controller on the node, and in file order: the scenarios without a subscription come
first, because a subscription the node has stored brings the node back to that controller.
"""

from __future__ import annotations

import dataclasses
import logging
import shutil
import tempfile
import time
from collections.abc import Iterator
from pathlib import Path

import pytest

from harness.chiptool import SUBSCRIPTION_ESTABLISHED, ChipTool, ChipToolInteractive
from harness.config import DutSpec, HarnessConfig
from harness.docker import remove_volume
from harness.enginedut import EngineDut
from harness.process import HarnessTimeout
from harness.redact import Redactor

pytestmark = [pytest.mark.docker, pytest.mark.timeout(600)]

# The node of these scenarios runs next to the other engine DUT (5541/3841) and the service
# DUTs; nothing else uses this port and this discriminator.
RESTART_PORT = 5570
RESTART_DISCRIMINATOR = 3850
NODE_ID = 21
TOGGLE_EVENT = r"^event CommandInvoked endpoint={endpoint} cluster=0x0006 command=0x0002 status=Success"
# What chip-tool prints when a command of its interactive session fails.
COMMAND_FAILED = r"Run command failure|CHIP Error 0x00000032"
# How long the first command after a restart may take to reach the node. chip-tool gives a
# command on a dead session up after about ten seconds and does not send it again, so a command
# that arrives at all arrives well within this.
FIRST_COMMAND_TIMEOUT = 8.0
# How long a node that came back may take to report to its subscriber again: it has to find
# the controller over DNS-SD and set up a session.
RESUME_TIMEOUT = 20.0
# A subscription whose reports stop ends after this long at the latest (chip-tool waits for
# the maximum interval and the time the retransmissions of a report take).
MAX_INTERVAL = 10


def restart_spec(config: HarnessConfig, state_dir: Path, controller: bool) -> DutSpec:
    """The engine example on the port and discriminator of these scenarios."""
    spec = config.engine_dut(state_dir)
    command = [word for word in spec.command if word != "--controller"]
    for option, value in (("--port", RESTART_PORT), ("--discriminator", RESTART_DISCRIMINATOR)):
        command[command.index(option) + 1] = str(value)
    if controller:
        command.append("--controller")
    return dataclasses.replace(
        spec, name=f"engine-restart-{'controller' if controller else 'bridge'}", command=tuple(command)
    )


@dataclasses.dataclass
class World:
    dut: EngineDut
    chiptool: ChipTool
    config: HarnessConfig
    redactor: Redactor
    logger: logging.Logger
    mode: str
    sessions: int = 0

    @property
    def endpoint(self) -> int:
        return self.dut.endpoint

    def session(self) -> ChipToolInteractive:
        """A new interactive chip-tool session on the fabric of these scenarios."""
        self.sessions += 1
        return ChipToolInteractive(
            self.chiptool,
            self.config,
            self.redactor,
            self.logger,
            self.config.logs_dir / f"restart-chip-tool-{self.mode}",
            label=f"{self.mode}-{self.sessions}",
        ).start()

    def note(self, text: str) -> None:
        """A measured time, in the harness log and in the output of the test."""
        self.logger.info("restart timing (%s): %s", self.mode, text)
        print(f"restart timing ({self.mode}): {text}")


@pytest.fixture(scope="module", params=["bridge", "controller"])
def world(
    request: pytest.FixtureRequest,
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
    docker: bool,
) -> Iterator[World]:
    """A node of its own, commissioned by a chip-tool with a fabric of its own."""
    mode = request.param
    if config.engine_dut_binary is None:
        message = "INTEROP_ENGINE_DUT does not name the built onoff_node example; the restart scenarios need it"
        if config.require_docker:
            pytest.fail(message)
        pytest.skip(message)
    if mode == "controller" and not config.engine_controller:
        pytest.skip("INTEROP_ENGINE_CONTROLLER is not set: the example may be built without the controller")
    state_dir = Path(tempfile.mkdtemp(prefix=f"interop-restart-{mode}-"))
    dut = EngineDut(
        restart_spec(config, state_dir, mode == "controller"), config.logs_dir / "dut", redactor, harness_logger
    ).start()
    chiptool = ChipTool(
        config,
        redactor,
        harness_logger,
        config.logs_dir / f"restart-chip-tool-{mode}",
        component=f"restart-chip-tool-{mode}",
        discriminator=RESTART_DISCRIMINATOR,
    )
    try:
        chiptool.pair(NODE_ID)
        yield World(dut, chiptool, config, redactor, harness_logger, mode)
    finally:
        dut.stop()
        remove_volume(chiptool.volume)
        shutil.rmtree(state_dir, ignore_errors=True)


def toggle(world: World, session: ChipToolInteractive) -> tuple[int, int, float]:
    """Send a toggle through ``session``; the marks of the node and of the session before it,
    and the time it was sent."""
    since = world.dut.mark()
    sent = time.monotonic()
    return since, session.send(f"onoff toggle {NODE_ID} {world.endpoint}"), sent


def first_command_arrives(world: World, session: ChipToolInteractive, what: str) -> None:
    """The first command after a restart reaches the node, at the first attempt."""
    since, _, sent = toggle(world, session)
    try:
        world.dut.wait_event(TOGGLE_EVENT.format(endpoint=world.endpoint), FIRST_COMMAND_TIMEOUT, since)
    except HarnessTimeout as error:
        raise AssertionError(
            f"the first command after {what} did not reach the node within {FIRST_COMMAND_TIMEOUT:.0f} s.\n"
            f"Last lines of the chip-tool session:\n{session.process.tail() if session.process else ''}\n{error}"
        ) from error
    world.note(f"first command after {what}: at the node after {time.monotonic() - sent:.2f} s")


def test_first_command_after_a_clean_restart_with_a_session_only(world: World) -> None:
    """A controller that holds a session and nothing else is told that the session is closed."""
    session = world.session()
    try:
        session.read_on_off(NODE_ID, world.endpoint)
        world.dut.restart()
        first_command_arrives(world, session, "a clean restart, with a session only")
    finally:
        session.close()


def test_first_command_after_a_kill_with_a_session_only(world: World) -> None:
    """A killed node tells nobody, and it does not know a controller that only held a session:
    the first command is lost, chip-tool notices after its retransmissions, the second arrives.

    This scenario measures; it passes when a command gets through at the second attempt at the
    latest.
    """
    session = world.session()
    try:
        session.read_on_off(NODE_ID, world.endpoint)
        world.dut.kill()
        world.dut.start()

        event = TOGGLE_EVENT.format(endpoint=world.endpoint)
        since, session_since, sent = toggle(world, session)
        deadline = sent + 60.0
        arrived = False
        while time.monotonic() < deadline:
            try:
                world.dut.wait_event(event, 0.5, since)
                arrived = True
                break
            except HarnessTimeout:
                pass
            try:
                session.wait_for(COMMAND_FAILED, 0.1, session_since)
                break
            except HarnessTimeout:
                pass
        elapsed = time.monotonic() - sent
        if arrived:
            world.note(f"first command after a kill, with a session only: at the node after {elapsed:.2f} s")
            return
        world.note(f"first command after a kill, with a session only: lost, chip-tool gave it up after {elapsed:.2f} s")

        since, _, sent = toggle(world, session)
        world.dut.wait_event(event, 30.0, since)
        world.note(
            f"second command after a kill, with a session only: at the node after {time.monotonic() - sent:.2f} s"
        )
    finally:
        session.close()


def test_first_command_after_a_clean_restart_with_a_subscription(world: World) -> None:
    """A subscriber is told that its session is closed, and the node comes back to it with the
    subscription it had: the command arrives, and its effect is reported without a new
    subscription."""
    session = world.session()
    try:
        session.subscribe_on_off(NODE_ID, world.endpoint, max_interval=MAX_INTERVAL)
        world.dut.restart()
        since = session.mark()
        first_command_arrives(world, session, "a clean restart, with a subscription")

        session.wait_for(r"OnOff:\s*(TRUE|FALSE)", RESUME_TIMEOUT, since)
        established_again = [line for line in session.process.lines[since:] if SUBSCRIPTION_ESTABLISHED in line]
        assert not established_again, f"chip-tool had to subscribe again: {established_again}"
    finally:
        session.close()


def test_first_command_after_a_kill_with_a_subscription(world: World) -> None:
    """A killed node comes back to its subscriber by itself: once its report is there, which
    takes a moment and no action of the controller, the first command arrives."""
    session = world.session()
    try:
        session.subscribe_on_off(NODE_ID, world.endpoint, max_interval=MAX_INTERVAL)
        world.dut.kill()
        since = session.mark()
        started = time.monotonic()
        world.dut.start()

        # The node reports to its subscriber again, with everything the subscription follows.
        session.wait_for(r"OnOff:\s*(TRUE|FALSE)", RESUME_TIMEOUT, since)
        world.note(f"subscription after a kill: reports again {time.monotonic() - started:.2f} s after the start")
        first_command_arrives(world, session, "a kill, with a subscription")
        established_again = [line for line in session.process.lines[since:] if SUBSCRIPTION_ESTABLISHED in line]
        assert not established_again, f"chip-tool had to subscribe again: {established_again}"
    finally:
        session.close()
