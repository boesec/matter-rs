"""The controller probe driver against a scripted stand-in: tags, refusals, events, restart."""

from __future__ import annotations

import logging
import sys
from pathlib import Path

import pytest

from harness.config import CONTROLLER_READY_PATTERN, DutSpec
from harness.controllerprobe import ANNOUNCED, ControllerProbe, ProbeRefusal
from harness.process import HarnessError, HarnessTimeout
from harness.redact import MASK, Redactor

LOGGER = logging.getLogger("interop.selftest")
QR_TEXT = "MT:Y.K90AFN00KA0648G00"

# A stand-in that speaks the probe's protocol. A commissioning is answered only when the next
# command arrives, so that two commands are in progress at once; the light is a counter file
# in the working directory, so that a restart finds the state the last run left.
FAKE_PROBE = """
import sys
from pathlib import Path
state = Path(sys.argv[1])
print('controller_probe: ready fabric=0123456789ABCDEF node=0x00000000000000C1 port=5560', flush=True)
pending = None
for line in sys.stdin:
    tag, _, rest = line.strip().partition(' ')
    words = rest.split()
    if words[0] == 'commission' and words[2] == 'strict':
        print(f'{tag} err attestation-rejected the attestation was rejected: unknown-root', flush=True)
    elif words[0] == 'commission':
        print(f'event CommissioningStep {{ node: NodeId({words[1]}), step: ArmingFailSafe }}', flush=True)
        print(f'log: commissioning with {words[3]}', flush=True)
        pending = tag
    elif words[0] == 'cancel':
        print(f'{tag} ok', flush=True)
        print(f'{pending} err cancelled the commissioning was cancelled', flush=True)
    elif words[0] == 'invoke':
        state.write_text('on' if not state.exists() or state.read_text() == 'off' else 'off')
        print(f'{tag} ok status=0x00', flush=True)
    elif words[0] == 'read' and words[1] == '9':
        print(f'{tag} ok status=0x7F', flush=True)
    elif words[0] == 'read':
        on = state.exists() and state.read_text() == 'on'
        print(f'{tag} ok value=Bool({"true" if on else "false"})', flush=True)
    elif words[0] == 'subscribe' and words[1] == '9':
        print(f'{tag} err unreachable node 0x0000000000000009 cannot be reached', flush=True)
    elif words[0] == 'subscribe':
        node = int(words[1], 0)
        print(f'event Report {{ subscription: SubscriptionId(3), node: NodeId({node}), attributes: '
              '[AttributeReport { path: ConcreteAttributePath { endpoint: EndpointId(1), cluster: '
              'ClusterId(6), attribute: AttributeId(0) }, outcome: Value { value: Bool(false), '
              'data_version: 7 } }], events: [] }', flush=True)
        print(f'event SubscriptionEstablished {{ subscription: SubscriptionId(3), node: NodeId({node}), '
              f'max_interval: {words[5]}s }}', flush=True)
        print(f'{tag} ok subscription=3', flush=True)
    elif words[0] == 'unsubscribe':
        print(f'event NodeAnnounced {{ node: NodeId(5) }}', flush=True)
        print(f'event SubscriptionLost {{ subscription: SubscriptionId({words[1]}), node: NodeId(5), '
              'cause: LivenessTimeout }', flush=True)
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
        name="fake-controller-probe",
        command=(sys.executable, "-u", "-c", FAKE_PROBE, str(tmp_path / "light")),
        ready_pattern=CONTROLLER_READY_PATTERN,
        ready_timeout=30.0,
        endpoint=0,
        stdin=True,
    )
    controller = ControllerProbe(spec, tmp_path, Redactor(), LOGGER).start()
    yield controller
    controller.stop()


def test_answers_are_matched_by_their_tag(probe: ControllerProbe) -> None:
    assert probe.fabric == "0123456789ABCDEF"
    assert probe.read_on_off(1, 1) is False
    probe.toggle(1, 1)
    assert probe.read_on_off(1, 1) is True


def test_a_refusal_carries_kind_and_reason(probe: ControllerProbe) -> None:
    refusal = probe.refusal("commission 5 strict", secret=QR_TEXT)
    assert refusal.kind == "attestation-rejected"
    assert refusal.reason == "the attestation was rejected: unknown-root"
    with pytest.raises(ProbeRefusal) as unknown:
        probe.command("fly 2")
    assert unknown.value.kind == "usage"
    with pytest.raises(HarnessError, match="although it must refuse"):
        probe.refusal("read 1 1 0x0006 0x0000")


def test_a_running_commissioning_is_cancelled_by_a_second_command(probe: ControllerProbe) -> None:
    since = probe.mark()
    pending = probe.begin_commission(5, QR_TEXT, accept_test_attestation=True)
    probe.wait_event(r"^event CommissioningStep \{ node: NodeId\(5\), step: ArmingFailSafe \}", 30.0, since)
    probe.cancel(5)
    with pytest.raises(ProbeRefusal) as cancelled:
        probe.finish(pending)
    assert cancelled.value.kind == "cancelled"


def test_the_pairing_code_reaches_neither_log_nor_message(probe: ControllerProbe, tmp_path: Path) -> None:
    pending = probe.begin_commission(5, QR_TEXT, accept_test_attestation=True)
    probe.cancel(5)
    with pytest.raises(ProbeRefusal) as cancelled:
        probe.finish(pending)
    assert QR_TEXT not in str(cancelled.value)
    assert "commission 5 accept" in str(cancelled.value)
    probe.stop()
    log = (tmp_path / "fake-controller-probe.log").read_text(encoding="utf-8")
    assert QR_TEXT not in log
    assert f"commissioning with {MASK}" in log


def test_a_subscription_is_followed_by_its_events(probe: ControllerProbe) -> None:
    since = probe.mark()
    subscription = probe.subscribe_on_off(5, 1, 30)
    assert subscription == 3
    probe.wait_report(subscription, False, 30.0, since)
    assert probe.wait_established(subscription, 30.0, since) == 30
    with pytest.raises(HarnessTimeout):
        probe.wait_report(subscription, True, 0.2, since)
    assert probe.losses(subscription) == []

    # The stand-in prints an announcement and a loss when it is asked to unsubscribe.
    probe.unsubscribe(subscription)
    probe.wait_event(ANNOUNCED.format(node=5), 30.0, since)
    assert probe.wait_lost(subscription, 30.0, since) == "LivenessTimeout"
    assert len(probe.losses(subscription)) == 1
    assert probe.losses(4) == []

    with pytest.raises(ProbeRefusal) as refused:
        probe.subscribe_on_off(9, 1, 30)
    assert refused.value.kind == "unreachable"


def test_a_value_that_is_no_boolean_is_an_error(probe: ControllerProbe) -> None:
    with pytest.raises(HarnessError, match="status=0x7F"):
        probe.read_on_off(9, 1)


def test_restart_runs_on_the_same_state(probe: ControllerProbe) -> None:
    probe.toggle(1, 1)
    probe.restart()
    assert probe.fabric == "0123456789ABCDEF"
    assert probe.read_on_off(1, 1) is True
    assert not [line for line in probe.process.lines if line.startswith("event")]


def test_a_missing_answer_times_out_with_the_log_tail(probe: ControllerProbe) -> None:
    pending = probe.begin_commission(5, QR_TEXT, accept_test_attestation=True)
    with pytest.raises(HarnessTimeout, match=r"did not print within"):
        probe.finish(pending, 0.5)
