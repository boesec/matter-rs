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
    LAMP_DIRECTORY_VARIABLE,
    LAMP_TEST,
    LAMP_WIFI_PASSWORD,
    LAMP_WIFI_SSID,
    MockBluetooth,
    bluezoo_command,
    bus_command,
    engine_test_command,
    lamp_command,
    refusing_bus_config,
)
from harness.config import HarnessConfig
from harness.controllerservice import ControllerSettings, controller_config_text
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

    assert bluetooth.missing_tools() == ["dbus-daemon", "dbus-send", "bluezoo (pip install -r requirements.txt)"]
    with pytest.raises(HarnessError, match="dbus-daemon"):
        MockBluetooth(tmp_path, Redactor(), logging.getLogger("interop.selftest")).start()


def test_a_bluetooth_service_without_an_adapter_is_started_with_none() -> None:
    command = bluezoo_command("/opt/bluezoo", "unix:path=/tmp/x/bus", adapters=())

    assert not [argument for argument in command if argument.startswith("--adapter")]


def test_a_refusing_bus_is_private_and_denies_the_bluetooth_service(tmp_path: Path) -> None:
    config_file = tmp_path / "bus.conf"
    command = bus_command(tmp_path / "bus", config_file)
    text = refusing_bus_config(tmp_path / "bus")

    assert command == ("dbus-daemon", f"--config-file={config_file}", "--nofork")
    assert f"<listen>unix:path={tmp_path / 'bus'}</listen>" in text
    assert '<deny send_destination="org.bluez"/>' in text
    # The denial comes after the general permission: the later rule wins.
    assert text.index('<allow send_destination="*"') < text.index("<deny")
    assert "system" not in text


def test_the_lamp_is_given_the_bus_and_its_directory_and_runs_alone(tmp_path: Path) -> None:
    command = lamp_command("unix:path=/tmp/x/bus", tmp_path, cargo="cargo test")

    assert command[:2] == ("env", f"{LAMP_DIRECTORY_VARIABLE}={tmp_path}")
    assert f"{BUS_VARIABLE}=unix:path=/tmp/x/bus" in command
    assert command[-3:] == ("--ignored", "--exact", LAMP_TEST)
    assert ENGINE_TEST not in command


def test_the_lamp_and_its_network_are_those_of_the_engine_crate() -> None:
    """The names the harness holds are the ones in the engine's sources."""
    sources = bluetooth.REPOSITORY / "crates" / "engine-rsmatter" / "src"
    tests = (sources / "ble_on_rsmatter.rs").read_text(encoding="utf-8")
    world = (sources / "ble_fake.rs").read_text(encoding="utf-8")

    for test in (ENGINE_TEST, LAMP_TEST):
        assert f"fn {test.rsplit('::', 1)[1]}()" in tests
    assert f'"{LAMP_DIRECTORY_VARIABLE}"' in tests
    assert f'b"{LAMP_WIFI_SSID}"' in world
    assert f'b"{LAMP_WIFI_PASSWORD}"' in world


def test_the_configuration_of_the_service_can_switch_bluetooth_on(tmp_path: Path) -> None:
    password_file = tmp_path / "wifi-password"
    settings = ControllerSettings(extra='[bluetooth]\nadapter = "hci1"', wifi=("home", password_file))
    text = controller_config_text(HarnessConfig.from_env({}), tmp_path / "state", settings, "token")

    assert '[bluetooth]\nadapter = "hci1"\n' in text
    assert f"[controller.wifi]\nssid = \"home\"\npassword = {{ file = '{password_file}' }}\n" in text
    # Without them the configuration is the one every other scenario runs with.
    plain = controller_config_text(HarnessConfig.from_env({}), tmp_path / "state", ControllerSettings(), "token")
    assert "bluetooth" not in plain and "wifi" not in plain
