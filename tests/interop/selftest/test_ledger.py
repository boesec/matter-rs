"""The stand-in ledger must answer in the shape the ledger answers, and record what was asked."""

from __future__ import annotations

import base64
import hashlib
import json
import socket
import urllib.error
import urllib.request

import pytest

from harness.ledger import StandInLedger
from harness.otaimage import OtaImage, pattern


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


@pytest.fixture
def ledger():
    running = StandInLedger(free_port()).start()
    yield running
    running.stop()


def get(ledger: StandInLedger, path: str) -> bytes:
    with urllib.request.urlopen(f"{ledger.url}{path}", timeout=10) as response:
        return response.read()


def test_a_product_without_an_entry_is_not_found(ledger: StandInLedger) -> None:
    with pytest.raises(urllib.error.HTTPError) as refused:
        get(ledger, "/dcl/model/versions/65521/32772")

    assert refused.value.code == 404
    assert ledger.asked() == ["/dcl/model/versions/65521/32772"]


def test_an_entered_version_is_listed_with_its_file(ledger: StandInLedger) -> None:
    images = [
        OtaImage(vendor_id=0xFFF1, product_id=0x8004, software_version=version, payload=pattern(100 + version))
        for version in (3, 2)
    ]
    paths = [ledger.enter(image) for image in images]

    listed = json.loads(get(ledger, "/dcl/model/versions/65521/32772"))
    assert listed == {"modelVersions": {"vid": 65521, "pid": 32772, "softwareVersions": [2, 3]}}
    record = json.loads(get(ledger, "/dcl/model/versions/65521/32772/3"))["modelVersion"]
    file = images[0].build()
    assert record["softwareVersion"] == 3
    assert record["softwareVersionValid"] is True
    assert record["otaUrl"] == f"{ledger.url}{paths[0]}"
    # A string, as the ledger writes it.
    assert record["otaFileSize"] == str(len(file))
    assert base64.b64decode(record["otaChecksum"]) == hashlib.sha256(file).digest()
    assert record["otaChecksumType"] == 1
    assert (record["minApplicableSoftwareVersion"], record["maxApplicableSoftwareVersion"]) == (0, 2)
    assert get(ledger, paths[0]) == file
    assert ledger.asked().count(paths[0]) == 1
