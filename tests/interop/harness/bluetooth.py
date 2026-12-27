"""A Bluetooth without hardware: the BlueZ mock ``bluezoo`` on a D-Bus of its own.

The engine's Bluetooth radio talks to BlueZ, the Bluetooth service of Linux, over D-Bus.
``bluezoo`` (https://github.com/Samsung/BlueZoo, the mock connectedhomeip's own tests use)
serves the same D-Bus interface under the name ``org.bluez`` with virtual adapters that see
each other, so two programs on one machine can be the two ends of a Bluetooth LE link: no
adapter, no kernel Bluetooth and no privileges are needed.

:class:`MockBluetooth` starts a private ``dbus-daemon`` on a socket in a temporary directory
and ``bluezoo`` on it with two adapters, ``hci0`` and ``hci1``. Nothing here ever names the
system bus: the Bluetooth of the machine the harness runs on is not touched. A program is
pointed at the mock by the bus address :attr:`MockBluetooth.address`; the service binary
takes it for the system bus when ``DBUS_SYSTEM_BUS_ADDRESS`` names it
(:meth:`MockBluetooth.environment`).

For what a Bluetooth that is not there looks like, the parts also come one by one: the bus
without the mock (:meth:`MockBluetooth.start_bus`), the mock without an adapter, an adapter
that is added and removed while everything runs, and a bus whose policy refuses every call
to the mock.

:class:`LampHost` is the device for a controller in another process: the engine's Bluetooth
test lamp on ``hci0``, hosted by a test of the engine crate that only waits.
"""

from __future__ import annotations

import logging
import os
import shlex
import shutil
import subprocess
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
# The test that only hosts the lamp, the directory it is given, and the Wi-Fi network of the
# world the lamp lives in (`Air` in the engine's `ble_fake`): the one it joins.
LAMP_TEST = "ble_on_rsmatter::a_lamp_waits_on_the_bluetooth_service_of_linux_for_a_controller"
LAMP_DIRECTORY_VARIABLE = "MATTER_RS_TEST_LAMP_DIR"
LAMP_WIFI_SSID = "world-of-the-test"
LAMP_WIFI_PASSWORD = "wifi-password-2718"
# The Thread network of the same world, as the dataset a border router would give out for
# it and as the lamp expects it octet for octet: channel 15, PAN id 0x2718, the extended PAN
# id "MRS-test", the network name "world" and the network key. The variable tells the lamp
# which of its networks it asks for; without it, Wi-Fi.
LAMP_NETWORK_VARIABLE = "MATTER_RS_TEST_LAMP_NETWORK"
LAMP_THREAD_NAME = "world"
LAMP_THREAD_EXTENDED_PAN_ID = b"MRS-test".hex()
LAMP_THREAD_KEY = b"thread-key-31415".hex()
LAMP_THREAD_DATASET = (
    "000300000f"
    + "01022718"
    + "0208"
    + LAMP_THREAD_EXTENDED_PAN_ID
    + "0305"
    + b"world".hex()
    + "0510"
    + LAMP_THREAD_KEY
)
# The interface the mock has beside BlueZ's, to add and remove adapters while it runs.
MOCK_NAME = "org.bluez"
MOCK_MANAGER = ("/org/bluezoo", "org.bluezoo.Manager1")
CALL_TIMEOUT = 20.0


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
    for tool in ("dbus-daemon", "dbus-send"):
        if shutil.which(tool) is None:
            missing.append(tool)
    if find_bluezoo() is None:
        missing.append("bluezoo (pip install -r requirements.txt)")
    return missing


def bus_command(socket: Path, config_file: Path | None = None) -> tuple[str, ...]:
    """The command of the private bus: in the foreground, so that it ends with the harness."""
    if config_file is not None:
        return ("dbus-daemon", f"--config-file={config_file}", "--nofork")
    return ("dbus-daemon", "--session", f"--address=unix:path={socket}", "--nofork")


def refusing_bus_config(socket: Path) -> str:
    """The configuration of a bus on which nobody may call the Bluetooth service: what a
    system looks like to a user its policy does not let through."""
    return f"""<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={socket}</listen>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
    <deny send_destination="{MOCK_NAME}"/>
  </policy>
</busconfig>
"""


def bluezoo_command(bluezoo: str, address: str, adapters: tuple[str, ...] = ADAPTERS) -> tuple[str, ...]:
    """The command of the mock on the bus at ``address``.

    ``bluezoo`` serves on what it takes for the system bus; the variable makes that the
    private bus. A scan reports what it sees every second instead of every ten.
    """
    adapters = tuple(f"--adapter={adapter}" for adapter in adapters)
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
    """A running private bus with ``bluezoo`` and two virtual adapters on it.

    ``refusing`` makes the bus one whose policy lets nobody call the mock.
    """

    def __init__(
        self,
        logs_dir: Path,
        redactor: Redactor,
        logger: logging.Logger,
        *,
        name: str = "",
        refusing: bool = False,
    ) -> None:
        # The name tells the logs of several mocks in one directory apart.
        self._suffix = f"-{name}" if name else ""
        self._logs_dir = logs_dir
        self._redactor = redactor
        self._logger = logger
        self._refusing = refusing
        self._directory: str | None = None
        self._bus: ManagedProcess | None = None
        self._bluezoo: ManagedProcess | None = None
        self._mocks = 0
        self._buses = 0
        self.address = ""

    def start(self) -> MockBluetooth:
        """The bus and the mock with its two adapters."""
        try:
            self.start_bus()
            self.start_mock()
        except BaseException:
            self.stop()
            raise
        return self

    def start_bus(self) -> MockBluetooth:
        """The private bus alone: a system on which no Bluetooth service runs."""
        missing = missing_tools()
        if missing:
            raise HarnessError("the Bluetooth mock cannot start, missing: " + ", ".join(missing))
        # A directory of its own under the system's temporary directory: the path of a Unix
        # socket is short, and the logs directory may be deep.
        self._directory = tempfile.mkdtemp(prefix="mrs-bt-")
        self.address = f"unix:path={Path(self._directory) / 'bus'}"
        self._open_bus()
        return self

    def _open_bus(self) -> None:
        """Start the bus in the directory and wait for its socket."""
        assert self._directory is not None
        socket = Path(self._directory) / "bus"
        config_file = None
        if self._refusing:
            config_file = Path(self._directory) / "bus.conf"
            config_file.write_text(refusing_bus_config(socket), encoding="utf-8")
        self._buses += 1
        # The first bus of a mock keeps the plain name of its log.
        number = f"-{self._buses}" if self._buses > 1 else ""
        try:
            self._bus = ManagedProcess(
                "bluetooth-bus",
                bus_command(socket, config_file),
                self._logs_dir / f"bluetooth-bus{self._suffix}{number}.log",
                self._redactor,
                self._logger,
            ).start()
            deadline = time.monotonic() + SOCKET_TIMEOUT
            while not socket.exists():
                if self._bus.returncode is not None or time.monotonic() > deadline:
                    raise HarnessError(f"the private bus did not open its socket.\n{self._bus.tail()}")
                time.sleep(0.05)
        except BaseException:
            self.stop()
            raise

    def stop_bus(self) -> None:
        """The bus goes away, and the Bluetooth service with it: every connection ends."""
        self.stop_mock()
        if self._bus is not None:
            self._bus.stop()
            self._bus = None
        if self._directory is not None:
            (Path(self._directory) / "bus").unlink(missing_ok=True)

    def restart_bus(self) -> None:
        """A bus that was stopped is there again, at the same address and without the mock."""
        self._open_bus()

    def start_mock(self, adapters: tuple[str, ...] = ADAPTERS) -> None:
        """The mock on the running bus, with ``adapters``; none is a Bluetooth service that
        has no adapter."""
        bluezoo = find_bluezoo()
        assert bluezoo is not None
        self._mocks += 1
        self._bluezoo = ManagedProcess(
            "bluezoo",
            bluezoo_command(bluezoo, self.address, adapters),
            self._logs_dir / f"bluezoo{self._suffix}-{self._mocks}.log",
            self._redactor,
            self._logger,
        ).start()
        since = 0
        for _ in adapters:
            self._bluezoo.wait_for(ADAPTER_ADDED, START_TIMEOUT, since=since)
            since = self._first_after(since)
        deadline = time.monotonic() + START_TIMEOUT
        while not self._mock_on_bus():
            if self._bluezoo.returncode is not None or time.monotonic() > deadline:
                raise HarnessError(f"the Bluetooth mock did not appear on the bus.\n{self._bluezoo.tail()}")
            time.sleep(0.05)

    def stop_mock(self) -> None:
        """The Bluetooth service goes away; the bus stays."""
        if self._bluezoo is not None:
            self._bluezoo.stop()
            self._bluezoo = None

    def environment(self) -> dict[str, str]:
        """What makes a program take the private bus for the system bus."""
        return {"DBUS_SYSTEM_BUS_ADDRESS": self.address}

    def _call(self, destination: str, path: str, method: str, *arguments: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            ["dbus-send", f"--bus={self.address}", "--print-reply", f"--dest={destination}", path, method, *arguments],
            capture_output=True,
            text=True,
            timeout=CALL_TIMEOUT,
            check=False,
        )

    def _mock_on_bus(self) -> bool:
        answer = self._call("org.freedesktop.DBus", "/", "org.freedesktop.DBus.NameHasOwner", f"string:{MOCK_NAME}")
        return answer.returncode == 0 and "boolean true" in answer.stdout

    def _manage(self, method: str, *arguments: str) -> None:
        path, interface = MOCK_MANAGER
        answer = self._call(MOCK_NAME, path, f"{interface}.{method}", *arguments)
        if answer.returncode != 0:
            raise HarnessError(f"the Bluetooth mock refused {method}: {answer.stderr.strip()}")

    def add_adapter(self, index: int, address: str) -> None:
        """An adapter ``hci<index>`` is plugged in while everything runs."""
        self._manage("AddAdapter", f"byte:{index}", f"string:{address}")

    def remove_adapter(self, index: int) -> None:
        """The adapter ``hci<index>`` is pulled out."""
        self._manage("RemoveAdapter", f"byte:{index}")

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


def lamp_command(address: str, directory: Path, cargo: str | None = None, network: str = "wifi") -> tuple[str, ...]:
    """The command that hosts the engine's Bluetooth test lamp on the bus at ``address``;
    ``network`` is the kind of network the lamp asks for, ``wifi`` or ``thread``."""
    if network not in ("wifi", "thread"):
        raise ValueError(f"the lamp joins a wifi or a thread network, not {network!r}")
    command = engine_test_command(address, cargo)
    assert command[-1] == ENGINE_TEST
    kind = () if network == "wifi" else (f"{LAMP_NETWORK_VARIABLE}={network}",)
    return ("env", f"{LAMP_DIRECTORY_VARIABLE}={directory}", *kind, *command[:-1], LAMP_TEST)


# The program of matterjs-server that lends the Bluetooth radio of its machine over a
# WebSocket (PyPI: ``matter-ble-proxy``), as it is installed, and what it logs at the debug
# level when it is told to connect to a device.
RADIO_CLIENT = "matter-ble-proxy"
RADIO_CLIENT_CONNECTED = r"Connected\. BLE proxy active"
RADIO_CLIENT_TOLD_TO_CONNECT = r"\[←CMD\] id=\S+ connect\b"
RADIO_CLIENT_START_TIMEOUT = 60.0
# The shortest secret of a way in: 32 bytes in base64 without padding.
SECRET_LENGTH = 43
# The seeds that are tried for the order of the client's adapters.
HASH_SEEDS = range(256)


def find_radio_client() -> str | None:
    """The ``matter-ble-proxy`` executable: on the path, or next to the Python that runs the
    harness. It needs Python 3.12; an older harness has none."""
    found = shutil.which(RADIO_CLIENT)
    if found:
        return found
    beside = Path(sys.executable).parent / RADIO_CLIENT
    return str(beside) if beside.is_file() else None


def radio_client_python(client: str) -> str:
    """The Python the installed client runs in: the interpreter of its first line."""
    with Path(client).open(encoding="utf-8", errors="replace") as script:
        first = script.readline().strip()
    if first.startswith("#!") and Path(first[2:].split()[0]).is_file():
        return first[2:].split()[0]
    return sys.executable


def adapter_seed(python: str, adapter: str = CONTROLLER_ADAPTER, other: str = DEVICE_ADAPTER) -> int:
    """A value of ``PYTHONHASHSEED`` with which the client uses ``adapter``.

    The client has no option for the adapter: its Bluetooth library takes the first one of
    a set of D-Bus paths, and the order of a set of texts follows the seed of the
    interpreter. The mock shows an adapter no device of its own, so the client has to scan
    on the other one than the device advertises on. The seed is found by asking the
    client's interpreter itself, for both orders the paths can be added in.
    """
    wanted, unwanted = f"/org/bluez/{adapter}", f"/org/bluez/{other}"
    probe = (
        "import sys; a, b = sys.argv[1:3]; sys.exit(0 if next(iter({a, b})) == a and next(iter({b, a})) == a else 1)"
    )
    for seed in HASH_SEEDS:
        answer = subprocess.run(
            [python, "-c", probe, wanted, unwanted],
            env={"PYTHONHASHSEED": str(seed)},
            capture_output=True,
            timeout=CALL_TIMEOUT,
            check=False,
        )
        if answer.returncode == 0:
            return seed
    raise HarnessError(f"no hash seed makes {python} take {wanted} before {unwanted}")


def radio_client_command(client: str, address: str, url: str, seed: int) -> tuple[str, ...]:
    """The command of the unchanged client: the bus of the mock for the system bus, the seed
    that chooses its adapter, and the address of the service it lends its radio to."""
    return (
        "env",
        f"DBUS_SYSTEM_BUS_ADDRESS={address}",
        f"PYTHONHASHSEED={seed}",
        client,
        "--server",
        url,
        "--log-level",
        "DEBUG",
    )


class RadioClient:
    """A machine that lends its Bluetooth radio: the unchanged ``matter-ble-proxy`` on the
    adapter ``hci1`` of the mock, connected to the address ``url`` of a service.

    The address holds the secret of the way in: it is a secret of the redactor before the
    client is started, because the client logs it on its side.
    """

    def __init__(
        self,
        mock: MockBluetooth,
        url: str,
        logs_dir: Path,
        redactor: Redactor,
        logger: logging.Logger,
        name: str = "radio-client",
    ) -> None:
        client = find_radio_client()
        if client is None:
            raise HarnessError(f"{RADIO_CLIENT} is not installed (pip install -r requirements.txt)")
        # The last segment alone: the path in front of it is no secret, and the service
        # logs it.
        # A path without a secret ends in a word of the route, which is none.
        last = url.rsplit("/", 1)[-1]
        if len(last) >= SECRET_LENGTH:
            redactor.add_secret(last)
        seed = adapter_seed(radio_client_python(client))
        self._process = ManagedProcess(
            name,
            radio_client_command(client, mock.address, url, seed),
            logs_dir / f"{name}.log",
            redactor,
            logger,
        )

    def start(self) -> RadioClient:
        """Start the client and wait until the service let it in."""
        self._process.start()
        try:
            self._process.wait_for(RADIO_CLIENT_CONNECTED, RADIO_CLIENT_START_TIMEOUT)
        except BaseException:
            self.stop()
            raise
        return self

    def wait_told_to_connect(self, timeout: float) -> None:
        """Wait until the service told the client to connect to a device."""
        self._process.wait_for(RADIO_CLIENT_TOLD_TO_CONNECT, timeout)

    def wait_exit(self, timeout: float) -> int:
        """Wait until the client ended by itself, and return its exit code."""
        return self._process.wait(timeout)

    def vanish(self) -> None:
        """The machine is gone at once: the client is killed and says nothing to anybody."""
        self._process.kill()

    def tail(self) -> str:
        return self._process.tail()

    def stop(self) -> None:
        self._process.stop()


class LampHost:
    """The engine's Bluetooth test lamp, advertising on ``hci0`` of the mock until it is
    stopped: an on/off light that is on no network, takes the Wi-Fi network
    :data:`LAMP_WIFI_SSID` over Bluetooth and is then reached over the network of this machine.

    With ``network="thread"`` the lamp asks for a Thread network instead and joins the one
    of :data:`LAMP_THREAD_DATASET`. It has no Thread radio: once it was given the dataset it
    is reached over the network of this machine, as the Wi-Fi lamp is.

    The lamp is hosted by a test of the engine crate; building it takes most of the start.
    Its pairing code is a secret of the redactor.
    """

    def __init__(
        self,
        mock: MockBluetooth,
        logs_dir: Path,
        redactor: Redactor,
        logger: logging.Logger,
        name: str = "lamp",
        network: str = "wifi",
    ) -> None:
        self._redactor = redactor
        self._directory = Path(tempfile.mkdtemp(prefix="mrs-lamp-"))
        self._process = ManagedProcess(
            f"bluetooth-{name}",
            lamp_command(mock.address, self._directory, network=network),
            logs_dir / f"bluetooth-{name}.log",
            redactor,
            logger,
        )
        self.code = ""

    def start(self, timeout: float) -> LampHost:
        """Start the lamp and wait until it advertises: then its pairing code is there."""
        self._process.start()
        code = self._directory / "code"
        deadline = time.monotonic() + timeout
        try:
            while not code.exists():
                if self._process.returncode is not None:
                    raise HarnessError(f"the lamp ended before it advertised.\n{self._process.tail()}")
                if time.monotonic() > deadline:
                    raise HarnessError(f"the lamp did not advertise within {timeout:.0f} s.\n{self._process.tail()}")
                time.sleep(0.2)
        except BaseException:
            self.stop()
            raise
        self.code = code.read_text(encoding="utf-8").strip()
        self._redactor.add_secret(self.code)
        return self

    def finish(self, timeout: float = 60.0) -> None:
        """Tell the lamp to end and require what it checks then: it is on its network and
        holds a fabric."""
        (self._directory / "stop").touch()
        code = self._process.wait(timeout)
        if code != 0:
            raise HarnessError(f"the lamp was not commissioned (exit {code}).\n{self._process.tail()}")
        self._process.expect_pattern(r"^test result: ok\. 1 passed; 0 failed")

    def stop(self) -> None:
        self._process.stop()
        shutil.rmtree(self._directory, ignore_errors=True)
