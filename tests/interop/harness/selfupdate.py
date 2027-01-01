"""What the scenarios of the self-update need: update images signed with a key of the run, a
stand-in for the update helper, the service of the next version, and the service under test.

**Keys and images.** ``cargo xtask`` makes the key pair of the run in a temporary directory
outside of the repository and signs the images, as the release workflow does. The private key
goes to it through the environment and is in no log. What an image carries as its package is
invented: nothing here installs one.

**The helper.** The program that installs updates runs as root and is not part of the harness;
the crates and ``packaging/deb/test-update.sh`` test it. :class:`HelperStandIn` is the side of
it that the service sees: the status file, which the environment variable
``MATTER_RS_UPDATE_STATUS`` names, and the taking of the image. A build of the service without
release keys leaves the signatures to the helper and accepts an image only when one of its
keys is among those the helper lists, so the stand-in lists the key of the run.

**The next version.** :func:`build_next_service` is the same source with another version in it
(``build-next-service.sh``): the service that runs once the update is "installed".
"""

from __future__ import annotations

import json
import logging
import os
import platform
import subprocess
import time
import tomllib
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Any

from harness.config import INTEROP_ROOT, HarnessConfig
from harness.docker import host_path, run_command
from harness.process import HarnessError, ManagedProcess
from harness.redact import Redactor
from harness.servicedut import (
    BUILD_TIMEOUT,
    REPOSITORY_ROOT,
    ServiceBuild,
    ServiceDut,
    binary_features,
    build_service_binary,
    cargo_target_dir,
)

FEATURE = "self-update"


def _workspace_version() -> str:
    manifest = tomllib.loads((REPOSITORY_ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    return manifest["workspace"]["package"]["version"]


# The version of this source, which changes with every release; the one of the images that are
# refused; and the one the scenarios install. Each has to be newer than the one before it.
THIS_VERSION = _workspace_version()
REFUSED_VERSION = "0.999.0"
NEXT_VERSION = "1.0.0"
# The product the service announces itself as, which its images are for.
VENDOR_ID = 0xFFF1
PRODUCT_ID = 0x8001
# What the helper's status file is named to the service with.
STATUS_VARIABLE = "MATTER_RS_UPDATE_STATUS"
KEY_VARIABLE = "MATTER_RS_UPDATE_SIGNING_KEY"
# Several dozen blocks of a transfer.
PACKAGE_SIZE = 60_000
COMMAND_TIMEOUT = 30.0
POLL = 0.2


def software_version(version: str) -> int:
    """The number Matter compares for a release, by the rule of ``crates/update-image``."""
    major, minor, patch = (int(part) for part in version.split("."))
    return major * 1_000_000 + minor * 1_000 + patch + 1


def debian_architecture() -> str:
    """The architecture of this machine as packages name it."""
    machine = platform.machine()
    known = {"x86_64": "amd64", "aarch64": "arm64"}
    if machine not in known:
        raise HarnessError(f"no update image is built for {machine}")
    return known[machine]


# -- programs --------------------------------------------------------------------------------


def build_self_update_binary(logger: logging.Logger) -> ServiceBuild:
    """The service with the self-update: ``INTEROP_SERVICE_DUT`` when it has the feature, else
    a build of its own."""
    if os.environ.get("INTEROP_SERVICE_DUT"):
        given = build_service_binary(logger)
        if FEATURE in binary_features(given.binary):
            return given
    return build_service_binary(logger, features=(FEATURE,))


def build_next_service(binary: Path, logger: logging.Logger) -> Path:
    """The service of :data:`NEXT_VERSION` with the features of ``binary``:
    ``INTEROP_SERVICE_DUT_NEXT`` when it names a file, else built here."""
    given = os.environ.get("INTEROP_SERVICE_DUT_NEXT")
    if given:
        out = Path(given).resolve()
        if not out.is_file():
            raise HarnessError(f"INTEROP_SERVICE_DUT_NEXT names {out}, which is not a file")
    else:
        work = cargo_target_dir() / "interop-next"
        out = work / "matter-rs"
        _checked(
            [
                str(INTEROP_ROOT / "build-next-service.sh"),
                NEXT_VERSION,
                ",".join(binary_features(binary)),
                str(out),
                str(work / "build"),
            ],
            logger,
            timeout=BUILD_TIMEOUT,
        )
    said = _checked([str(out), "--version"], logger)
    if NEXT_VERSION not in said:
        raise HarnessError(f"{out} is not version {NEXT_VERSION}: {said.strip()}")
    return out


def _checked(
    command: list[str], logger: logging.Logger, *, timeout: float = COMMAND_TIMEOUT, env: dict[str, str] | None = None
) -> str:
    """Run ``command`` and return its standard output; raise with its last lines otherwise.
    ``env`` is added to the environment and never logged."""
    logger.info("running %s", " ".join(command))
    result = subprocess.run(
        command,
        cwd=REPOSITORY_ROOT,
        env={**os.environ, **(env or {})},
        capture_output=True,
        text=True,
        timeout=timeout,
        check=False,
    )
    if result.returncode != 0:
        raise HarnessError(f"{command[0]} exited with {result.returncode}:\n{result.stdout}{result.stderr[-4000:]}")
    return result.stdout


# -- keys and images -------------------------------------------------------------------------


@dataclass(frozen=True)
class SigningKey:
    """A key pair of the run: its id, and the file of the private key."""

    identifier: str
    secret: Path


class ImageMaker:
    """Makes signing keys and signed images in ``directory``, which is no repository."""

    def __init__(self, directory: Path, logger: logging.Logger) -> None:
        self._directory = directory
        self._logger = logger
        _checked(["cargo", "build", "--release", "--quiet", "-p", "matter-rs-xtask"], logger, timeout=BUILD_TIMEOUT)
        self._xtask = cargo_target_dir() / "release" / "xtask"

    def key(self, name: str) -> SigningKey:
        directory = self._directory / f"key-{name}"
        _checked([str(self._xtask), "update-key", "new", str(directory)], self._logger)
        (secret,) = directory.glob("*.secret")
        return SigningKey(secret.stem.rsplit("-", 1)[-1], secret)

    def image(self, version: str, key: SigningKey) -> Path:
        """The image of ``version``, signed with ``key``, as a file of the directory."""
        package = self._directory / f"{version}-{key.identifier}.deb"
        package.write_bytes(os.urandom(PACKAGE_SIZE))
        out = self._directory / f"{version}-{key.identifier}.ota"
        _checked(
            [
                str(self._xtask),
                "update-image",
                "build",
                "--package",
                str(package),
                "--arch",
                debian_architecture(),
                "--version",
                version,
                "--rollback-floor",
                THIS_VERSION,
                "--out",
                str(out),
            ],
            self._logger,
            env={KEY_VARIABLE: key.secret.read_text(encoding="utf-8").strip()},
        )
        return out


# -- the helper ------------------------------------------------------------------------------


class HelperStandIn:
    """What the service sees of the update helper."""

    NONCE = "0123456789abcdef0123456789abcdef"

    def __init__(self, directory: Path, state_dir: Path, keys: tuple[str, ...]) -> None:
        directory.mkdir(parents=True, exist_ok=True)
        self.status_file = directory / "status.json"
        self.spool = state_dir / "self-update"
        self._status: dict[str, Any] = {
            "format": 1,
            "enabled": True,
            "ready": True,
            "keys": list(keys),
            "installed": THIS_VERSION,
            "failed": [],
            "offers": str(self.spool),
        }
        self._write()

    def _write(self) -> None:
        new = self.status_file.with_suffix(".new")
        new.write_text(json.dumps(self._status), encoding="utf-8")
        new.chmod(0o644)
        new.replace(self.status_file)

    def environment(self) -> dict[str, str]:
        return {STATUS_VARIABLE: str(self.status_file)}

    def handed_over(self) -> bool:
        """Whether an image lies where the helper takes it."""
        return (self.spool / "offer.ota").exists()

    def take(self, version: str, timeout: float) -> bytes:
        """Wait for an image, take it as the helper does, and say that it is being installed."""
        offer = self.spool / "offer.ota"
        deadline = time.monotonic() + timeout
        while not offer.exists():
            if time.monotonic() > deadline:
                raise HarnessError(f"no image was handed over within {timeout:.0f} s")
            time.sleep(POLL)
        image = offer.read_bytes()
        offer.unlink()
        self._status |= {"phase": "installing", "target": version, "nonce": self.NONCE}
        self._write()
        return image

    def watches(self) -> None:
        """The new version is installed, and its sign of life is waited for."""
        self._status["phase"] = "watching"
        self._write()

    def sign_of_life(self, timeout: float) -> str:
        """Wait for the sign of life of the new version and return it."""
        alive = self.spool / "alive"
        deadline = time.monotonic() + timeout
        while not alive.exists():
            if time.monotonic() > deadline:
                raise HarnessError(f"the new version gave no sign of life within {timeout:.0f} s")
            time.sleep(POLL)
        return alive.read_text(encoding="utf-8")

    def ends(self, result: str, version: str, reason: str | None = None) -> None:
        """The attempt is over: ``installed`` or ``rolled back``."""
        for member in ("phase", "target", "nonce"):
            self._status.pop(member, None)
        self._status["last"] = {
            "result": result,
            "reason": reason,
            "detail": None,
            "from": THIS_VERSION,
            "to": version,
            "at": int(time.time()),
        }
        if result == "installed":
            self._status["installed"] = version
        else:
            self._status["failed"] = [version]
        self._write()


# -- the service -----------------------------------------------------------------------------


def self_update_section(confirm: str, *, mqtt_start: bool = False) -> str:
    """The table ``[self_update]`` of a service that takes updates, and asks its default
    providers only when it is told to, so that no question comes between two steps."""
    lines = ["[self_update]", "enabled = true", f'confirm = "{confirm}"', "check = false"]
    if mqtt_start:
        lines.append("mqtt_start = true")
    return "\n".join([*lines, ""])


class UpdatingService(ServiceDut):
    """A service in bridge mode that takes updates, and its helper.

    ``start_next`` starts it again on the same state directory as the version that was
    "installed"."""

    def __init__(
        self,
        binary: Path,
        config: HarnessConfig,
        work_dir: Path,
        logs_dir: Path,
        redactor: Redactor,
        logger: logging.Logger,
        *,
        port: int,
        discriminator: int,
        keys: tuple[str, ...],
        sections: str,
    ) -> None:
        super().__init__(binary, config, work_dir, logs_dir, redactor, logger, port=port, discriminator=discriminator)
        self.binary = binary
        self._sections = sections
        self._without = self.config_path.read_text(encoding="utf-8")
        self.helper = HelperStandIn(work_dir / "helper", self.state_dir, keys)
        self.set_sections(sections)
        self._run(binary)

    def set_sections(self, sections: str) -> None:
        """Write the configuration with ``sections``, for the next start."""
        self.config_path.write_text(f"{self._without}\n{sections}", encoding="utf-8")

    def _run(self, binary: Path) -> None:
        variables = (f"{key}={value}" for key, value in self.helper.environment().items())
        command = ("env", *variables, str(binary), "run", "--config", str(self.config_path))
        self.spec = replace(self.spec, command=command)

    def start_next(self, binary: Path) -> None:
        """What the package manager does: the old version is stopped, the new one started."""
        code, seconds, _ = self.terminate()
        if code != 0:
            raise HarnessError(f"the service exited with {code} after {seconds:.1f} s")
        self._run(binary)
        self.start()

    def command(self, *arguments: str) -> tuple[int, Any]:
        """``matter-rs self-update --json``: the exit code and the answer."""
        result = subprocess.run(
            [str(self.binary), "self-update", "--json", "--state-dir", str(self.state_dir), *arguments],
            capture_output=True,
            text=True,
            timeout=COMMAND_TIMEOUT,
            check=False,
        )
        try:
            answer = json.loads(result.stdout)
        except json.JSONDecodeError as error:
            raise HarnessError(f"self-update {' '.join(arguments)}: {result.stdout}{result.stderr}") from error
        self._logger.info("self-update %s: exit %s, %s", " ".join(arguments), result.returncode, answer)
        return result.returncode, answer

    def status(self) -> dict[str, Any]:
        code, answer = self.command("status")
        if code != 0:
            raise HarnessError(f"self-update status failed: {answer}")
        return answer


# -- the provider ----------------------------------------------------------------------------


class MatterjsProvider:
    """The matter.js controller that is the provider (``containers/matterjs/ota-provider.mjs``)."""

    def __init__(
        self,
        config: HarnessConfig,
        images: Path,
        logs_dir: Path,
        redactor: Redactor,
        logger: logging.Logger,
        *,
        component: str,
        port: int,
    ) -> None:
        name = config.container_name(component)
        command = run_command(
            config.matterjs_image,
            ("node", "ota-provider.mjs", "--storage-path=/state", "--images=/images", f"--port={port}"),
            name=name,
            interactive=True,
            mounts=((host_path(images), "/images", True),),
        )
        self.process = ManagedProcess(
            component, command, logs_dir / f"{component}.log", redactor, logger, stdin=True, container_name=name
        )

    def start(self, timeout: float) -> MatterjsProvider:
        self.process.start()
        try:
            self.process.wait_for(r"^ota-provider: ready$", timeout)
        except HarnessError:
            self.process.stop()
            raise
        return self

    def step(self, step: str, *arguments: str, timeout: float = 60.0) -> int:
        """Take a step and wait for its end; returns the mark before it. Raises when it
        failed."""
        since = self.process.mark()
        self.process.send(" ".join((step, *arguments)))
        end = self.process.wait_for(rf"^ota-provider: {step} (done|failed: .*)$", timeout, since)
        if end.group(1) != "done":
            raise HarnessError(f"the provider's step {step} {end.group(1)}")
        return since

    def said(self, since: int) -> list[str]:
        """What the script said from ``since`` on, without the log of matter.js."""
        prefix = "ota-provider: "
        return [line.removeprefix(prefix) for line in self.process.lines[since:] if line.startswith(prefix)]

    def servers(self) -> set[int]:
        """The server clusters of the node's root endpoint, as the controller knows them."""
        since = self.step("servers")
        line = next(line for line in self.said(since) if line.startswith("servers "))
        return {int(cluster) for cluster in line.removeprefix("servers ").split(",")}

    def stop(self) -> None:
        self.process.stop()
