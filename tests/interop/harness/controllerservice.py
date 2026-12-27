"""The service binary in controller mode as the party under test.

``matter-rs run`` with ``mode = "controller"`` is the bridge and, on the same node, a controller
with a fabric of its own. It is operated in two ways, and both are driven here:

- the command line ``matter-rs nodes``, which talks to the service over the control socket in
  its state directory (:class:`CliOperator`);
- the management API under ``/api/v1/controller`` (:class:`ApiOperator`).

Both implement :class:`Operator`, so a scenario runs unchanged through either. A pairing code
never becomes an argument of a command: the command line reads it from standard input, the API
takes it in the body of a request. Every output passes the redactor before it is logged.

The binary comes from ``INTEROP_SERVICE_DUT`` when that names a file; otherwise
:func:`build_controller_binary` builds the service with the features it needs.
"""

from __future__ import annotations

import contextlib
import hashlib
import json
import logging
import os
import re
import shutil
import signal
import subprocess
import time
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from harness.config import HarnessConfig
from harness.process import HarnessError
from harness.redact import Redactor
from harness.servicedut import (
    BUILD_TIMEOUT,
    CONTROLLER_MODE,
    REPOSITORY_ROOT,
    SERVICE_READY_PATTERN,
    STOP_TIMEOUT,
    ServiceBuild,
    ServiceProcess,
    binary_features,
    cargo_target_dir,
)

FEATURES = ("role-controller", "mgmt-api")
# The last line of a start in controller mode: the controller runs and can be reached.
CONTROLLER_READY_PATTERN = r"control socket listening"
# The service in controller mode runs next to every other device under test.
DEFAULT_CONTROLLER_PORT = 5562
DEFAULT_CONTROLLER_DISCRIMINATOR = 3862
DEFAULT_CONTROLLER_API_PORT = 5563
# A second instance that trusts nothing, for the attestation scenario.
STRICT_CONTROLLER_PORT = 5564
STRICT_CONTROLLER_DISCRIMINATOR = 3864
# Every kind of finding a development device may have and the configuration can accept.
ACCEPT_DEVELOPMENT_DEVICES = (
    "unknown-root",
    "certificate-expired",
    "test-declaration-signer",
    "unknown-declaration-signer",
)
# The service bounds a commissioning to three minutes; a client waits a little longer.
COMMISSION_TIMEOUT = 200.0
COMMAND_TIMEOUT = 60.0
POLL = 0.5

SUBSCRIBED = "subscribed"
CURRENT = "current"
LAST_KNOWN = "last-known"
RUNNING = "running"
SUCCEEDED = "succeeded"
CANCELLED = "cancelled"
FAILED = "failed"


class ControllerFailure(Exception):
    """The controller refused or failed a request, with the stable code of the failure."""

    def __init__(self, code: str, message: str, details: dict[str, Any]) -> None:
        super().__init__(f"{code}: {message}")
        self.code = code
        self.message = message
        self.details = details

    @classmethod
    def from_error(cls, error: dict[str, Any]) -> ControllerFailure:
        """From the ``error`` object of the control socket and of a commissioning."""
        details = {key: value for key, value in error.items() if key not in ("code", "message")}
        return cls(str(error.get("code")), str(error.get("message")), details)


def build_controller_binary(
    logger: logging.Logger, env: dict[str, str] | None = None, features: tuple[str, ...] = FEATURES
) -> ServiceBuild:
    """The service binary with the controller and the management API.

    ``INTEROP_SERVICE_DUT`` names it when it is a file; it must have been built with
    ``features``. Otherwise it is built here. Raises :class:`HarnessError` when neither works.
    """
    env = dict(os.environ if env is None else env)
    given = env.get("INTEROP_SERVICE_DUT")
    if given:
        binary = Path(given).resolve()
        if not binary.is_file():
            raise HarnessError(f"INTEROP_SERVICE_DUT names {binary}, which is not a file")
        build = ServiceBuild(binary, 0.0, built=False)
    else:
        cargo = shutil.which("cargo")
        if cargo is None:
            raise HarnessError("cargo is not on PATH; build matter-rs and name it with INTEROP_SERVICE_DUT")
        command = [cargo, "build", "--release", "-p", "matter-rs", "--features", ",".join(features)]
        logger.info("controller service: building with %s", " ".join(command))
        started = time.monotonic()
        result = subprocess.run(
            command,
            cwd=REPOSITORY_ROOT,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            check=False,
            timeout=BUILD_TIMEOUT,
        )
        seconds = time.monotonic() - started
        if result.returncode != 0:
            output = result.stdout.decode("utf-8", errors="replace")
            raise HarnessError(f"cargo build of matter-rs failed after {seconds:.0f} s:\n{output[-4000:]}")
        build = ServiceBuild(cargo_target_dir(env) / "release" / "matter-rs", seconds, built=True)
    missing = [feature for feature in features if feature not in binary_features(build.binary)]
    if missing:
        raise HarnessError(
            f"{build.binary} was built without {', '.join(missing)}; the controller scenarios need "
            f"`cargo build --release -p matter-rs --features {','.join(features)}`"
        )
    return build


# The text of a QR code, as opposed to the `MT:...` a help text shows.
ONBOARDING_PAYLOAD = re.compile(r"MT:[A-Z0-9.\-]{8,}")
# A number of the shape of a manual pairing code.
MANUAL_CODE_SHAPE = re.compile(r"(?<![0-9])(?:[0-9]{11}|[0-9]{21})(?![0-9])")


class SecretWatch:
    """Stands between a process and the redactor and notes the lines in which the process
    printed a secret: a registered one (passcodes, pairing codes, the API token) or an
    onboarding payload. Only the numbers of those lines are kept, never their text.

    The redactor also masks anything of the shape of a pairing code, which an id in a log can
    have by chance; a redaction mark in a stored log therefore does not say that a secret was
    printed. This does.

    A pairing code that the process made itself (the code of a commissioning window it opened
    on a device) is not known when the process could have printed it: the harness learns it
    from the answer, after the lines of the request. So a digest of every number of the shape
    of a manual pairing code is kept, never the number, and :meth:`printed` says afterwards
    whether a code was among them.
    """

    def __init__(self, redactor: Redactor) -> None:
        self._redactor = redactor
        self.lines = 0
        self.secret_lines: list[int] = []
        self._digests: set[bytes] = set()

    @staticmethod
    def _digest(text: str) -> bytes:
        return hashlib.sha256(text.encode()).digest()

    def redact(self, text: str) -> str:
        self.lines += 1
        if ONBOARDING_PAYLOAD.search(text) or any(secret in text for secret in self._redactor.secrets):
            self.secret_lines.append(self.lines)
        for match in MANUAL_CODE_SHAPE.finditer(text):
            self._digests.add(self._digest(match.group(0)))
        return self._redactor.redact(text)

    def printed(self, manual_code: str) -> bool:
        """Whether the process ever printed this manual pairing code, also before the harness
        knew it."""
        return self._digest(manual_code) in self._digests


# `controller.fabric_label` of a configuration that does not set it.
DEFAULT_FABRIC_LABEL = "matter-rs"


@dataclass(frozen=True)
class ControllerSettings:
    """What the configuration of one service in controller mode says."""

    port: int = DEFAULT_CONTROLLER_PORT
    discriminator: int = DEFAULT_CONTROLLER_DISCRIMINATOR
    # The TCP port of the management API on the loopback address; ``None`` is no API.
    api_port: int | None = DEFAULT_CONTROLLER_API_PORT
    max_nodes: int = 128
    # The longest time without a report the controller asks its devices for, in seconds.
    report_interval: int = 5
    trust_dir: Path | None = None
    accept: tuple[str, ...] = ()
    log_level: str = "debug"
    # Further tables of the configuration, appended as they are (``[bluetooth]``).
    extra: str = ""
    # The Wi-Fi network of ``[controller.wifi]``: its name and the file its password is in.
    wifi: tuple[str, Path] | None = None


def controller_config_text(config: HarnessConfig, state_dir: Path, settings: ControllerSettings, token: str) -> str:
    """The configuration file of the service. It holds the passcode and the token: keep it out
    of ``logs/``. The ledger is off: no scenario talks to the public ledger."""
    lines = [
        'mode = "controller"',
        "",
        "[node]",
        f"passcode = {config.passcode}",
        f"discriminator = {settings.discriminator}",
        'node_label = "matter-rs-controller"',
        "",
        "[network]",
    ]
    if config.engine_interface:
        lines.append(f'interface = "{config.engine_interface}"')
    lines += [
        f"port = {settings.port}",
        "",
        "[state]",
        f"dir = '{state_dir}'",
        "",
        "[log]",
        f'level = "{settings.log_level}"',
        'format = "text"',
        "",
        "[bridge]",
        "",
    ]
    if settings.api_port is not None:
        lines += [
            "[management]",
            "enabled = true",
            f'listen = "127.0.0.1:{settings.api_port}"',
            f'token = "{token}"',
            "",
        ]
    lines += [
        "[controller]",
        f"max_nodes = {settings.max_nodes}",
        f"report_interval = {settings.report_interval}",
        "",
        "[controller.attestation]",
    ]
    if settings.trust_dir is not None:
        lines.append(f"trust_dir = '{settings.trust_dir}'")
    accepted = ", ".join(f'"{kind}"' for kind in settings.accept)
    lines += [
        f"accept = [{accepted}]",
        "",
        "[controller.attestation.dcl]",
        "enabled = false",
        "",
    ]
    if settings.wifi is not None:
        ssid, password_file = settings.wifi
        lines += ["[controller.wifi]", f'ssid = "{ssid}"', f"password = {{ file = '{password_file}' }}", ""]
    if settings.extra:
        lines += [settings.extra, ""]
    return "\n".join(lines)


# The members of an answer that are pairing codes: those of a window the controller opened.
WINDOW_CODES = ("manual_code", "qr_text")


def window_codes(answer: Any) -> list[str]:
    """The pairing codes an answer carries, if it is the answer to an opened window."""
    if not isinstance(answer, dict):
        return []
    return [answer[key] for key in WINDOW_CODES if isinstance(answer.get(key), str)]


# The path under which machines that lend their Bluetooth radio connect; its last segment,
# in the answer to the opening of the way in, is the secret that lets them in.
LENT_RADIO_PATH = "/api/v1/controller/bluetooth/proxy/"


def lent_radio_secrets(answer: Any) -> list[str]:
    """The secret an answer carries, if it is the answer to an opened way in for lent radios."""
    if not isinstance(answer, dict):
        return []
    path = answer.get("path")
    if not isinstance(path, str) or not path.startswith(LENT_RADIO_PATH):
        return []
    secret = path[len(LENT_RADIO_PATH) :]
    return [secret] if secret else []


@dataclass
class CommandResult:
    """How a ``matter-rs nodes`` command ended; both outputs are redacted."""

    code: int
    stdout: str
    stderr: str
    # The answer as the command printed it, when the caller asked for it: the one answer that
    # carries pairing codes, which the redacted output no longer has.
    revealed: Any = None

    def json(self) -> Any:
        try:
            return json.loads(self.stdout)
        except json.JSONDecodeError as error:
            raise HarnessError(f"the command printed no JSON ({error}): {self.stdout!r} / {self.stderr!r}") from error


class ControllerService:
    """``matter-rs run`` in controller mode on a configuration in ``work_dir``."""

    def __init__(
        self,
        binary: Path,
        config: HarnessConfig,
        work_dir: Path,
        logs_dir: Path,
        redactor: Redactor,
        logger: logging.Logger,
        settings: ControllerSettings,
        *,
        name: str = "controller-service",
        environment: dict[str, str] | None = None,
    ) -> None:
        self.binary = binary
        self.name = name
        # Further variables in the environment of the service, not of its commands.
        self._environment = dict(environment or {})
        self.settings = settings
        self.mode = CONTROLLER_MODE
        self.state_dir = work_dir / "state"
        self.config_path = work_dir / "config.toml"
        self.token = f"interop-{config.run_id}-controller-token"
        self._ready_timeout = config.ready_timeout
        self._logs_dir = logs_dir
        self._redactor = redactor
        self._logger = logger
        self._watch = SecretWatch(redactor)
        self._starts = 0
        self._commands = 0
        self.process: ServiceProcess | None = None
        redactor.add_secret(self.token)
        work_dir.mkdir(parents=True, exist_ok=True)
        self.config_path.write_text(
            controller_config_text(config, self.state_dir, settings, self.token), encoding="utf-8"
        )
        self.config_path.chmod(0o600)

    # -- the service -------------------------------------------------------------------------

    def start(self) -> ControllerService:
        """Start the service and wait until the node runs and the controller can be reached."""
        self._starts += 1
        process = ServiceProcess(
            self.name,
            (*self._environment_prefix(), str(self.binary), "run", "--config", str(self.config_path)),
            self._logs_dir / f"{self.name}-{self._starts}.log",
            self._watch,  # type: ignore[arg-type]
            self._logger,
        ).start()
        try:
            process.wait_for(SERVICE_READY_PATTERN, self._ready_timeout)
            if self.mode == CONTROLLER_MODE:
                process.wait_for(CONTROLLER_READY_PATTERN, self._ready_timeout)
        except HarnessError:
            process.stop()
            raise
        self.process = process
        return self

    def _environment_prefix(self) -> tuple[str, ...]:
        """``env`` with the further variables. It becomes the service: the process id and the
        signals are the service's own."""
        if not self._environment:
            return ()
        return ("env", *(f"{key}={value}" for key, value in self._environment.items()))

    @property
    def secret_lines(self) -> list[int]:
        """The numbers of the lines, over all starts, in which the service printed a secret."""
        return list(self._watch.secret_lines)

    @property
    def logged_lines(self) -> int:
        """How many lines the service printed, over all starts."""
        return self._watch.lines

    @property
    def logs_root(self) -> Path:
        """The directory of everything the harness stores of this run."""
        return self._logs_dir.parent

    def printed(self, manual_code: str) -> bool:
        """Whether the service ever printed this manual pairing code, over all starts."""
        return self._watch.printed(manual_code)

    def _reveal(self, raw: str) -> Any:
        """The answer in ``raw`` as it is, with its pairing codes, which become secrets of the
        redactor before anything of the answer is logged. ``None`` when ``raw`` is no JSON."""
        try:
            answer = json.loads(raw)
        except json.JSONDecodeError:
            return None
        for code in (*window_codes(answer), *lent_radio_secrets(answer)):
            self._redactor.add_secret(code)
        return answer

    def running(self) -> ServiceProcess:
        if self.process is None:
            raise HarnessError(f"{self.name} is not running")
        return self.process

    @property
    def pid(self) -> int:
        pid = self.running().pid
        if pid is None:
            raise HarnessError(f"{self.name} has no process id")
        return pid

    def terminate(self, timeout: float = STOP_TIMEOUT) -> tuple[int, float, list[str]]:
        """Send ``SIGTERM`` and wait for the exit: the exit code, the seconds it took and the
        (redacted) output lines."""
        process = self.running()
        started = time.monotonic()
        process.send_signal(signal.SIGTERM)
        try:
            code = process.wait(timeout)
            seconds = time.monotonic() - started
        finally:
            process.stop()
            self.process = None
        return code, seconds, process.lines

    def set_mode(self, mode: str) -> None:
        """Write ``mode`` into the configuration of the stopped service; the next start runs in
        it on the same state directory."""
        if self.process is not None:
            raise HarnessError(f"{self.name} is running: the mode is read at the start")
        text = self.config_path.read_text(encoding="utf-8")
        current = f'mode = "{self.mode}"\n'
        if not text.startswith(current):
            raise HarnessError(f"the configuration of {self.name} does not begin with its mode")
        self.config_path.write_text(f'mode = "{mode}"\n' + text[len(current) :], encoding="utf-8")
        self.mode = mode

    def restart(self) -> ControllerService:
        """A clean stop and a start on the same state directory."""
        code, seconds, lines = self.terminate()
        if code != 0:
            raise HarnessError(f"{self.name} exited with {code} after {seconds:.1f} s:\n" + "\n".join(lines[-40:]))
        return self.start()

    def stop(self) -> None:
        if self.process is not None:
            self.process.stop(grace=STOP_TIMEOUT)
            self.process = None

    def rss_bytes(self) -> int:
        """The resident set size of the running service, from ``/proc``."""
        for line in Path(f"/proc/{self.pid}/status").read_text(encoding="utf-8").splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1]) * 1024
        raise HarnessError(f"/proc/{self.pid}/status has no VmRSS")

    # -- the command line --------------------------------------------------------------------

    def nodes_command(self, *arguments: str) -> list[str]:
        """The command line of ``matter-rs nodes --json`` with ``arguments``."""
        return [str(self.binary), "nodes", "--state-dir", str(self.state_dir), "--json", *arguments]

    def nodes(
        self,
        *arguments: str,
        stdin: str | None = None,
        timeout: float = COMMAND_TIMEOUT,
        reveal: bool = False,
    ) -> CommandResult:
        """Run ``matter-rs nodes --json`` with ``arguments``; ``stdin`` is what it reads there.

        With ``reveal`` the result also holds the answer before redaction, for the command
        whose answer is a pairing code; what is logged is redacted all the same."""
        self._commands += 1
        command = self.nodes_command(*arguments)
        # An argument may be a secret of the test, the name of a Wi-Fi network for example.
        shown = self._redactor.redact(" ".join(arguments))
        self._logger.info("%s: nodes %s", self.name, shown)
        completed = subprocess.run(
            command,
            input=(stdin or "").encode(),
            capture_output=True,
            timeout=timeout,
            check=False,
        )
        raw = completed.stdout.decode("utf-8", errors="replace")
        # Before the redaction below, so that the codes are masked as secrets there.
        revealed = self._reveal(raw) if reveal else None
        result = CommandResult(
            completed.returncode,
            self._redactor.redact(raw),
            self._redactor.redact(completed.stderr.decode("utf-8", errors="replace")),
            revealed,
        )
        log = self._logs_dir / f"{self.name}-nodes.log"
        with log.open("a", encoding="utf-8") as file:
            file.write(f"$ nodes {shown}\n{result.stdout}{result.stderr}exit {result.code}\n")
        return result

    def thread(self, *arguments: str, stdin: str | None = None, timeout: float = COMMAND_TIMEOUT) -> CommandResult:
        """Run ``matter-rs thread --json`` with ``arguments``; ``stdin`` is what it reads
        there, the dataset of an import for example.

        No answer of these commands may hold a secret of the test, a dataset or a key of
        one: raises :class:`HarnessError` when one does, before anything is redacted."""
        self._commands += 1
        command = [str(self.binary), "thread", "--state-dir", str(self.state_dir), "--json", *arguments]
        shown = self._redactor.redact(" ".join(arguments))
        self._logger.info("%s: thread %s", self.name, shown)
        completed = subprocess.run(
            command,
            input=(stdin or "").encode(),
            capture_output=True,
            timeout=timeout,
            check=False,
        )
        raw = completed.stdout.decode("utf-8", errors="replace")
        errors = completed.stderr.decode("utf-8", errors="replace")
        result = CommandResult(completed.returncode, self._redactor.redact(raw), self._redactor.redact(errors), None)
        log = self._logs_dir / f"{self.name}-thread.log"
        with log.open("a", encoding="utf-8") as file:
            file.write(f"$ thread {shown}\n{result.stdout}{result.stderr}exit {result.code}\n")
        if any(secret in raw or secret in errors for secret in self._redactor.secrets):
            raise HarnessError(f"{self.name}: `matter-rs thread {shown}` printed a secret; see {log}")
        return result

    def start_nodes(self, *arguments: str) -> subprocess.Popen[bytes]:
        """Start ``matter-rs nodes --json`` and leave it running, with pipes for all three
        streams; for a command that is followed, interrupted or abandoned."""
        shown = self._redactor.redact(" ".join(arguments))
        self._logger.info("%s: nodes %s (left running)", self.name, shown)
        return subprocess.Popen(
            self.nodes_command(*arguments),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

    # -- the management API ------------------------------------------------------------------

    def http(
        self,
        method: str,
        path: str,
        body: dict[str, Any] | None = None,
        *,
        token: bool = True,
        timeout: float = COMMAND_TIMEOUT,
        reveal: bool = False,
    ) -> tuple[int, dict[str, str], Any]:
        """One request to ``/api/v1<path>``: the status, the headers (lower case) and the JSON.

        The JSON is redacted, unless ``reveal`` asks for the answer as it is: the one answer
        that carries pairing codes."""
        if self.settings.api_port is None:
            raise HarnessError(f"{self.name} has no management API")
        request = urllib.request.Request(
            f"http://127.0.0.1:{self.settings.api_port}/api/v1{path}",
            method=method,
            data=None if body is None else json.dumps(body).encode(),
        )
        if body is not None:
            request.add_header("Content-Type", "application/json")
        if token:
            request.add_header("Authorization", f"Bearer {self.token}")
        try:
            with urllib.request.urlopen(request, timeout=timeout) as response:
                status, headers, raw = response.status, response.headers, response.read()
        except urllib.error.HTTPError as error:
            status, headers, raw = error.code, error.headers, error.read()
        decoded = raw.decode("utf-8", errors="replace")
        revealed = self._reveal(decoded) if reveal else None
        text = self._redactor.redact(decoded)
        self._logger.info("%s: %s %s -> %d", self.name, method, path, status)
        if revealed is not None:
            return status, {key.lower(): value for key, value in headers.items()}, revealed
        try:
            value = json.loads(text) if text else None
        except json.JSONDecodeError as error:
            raise HarnessError(f"{method} {path} answered {status} without JSON ({error}): {text!r}") from error
        return status, {key.lower(): value for key, value in headers.items()}, value


class Operator:
    """What an operator can ask of the running controller, whichever way in is used."""

    name: str

    def state(self) -> dict[str, Any]:
        raise NotImplementedError

    def discover(self, discriminator: int | None = None, window: int = 5) -> list[dict[str, Any]]:
        raise NotImplementedError

    def commission(self, code: str, label: str | None = None, exposure: dict[str, Any] | None = None) -> dict[str, Any]:
        """Commission the device with ``code`` and wait for the end: the commissioning as it
        ended. Raises :class:`ControllerFailure` when it did not succeed.

        ``exposure`` says how the node is shown to the outside from the start, with the
        members of :meth:`expose`."""
        raise NotImplementedError

    def exposure(self, node: int) -> dict[str, Any]:
        """How the node is shown to the outside: its settings, its parts and what is no part."""
        raise NotImplementedError

    def expose(self, node: int, change: dict[str, Any]) -> dict[str, Any]:
        """Change how the node is shown to the outside and return the new state. ``change``
        may hold ``topic`` (a string), ``mirrored`` and ``set`` (booleans) and ``bridged``
        (``"all"``, ``"none"`` or a list of endpoint numbers)."""
        raise NotImplementedError

    def nodes(self) -> list[dict[str, Any]]:
        raise NotImplementedError

    def node(self, node: int) -> dict[str, Any]:
        raise NotImplementedError

    def label(self, node: int, label: str | None) -> dict[str, Any]:
        raise NotImplementedError

    def remove(self, node: int, wait: int = 120) -> dict[str, Any]:
        raise NotImplementedError

    def open_window(self, node: int, minutes: int | None = None) -> dict[str, Any]:
        """Open a commissioning window on the node's device. The answer carries the window's
        pairing codes as they are; they are secrets of the redactor from here on."""
        raise NotImplementedError

    def close_window(self, node: int) -> dict[str, Any]:
        raise NotImplementedError

    def admins(self, node: int) -> list[dict[str, Any]]:
        """The administrators the node's device has now."""
        raise NotImplementedError

    def remove_admin(
        self, node: int, fabric_index: int, vendor_id: int | None = None, fabric_id: str | None = None
    ) -> dict[str, Any]:
        """Remove another administrator; ``vendor_id`` and ``fabric_id`` are the confirmation.
        Without them the command line confirms with what the device lists and the API sends
        no confirmation at all."""
        raise NotImplementedError


class CliOperator(Operator):
    """The command line ``matter-rs nodes``."""

    name = "cli"

    def __init__(self, service: ControllerService) -> None:
        self._service = service

    def _ask(
        self, *arguments: str, stdin: str | None = None, timeout: float = COMMAND_TIMEOUT, reveal: bool = False
    ) -> Any:
        result = self._service.nodes(*arguments, stdin=stdin, timeout=timeout, reveal=reveal)
        answer = result.revealed if reveal and result.revealed is not None else result.json()
        if result.code != 0:
            if result.code != 1 or not isinstance(answer, dict) or "error" not in answer:
                raise HarnessError(f"nodes {' '.join(arguments)} exited with {result.code}: {result.stderr}")
            raise ControllerFailure.from_error(answer["error"])
        return answer

    def state(self) -> dict[str, Any]:
        return self._ask("status")

    def discover(self, discriminator: int | None = None, window: int = 5) -> list[dict[str, Any]]:
        arguments = ["discover", "--window", str(window)]
        if discriminator is not None:
            arguments += ["--discriminator", str(discriminator)]
        return self._ask(*arguments, timeout=window + COMMAND_TIMEOUT)["devices"]

    def commission(self, code: str, label: str | None = None, exposure: dict[str, Any] | None = None) -> dict[str, Any]:
        arguments = ["commission"]
        if label is not None:
            arguments += ["--label", label]
        exposure = exposure or {}
        if "topic" in exposure:
            arguments += ["--topic", exposure["topic"]]
        if exposure.get("mirrored") is False:
            arguments.append("--no-mirror")
        if exposure.get("set") is False:
            arguments.append("--read-only")
        if exposure.get("bridged") == "all":
            arguments.append("--bridge-all")
        elif "bridged" in exposure:
            raise HarnessError("the command line bridges all parts at a commissioning, or none")
        return self._ask(*arguments, stdin=f"{code}\n", timeout=COMMISSION_TIMEOUT)

    def exposure(self, node: int) -> dict[str, Any]:
        return self._ask("expose", str(node))

    def expose(self, node: int, change: dict[str, Any]) -> dict[str, Any]:
        arguments = ["expose", str(node)]
        if "topic" in change:
            arguments += ["--topic", change["topic"]]
        for member, option in (("mirrored", "--mirror"), ("set", "--set")):
            if member in change:
                arguments += [option, "on" if change[member] else "off"]
        if "bridged" in change:
            bridged = change["bridged"]
            arguments += ["--bridge", bridged if isinstance(bridged, str) else ",".join(map(str, bridged))]
        return self._ask(*arguments)

    def nodes(self) -> list[dict[str, Any]]:
        return self._ask("list")["nodes"]

    def node(self, node: int) -> dict[str, Any]:
        return self._ask("show", str(node))

    def label(self, node: int, label: str | None) -> dict[str, Any]:
        arguments = ["label", str(node)]
        if label is not None:
            arguments.append(label)
        return self._ask(*arguments)

    def remove(self, node: int, wait: int = 120) -> dict[str, Any]:
        return self._ask("remove", str(node), "--wait", str(wait), timeout=wait + COMMAND_TIMEOUT)

    def open_window(self, node: int, minutes: int | None = None) -> dict[str, Any]:
        arguments = ["window", "open", str(node)]
        if minutes is not None:
            arguments += ["--minutes", str(minutes)]
        return self._ask(*arguments, timeout=2 * COMMAND_TIMEOUT, reveal=True)

    def close_window(self, node: int) -> dict[str, Any]:
        return self._ask("window", "close", str(node), timeout=2 * COMMAND_TIMEOUT)

    def admins(self, node: int) -> list[dict[str, Any]]:
        return self._ask("admins", "list", str(node), timeout=2 * COMMAND_TIMEOUT)["admins"]

    def remove_admin(
        self, node: int, fabric_index: int, vendor_id: int | None = None, fabric_id: str | None = None
    ) -> dict[str, Any]:
        # Standard input is no terminal here, so nothing is asked: `--yes` is the confirmation.
        arguments = ["admins", "remove", str(node), str(fabric_index), "--yes"]
        if vendor_id is not None:
            arguments += ["--vendor-id", str(vendor_id)]
        if fabric_id is not None:
            arguments += ["--fabric-id", fabric_id]
        return self._ask(*arguments, timeout=3 * COMMAND_TIMEOUT)


class ApiOperator(Operator):
    """The management API under ``/api/v1/controller``."""

    name = "api"

    def __init__(self, service: ControllerService) -> None:
        self._service = service

    def _ask(
        self,
        method: str,
        path: str,
        body: dict[str, Any] | None = None,
        *,
        expect: tuple[int, ...] = (200,),
        timeout: float = COMMAND_TIMEOUT,
        reveal: bool = False,
    ) -> Any:
        status, _, answer = self._service.http(method, f"/controller{path}", body, timeout=timeout, reveal=reveal)
        if status in expect:
            return answer
        if isinstance(answer, dict) and "error" in answer:
            details = {key: value for key, value in answer.items() if key not in ("error", "message")}
            raise ControllerFailure(str(answer["error"]), str(answer.get("message")), details)
        raise HarnessError(f"{method} /controller{path} answered {status}: {answer!r}")

    def state(self) -> dict[str, Any]:
        return self._ask("GET", "")

    def discover(self, discriminator: int | None = None, window: int = 5) -> list[dict[str, Any]]:
        body: dict[str, Any] = {"window_s": window}
        if discriminator is not None:
            body["discriminator"] = discriminator
        return self._ask("POST", "/discover", body, timeout=window + COMMAND_TIMEOUT)["devices"]

    def begin(self, code: str, label: str | None = None, exposure: dict[str, Any] | None = None) -> dict[str, Any]:
        """Start a commissioning and return it as it was accepted."""
        body: dict[str, Any] = {"code": code}
        if label is not None:
            body["label"] = label
        if exposure is not None:
            body["exposure"] = exposure
        return self._ask("POST", "/commissioning", body, expect=(202,))

    def commissioning(self, identifier: int) -> dict[str, Any]:
        return self._ask("GET", f"/commissioning/{identifier}")

    def cancel(self, identifier: int) -> dict[str, Any]:
        return self._ask("DELETE", f"/commissioning/{identifier}", expect=(200, 202))

    def follow(self, identifier: int, timeout: float = COMMISSION_TIMEOUT) -> dict[str, Any]:
        """Wait for the commissioning to end, as a client does that polls its address."""
        deadline = time.monotonic() + timeout
        while True:
            commissioning = self.commissioning(identifier)
            if commissioning["state"] != RUNNING:
                return commissioning
            if time.monotonic() > deadline:
                raise HarnessError(f"commissioning {identifier} did not end within {timeout:.0f} s: {commissioning}")
            time.sleep(POLL)

    def commission(self, code: str, label: str | None = None, exposure: dict[str, Any] | None = None) -> dict[str, Any]:
        end = self.follow(self.begin(code, label, exposure)["id"])
        if end["state"] != SUCCEEDED:
            raise ControllerFailure.from_error(end["error"])
        return end

    def exposure(self, node: int) -> dict[str, Any]:
        return self._ask("GET", f"/nodes/{node}/exposure")

    def expose(self, node: int, change: dict[str, Any]) -> dict[str, Any]:
        return self._ask("PATCH", f"/nodes/{node}/exposure", change)

    def nodes(self) -> list[dict[str, Any]]:
        return self._ask("GET", "/nodes")["nodes"]

    def node(self, node: int) -> dict[str, Any]:
        return self._ask("GET", f"/nodes/{node}")

    def label(self, node: int, label: str | None) -> dict[str, Any]:
        return self._ask("PUT", f"/nodes/{node}/label", {"label": label})

    def remove(self, node: int, wait: int = 120) -> dict[str, Any]:
        return self._ask("DELETE", f"/nodes/{node}?wait_s={wait}", expect=(200, 202), timeout=wait + COMMAND_TIMEOUT)

    def open_window(self, node: int, minutes: int | None = None) -> dict[str, Any]:
        body = None if minutes is None else {"minutes": minutes}
        return self._ask("POST", f"/nodes/{node}/window", body, timeout=2 * COMMAND_TIMEOUT, reveal=True)

    def close_window(self, node: int) -> dict[str, Any]:
        return self._ask("DELETE", f"/nodes/{node}/window", timeout=2 * COMMAND_TIMEOUT)

    def admins(self, node: int) -> list[dict[str, Any]]:
        return self._ask("GET", f"/nodes/{node}/admins", timeout=2 * COMMAND_TIMEOUT)["admins"]

    def remove_admin(
        self, node: int, fabric_index: int, vendor_id: int | None = None, fabric_id: str | None = None
    ) -> dict[str, Any]:
        confirmation = [
            f"{key}={value}" for key, value in (("vendor_id", vendor_id), ("fabric_id", fabric_id)) if value is not None
        ]
        query = "?" + "&".join(confirmation) if confirmation else ""
        return self._ask("DELETE", f"/nodes/{node}/admins/{fabric_index}{query}", timeout=3 * COMMAND_TIMEOUT)


def attribute(node: dict[str, Any], endpoint: int, cluster: int, attribute_id: int) -> Any:
    """The value the node's answer holds for an attribute; raises when it holds none."""
    for entry in node["endpoints"]:
        if entry["endpoint"] != endpoint:
            continue
        for held in entry["clusters"]:
            if held["cluster"] != cluster:
                continue
            for item in held["attributes"]:
                if item["attribute"] == attribute_id and "value" in item:
                    return item["value"]
    raise HarnessError(
        f"node {node.get('node')} holds no value for endpoint {endpoint}, cluster 0x{cluster:04X}, "
        f"attribute 0x{attribute_id:04X}"
    )


def summary(operator: Operator, node: int) -> dict[str, Any] | None:
    """The node's entry in the list of nodes; ``None`` when the controller has no such node."""
    return next((entry for entry in operator.nodes() if entry["node"] == node), None)


def wait_for(what: str, condition: Any, timeout: float, poll: float = POLL) -> Any:
    """Poll ``condition`` until it returns something true and return that; fail with ``what``
    when it does not in time."""
    deadline = time.monotonic() + timeout
    while True:
        value = condition()
        if value:
            return value
        if time.monotonic() > deadline:
            raise HarnessError(f"not within {timeout:.0f} s: {what}")
        time.sleep(poll)


def wait_named(operator: Operator, node: int, timeout: float) -> None:
    """Wait until the device of ``node`` lists the controller's fabric with the service's label:
    the controller sets it once the node's subscription stands."""
    wait_for(
        f"the device of node {node} names our fabric {DEFAULT_FABRIC_LABEL!r}",
        lambda: any(
            admin["ours"] is True and admin["label"] == DEFAULT_FABRIC_LABEL for admin in operator.admins(node)
        ),
        timeout,
    )


def wait_current(operator: Operator, node: int, timeout: float) -> dict[str, Any]:
    """Wait until the node is subscribed and its values are current; returns its list entry."""

    def current() -> dict[str, Any] | None:
        entry = summary(operator, node)
        if entry is not None and (entry["state"], entry["freshness"]) == (SUBSCRIBED, CURRENT):
            return entry
        return None

    return wait_for(f"node {node} is subscribed and current", current, timeout)


@dataclass
class Abandoned:
    """A ``matter-rs nodes`` command that was left running, to be ended by the scenario."""

    process: subprocess.Popen[bytes]
    stderr: list[str] = field(default_factory=list)

    def kill(self) -> None:
        """End the command without letting it say goodbye, as a crashed client ends."""
        self.process.kill()
        with contextlib.suppress(subprocess.TimeoutExpired):
            self.process.communicate(timeout=30)
