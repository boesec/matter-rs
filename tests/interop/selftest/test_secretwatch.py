"""The watch for secrets a service prints: registered ones, onboarding payloads, and pairing
codes the service made itself, which the harness learns only afterwards."""

from __future__ import annotations

import logging
from pathlib import Path

import pytest

from harness.config import HarnessConfig
from harness.controllerservice import (
    ControllerService,
    ControllerSettings,
    SecretWatch,
    lent_radio_secrets,
    window_codes,
)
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


def test_a_secret_among_the_arguments_of_a_command_is_not_logged(
    tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    logs = tmp_path / "logs"
    logs.mkdir()
    # `echo` stands in for the program: it also answers with its arguments.
    service = ControllerService(
        Path("/bin/echo"),
        HarnessConfig.from_env({}),
        tmp_path / "work",
        logs,
        Redactor(["name-of-a-network"]),
        logging.getLogger("selftest"),
        ControllerSettings(),
    )
    with caplog.at_level(logging.INFO, logger="selftest"):
        service.nodes("commission", "--wifi-ssid", "name-of-a-network")
        service.start_nodes("commission", "--wifi-ssid", "name-of-a-network").communicate(timeout=30)
    written = (logs / "controller-service-nodes.log").read_text(encoding="utf-8")
    assert f"$ nodes commission --wifi-ssid {MASK}\n" in written
    assert "name-of-a-network" not in written + caplog.text
    assert caplog.text.count(MASK) == 2


def test_the_secret_of_an_opened_way_in_for_lent_radios_is_found_in_its_answer() -> None:
    answer = {"url": None, "path": "/api/v1/controller/bluetooth/proxy/the-secret-of-it", "minutes": 15}

    assert lent_radio_secrets(answer) == ["the-secret-of-it"]
    # The path alone is no secret, and neither is the path of anything else.
    assert lent_radio_secrets({"path": "/api/v1/controller/bluetooth/proxy/"}) == []
    assert lent_radio_secrets({"path": "/api/v1/controller/nodes/the-secret-of-it"}) == []
    assert lent_radio_secrets({"path": 5}) == []
    assert lent_radio_secrets(None) == []
