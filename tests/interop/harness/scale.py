"""A node with several hundred bridged devices: the device plan and the DUT that carries it.

The scale scenario runs the engine example a second time, on its own port and discriminator,
without its initial light and with an endpoint capacity sized for the plan. :class:`ScalePlan`
says which endpoints the node gets: a repeating mix of single devices of four device types and,
as every fifth device, a composed one (a bridged node with two lights as its parts). The plan is
plain data, so the scenario and the self-tests agree on which endpoint is what.
"""

from __future__ import annotations

import os
from dataclasses import dataclass
from pathlib import Path

from harness.config import ENGINE_READY_PATTERN, DutSpec, HarnessConfig
from harness.enginedut import EngineDut

# The scale DUT runs next to the other devices under test (5541 to 5545 and 5571, 3840 to 3845).
DEFAULT_SCALE_PORT = 5546
DEFAULT_SCALE_DISCRIMINATOR = 3846
DEFAULT_SCALE_DEVICES = 250
# The first endpoint a product may use: 0 is the root node, 1 the aggregator.
FIRST_ENDPOINT = 2
# Every n-th device is composed; the others cycle through the single device types.
COMPOSED_EVERY = 5
SINGLE_TYPES = ("on-off-light", "dimmable-light", "contact-sensor", "temperature-sensor")
COMPOSED_PARENT_TYPE = "bridged-node"
COMPOSED_PART_TYPE = "on-off-light"
# Two parts of the same device type under one parent need distinct tags (`Common Number`).
COMPOSED_PART_TAGS = ("7:1", "7:2")


@dataclass(frozen=True)
class Probe:
    """How to change the main attribute of a device type and how the controllers print it."""

    cluster: int
    attribute: int
    value: str
    # chip-tool's data model logger: the value line that follows the report header.
    chip_tool_value: str
    # The matter.js shell: the attribute name and the value in its change line.
    shell_attribute: str
    shell_value: str


ON_OFF = Probe(0x0006, 0x0000, "true", r"OnOff:\s*TRUE", "onOff", "true")
# The example starts a temperature sensor at 2150 (21.50 °C); the probe must differ from it.
PROBES: dict[str, Probe] = {
    "on-off-light": ON_OFF,
    "dimmable-light": ON_OFF,
    "contact-sensor": Probe(0x0045, 0x0000, "true", r"StateValue:\s*TRUE", "stateValue", "true"),
    "temperature-sensor": Probe(0x0402, 0x0000, "1875", r"MeasuredValue:\s*1875\b", "measuredValue", "1875"),
}


@dataclass(frozen=True)
class PlannedEndpoint:
    """One endpoint of the plan, in the order it is added."""

    endpoint: int
    device_type: str
    parent: int | None = None
    tags: tuple[str, ...] = ()

    @property
    def probe(self) -> Probe | None:
        """The attribute a scenario changes on this endpoint; a bridged-node parent has none."""
        return PROBES.get(self.device_type)


@dataclass(frozen=True)
class PlannedDevice:
    """One bridged device: its endpoint below the aggregator and, when composed, its parts."""

    endpoint: int
    device_type: str
    parts: tuple[int, ...] = ()

    @property
    def composed(self) -> bool:
        return bool(self.parts)

    @property
    def endpoints(self) -> tuple[int, ...]:
        return (self.endpoint, *self.parts)


@dataclass(frozen=True)
class ScalePlan:
    """The devices of the scale node and the endpoints that make them up."""

    devices: tuple[PlannedDevice, ...]
    endpoints: tuple[PlannedEndpoint, ...]

    @classmethod
    def mixed(cls, device_count: int, first_endpoint: int = FIRST_ENDPOINT) -> ScalePlan:
        """``device_count`` devices with consecutive endpoint ids from ``first_endpoint`` on."""
        if device_count < 0:
            raise ValueError("a plan cannot have a negative number of devices")
        devices: list[PlannedDevice] = []
        endpoints: list[PlannedEndpoint] = []
        endpoint = first_endpoint
        for index in range(device_count):
            if index % COMPOSED_EVERY == COMPOSED_EVERY - 1:
                parts = tuple(endpoint + 1 + offset for offset in range(len(COMPOSED_PART_TAGS)))
                devices.append(PlannedDevice(endpoint, COMPOSED_PARENT_TYPE, parts))
                endpoints.append(PlannedEndpoint(endpoint, COMPOSED_PARENT_TYPE))
                endpoints.extend(
                    PlannedEndpoint(part, COMPOSED_PART_TYPE, endpoint, (tag,))
                    for part, tag in zip(parts, COMPOSED_PART_TAGS, strict=True)
                )
                endpoint += 1 + len(parts)
            else:
                device_type = SINGLE_TYPES[index % len(SINGLE_TYPES)]
                devices.append(PlannedDevice(endpoint, device_type))
                endpoints.append(PlannedEndpoint(endpoint, device_type))
                endpoint += 1
        return cls(tuple(devices), tuple(endpoints))

    @property
    def endpoint_ids(self) -> tuple[int, ...]:
        return tuple(planned.endpoint for planned in self.endpoints)

    @property
    def next_endpoint(self) -> int:
        """The first endpoint id behind the plan, free for what a scenario adds at run time."""
        return max(self.endpoint_ids, default=FIRST_ENDPOINT - 1) + 1

    @property
    def singles(self) -> tuple[PlannedDevice, ...]:
        return tuple(device for device in self.devices if not device.composed)

    @property
    def composed(self) -> tuple[PlannedDevice, ...]:
        return tuple(device for device in self.devices if device.composed)

    def planned(self, endpoint: int) -> PlannedEndpoint:
        for planned in self.endpoints:
            if planned.endpoint == endpoint:
                return planned
        raise KeyError(f"endpoint {endpoint} is not part of the plan")

    def spread(self, count: int, exclude: frozenset[int] | set[int] = frozenset()) -> tuple[PlannedEndpoint, ...]:
        """Up to ``count`` endpoints with a probe, evenly spread over the plan, without ``exclude``."""
        candidates = [
            planned for planned in self.endpoints if planned.probe is not None and planned.endpoint not in exclude
        ]
        if count <= 0 or not candidates:
            return ()
        if len(candidates) <= count:
            return tuple(candidates)
        return tuple(candidates[(index * len(candidates)) // count] for index in range(count))

    def apply(self, dut: EngineDut) -> None:
        """Add every endpoint of the plan to the running node, parents before their parts."""
        for planned in self.endpoints:
            dut.add(planned.endpoint, planned.device_type, parent=planned.parent, tags=planned.tags)


def scale_port(env: dict[str, str] | None = None) -> int:
    env = dict(os.environ if env is None else env)
    return int(env.get("INTEROP_SCALE_DUT_PORT") or str(DEFAULT_SCALE_PORT), 0)


def scale_discriminator(env: dict[str, str] | None = None) -> int:
    env = dict(os.environ if env is None else env)
    return int(env.get("INTEROP_SCALE_DISCRIMINATOR") or str(DEFAULT_SCALE_DISCRIMINATOR), 0)


def scale_devices(env: dict[str, str] | None = None) -> int:
    """How many bridged devices the scale node carries (``INTEROP_SCALE_DEVICES``)."""
    env = dict(os.environ if env is None else env)
    count = int(env.get("INTEROP_SCALE_DEVICES") or str(DEFAULT_SCALE_DEVICES), 0)
    if count < 1:
        raise ValueError("INTEROP_SCALE_DEVICES must be at least 1")
    return count


def scale_dut(config: HarnessConfig, state_dir: Path, endpoint_capacity: int) -> DutSpec:
    """The engine example as the scale node: no initial light, a given capacity, heap statistics."""
    if config.engine_dut_binary is None:
        raise ValueError("INTEROP_ENGINE_DUT names the built onoff_node binary; it is not set")
    command: list[str] = [
        str(config.engine_dut_binary),
        "--state-dir",
        str(state_dir),
        "--port",
        str(scale_port()),
        "--discriminator",
        str(scale_discriminator()),
        "--passcode",
        str(config.passcode),
        "--no-initial-device",
        "--endpoint-capacity",
        str(endpoint_capacity),
        "--heap-stats",
    ]
    if config.engine_interface:
        command += ["--interface", config.engine_interface]
    return DutSpec(
        name="engine-scale-node",
        command=tuple(command),
        ready_pattern=ENGINE_READY_PATTERN,
        ready_timeout=config.ready_timeout,
        endpoint=FIRST_ENDPOINT,
        stdin=True,
    )
