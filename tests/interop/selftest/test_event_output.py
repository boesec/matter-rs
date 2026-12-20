"""The reader for the events in chip-tool's output."""

from __future__ import annotations

from harness.chiptool import EventRecord, parse_events

PREFIX = "[1766220000.123] [17:17] [TOO] "

# Two events of the Switch cluster as chip-tool logs them, between other lines of a read.
OUTPUT = """
ReportDataMessage = {
Endpoint: 4 Cluster: 0x0000_003B Event 0x0000_0001
  Event number: 65541
  Priority: Info
  Timestamp: 1766220000123
  InitialPress: {
    NewPosition: 1
   }
Endpoint: 6 Cluster: 0x0000_003B Event 0x0000_0006
  Event number: 65543
  Priority: Info
  Timestamp: 1766220000456
  MultiPressComplete: {
    PreviousPosition: 1
    TotalNumberOfPressesCounted: 3
   }
Refresh LivenessCheckTime for 30000 milliseconds: 7
"""


def lines() -> list[str]:
    return [PREFIX + line for line in OUTPUT.strip().splitlines()]


def test_events_are_read_with_their_fields() -> None:
    assert parse_events(lines()) == [
        EventRecord(4, 0x3B, 1, 65541, (("NewPosition", 1),)),
        EventRecord(6, 0x3B, 6, 65543, (("PreviousPosition", 1), ("TotalNumberOfPressesCounted", 3))),
    ]


def test_a_field_is_looked_up_by_name() -> None:
    last = parse_events(lines())[-1]
    assert last.field("TotalNumberOfPressesCounted") == 3
    assert last.field("NewPosition") is None


def test_lines_outside_an_event_are_no_fields() -> None:
    # The timestamp and the line after the structure are numbers too, but belong to no structure.
    for record in parse_events(lines()):
        assert all(name not in ("Timestamp", "milliseconds") for name, _ in record.fields)


def test_output_without_events_and_cut_off_events_give_nothing() -> None:
    assert parse_events([]) == []
    assert parse_events(["Endpoint: 4 Cluster: 0x0000_003B Attribute 0x0000_0001", "  CurrentPosition: 1"]) == []
    assert parse_events(lines()[:2]) == []
