"""The groups of the service in controller mode, as a scenario works with them: the member
devices, the two ways to a group (``matter-rs groups`` and the management API) and what the
lights report."""

from __future__ import annotations

import json
import logging
import subprocess
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from .config import ControlledDevice
from .controllerservice import (
    COMMAND_TIMEOUT,
    CliOperator,
    ControllerFailure,
    ControllerService,
    attribute,
    wait_for,
)
from .pairing import manual_pairing_code
from .process import HarnessError, ManagedProcess
from .redact import Redactor

REPORT_TIMEOUT = 60.0
# How long the controller is given to ask a device before the answer is returned, in seconds.
WAIT = 60

ON_OFF_CLUSTER = 0x0006
ON_OFF_ATTRIBUTE = 0x0000

DONE = "done"


@dataclass
class Member:
    """One device of the groups: its container and the node it is on the controller's fabric."""

    kind: str
    device: ControlledDevice
    process: ManagedProcess
    node: int | None = None

    @property
    def light(self) -> int:
        return self.device.spec.endpoint

    @property
    def code(self) -> str:
        return manual_pairing_code(self.device.passcode, self.device.discriminator)


class World:
    """The service, its two devices and the ways to its groups."""

    def __init__(
        self,
        service: ControllerService,
        listener: Member,
        other: Member,
        logs: Path,
        redactor: Redactor,
        logger: logging.Logger,
    ) -> None:
        self.service = service
        # The device on the Matter port, which hears the groups, and the one that cannot.
        self.listener = listener
        self.other = other
        self.operator = CliOperator(service)
        self.logs = logs
        self.redactor = redactor
        self.logger = logger
        # The groups the scenarios hand on to each other.
        self.both: int | None = None
        self.later: int | None = None

    @property
    def members(self) -> tuple[Member, Member]:
        return (self.listener, self.other)

    # -- the two ways in ---------------------------------------------------------------------

    def cli(self, *arguments: str) -> Any:
        """``matter-rs groups --json`` with ``arguments``; the answer, or the failure it names."""
        command = [
            str(self.service.binary),
            "groups",
            "--state-dir",
            str(self.service.state_dir),
            "--json",
            *arguments,
        ]
        self.logger.info("%s: groups %s", self.service.name, " ".join(arguments))
        completed = subprocess.run(command, input=b"", capture_output=True, timeout=WAIT + COMMAND_TIMEOUT, check=False)
        stdout = self.redactor.redact(completed.stdout.decode("utf-8", errors="replace"))
        stderr = self.redactor.redact(completed.stderr.decode("utf-8", errors="replace"))
        with (self.logs / f"{self.service.name}-groups.log").open("a", encoding="utf-8") as file:
            file.write(f"$ groups {' '.join(arguments)}\n{stdout}{stderr}exit {completed.returncode}\n")
        try:
            answer = json.loads(stdout) if stdout.strip() else None
        except ValueError as error:
            raise HarnessError(f"groups {' '.join(arguments)} printed no JSON ({error}): {stdout!r}") from error
        if completed.returncode != 0:
            if completed.returncode != 1 or not isinstance(answer, dict) or "error" not in answer:
                raise HarnessError(f"groups {' '.join(arguments)} exited with {completed.returncode}: {stderr}")
            raise ControllerFailure.from_error(answer["error"])
        return answer

    def api(self, method: str, path: str, body: dict[str, Any] | None = None) -> Any:
        """One request to the group routes of the management API; the answer, or the failure."""
        status, _, answer = self.service.http(method, f"/controller/groups{path}", body, timeout=WAIT + COMMAND_TIMEOUT)
        if status >= 400 and isinstance(answer, dict) and "error" in answer:
            # The API names the code as `error`, beside the message.
            details = {key: value for key, value in answer.items() if key not in ("error", "message")}
            raise ControllerFailure(str(answer["error"]), str(answer.get("message", "")), details)
        assert status == 200, f"{method} /controller/groups{path} answered {status}: {answer}"
        return answer

    # -- what the scenarios look at ----------------------------------------------------------

    def group(self, group: int) -> dict[str, Any]:
        return self.cli("show", str(group))

    def member(self, group: int, member: Member) -> dict[str, Any] | None:
        """How ``member`` stands in ``group``; ``None`` when it is no member."""
        for entry in self.group(group)["members"]:
            if (entry["node"], entry["endpoint"]) == (member.node, member.light):
                return entry
        return None

    def wait_done(self, group: int, member: Member, timeout: float = REPORT_TIMEOUT) -> None:
        def done() -> bool:
            entry = self.member(group, member)
            assert entry is not None, f"node {member.node} is no member of group {group} any more"
            assert entry["state"] != "refused", f"the {member.kind} device refused group {group}: {entry}"
            return entry["state"] == DONE

        wait_for(f"the {member.kind} device has group {group}", done, timeout)

    def on_off(self, member: Member) -> bool:
        assert member.node is not None
        value = attribute(self.operator.node(member.node), member.light, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE)
        assert isinstance(value, bool), f"OnOff of the {member.kind} light is {value!r}"
        return value

    def wait_light(self, state: bool, timeout: float = REPORT_TIMEOUT, member: Member | None = None) -> None:
        """Wait until ``member``, the listener when none is named, reports the state a command
        for a group asked for."""
        light = member or self.listener
        word = "on" if state else "off"
        wait_for(
            f"the {light.kind} light reports that it is {word}",
            lambda: self.on_off(light) is state,
            timeout,
        )


def sent(answer: dict[str, Any], group: int, command: str, not_ready: list[tuple[int | None, int]]) -> None:
    """What the answer of a command for a group says: that it was sent, never what it did."""
    assert answer["group"] == group and answer["command"] == command, answer
    assert answer["result"] == "sent", answer
    assert [(entry["node"], entry["endpoint"]) for entry in answer["not_ready"]] == not_ready, answer
