"""Find a bridged device's endpoint by the id it has in the service configuration.

The bridge hands out endpoint numbers in the order of the device ids, so a number written into a
scenario breaks the moment a device is added before it. What stays is the device id: the bridge
serves it as the ``UniqueID`` of the Bridged Device Basic Information cluster on the device's
top endpoint (the id itself when it is at most 32 characters of letters, digits and ``-_.:``,
which every id of the scenarios is).

:class:`BridgedDevices` reads the aggregator's ``PartsList``, the ``UniqueID`` of every part
that has one, and caches the answer for one commissioned node. The parts of a composed device
carry no such cluster: they are the children of the device's top endpoint, found by the label
of their semantic tag (the ``Label`` of their Descriptor ``TagList``).
"""

from __future__ import annotations

import re
from collections.abc import Iterable

from harness.chiptool import ChipTool
from harness.process import HarnessError

AGGREGATOR = 1
# The longest UniqueID the cluster allows and the characters the bridge keeps in it unchanged.
MAX_UNIQUE_ID = 32
PLAIN_ID = re.compile(r"[A-Za-z0-9_.:-]+")
# chip-tool prints a string attribute as `UniqueID: "lamp"`; the quotes are optional here.
_STRING = r':\s*"?(.*?)"?\s*$'
_TAG_LABEL = re.compile(r"\bLabel" + _STRING)


def parse_string_attribute(lines: Iterable[str], label: str) -> str | None:
    """The value of the string attribute ``label`` in chip-tool's output, or ``None`` without one."""
    pattern = re.compile(rf"\b{re.escape(label)}{_STRING}")
    for line in lines:
        match = pattern.search(line)
        if match:
            return match.group(1)
    return None


def parse_tag_labels(lines: Iterable[str]) -> list[str]:
    """The ``Label`` of every tag in a ``TagList`` read, in order; a tag without a label is left out."""
    return [match.group(1) for line in lines if (match := _TAG_LABEL.search(line))]


def is_plain_id(device_id: str) -> bool:
    """Whether the bridge serves ``device_id`` unchanged as the ``UniqueID``."""
    return len(device_id) <= MAX_UNIQUE_ID and PLAIN_ID.fullmatch(device_id) is not None


class BridgedDevices:
    """The endpoints of the bridged devices of one commissioned node, looked up by device id."""

    def __init__(self, tool: ChipTool, node_id: int, aggregator: int = AGGREGATOR) -> None:
        self._tool = tool
        self._node = node_id
        self._aggregator = aggregator
        self._by_id: dict[str, int] | None = None
        self._parts: dict[tuple[int, str], int] = {}

    def endpoint(self, device_id: str, part: str | None = None) -> int:
        """The endpoint of device ``device_id``; with ``part``, of its part with that label."""
        if not is_plain_id(device_id):
            raise HarnessError(f"device id {device_id!r} is not served as the UniqueID unchanged")
        top = self._ids().get(device_id)
        if top is None:
            raise HarnessError(f"no bridged device {device_id!r}; the node has {sorted(self._ids())}")
        if part is None:
            return top
        found = self._part(top, part)
        if found is None:
            raise HarnessError(f"device {device_id!r} has no part labelled {part!r}")
        return found

    def _ids(self) -> dict[str, int]:
        if self._by_id is None:
            self._by_id = {}
            for endpoint in self._tool.read_parts_list(self._node, self._aggregator):
                unique_id = self._read_unique_id(endpoint)
                if unique_id is not None:
                    self._by_id[unique_id] = endpoint
        return self._by_id

    def _read_unique_id(self, endpoint: int) -> str | None:
        # The children of a composed device have no such cluster; chip-tool then reports a failure.
        process = self._tool.read(
            "bridgeddevicebasicinformation", "unique-id", self._node, endpoint, expect_success=False
        )
        return parse_string_attribute(process.lines, "UniqueID")

    def _part(self, top: int, label: str) -> int | None:
        key = (top, label)
        if key not in self._parts:
            for child in self._tool.read_parts_list(self._node, top):
                process = self._tool.read("descriptor", "tag-list", self._node, child, expect_success=False)
                for found in parse_tag_labels(process.lines):
                    self._parts[(top, found)] = child
        return self._parts.get(key)
