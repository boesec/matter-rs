"""A Bluetooth without hardware: the BlueZ mock ``bluezoo`` on a D-Bus of its own.

The engine's Bluetooth radio talks to BlueZ, the Bluetooth service of Linux, over D-Bus.
``bluezoo`` (https://github.com/Samsung/BlueZoo, the mock connectedhomeip's own tests use)
serves the same D-Bus interface under the name ``org.bluez`` with virtual adapters that see
each other, so two programs on one machine can be the two ends of a Bluetooth LE link: no
adapter, no kernel Bluetooth and no privileges are needed.

:class:`MockBluetooth` starts a private ``dbus-daemon`` on a socket in a temporary directory
and ``bluezoo`` on it with two adapters, ``hci0`` and ``hci1``. Nothing here ever names the
system bus: the Bluetooth of the machine the harness runs on is not touched. A program is
pointed at the mock by the bus address :attr:`MockBluetooth.address`.
"""

from __future__ import annotations

import logging
import os
import shlex
import shutil
import sys
import tempfile
import time
from pathlib import Path

from harness.config import INTEROP_ROOT
from harness.process import HarnessError, ManagedProcess
from harness.redact import Redactor

# The addresses of the two virtual adapters, published as ``hci0`` and ``hci1``.
ADAPTERS = ("00:00:00:11:11:11", "00:00:00:22:22:22")
DEVICE_ADAPTER = "hci0"
CONTROLLER_ADAPTER = "hci1"
ADAPTER_ADDED = r"Adding adapter\["
START_TIMEOUT = 30.0
SOCKET_TIMEOUT = 10.0
REPOSITORY = INTEROP_ROOT.parent.parent
# The variable the engine's test takes its bus from, and the test.
BUS_VARIABLE = "MATTER_RS_TEST_BLUEZ_BUS"
ENGINE_TEST = "ble_on_rsmatter::a_lamp_is_commissioned_through_the_bluetooth_service_of_linux"


def find_bluezoo() -> str | None:
    """The ``bluezoo`` executable: on the path, or next to the Python that runs the harness."""
    found = shutil.which("bluezoo")
    if found:
        return found
    beside = Path(sys.executable).parent / "bluezoo"
    return str(beside) if beside.is_file() else None


def missing_tools() -> list[str]:
    """What the mock needs and this machine does not have."""
    missing = []
    if shutil.which("dbus-daemon") is None:
        missing.append("dbus-daemon")
    if find_bluezoo() is None:
        missing.append("bluezoo (pip install -r requirements.txt)")
    return missing


def bus_command(socket: Path) -> tuple[str, ...]:
    """The command of the private bus: in the foreground, so that it ends with the harness."""
    return ("dbus-daemon", "--session", f"--address=unix:path={socket}", "--nofork")


def bluezoo_command(bluezoo: str, address: str) -> tuple[str, ...]:
    """The command of the mock on the bus at ``address``.

    ``bluezoo`` serves on what it takes for the system bus; the variable makes that the
    private bus. A scan reports what it sees every second instead of every ten.
    """
    adapters = tuple(f"--adapter={adapter}" for adapter in ADAPTERS)
    return (
        "env",
        f"DBUS_SYSTEM_BUS_ADDRESS={address}",
        bluezoo,
        "--verbose",
        "--auto-enable",
        "--scan-interval=1",
        *adapters,
    )


def engine_test_command(address: str, cargo: str | None = None) -> tuple[str, ...]:
    """The command that runs the engine's Bluetooth test against the bus at ``address``.

    ``INTEROP_BLUETOOTH_CARGO`` replaces ``cargo test --release``, for example to choose
    another profile.
    """
    cargo = cargo if cargo is not None else os.environ.get("INTEROP_BLUETOOTH_CARGO", "cargo test --release")
    return (
        "env",
        f"{BUS_VARIABLE}={address}",
        *shlex.split(cargo),
        "--manifest-path",
        str(REPOSITORY / "Cargo.toml"),
        "-p",
        "matter-rs-engine-rsmatter",
        "--features",
        "ble",
        "--lib",
        "--",
        "--ignored",
        "--exact",
        ENGINE_TEST,
    )


class MockBluetooth:
    """A running private bus with ``bluezoo`` and two virtual adapters on it."""

    def __init__(self, logs_dir: Path, redactor: Redactor, logger: logging.Logger) -> None:
        self._logs_dir = logs_dir
        self._redactor = redactor
        self._logger = logger
        self._directory: str | None = None
        self._bus: ManagedProcess | None = None
        self._bluezoo: ManagedProcess | None = None
        self.address = ""

    def start(self) -> MockBluetooth:
        missing = missing_tools()
        if missing:
            raise HarnessError("the Bluetooth mock cannot start, missing: " + ", ".join(missing))
        bluezoo = find_bluezoo()
        assert bluezoo is not None
        # A directory of its own under the system's temporary directory: the path of a Unix
        # socket is short, and the logs directory may be deep.
        self._directory = tempfile.mkdtemp(prefix="mrs-bt-")
        socket = Path(self._directory) / "bus"
        self.address = f"unix:path={socket}"
        try:
            self._bus = ManagedProcess(
                "bluetooth-bus", bus_command(socket), self._logs_dir / "bluetooth-bus.log", self._redactor, self._logger
            ).start()
            deadline = time.monotonic() + SOCKET_TIMEOUT
            while not socket.exists():
                if self._bus.returncode is not None or time.monotonic() > deadline:
                    raise HarnessError(f"the private bus did not open its socket.\n{self._bus.tail()}")
                time.sleep(0.05)
            self._bluezoo = ManagedProcess(
                "bluezoo",
                bluezoo_command(bluezoo, self.address),
                self._logs_dir / "bluezoo.log",
                self._redactor,
                self._logger,
            ).start()
            since = 0
            for _ in ADAPTERS:
                self._bluezoo.wait_for(ADAPTER_ADDED, START_TIMEOUT, since=since)
                since = self._first_after(since)
        except BaseException:
            self.stop()
            raise
        return self

    def _first_after(self, since: int) -> int:
        """The index after the first line from ``since`` on that reports an adapter."""
        assert self._bluezoo is not None
        lines = self._bluezoo.lines
        for index in range(since, len(lines)):
            if "Adding adapter[" in lines[index]:
                return index + 1
        return len(lines)

    def stop(self) -> None:
        for process in (self._bluezoo, self._bus):
            if process is not None:
                process.stop()
        self._bluezoo = None
        self._bus = None
        if self._directory is not None:
            shutil.rmtree(self._directory, ignore_errors=True)
            self._directory = None

    def __enter__(self) -> MockBluetooth:
        return self.start()

    def __exit__(self, *_: object) -> None:
        self.stop()
