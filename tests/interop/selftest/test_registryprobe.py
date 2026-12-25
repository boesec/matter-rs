"""The registry probe driver: its answers parsed, and the commands against a scripted stand-in."""

from __future__ import annotations

import logging
import sys
from pathlib import Path

import pytest

from harness.config import REGISTRY_READY_PATTERN, DutSpec
from harness.controllerprobe import ProbeRefusal
from harness.process import HarnessError, HarnessTimeout
from harness.redact import MASK, Redactor
from harness.registryprobe import (
    CURRENT,
    LAST_KNOWN,
    NOT_SUBSCRIBED,
    SUBSCRIBED,
    EndpointInfo,
    Held,
    NodeInfo,
    RegistryProbe,
    parse_fields,
    parse_held,
    parse_ids,
    parse_node,
    parse_nodes,
    path,
)

LOGGER = logging.getLogger("interop.selftest")
CODE = "3497-011-2332"

# A stand-in that speaks the probe's protocol for one node, 7, with a light on endpoint 1. The
# node is last known until its light was toggled once; a removal is answered after its events.
FAKE_PROBE = """
import sys
print('registry_probe: ready fabric=0123456789ABCDEF node=0x00000000000000C1 port=5561 nodes=1 problems=0', flush=True)
on, current, known = False, False, True
for line in sys.stdin:
    tag, _, rest = line.strip().partition(' ')
    words = rest.split()
    fresh = 'current' if current else 'last-known'
    if words[0] == 'commission':
        print(f'log: commissioning with {words[2]}', flush=True)
        print(f'{tag} ok node=8 vendor=65521 product=32770', flush=True)
    elif words[0] == 'nodes':
        listed = f'7:{"subscribed" if current else "subscribing"}:{fresh}' if known else 'none'
        print(f'{tag} ok count={1 if known else 0} nodes={listed}', flush=True)
    elif words[0] in ('node', 'endpoint', 'get', 'remove') and (words[1] != '7' or not known):
        print(f'{tag} err unknown-node the registry has no node {words[1]}', flush=True)
    elif words[0] == 'node':
        print(f'{tag} ok state={"subscribed" if current else "subscribing"} freshness={fresh} handle=1 '
              'endpoints=0,1 attributes=141 watermark=none label=the hall light', flush=True)
    elif words[0] == 'endpoint' and words[2] == '1':
        print(f'{tag} ok types=0x0100 parts=none clusters=0x0006,0x001D', flush=True)
    elif words[0] == 'endpoint':
        print(f'{tag} err absent node 7 has no endpoint {words[2]}', flush=True)
    elif words[0] == 'get' and words[2] == '1':
        print(f'{tag} ok value=Bool({"true" if on else "false"}) freshness={fresh} version=12', flush=True)
    elif words[0] == 'get':
        print(f'{tag} err absent the registry has no value for the attribute', flush=True)
    elif words[0] == 'invoke':
        on, current = not on, True
        print(f'{tag} ok status=0x00', flush=True)
        print('event state node=7 state=subscribed', flush=True)
        print('event structure node=7 added=1 removed=none changed=0', flush=True)
        print('event values node=7 paths=0/0x0028/0x0005,1/0x0006/0x0000,1/0x0006/0x4000', flush=True)
    elif words[0] == 'remove':
        known = False
        print('event state node=7 state=removing', flush=True)
        print('event removed node=7 fabric=may-remain', flush=True)
        print(f'{tag} ok fabric=may-remain reason=node 0x0000000000000007 cannot be reached', flush=True)
    elif words[0] == 'flush':
        print(f'{tag} ok', flush=True)
    elif words[0] == 'quit':
        print(f'{tag} ok', flush=True)
        break
    else:
        print(f'{tag} err usage unknown command {words[0]}', flush=True)
"""


@pytest.fixture
def probe(tmp_path: Path):
    spec = DutSpec(
        name="fake-registry-probe",
        command=(sys.executable, "-u", "-c", FAKE_PROBE),
        ready_pattern=REGISTRY_READY_PATTERN,
        ready_timeout=30.0,
        endpoint=0,
        stdin=True,
    )
    registry = RegistryProbe(spec, tmp_path, Redactor([CODE]), LOGGER).start()
    yield registry
    registry.stop()


def test_answers_are_split_into_fields() -> None:
    assert parse_fields("node=8 vendor=65521") == {"node": "8", "vendor": "65521"}
    assert parse_fields("fabric=may-remain reason=node 7 cannot be reached", last="reason") == {
        "fabric": "may-remain",
        "reason": "node 7 cannot be reached",
    }
    with pytest.raises(HarnessError):
        parse_fields("fabric=removed", last="reason")
    with pytest.raises(HarnessError):
        parse_fields("node=8 loose")
    assert parse_ids("none") == []
    assert parse_ids("0,0x001D,7") == [0, 0x1D, 7]
    assert path(1, 6, 0) == "1/0x0006/0x0000"


def test_a_node_and_the_list_of_nodes_are_parsed() -> None:
    line = "state=unreachable freshness=last-known handle=none endpoints=none attributes=0 watermark=41 label=none"
    assert parse_node(line) == NodeInfo("unreachable", LAST_KNOWN, None, (), 0, 41, None)
    labelled = parse_node(
        "state=subscribed freshness=current handle=3 endpoints=0,1 attributes=141 watermark=none label=a b=c"
    )
    assert labelled == NodeInfo(SUBSCRIBED, CURRENT, 3, (0, 1), 141, None, "a b=c")
    assert parse_nodes("count=0 nodes=none") == {}
    assert parse_nodes("count=2 nodes=1:subscribed:current,2:over-capacity:last-known") == {
        1: (SUBSCRIBED, CURRENT),
        2: ("over-capacity", LAST_KNOWN),
    }
    with pytest.raises(HarnessError, match="counts 2"):
        parse_nodes("count=2 nodes=1:subscribed:current")


def test_a_held_value_may_contain_spaces() -> None:
    assert parse_held('value=Utf8("freshness=x y") freshness=last-known version=none') == Held(
        'Utf8("freshness=x y")', LAST_KNOWN
    )
    with pytest.raises(HarnessError):
        parse_held("status=0x86")


def test_the_registry_is_read_and_followed(probe: RegistryProbe) -> None:
    assert probe.loaded_nodes == 1
    assert probe.nodes() == {7: ("subscribing", LAST_KNOWN)}
    info = probe.node(7)
    assert (info.state in NOT_SUBSCRIBED, info.handle, info.label) == (True, 1, "the hall light")
    assert probe.endpoint(7, 1) == EndpointInfo((0x100,), (), (6, 0x1D))
    assert probe.endpoint(7, 9) is None
    assert probe.held_on_off(7, 1) == (False, LAST_KNOWN)
    assert probe.get(7, 2, 6, 0) is None

    since = probe.mark()
    probe.toggle(7, 1)
    assert probe.wait_state(7, SUBSCRIBED, 30.0, since) == SUBSCRIBED
    assert probe.wait_structure(7, 30.0, since) == {"added": [1], "removed": [], "changed": [0]}
    probe.wait_value(7, 1, 6, 0, 30.0, since)
    probe.wait_value(7, 0, 0x28, 5, 30.0, since)
    with pytest.raises(HarnessTimeout):
        probe.wait_value(7, 1, 6, 1, 0.2, since)
    assert probe.held_on_off(7, 1) == (True, CURRENT)
    assert probe.state_changes(7, since) == [SUBSCRIBED]
    probe.flush()


def test_a_removal_says_what_became_of_the_fabric(probe: RegistryProbe) -> None:
    assert probe.remove(7) == {"fabric": "may-remain", "reason": "node 0x0000000000000007 cannot be reached"}
    assert probe.nodes() == {}
    with pytest.raises(ProbeRefusal) as unknown:
        probe.node(7)
    assert unknown.value.kind == "unknown-node"


def test_a_commissioning_returns_the_node_and_hides_the_code(probe: RegistryProbe, tmp_path: Path) -> None:
    assert probe.commission(CODE) == 8
    probe.stop()
    log = (tmp_path / "fake-registry-probe.log").read_text(encoding="utf-8")
    assert CODE not in log
    assert f"commissioning with {MASK}" in log
