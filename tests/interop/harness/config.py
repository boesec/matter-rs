"""Configuration of a harness run: pinned images, commissioning parameters, the device under test.

Everything comes from ``containers/images.toml`` and environment variables with defaults, so a
local run and the workflow use the same code path. A device under test is a command line plus a
ready pattern (:class:`DutSpec`). Two are built in: the matter.js on/off light from
``containers/matterjs/`` (the default, ``INTEROP_DUT_COMMAND`` swaps it for any other program)
and the engine example ``onoff_node`` of this repository, a native binary named by
``INTEROP_ENGINE_DUT`` that runs on its own port and discriminator next to the first.

The engine's controller is the third party under test: the probe ``controller_probe``, a native
binary named by ``INTEROP_CONTROLLER_PROBE``, commissions devices that are started for it alone
(:meth:`HarnessConfig.controlled_matterjs`, :meth:`HarnessConfig.controlled_all_clusters`).
"""

from __future__ import annotations

import os
import shlex
import tomllib
import uuid
from dataclasses import dataclass
from pathlib import Path

from harness.docker import DBUS_CLIENT_SECURITY_OPTS, run_command

INTEROP_ROOT = Path(__file__).resolve().parent.parent
IMAGES_FILE = INTEROP_ROOT / "containers" / "images.toml"

DEFAULT_PASSCODE = 20202021
DEFAULT_DISCRIMINATOR = 3840
DEFAULT_VENDOR_ID = 0xFFF1
DEFAULT_PRODUCT_ID = 0x8000
# The matter.js DUT stays off 5540 on purpose: a controller sends every message for a group to
# that port, whatever port the members use, so the one node of a run that is switched through
# a group has it (see scenarios/test_groups.py).
DEFAULT_PORT = 5571
DEFAULT_DBUS_SOCKET = "/var/run/dbus/system_bus_socket"
DEFAULT_MATTERJS_IMAGE = "matter-rs-interop-matterjs:local"
DEFAULT_READY_TIMEOUT = 90.0
# The engine DUT runs next to the matter.js DUT: another port and another discriminator, so
# that both can be commissionable at the same time and chip-tool tells them apart.
DEFAULT_ENGINE_PORT = 5541
DEFAULT_ENGINE_DISCRIMINATOR = 3841
ENGINE_READY_PATTERN = r"onoff_node: ready"
ENGINE_ENDPOINT = 2
# The controller probe is a node of its own (a bridge without devices) with the controller on
# it. The devices it commissions are started for it alone. Their discriminators differ from
# each other and from every other device of the run in the upper four bits, which is all a
# manual pairing code carries: a commissioning by manual code then finds exactly one device.
DEFAULT_CONTROLLER_PORT = 5560
DEFAULT_CONTROLLER_DISCRIMINATOR = 3860
CONTROLLER_READY_PATTERN = r"controller_probe: ready fabric=(?P<fabric>\S+)"
# The registry probe is the same kind of node with the controller's node registry on it. It
# takes the devices of the controller probe, at another time, and a bridge of its own: the
# engine example, which chip-tool commissions first and opens a window on. The window's
# discriminator differs from every other one of the run in its upper four bits.
DEFAULT_REGISTRY_PORT = 5561
DEFAULT_REGISTRY_DISCRIMINATOR = 3861
REGISTRY_READY_PATTERN = r"registry_probe: ready fabric=(?P<fabric>\S+) .*\bnodes=(?P<nodes>\d+)"
REGISTRY_BRIDGE_PORT = 5547
REGISTRY_BRIDGE_DISCRIMINATOR = 3847
REGISTRY_WINDOW_DISCRIMINATOR = 0x333
CONTROLLED_MATTERJS_PORT = 5550
CONTROLLED_MATTERJS_DISCRIMINATOR = 0x555
CONTROLLED_MATTERJS_PRODUCT_ID = 0x8002
CONTROLLED_PLUG_DISCRIMINATOR = 0x777
CONTROLLED_PLUG_PRODUCT_ID = 0x8003
# The matter.js light that takes firmware updates (``updatable-light.mjs``).
CONTROLLED_UPDATABLE_PORT = 5590
CONTROLLED_UPDATABLE_DISCRIMINATOR = 0x222
CONTROLLED_UPDATABLE_PRODUCT_ID = 0x8004
CONTROLLED_ALL_CLUSTERS_PORT = 5551
CONTROLLED_ALL_CLUSTERS_DISCRIMINATOR = 0xAAA
# A second all-clusters app, which the controller shares with chip-tool as a further
# administrator, and the discriminator of the windows that are opened on it.
SHARED_ALL_CLUSTERS_PORT = 5552
SHARED_ALL_CLUSTERS_DISCRIMINATOR = 0xBBB
SHARED_WINDOW_DISCRIMINATOR = 0x444
ALL_CLUSTERS_APP = "/root/chip-all-clusters-app"
# What the all-clusters-app of the certification image says about itself (its example
# configuration); the QR text carries both ids.
ALL_CLUSTERS_VENDOR_ID = 0xFFF1
ALL_CLUSTERS_PRODUCT_ID = 0x8001
ALL_CLUSTERS_READY_PATTERN = r"Server Listening\.\.\."


def _int(value: str | None, default: int | None) -> int | None:
    """An integer from the environment (decimal or 0x-prefixed hex), or the default when unset."""
    if value is None or value == "":
        return default
    return int(value, 0)


@dataclass(frozen=True)
class ImageRef:
    """One pinned image from ``images.toml``."""

    name: str
    tag: str
    digest: str
    platform: str
    commit: str | None = None

    @property
    def pinned(self) -> str:
        """The reference the harness pulls and runs: name plus digest."""
        return f"{self.name}@{self.digest}"

    @property
    def tagged(self) -> str:
        return f"{self.name}:{self.tag}"


def load_images(path: Path = IMAGES_FILE) -> dict[str, ImageRef]:
    with path.open("rb") as handle:
        data = tomllib.load(handle)
    images: dict[str, ImageRef] = {}
    for key, entry in data.items():
        images[key] = ImageRef(
            name=entry["name"],
            tag=entry["tag"],
            digest=entry["digest"],
            platform=entry["platform"],
            commit=entry.get("commit"),
        )
    return images


@dataclass(frozen=True)
class DutSpec:
    """The device under test: how to start it and how to tell it is ready."""

    name: str
    command: tuple[str, ...]
    ready_pattern: str
    ready_timeout: float
    endpoint: int
    container_name: str | None = None
    # True when the device takes commands on its standard input (the engine DUT does).
    stdin: bool = False
    # Named volumes that hold the device's state; removing them makes the next start a
    # factory-new device.
    volumes: tuple[str, ...] = ()


@dataclass(frozen=True)
class ControlledDevice:
    """A device the controller under test commissions: how to start it and how to pair it."""

    spec: DutSpec
    passcode: int
    discriminator: int
    vendor_id: int
    product_id: int


@dataclass(frozen=True)
class HarnessConfig:
    run_id: str
    logs_dir: Path
    passcode: int
    discriminator: int
    vendor_id: int
    product_id: int
    dut_port: int
    chip_image: str
    matterjs_image: str
    dbus_socket: str
    require_docker: bool
    ready_timeout: float
    dut_command: tuple[str, ...] | None
    dut_ready_pattern: str | None
    dut_endpoint: int | None
    engine_dut_binary: Path | None
    engine_interface: str | None
    engine_port: int
    engine_discriminator: int
    engine_controller: bool
    controller_probe_binary: Path | None
    controller_port: int
    controller_discriminator: int
    registry_probe_binary: Path | None

    @classmethod
    def from_env(cls, env: dict[str, str] | None = None) -> HarnessConfig:
        env = dict(os.environ if env is None else env)
        images = load_images()
        run_id = env.get("INTEROP_RUN_ID") or uuid.uuid4().hex[:8]
        dut_command = env.get("INTEROP_DUT_COMMAND")
        return cls(
            run_id=run_id,
            logs_dir=Path(env.get("INTEROP_LOGS_DIR") or INTEROP_ROOT / "logs").resolve(),
            passcode=_int(env.get("INTEROP_PASSCODE"), DEFAULT_PASSCODE),
            discriminator=_int(env.get("INTEROP_DISCRIMINATOR"), DEFAULT_DISCRIMINATOR),
            vendor_id=_int(env.get("INTEROP_VENDOR_ID"), DEFAULT_VENDOR_ID),
            product_id=_int(env.get("INTEROP_PRODUCT_ID"), DEFAULT_PRODUCT_ID),
            dut_port=_int(env.get("INTEROP_DUT_PORT"), DEFAULT_PORT),
            chip_image=env.get("INTEROP_CHIP_IMAGE") or images["chip"].pinned,
            matterjs_image=env.get("INTEROP_MATTERJS_IMAGE") or DEFAULT_MATTERJS_IMAGE,
            dbus_socket=env.get("INTEROP_DBUS_SOCKET") or DEFAULT_DBUS_SOCKET,
            require_docker=env.get("INTEROP_REQUIRE_DOCKER", "") not in ("", "0", "false"),
            ready_timeout=float(env.get("INTEROP_READY_TIMEOUT") or DEFAULT_READY_TIMEOUT),
            dut_command=tuple(shlex.split(dut_command)) if dut_command else None,
            dut_ready_pattern=env.get("INTEROP_DUT_READY_PATTERN") or None,
            dut_endpoint=_int(env.get("INTEROP_DUT_ENDPOINT"), None),
            engine_dut_binary=Path(env["INTEROP_ENGINE_DUT"]).resolve() if env.get("INTEROP_ENGINE_DUT") else None,
            engine_interface=env.get("INTEROP_ENGINE_INTERFACE") or None,
            engine_port=_int(env.get("INTEROP_ENGINE_DUT_PORT"), DEFAULT_ENGINE_PORT),
            engine_discriminator=_int(env.get("INTEROP_ENGINE_DISCRIMINATOR"), DEFAULT_ENGINE_DISCRIMINATOR),
            engine_controller=env.get("INTEROP_ENGINE_CONTROLLER", "") not in ("", "0", "false"),
            controller_probe_binary=(
                Path(env["INTEROP_CONTROLLER_PROBE"]).resolve() if env.get("INTEROP_CONTROLLER_PROBE") else None
            ),
            controller_port=_int(env.get("INTEROP_CONTROLLER_PORT"), DEFAULT_CONTROLLER_PORT),
            controller_discriminator=_int(
                env.get("INTEROP_CONTROLLER_DISCRIMINATOR"), DEFAULT_CONTROLLER_DISCRIMINATOR
            ),
            registry_probe_binary=(
                Path(env["INTEROP_REGISTRY_PROBE"]).resolve() if env.get("INTEROP_REGISTRY_PROBE") else None
            ),
        )

    def container_name(self, component: str) -> str:
        return f"interop-{self.run_id}-{component}"

    def volume_name(self, component: str) -> str:
        return f"interop-{self.run_id}-{component}"

    def _matterjs_device(
        self,
        component: str,
        name: str,
        *,
        port: int,
        discriminator: int,
        product_id: int,
        script: str = "device.mjs",
        network: str = "host",
    ) -> DutSpec:
        """A matter.js device in its container, with its state in a named volume: the on/off
        light, or what ``script`` of the image is."""
        container = self.container_name(component)
        volume = self.volume_name(component)
        command = (
            "docker",
            "run",
            "--rm",
            "--network",
            network,
            "--name",
            container,
            "-v",
            f"{volume}:/state",
            self.matterjs_image,
            "node",
            script,
            f"--passcode={self.passcode}",
            f"--discriminator={discriminator}",
            f"--port={port}",
            f"--vendorid={self.vendor_id}",
            f"--productid={product_id}",
            "--storage-path=/state",
            "--log-format=plain",
        )
        return DutSpec(
            name=name,
            command=command,
            ready_pattern=r"interop-dut: node is online",
            ready_timeout=self.ready_timeout,
            endpoint=1,
            container_name=container,
            volumes=(volume,),
        )

    def matterjs_dut(self) -> DutSpec:
        """The default device under test: the matter.js on/off light in its container."""
        return self._matterjs_device(
            "dut",
            "matterjs-onoff-light",
            port=self.dut_port,
            discriminator=self.discriminator,
            product_id=self.product_id,
        )

    def controlled_matterjs(self, port: int = CONTROLLED_MATTERJS_PORT, network: str = "host") -> ControlledDevice:
        """A second matter.js light, for the controller under test alone, on the Docker network
        ``network``.

        Its default port is the one chip-tool binds as a commissioner: a scenario that runs
        both at once gives the light another one."""
        spec = self._matterjs_device(
            "controlled-matterjs",
            "controlled-matterjs-light",
            port=port,
            discriminator=CONTROLLED_MATTERJS_DISCRIMINATOR,
            product_id=CONTROLLED_MATTERJS_PRODUCT_ID,
            network=network,
        )
        return ControlledDevice(
            spec=spec,
            passcode=self.passcode,
            discriminator=CONTROLLED_MATTERJS_DISCRIMINATOR,
            vendor_id=self.vendor_id,
            product_id=CONTROLLED_MATTERJS_PRODUCT_ID,
        )

    def controlled_measuring_plug(self, port: int) -> ControlledDevice:
        """The matter.js plug that measures (``measuring-plug.mjs``), for the controller under
        test: one endpoint that is a plug and an Electrical Sensor, with readings that change
        every two seconds."""
        spec = self._matterjs_device(
            "controlled-plug",
            "controlled-matterjs-plug",
            port=port,
            discriminator=CONTROLLED_PLUG_DISCRIMINATOR,
            product_id=CONTROLLED_PLUG_PRODUCT_ID,
            script="measuring-plug.mjs",
        )
        return ControlledDevice(
            spec=spec,
            passcode=self.passcode,
            discriminator=CONTROLLED_PLUG_DISCRIMINATOR,
            vendor_id=self.vendor_id,
            product_id=CONTROLLED_PLUG_PRODUCT_ID,
        )

    def controlled_updatable_light(self, port: int = CONTROLLED_UPDATABLE_PORT) -> ControlledDevice:
        """The matter.js light that takes firmware updates (``updatable-light.mjs``), for the
        controller under test: an on/off light with an OTA Requestor endpoint, which starts
        again with the software version of an image it was given. It prints its ready line
        after every start."""
        spec = self._matterjs_device(
            "controlled-updatable",
            "controlled-matterjs-updatable-light",
            port=port,
            discriminator=CONTROLLED_UPDATABLE_DISCRIMINATOR,
            product_id=CONTROLLED_UPDATABLE_PRODUCT_ID,
            script="updatable-light.mjs",
        )
        return ControlledDevice(
            spec=spec,
            passcode=self.passcode,
            discriminator=CONTROLLED_UPDATABLE_DISCRIMINATOR,
            vendor_id=self.vendor_id,
            product_id=CONTROLLED_UPDATABLE_PRODUCT_ID,
        )

    def shared_all_clusters(self) -> ControlledDevice:
        """A ``chip-all-clusters-app`` of its own for the scenarios with two administrators."""
        return self.controlled_all_clusters(
            "shared-all-clusters", SHARED_ALL_CLUSTERS_PORT, SHARED_ALL_CLUSTERS_DISCRIMINATOR
        )

    def controlled_all_clusters(
        self,
        component: str = "controlled-all-clusters",
        port: int = CONTROLLED_ALL_CLUSTERS_PORT,
        discriminator: int = CONTROLLED_ALL_CLUSTERS_DISCRIMINATOR,
        network: str = "host",
    ) -> ControlledDevice:
        """The ``chip-all-clusters-app`` of the certification image, for the controller under test.

        It runs on the host network like every counterpart, unless ``network`` names one of
        Docker's. The D-Bus socket is mounted as for
        the other programs of that image, for a build that announces itself through the host's
        Avahi daemon; a build with its own mDNS responder does not use it. Its state lives in a
        named volume; its on/off light is endpoint 1.
        """
        container = self.container_name(component)
        volume = self.volume_name(component)
        command = run_command(
            self.chip_image,
            (
                ALL_CLUSTERS_APP,
                "--discriminator",
                str(discriminator),
                "--passcode",
                str(self.passcode),
                "--secured-device-port",
                str(port),
                "--KVS",
                "/state/kvs",
            ),
            name=container,
            network=network,
            mounts=(
                (self.dbus_socket, self.dbus_socket, False),
                (volume, "/state", False),
            ),
            security_opts=DBUS_CLIENT_SECURITY_OPTS,
        )
        spec = DutSpec(
            name=f"{component}-app",
            command=command,
            ready_pattern=ALL_CLUSTERS_READY_PATTERN,
            ready_timeout=self.ready_timeout,
            endpoint=1,
            container_name=container,
            volumes=(volume,),
        )
        return ControlledDevice(
            spec=spec,
            passcode=self.passcode,
            discriminator=discriminator,
            vendor_id=ALL_CLUSTERS_VENDOR_ID,
            product_id=ALL_CLUSTERS_PRODUCT_ID,
        )

    def controller_probe(self, state_dir: Path, paa_dir: Path | None = None) -> DutSpec:
        """The engine's controller probe as a native process on ``state_dir``.

        ``INTEROP_CONTROLLER_PROBE`` names the built binary; without it there is no controller
        under test. ``paa_dir`` is the directory of the attestation roots the controller trusts;
        without it the controller trusts none.
        """
        if self.controller_probe_binary is None:
            raise ValueError("INTEROP_CONTROLLER_PROBE names the built controller_probe binary; it is not set")
        command: list[str] = [
            str(self.controller_probe_binary),
            "--state-dir",
            str(state_dir),
            "--port",
            str(self.controller_port),
            "--discriminator",
            str(self.controller_discriminator),
            "--passcode",
            str(self.passcode),
        ]
        if self.engine_interface:
            command += ["--interface", self.engine_interface]
        if paa_dir is not None:
            command += ["--paa-dir", str(paa_dir)]
        return DutSpec(
            name="controller-probe",
            command=tuple(command),
            ready_pattern=CONTROLLER_READY_PATTERN,
            ready_timeout=self.ready_timeout,
            endpoint=0,
            stdin=True,
        )

    def registry_probe(self, state_dir: Path, max_interval: int | None = None) -> DutSpec:
        """The probe of the controller's node registry as a native process on ``state_dir``.

        ``INTEROP_REGISTRY_PROBE`` names the built binary; without it there is no registry
        under test. ``max_interval`` is the longest time without a report the registry asks
        its devices for, in seconds; without it the registry's default applies.
        """
        if self.registry_probe_binary is None:
            raise ValueError("INTEROP_REGISTRY_PROBE names the built registry_probe binary; it is not set")
        command: list[str] = [
            str(self.registry_probe_binary),
            "--state-dir",
            str(state_dir),
            "--port",
            str(DEFAULT_REGISTRY_PORT),
            "--discriminator",
            str(DEFAULT_REGISTRY_DISCRIMINATOR),
            "--passcode",
            str(self.passcode),
        ]
        if max_interval is not None:
            command += ["--max-interval", str(max_interval)]
        if self.engine_interface:
            command += ["--interface", self.engine_interface]
        return DutSpec(
            name="registry-probe",
            command=tuple(command),
            ready_pattern=REGISTRY_READY_PATTERN,
            ready_timeout=self.ready_timeout,
            endpoint=0,
            stdin=True,
        )

    def registry_bridge(self, state_dir: Path) -> DutSpec:
        """The engine example ``onoff_node`` as the bridge the registry probe takes under control.

        It is a node of its own next to the engine DUT, so that a second fabric and endpoints
        that come and go change nothing the engine scenarios look at.
        """
        if self.engine_dut_binary is None:
            raise ValueError("INTEROP_ENGINE_DUT names the built onoff_node binary; it is not set")
        command: list[str] = [
            str(self.engine_dut_binary),
            "--state-dir",
            str(state_dir),
            "--port",
            str(REGISTRY_BRIDGE_PORT),
            "--discriminator",
            str(REGISTRY_BRIDGE_DISCRIMINATOR),
            "--passcode",
            str(self.passcode),
        ]
        if self.engine_interface:
            command += ["--interface", self.engine_interface]
        return DutSpec(
            name="registry-bridge",
            command=tuple(command),
            ready_pattern=ENGINE_READY_PATTERN,
            ready_timeout=self.ready_timeout,
            endpoint=ENGINE_ENDPOINT,
            stdin=True,
        )

    def engine_dut(self, state_dir: Path) -> DutSpec:
        """The engine example ``onoff_node`` as a native process on ``state_dir``.

        It keeps its initial light at endpoint 2 and takes the line protocol on standard input.
        ``INTEROP_ENGINE_DUT`` names the built binary; without it there is no engine DUT. With
        ``INTEROP_ENGINE_CONTROLLER`` the node also starts the engine's controller (the binary
        must be built with the feature ``controller``).
        """
        if self.engine_dut_binary is None:
            raise ValueError("INTEROP_ENGINE_DUT names the built onoff_node binary; it is not set")
        command: list[str] = [
            str(self.engine_dut_binary),
            "--state-dir",
            str(state_dir),
            "--port",
            str(self.engine_port),
            "--discriminator",
            str(self.engine_discriminator),
            "--passcode",
            str(self.passcode),
        ]
        if self.engine_interface:
            command += ["--interface", self.engine_interface]
        if self.engine_controller:
            # The node then carries the fabric of its own controller while it is tested as a
            # bridge; nothing a commissioner sees of the bridge may change through it.
            command.append("--controller")
        return DutSpec(
            name="engine-onoff-node",
            command=tuple(command),
            ready_pattern=ENGINE_READY_PATTERN,
            ready_timeout=self.ready_timeout,
            endpoint=ENGINE_ENDPOINT,
            stdin=True,
        )

    def dut(self) -> DutSpec:
        """The configured device under test: the environment override or the matter.js device."""
        if self.dut_command is None:
            return self.matterjs_dut()
        if self.dut_ready_pattern is None:
            raise ValueError("INTEROP_DUT_COMMAND needs INTEROP_DUT_READY_PATTERN")
        return DutSpec(
            name="custom",
            command=self.dut_command,
            ready_pattern=self.dut_ready_pattern,
            ready_timeout=self.ready_timeout,
            endpoint=self.dut_endpoint if self.dut_endpoint is not None else 1,
        )
