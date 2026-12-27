"""A second fabric entered over an operational session of the first: the probe and its report.

``probes/second_fabric.py`` is an administrator built on connectedhomeip's Python controller. It
runs in the certification image, commissions a device and adds two more fabrics the way an
ecosystem does that keeps its accessories on a fabric of their own: ``ArmFailSafe``,
``CSRRequest`` and ``AddTrustedRootCertificate`` over the session it already has. It judges every
answer and writes a report with one entry per check, which is parsed here.

What is known to be wrong is in :data:`KNOWN_DEFECTS`: a check named there is left out of the
verdict on the rest and has an expected failure of its own instead.
"""

from __future__ import annotations

import json
import logging
import os
from dataclasses import dataclass, field
from fnmatch import fnmatchcase

from harness.config import INTEROP_ROOT, HarnessConfig
from harness.docker import DBUS_CLIENT_SECURITY_OPTS, host_path, remove_volume, run_command
from harness.process import HarnessError, ManagedProcess
from harness.pythontc import PAA_DIR
from harness.redact import Redactor

PROBES_DIR = INTEROP_ROOT / "probes"
PROBE = "second_fabric.py"
REPORT_FILE = "report.json"
# The service of these scenarios runs next to the other devices under test.
SERVICE_PORT = 5548
SERVICE_DISCRIMINATOR = 0x666
# The probe waits for the end of a fail-safe of 30 seconds and takes less than a minute besides.
PROBE_TIMEOUT = 420.0


@dataclass(frozen=True)
class Check:
    """One statement of the probe about an answer of the device."""

    name: str
    passed: bool
    seen: str = ""

    def __str__(self) -> str:
        return f"{'ok  ' if self.passed else 'FAIL'} {self.name}: {self.seen}"


@dataclass(frozen=True)
class KnownDefect:
    """A defect of the device: the checks (name patterns) that show it and what is wrong."""

    name: str
    checks: tuple[str, ...]
    reason: str

    def covers(self, check: str) -> bool:
        return any(fnmatchcase(check, pattern) for pattern in self.checks)


KNOWN_DEFECTS = (
    KnownDefect(
        "access-event-names-nobody",
        ("*/new-fabric/access-event",),
        "AccessControlEntryChanged after AddNOC over an operational session names passcode 0 instead of the "
        "administrator's node",
    ),
    KnownDefect(
        "wrong-status-for-another-admin",
        ("*/other-admin/csr-refused", "*/other-admin/root-refused"),
        "a command that needs the fail-safe of another fabric is refused with FAILURE instead of FAILSAFE_REQUIRED",
    ),
    KnownDefect(
        "csr-only-once",
        ("rules/csr-again",),
        "a second CSRRequest in one fail-safe is refused although no NOC was added yet",
    ),
    KnownDefect(
        "any-admin-ends-the-fail-safe",
        ("rules/other-admin-cannot-end-it", "rules/fail-safe-survives-other-admin"),
        "ArmFailSafe with 0 seconds from another fabric ends the fail-safe instead of being refused as busy",
    ),
    KnownDefect(
        "domain-component",
        ("roots/with-domain-component",),
        "a root certificate with a domain component in its name is refused: the attribute is encoded as UTF8String "
        "instead of IA5String, so the signature does not match",
    ),
    KnownDefect(
        "root-validity-period",
        ("roots/begins-in-a-minute", "roots/ended-yesterday"),
        "AddTrustedRootCertificate judges the validity period of the root, so a certificate made by a clock that is "
        "ahead of the device's is refused",
    ),
    KnownDefect(
        "expiry-is-not-reported",
        ("abandoned/breadcrumb-has-a-new-version", "subscription/abandoned/breadcrumb"),
        "the end of a fail-safe resets Breadcrumb without a report to subscribers or a new data version",
    ),
)


@dataclass(frozen=True)
class SecondFabricReport:
    """What the probe wrote, and where its log is."""

    checks: tuple[Check, ...]
    error: str | None = None
    seconds: dict[str, float] = field(default_factory=dict)
    facts: dict[str, object] = field(default_factory=dict)
    endpoints: int = 0

    @classmethod
    def parse(cls, text: str) -> SecondFabricReport:
        try:
            data = json.loads(text)
            return cls(
                tuple(Check(entry["name"], entry["passed"], entry["seen"]) for entry in data["checks"]),
                data["error"],
                data["seconds"],
                data["facts"],
                data["endpoints"],
            )
        except (ValueError, KeyError, TypeError) as error:
            raise HarnessError(f"the report of the second fabric probe is not readable: {error!r}") from error

    def of(self, defect: KnownDefect) -> tuple[Check, ...]:
        return tuple(check for check in self.checks if defect.covers(check.name))

    def unexpected(self, known: tuple[KnownDefect, ...] = KNOWN_DEFECTS) -> tuple[Check, ...]:
        """The failed checks no known defect explains."""
        return tuple(
            check
            for check in self.checks
            if not check.passed and not any(defect.covers(check.name) for defect in known)
        )

    def missing(self, known: tuple[KnownDefect, ...] = KNOWN_DEFECTS) -> tuple[str, ...]:
        """The patterns of known defects without a check: an expected failure of theirs would
        say nothing."""
        return tuple(
            pattern
            for defect in known
            for pattern in defect.checks
            if not any(fnmatchcase(check.name, pattern) for check in self.checks)
        )


def native_python(env: dict[str, str] | None = None) -> str | None:
    """``INTEROP_CHIP_PYTHON``: an interpreter with connectedhomeip's controller, which runs the
    probe in place of the certification image. For machines that image is not made for."""
    env = dict(os.environ if env is None else env)
    return env.get("INTEROP_CHIP_PYTHON") or None


class SecondFabricProbe:
    """Runs the probe against one device, on a fabric storage of its own."""

    def __init__(self, config: HarnessConfig, redactor: Redactor, logger: logging.Logger, name: str) -> None:
        self._config = config
        self._redactor = redactor
        self._logger = logger
        self._component = f"second-fabric-{name}"
        self._logs = config.logs_dir / "second-fabric" / name

    def arguments(self, discriminator: int, endpoints: int, storage: str, paa: str, report: str) -> tuple[str, ...]:
        return (
            *("--discriminator", str(discriminator)),
            *("--endpoints", str(endpoints)),
            *("--storage", storage),
            *("--paa-dir", paa),
            *("--report", report),
            "--subscribe",
        )

    def command(self, discriminator: int, endpoints: int, python: str | None) -> tuple[str, ...]:
        """The command line of one run; without ``python`` a container of the certification image."""
        passcode = str(self._config.passcode)
        if python is not None:
            report = str(self._logs / REPORT_FILE)
            storage = str(self._logs / "storage.json")
            arguments = self.arguments(discriminator, endpoints, storage, str(PAA_DIR), report)
            return ("env", f"PROBE_PASSCODE={passcode}", python, str(PROBES_DIR / PROBE), *arguments)
        # The container runs as root; the report is handed back to the calling user.
        owner = f"{os.getuid()}:{os.getgid()}" if hasattr(os, "getuid") else "0:0"
        inner = f'python3 "$0" "$@"; status=$?; chown -R {owner} /report; exit $status'
        return run_command(
            self._config.chip_image,
            (
                *("bash", "-c", inner, f"/probes/{PROBE}"),
                *self.arguments(discriminator, endpoints, "/state/storage.json", "/paa", f"/report/{REPORT_FILE}"),
            ),
            name=self._config.container_name(self._component),
            mounts=(
                (self._config.dbus_socket, self._config.dbus_socket, False),
                (self._config.volume_name(self._component), "/state", False),
                (host_path(self._logs), "/report", False),
                (host_path(PROBES_DIR), "/probes", True),
                (host_path(PAA_DIR), "/paa", True),
            ),
            env={"PROBE_PASSCODE": passcode},
            security_opts=DBUS_CLIENT_SECURITY_OPTS,
        )

    def run(self, discriminator: int, endpoints: int = 0) -> SecondFabricReport:
        """One run against the factory-new device with ``discriminator``."""
        python = native_python()
        self._logs.mkdir(parents=True, exist_ok=True)
        process = ManagedProcess(
            self._component,
            self.command(discriminator, endpoints, python),
            self._logs / "probe.log",
            self._redactor,
            self._logger,
            container_name=None if python else self._config.container_name(self._component),
        )
        try:
            process.run(PROBE_TIMEOUT, expect_success=False)
        finally:
            if python is None:
                remove_volume(self._config.volume_name(self._component))
            # The administrators' keys are of no use to a reader of the logs.
            (self._logs / "storage.json").unlink(missing_ok=True)
        path = self._logs / REPORT_FILE
        if not path.is_file():
            raise HarnessError(f"{self._component}: no report.\nLast lines of probe.log:\n{process.tail()}")
        self._redactor.redact_file(path)
        report = SecondFabricReport.parse(path.read_text(encoding="utf-8"))
        self._logger.info(
            "%s: %d checks, %d endpoints, seconds %s, facts %s",
            self._component,
            len(report.checks),
            report.endpoints,
            report.seconds,
            report.facts,
        )
        return report
