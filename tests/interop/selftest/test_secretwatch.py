"""The watch for secrets a service prints: registered ones, onboarding payloads, and pairing
codes the service made itself, which the harness learns only afterwards."""

from __future__ import annotations

from harness.controllerservice import SecretWatch, window_codes
from harness.redact import MASK, Redactor


def test_registered_secrets_and_payloads_are_noted_by_line() -> None:
    watch = SecretWatch(Redactor(["token-1234"]))
    assert watch.redact("node 2 subscribed") == "node 2 subscribed"
    assert watch.redact("authorised with token-1234") == f"authorised with {MASK}"
    assert watch.redact("QR MT:Y.K9042C00KA0648G00") == f"QR {MASK}"
    assert (watch.lines, watch.secret_lines) == (3, [2, 3])


def test_a_code_printed_before_it_was_known_is_found_afterwards() -> None:
    watch = SecretWatch(Redactor())
    # The redactor masks the shape; the watch remembers that it was this number.
    assert watch.redact("window opened with 21987604431") == f"window opened with {MASK}"
    watch.redact("an id that looks like a code: 10000000001")
    assert watch.secret_lines == [], "a number of the shape of a code is not a secret by itself"
    assert watch.printed("21987604431")
    assert not watch.printed("34970112332")
    # Only whole numbers of that shape count.
    assert not watch.printed("2198760443")


def test_only_the_answer_to_an_opened_window_carries_codes() -> None:
    answer = {"node": 2, "manual_code": "21987604431", "qr_text": "MT:W0GU2OTB00KA0648G00", "minutes": 15}
    assert window_codes(answer) == ["21987604431", "MT:W0GU2OTB00KA0648G00"]
    assert window_codes({"node": 2, "closed": True}) == []
    assert window_codes({"manual_code": 5}) == []
    assert window_codes(["21987604431"]) == []
    assert window_codes(None) == []
