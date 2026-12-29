"""The engine's controller as the party under test, driven through the probe's standard input.

``controller_probe`` (an example of the engine crate) starts a node with the controller on it
and takes one command per line, each with a tag; it answers ``<tag> ok [<result>]`` or
``<tag> err <kind> <reason>`` and prints the controller's events as ``event ...`` lines.
:class:`ControllerProbe` sends commands, waits for their answers and for events, and restarts
the process on the same state directory, which is the same controller with the same fabric.
Commands run at the same time in the probe, so :meth:`ControllerProbe.begin` and
:meth:`ControllerProbe.finish` let a scenario cancel a commissioning while it is in progress.
The protocol itself is documented in the probe's source (``crates/engine-rsmatter/examples``).
"""

from __future__ import annotations

import logging
import re
from pathlib import Path

from harness.config import DutSpec
from harness.process import HarnessError, ManagedProcess
from harness.redact import Redactor

DEFAULT_COMMAND_TIMEOUT = 30.0
# A commissioning looks for the device, runs both secure session handshakes and a dozen
# exchanges; two minutes cover a slow runner.
COMMISSION_TIMEOUT = 120.0
ON_OFF_CLUSTER = 0x0006
ON_OFF_ATTRIBUTE = 0x0000
TOGGLE_COMMAND = 0x02
SUCCESS = "status=0x00"
# A subscribe that meets a dead session waits for its retransmissions, drops the session and
# establishes a new one, which looks the device up first.
SUBSCRIBE_TIMEOUT = 120.0
# The events of a subscription as the probe prints them (Rust's debug form).
REPORT = r"^event Report \{{ subscription: SubscriptionId\({subscription}\), .*Bool\({value}\)"
ESTABLISHED = (
    r"^event SubscriptionEstablished \{{ subscription: SubscriptionId\({subscription}\), "
    r".*max_interval: (?P<seconds>\d+)s \}}"
)
LOST = r"^event SubscriptionLost \{{ subscription: SubscriptionId\({subscription}\), .*cause: (?P<cause>.*) \}}"
# An update takes as long as the device: it asks when it likes, fetches the image, applies
# it and starts again.
UPDATE_TIMEOUT = 300.0
BASIC_INFORMATION_CLUSTER = 0x0028
SOFTWARE_VERSION_ATTRIBUTE = 0x0009
UPDATE_STEP = r"^event UpdateStep \{{ node: NodeId\({node}\), step: (?P<step>\w+) \}}"
UPDATE_PROGRESS = r"^event UpdateProgress \{{ node: NodeId\({node}\), sent: (?P<sent>\d+), size: (?P<size>\d+) \}}"
ANNOUNCED = r"^event NodeAnnounced \{{ node: NodeId\({node}\) \}}"


class ProbeRefusal(HarnessError):
    """The probe answered ``err``: ``kind`` is the kind of the error, ``reason`` its text."""

    def __init__(self, command: str, kind: str, reason: str) -> None:
        super().__init__(f"the controller refused {command!r}: {kind}: {reason}")
        self.kind = kind
        self.reason = reason


class ControllerProbe:
    """A running ``controller_probe`` with its line protocol."""

    def __init__(self, spec: DutSpec, logs_dir: Path, redactor: Redactor, logger: logging.Logger) -> None:
        if not spec.stdin:
            raise ValueError("the probe takes commands on its standard input; the spec must say so")
        self.spec = spec
        self._logs_dir = logs_dir
        self._redactor = redactor
        self._logger = logger
        self._tags = 0
        # What each running command was, without its secret part, for error messages.
        self._labels: dict[str, str] = {}
        self.process: ManagedProcess | None = None
        self.ready: re.Match[str] | None = None

    # -- lifecycle -------------------------------------------------------------------------

    def start(self) -> ControllerProbe:
        """Start the process and wait for its ready line; stop it again when that fails."""
        process = ManagedProcess(
            self.spec.name,
            self.spec.command,
            self._logs_dir / f"{self.spec.name}.log",
            self._redactor,
            self._logger,
            stdin=True,
        ).start()
        try:
            self.ready = process.wait_for(self.spec.ready_pattern, self.spec.ready_timeout)
        except HarnessError:
            process.stop()
            raise
        self.process = process
        return self

    def stop(self, timeout: float = DEFAULT_COMMAND_TIMEOUT) -> None:
        """Ask the probe to quit and wait for its exit; kill it if it lingers."""
        process = self.process
        if process is None:
            return
        self.process = None
        self._labels.clear()
        try:
            if process.returncode is None:
                process.send("bye quit")
                process.wait(timeout)
        except (HarnessError, OSError):
            pass
        finally:
            process.stop()

    def restart(self) -> ControllerProbe:
        """Stop the probe and start it again on the same state directory."""
        self.stop()
        return self.start()

    @property
    def fabric(self) -> str:
        """The compressed fabric id the probe printed in its ready line."""
        if self.ready is None:
            raise HarnessError("the controller probe is not running")
        return self.ready.group("fabric")

    # -- protocol --------------------------------------------------------------------------

    def _running(self) -> ManagedProcess:
        if self.process is None:
            raise HarnessError("the controller probe is not running")
        return self.process

    def begin(self, command: str, *, secret: str = "") -> str:
        """Send one command and return its tag; :meth:`finish` waits for the answer.

        ``secret`` is appended to the command on the wire and left out of every message.
        """
        process = self._running()
        self._tags += 1
        tag = f"c{self._tags}"
        self._labels[tag] = command
        process.send(f"{tag} {command}{' ' + secret if secret else ''}")
        return tag

    def finish(self, tag: str, timeout: float = DEFAULT_COMMAND_TIMEOUT) -> str:
        """Wait for the answer to the command ``tag``; return its result or raise the refusal."""
        process = self._running()
        label = self._labels.pop(tag)
        match = process.wait_for(rf"^{re.escape(tag)} (ok|err)(?: (.*))?$", timeout)
        rest = match.group(2) or ""
        if match.group(1) == "ok":
            return rest
        kind, _, reason = rest.partition(" ")
        raise ProbeRefusal(label, kind, reason)

    def command(self, command: str, timeout: float = DEFAULT_COMMAND_TIMEOUT, *, secret: str = "") -> str:
        """Send one command and return the result part of its ``ok`` answer."""
        return self.finish(self.begin(command, secret=secret), timeout)

    def refusal(self, command: str, timeout: float = DEFAULT_COMMAND_TIMEOUT, *, secret: str = "") -> ProbeRefusal:
        """Send one command that must be refused; returns the refusal."""
        try:
            result = self.command(command, timeout, secret=secret)
        except ProbeRefusal as refusal:
            return refusal
        process = self._running()
        raise HarnessError(
            f"the controller accepted {command!r} although it must refuse it: {result}\n"
            f"Last lines of {process.log_path.name}:\n{process.tail()}"
        )

    def mark(self) -> int:
        """The current line count of the output; pass it to :meth:`wait_event` as ``since``."""
        return self._running().mark()

    def wait_event(self, pattern: str, timeout: float, since: int = 0) -> re.Match[str]:
        """Wait for an ``event ...`` line matching ``pattern`` (a regular expression)."""
        return self._running().wait_for(pattern, timeout, since)

    # -- commands --------------------------------------------------------------------------

    def begin_commission(self, node: int, code: str, *, accept_test_attestation: bool) -> str:
        """Start commissioning the device with the pairing ``code`` as ``node``; returns the tag."""
        policy = "accept" if accept_test_attestation else "strict"
        return self.begin(f"commission {node} {policy}", secret=code)

    def commission(self, node: int, code: str, *, accept_test_attestation: bool = True) -> str:
        """Commission the device with the manual pairing code or QR text ``code`` as ``node``."""
        tag = self.begin_commission(node, code, accept_test_attestation=accept_test_attestation)
        return self.finish(tag, COMMISSION_TIMEOUT)

    def cancel(self, node: int) -> None:
        self.command(f"cancel {node}")

    def update(self, node: int, version: int, image: Path, timeout: float = UPDATE_TIMEOUT) -> tuple[str, str]:
        """Give the device the image file ``image`` for ``version`` and follow the update to
        its end; returns the name of the end (``updated``, ``image-refused``, ...) and its
        debug form."""
        result = self.command(f"update {node} {version} {image}", timeout)
        match = re.fullmatch(r"end=(\S+) (.*)", result)
        if match is None:
            raise HarnessError(f"the update of node {node} was answered {result!r}")
        return match.group(1), match.group(2)

    def update_steps(self, node: int, since: int = 0) -> list[str]:
        """The steps of updates of ``node`` the probe has printed, in their order."""
        pattern = re.compile(UPDATE_STEP.format(node=node))
        return [match.group("step") for line in self._running().lines[since:] if (match := pattern.match(line))]

    def update_progress(self, node: int, since: int = 0) -> list[tuple[int, int]]:
        """What the probe has printed about the progress of updates of ``node``: bytes sent
        and the size of the file, in their order."""
        pattern = re.compile(UPDATE_PROGRESS.format(node=node))
        return [
            (int(match.group("sent")), int(match.group("size")))
            for line in self._running().lines[since:]
            if (match := pattern.match(line))
        ]

    def read_software_version(self, node: int) -> int:
        """Read ``SoftwareVersion`` of the device's Basic Information."""
        result = self.command(f"read {node} 0 0x{BASIC_INFORMATION_CLUSTER:04X} 0x{SOFTWARE_VERSION_ATTRIBUTE:04X}")
        match = re.fullmatch(r"value=U(?:8|16|32)\((\d+)\)", result)
        if match is None:
            raise HarnessError(f"SoftwareVersion of node {node} was read as {result!r}")
        return int(match.group(1))

    def read_on_off(self, node: int, endpoint: int) -> bool:
        """Read ``OnOff`` of the endpoint; any answer but a boolean value is an error."""
        result = self.command(f"read {node} {endpoint} 0x{ON_OFF_CLUSTER:04X} 0x{ON_OFF_ATTRIBUTE:04X}")
        if result == "value=Bool(true)":
            return True
        if result == "value=Bool(false)":
            return False
        raise HarnessError(f"OnOff of node {node}, endpoint {endpoint} was read as {result!r}")

    def toggle(self, node: int, endpoint: int) -> None:
        """Invoke ``Toggle`` on the endpoint; the device must answer with success."""
        result = self.command(f"invoke {node} {endpoint} 0x{ON_OFF_CLUSTER:04X} 0x{TOGGLE_COMMAND:02X}")
        if result != SUCCESS:
            raise HarnessError(f"Toggle on node {node}, endpoint {endpoint} was answered {result!r}")

    def subscribe_on_off(self, node: int, endpoint: int, max_interval: int) -> int:
        """Subscribe to ``OnOff`` of the endpoint, one attempt; returns the subscription id."""
        result = self.command(
            f"subscribe {node} {endpoint} 0x{ON_OFF_CLUSTER:04X} 0x{ON_OFF_ATTRIBUTE:04X} {max_interval}",
            SUBSCRIBE_TIMEOUT,
        )
        match = re.fullmatch(r"subscription=(\d+)", result)
        if match is None:
            raise HarnessError(f"the subscribe on node {node} was answered {result!r}")
        return int(match.group(1))

    def unsubscribe(self, subscription: int) -> None:
        self.command(f"unsubscribe {subscription}")

    def wait_report(self, subscription: int, value: bool, timeout: float, since: int = 0) -> None:
        """Wait for a report of the subscription that carries ``OnOff`` as ``value``."""
        pattern = REPORT.format(subscription=subscription, value="true" if value else "false")
        self.wait_event(pattern, timeout, since)

    def wait_established(self, subscription: int, timeout: float, since: int = 0) -> int:
        """Wait for the subscription to be established; returns the agreed maximum interval."""
        match = self.wait_event(ESTABLISHED.format(subscription=subscription), timeout, since)
        return int(match.group("seconds"))

    def wait_lost(self, subscription: int, timeout: float, since: int = 0) -> str:
        """Wait for the loss of the subscription; returns its cause as the probe prints it."""
        return self.wait_event(LOST.format(subscription=subscription), timeout, since).group("cause")

    def losses(self, subscription: int) -> list[str]:
        """Every loss of the subscription the probe has printed so far."""
        pattern = re.compile(LOST.format(subscription=subscription))
        return [line for line in self._running().lines if pattern.search(line)]
