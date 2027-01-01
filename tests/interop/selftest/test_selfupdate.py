"""The stand-in for the update helper, and the version numbers of the images."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from harness.process import HarnessError
from harness.selfupdate import NEXT_VERSION, REFUSED_VERSION, THIS_VERSION, HelperStandIn, software_version


def test_versions_have_the_numbers_of_the_releases() -> None:
    assert software_version("0.0.0") == 1
    assert software_version("0.5.0") == 5_001
    assert software_version(NEXT_VERSION) == 1_000_001
    assert software_version("1.2.3") == 1_002_004


def test_the_versions_of_the_scenarios_are_in_order() -> None:
    """A release that reaches one of them needs later ones here and in the workflow."""
    this, refused, following = map(software_version, (THIS_VERSION, REFUSED_VERSION, NEXT_VERSION))
    assert this < refused < following


def test_the_stand_in_takes_an_image_and_says_how_it_ended(tmp_path: Path) -> None:
    helper = HelperStandIn(tmp_path / "helper", tmp_path / "state", ("0123456789abcdef",))

    def status() -> dict[str, object]:
        return json.loads(helper.status_file.read_text(encoding="utf-8"))

    assert (status()["enabled"], status()["keys"]) == (True, ["0123456789abcdef"])
    assert status()["offers"] == str(tmp_path / "state" / "self-update")
    with pytest.raises(HarnessError, match="no image was handed over"):
        helper.take(NEXT_VERSION, 0.0)

    helper.spool.mkdir(parents=True)
    (helper.spool / "offer.ota").write_bytes(b"image")
    assert helper.handed_over()
    assert helper.take(NEXT_VERSION, 1.0) == b"image"
    assert not helper.handed_over()
    assert (status()["phase"], status()["target"]) == ("installing", NEXT_VERSION)

    helper.ends("rolled back", NEXT_VERSION, "did not start")
    ended = status()
    assert "phase" not in ended and "nonce" not in ended
    assert ended["failed"] == [NEXT_VERSION]
    assert ended["installed"] == THIS_VERSION
