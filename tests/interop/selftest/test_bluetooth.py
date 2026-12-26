"""The Bluetooth mock of the harness: its commands, and that it never names the system bus."""

from __future__ import annotations

import logging
from pathlib import Path

import pytest

from harness import bluetooth
from harness.bluetooth import (
    ADAPTERS,
    BUS_VARIABLE,
    ENGINE_TEST,
    MockBluetooth,
    bluezoo_command,
    bus_command,
    engine_test_command,
)
from harness.process import HarnessError
from harness.redact import Redactor


def test_the_bus_is_private_and_stays_in_the_foreground(tmp_path: Path) -> None:
    command = bus_command(tmp_path / "bus")

    assert command[0] == "dbus-daemon"
    assert f"--address=unix:path={tmp_path / 'bus'}" in command
    assert "--nofork" in command
    assert "--system" not in command


def test_bluezoo_serves_two_adapters_on_the_given_bus() -> None:
    command = bluezoo_command("/opt/bluezoo", "unix:path=/tmp/x/bus")

    # The mock takes the private bus for the system bus; nothing else points it anywhere.
    assert command[:3] == ("env", "DBUS_SYSTEM_BUS_ADDRESS=unix:path=/tmp/x/bus", "/opt/bluezoo")
    assert [argument for argument in command if argument.startswith("--adapter=")] == [
        f"--adapter={adapter}" for adapter in ADAPTERS
    ]
    assert "--bus-session" not in command


def test_the_engine_test_is_given_the_bus_and_runs_alone() -> None:
    command = engine_test_command("unix:path=/tmp/x/bus", cargo="cargo test")

    assert command[:4] == ("env", f"{BUS_VARIABLE}=unix:path=/tmp/x/bus", "cargo", "test")
    assert command[-3:] == ("--ignored", "--exact", ENGINE_TEST)
    assert command[command.index("--features") + 1] == "ble"


def test_missing_tools_are_named(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    monkeypatch.setattr(bluetooth.shutil, "which", lambda _: None)
    monkeypatch.setattr(bluetooth.sys, "executable", str(tmp_path / "python"))

    assert bluetooth.missing_tools() == ["dbus-daemon", "bluezoo (pip install -r requirements.txt)"]
    with pytest.raises(HarnessError, match="dbus-daemon"):
        MockBluetooth(tmp_path, Redactor(), logging.getLogger("interop.selftest")).start()
