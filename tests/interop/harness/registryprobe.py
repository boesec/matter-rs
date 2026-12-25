"""The controller's node registry as the party under test, driven through its probe.

``registry_probe`` (an example of the service package) starts a node with the controller on
it, loads the registry of commissioned nodes from its state directory and takes one command per
line, like ``controller_probe``: each with a tag, answered ``<tag> ok [<result>]`` or
``<tag> err <kind> <reason>``. The registry keeps every node subscribed by itself; what it
learns is printed as ``event ...`` lines that name nodes, endpoints and paths, never a value.
:class:`RegistryProbe` adds the registry's commands to the tag handling, the event waiting and
the restart of :class:`~harness.controllerprobe.ControllerProbe`. The protocol itself is
documented in the probe's source (``crates/matter-rs/examples``).
"""

from __future__ import annotations

import re
from dataclasses import dataclass

from harness.controllerprobe import (
    COMMISSION_TIMEOUT,
    DEFAULT_COMMAND_TIMEOUT,
    ON_OFF_ATTRIBUTE,
    ON_OFF_CLUSTER,
    SUCCESS,
    TOGGLE_COMMAND,
    ControllerProbe,
    ProbeRefusal,
)
from harness.process import HarnessError

CURRENT = "current"
LAST_KNOWN = "last-known"
SUBSCRIBED = "subscribed"
# The states of a node whose subscription is not established: its values are last known.
NOT_SUBSCRIBED = ("subscribing", "unreachable")
# Telling a device that does not answer to drop the fabric ends with the engine's timeouts for
# the request and for a new session.
REMOVE_TIMEOUT = 180.0
STATE = r"^event state node={node} state=(?P<state>{state})$"
STRUCTURE = r"^event structure node={node} added=(?P<added>\S+) removed=(?P<removed>\S+) changed=(?P<changed>\S+)$"
VALUES = r"^event values node={node} paths=(?P<paths>\S+)$"


def parse_fields(result: str, last: str | None = None) -> dict[str, str]:
    """The ``key=value`` words of an answer. ``last`` names a key whose value is the rest of
    the line, spaces included."""
    rest = None
    if last is not None:
        result, separator, rest = result.partition(f"{last}=")
        if not separator:
            raise HarnessError(f"the answer has no {last}=: {result!r}")
    fields: dict[str, str] = {}
    for word in result.split():
        key, separator, value = word.partition("=")
        if not separator:
            raise HarnessError(f"the answer has a word that is no key=value: {word!r}")
        fields[key] = value
    if last is not None and rest is not None:
        fields[last] = rest
    return fields


def parse_ids(text: str) -> list[int]:
    """A list of ids as the probe prints it: ``none``, or decimal and ``0x`` numbers with commas."""
    return [] if text == "none" else [int(item, 0) for item in text.split(",")]


def path(endpoint: int, cluster: int, attribute: int) -> str:
    """An attribute path as the probe prints it in its events."""
    return f"{endpoint}/0x{cluster:04X}/0x{attribute:04X}"


@dataclass(frozen=True)
class NodeInfo:
    """What the registry says about one node."""

    state: str
    freshness: str
    # The handle of the node's subscription at the subscription manager; ``None`` without one.
    handle: int | None
    endpoints: tuple[int, ...]
    attributes: int
    watermark: int | None
    label: str | None


@dataclass(frozen=True)
class EndpointInfo:
    """The structure of one endpoint as the registry holds it."""

    device_types: tuple[int, ...]
    parts: tuple[int, ...]
    clusters: tuple[int, ...]


@dataclass(frozen=True)
class Held:
    """A value the registry holds, in Rust's debug form, and whether it is current."""

    value: str
    freshness: str


def _optional(text: str) -> int | None:
    return None if text == "none" else int(text, 0)


def parse_node(result: str) -> NodeInfo:
    fields = parse_fields(result, last="label")
    return NodeInfo(
        state=fields["state"],
        freshness=fields["freshness"],
        handle=_optional(fields["handle"]),
        endpoints=tuple(parse_ids(fields["endpoints"])),
        attributes=int(fields["attributes"]),
        watermark=_optional(fields["watermark"]),
        label=None if fields["label"] == "none" else fields["label"],
    )


def parse_nodes(result: str) -> dict[int, tuple[str, str]]:
    """The answer to ``nodes``: state and freshness by node id."""
    fields = parse_fields(result)
    nodes: dict[int, tuple[str, str]] = {}
    if fields["nodes"] != "none":
        for entry in fields["nodes"].split(","):
            node, state, freshness = entry.split(":")
            nodes[int(node)] = (state, freshness)
    if len(nodes) != int(fields["count"]):
        raise HarnessError(f"the answer counts {fields['count']} nodes and lists {len(nodes)}: {result!r}")
    return nodes


def parse_held(result: str) -> Held:
    """The answer to ``get``. The value comes first and may contain spaces."""
    match = re.fullmatch(r"value=(?P<value>.*) freshness=(?P<freshness>\S+) version=\S+", result)
    if match is None:
        raise HarnessError(f"the registry answered a get with {result!r}")
    return Held(match.group("value"), match.group("freshness"))


class RegistryProbe(ControllerProbe):
    """A running ``registry_probe`` with its line protocol."""

    @property
    def loaded_nodes(self) -> int:
        """How many nodes the registry had loaded when it printed its ready line."""
        if self.ready is None:
            raise HarnessError("the registry probe is not running")
        return int(self.ready.group("nodes"))

    def commission(self, code: str, *, accept_test_attestation: bool = True) -> int:  # type: ignore[override]
        """Commission the device with the pairing ``code``; returns the node id the registry gave it."""
        policy = "accept" if accept_test_attestation else "strict"
        result = self.finish(self.begin(f"commission {policy}", secret=code), COMMISSION_TIMEOUT)
        return int(parse_fields(result)["node"])

    def nodes(self) -> dict[int, tuple[str, str]]:
        return parse_nodes(self.command("nodes"))

    def node(self, node: int) -> NodeInfo:
        return parse_node(self.command(f"node {node}"))

    def endpoint(self, node: int, endpoint: int) -> EndpointInfo | None:
        """The structure of an endpoint; ``None`` when the registry has no such endpoint."""
        try:
            fields = parse_fields(self.command(f"endpoint {node} {endpoint}"))
        except ProbeRefusal as refusal:
            if refusal.kind == "absent":
                return None
            raise
        return EndpointInfo(
            device_types=tuple(parse_ids(fields["types"])),
            parts=tuple(parse_ids(fields["parts"])),
            clusters=tuple(parse_ids(fields["clusters"])),
        )

    def get(self, node: int, endpoint: int, cluster: int, attribute: int) -> Held | None:
        """What the registry holds for the attribute, without asking the device; ``None`` for nothing."""
        try:
            return parse_held(self.command(f"get {node} {endpoint} 0x{cluster:04X} 0x{attribute:04X}"))
        except ProbeRefusal as refusal:
            if refusal.kind == "absent":
                return None
            raise

    def held_on_off(self, node: int, endpoint: int) -> tuple[bool, str]:
        """``OnOff`` of the endpoint as the registry holds it, and its freshness."""
        held = self.get(node, endpoint, ON_OFF_CLUSTER, ON_OFF_ATTRIBUTE)
        if held is None or held.value not in ("Bool(true)", "Bool(false)"):
            raise HarnessError(f"the registry holds {held!r} for OnOff of node {node}, endpoint {endpoint}")
        return held.value == "Bool(true)", held.freshness

    def toggle(self, node: int, endpoint: int, timeout: float = DEFAULT_COMMAND_TIMEOUT) -> None:
        """Invoke ``Toggle`` on the endpoint; the device must answer with success."""
        result = self.command(f"invoke {node} {endpoint} 0x{ON_OFF_CLUSTER:04X} 0x{TOGGLE_COMMAND:02X}", timeout)
        if result != SUCCESS:
            raise HarnessError(f"Toggle on node {node}, endpoint {endpoint} was answered {result!r}")

    def remove(self, node: int, timeout: float = REMOVE_TIMEOUT) -> dict[str, str]:
        """Remove the node; the answer says whether the fabric is gone from the device
        (``fabric`` is ``removed`` or ``may-remain``, then with a ``reason``)."""
        result = self.command(f"remove {node}", timeout)
        return parse_fields(result, last="reason" if " reason=" in result else None)

    def flush(self) -> None:
        self.command("flush")

    def wait_state(self, node: int, state: str | tuple[str, ...], timeout: float, since: int = 0) -> str:
        """Wait for the node to reach ``state`` (or one of several); returns the state it reached."""
        states = (state,) if isinstance(state, str) else state
        pattern = STATE.format(node=node, state="|".join(re.escape(name) for name in states))
        return self.wait_event(pattern, timeout, since).group("state")

    def wait_structure(self, node: int, timeout: float, since: int = 0) -> dict[str, list[int]]:
        """Wait for a change of the node's structure; returns the endpoints it names."""
        match = self.wait_event(STRUCTURE.format(node=node), timeout, since)
        return {kind: parse_ids(match.group(kind)) for kind in ("added", "removed", "changed")}

    def wait_value(
        self, node: int, endpoint: int, cluster: int, attribute: int, timeout: float, since: int = 0
    ) -> None:
        """Wait for the registry to say that the attribute changed."""
        wanted = re.escape(path(endpoint, cluster, attribute))
        self.wait_event(rf"^event values node={node} paths=(?:\S+,)?{wanted}(?:,\S+)?$", timeout, since)

    def state_changes(self, node: int, since: int = 0) -> list[str]:
        """Every state the node was reported in since ``since``, in order."""
        pattern = re.compile(STATE.format(node=node, state=r"\S+"))
        matches = (pattern.search(line) for line in self._running().lines[since:])
        return [match.group("state") for match in matches if match]
