"""The parsing and the lookup of bridged devices, against chip-tool output as recorded."""

from __future__ import annotations

import pytest

from harness.devices import BridgedDevices, is_plain_id, parse_string_attribute, parse_tag_labels
from harness.process import HarnessError

UNIQUE_ID_OUTPUT = [
    "[1700000000.000] [1:1] CHIP:TOO: Endpoint: 2 Cluster: 0x0000_0039 Attribute 0x0000_0012 DataVersion: 1",
    '[1700000000.000] [1:1] CHIP:TOO:   UniqueID: "wall-remote"',
]
TAG_LIST_OUTPUT = [
    "[1700000000.000] [1:1] CHIP:TOO: Endpoint: 7 Cluster: 0x0000_001D Attribute 0x0000_0004 DataVersion: 1",
    "[1700000000.000] [1:1] CHIP:TOO:   TagList: 1 entries",
    "[1700000000.000] [1:1] CHIP:TOO:     [1]: {",
    "[1700000000.000] [1:1] CHIP:TOO:       MfgCode: null",
    "[1700000000.000] [1:1] CHIP:TOO:       NamespaceID: 7",
    "[1700000000.000] [1:1] CHIP:TOO:       Tag: 1",
    '[1700000000.000] [1:1] CHIP:TOO:       Label: "2"',
    "[1700000000.000] [1:1] CHIP:TOO:      }",
]


def test_unique_id_is_read_with_or_without_quotes() -> None:
    assert parse_string_attribute(UNIQUE_ID_OUTPUT, "UniqueID") == "wall-remote"
    assert parse_string_attribute(["UniqueID: lamp"], "UniqueID") == "lamp"


def test_unique_id_is_missing_from_a_failure() -> None:
    failure = ["CHIP:TOO: Response Failure: IM Error 0x00000581: General error: 0x81 (UNSUPPORTED_CLUSTER)"]
    assert parse_string_attribute(failure, "UniqueID") is None


def test_tag_labels_are_read_in_order() -> None:
    assert parse_tag_labels(TAG_LIST_OUTPUT) == ["2"]
    assert parse_tag_labels(TAG_LIST_OUTPUT[:6]) == []


def test_plain_ids() -> None:
    assert is_plain_id("wall-remote") and is_plain_id("a.b_c:d-1")
    assert not is_plain_id("living room") and not is_plain_id("x" * 33)


class FakeProcess:
    def __init__(self, lines: list[str]) -> None:
        self.lines = lines


class FakeTool:
    """A node with a lamp at 5, a remote at 3 with parts at 4 and 6, and an aggregator listing all."""

    def __init__(self) -> None:
        self.reads: list[tuple[str, int]] = []

    def read_parts_list(self, node_id: int, endpoint: int) -> list[int]:
        return {1: [3, 4, 5, 6], 3: [4, 6]}.get(endpoint, [])

    def read(self, cluster: str, attribute: str, node_id: int, endpoint: int, *, expect_success: bool = True):
        self.reads.append((attribute, endpoint))
        ids = {3: "wall-remote", 5: "lamp"}
        if attribute == "unique-id":
            return FakeProcess([f'UniqueID: "{ids[endpoint]}"'] if endpoint in ids else ["Response Failure: ..."])
        return FakeProcess([f'Label: "{ {4: 1, 6: 2}[endpoint] }"'])


def test_endpoints_are_found_by_id_and_cached() -> None:
    tool = FakeTool()
    devices = BridgedDevices(tool, 31)  # type: ignore[arg-type]
    assert devices.endpoint("lamp") == 5
    assert devices.endpoint("wall-remote") == 3
    assert devices.endpoint("wall-remote", "2") == 6
    assert devices.endpoint("wall-remote", "1") == 4
    reads = len(tool.reads)
    assert devices.endpoint("lamp") == 5 and devices.endpoint("wall-remote", "2") == 6
    assert len(tool.reads) == reads, "a cached lookup reads again"


def test_unknown_device_and_part_are_errors() -> None:
    devices = BridgedDevices(FakeTool(), 31)  # type: ignore[arg-type]
    with pytest.raises(HarnessError, match="no bridged device 'nope'"):
        devices.endpoint("nope")
    with pytest.raises(HarnessError, match="no part labelled '9'"):
        devices.endpoint("wall-remote", "9")
