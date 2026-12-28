"""The pins of the Matter device of the Thread scenario, and what its workflow runs on.

The scenario itself (``thread-radio/run.sh --device``) is no part of this harness: it takes a
build of connectedhomeip and runs in a workflow of its own. What can be checked without that
build is here: the device is built from the state of connectedhomeip the harness is pinned to,
in an image pinned by digest, with the Bluetooth mock the harness pins, and the workflow runs
weekly, by hand and for changes of the paths it names, not for every push.
"""

from __future__ import annotations

import re
import shutil
import subprocess

import pytest
import yaml

from harness.config import INTEROP_ROOT, load_images

SCENARIO = INTEROP_ROOT / "thread-radio"
WORKFLOWS = INTEROP_ROOT.parent.parent / ".github" / "workflows"
PINNED_IMAGE = re.compile(r"^[a-z0-9./-]+@sha256:[0-9a-f]{64}$")


def pins() -> dict[str, str]:
    """The assignments of ``chip-device/pin.env``."""
    found = {}
    for line in (SCENARIO / "chip-device" / "pin.env").read_text(encoding="utf-8").splitlines():
        if line and not line.startswith("#"):
            name, _, value = line.partition("=")
            found[name] = value
    return found


def triggers(workflow: str) -> dict:
    """The ``on`` table of a workflow. YAML reads the bare key ``on`` as the boolean."""
    loaded = yaml.safe_load((WORKFLOWS / workflow).read_text(encoding="utf-8"))
    return loaded[True] if True in loaded else loaded["on"]


def test_the_device_is_built_from_the_commit_the_harness_is_pinned_to() -> None:
    assert pins()["CHIP_COMMIT"] == load_images()["chip"].commit


def test_the_build_image_is_pinned_by_digest() -> None:
    assert PINNED_IMAGE.match(pins()["CHIP_BUILD_IMAGE"]), pins()["CHIP_BUILD_IMAGE"]


def test_the_device_has_a_thread_radio_and_no_wifi() -> None:
    target = pins()["CHIP_TARGET"]
    assert "-openthread-endpoint" in target and "-no-wifi" in target, target


def test_the_scenario_takes_the_bluetooth_mock_the_harness_pins() -> None:
    # The line run.sh reads the version from.
    lines = (INTEROP_ROOT / "requirements.txt").read_text(encoding="utf-8").splitlines()
    versions = [line.removeprefix("bluezoo==") for line in lines if line.startswith("bluezoo==")]
    assert len(versions) == 1 and re.fullmatch(r"[0-9.]+", versions[0]), versions
    assert "sed -n 's/^bluezoo==//p'" in (SCENARIO / "run.sh").read_text(encoding="utf-8")


def test_the_device_scenario_runs_weekly_by_hand_and_for_its_paths_only() -> None:
    on = triggers("thread-device.yml")
    assert set(on) == {"schedule", "workflow_dispatch", "push", "pull_request"}
    # One day of the week.
    (schedule,) = on["schedule"]
    minute, hour, day, month, weekday = schedule["cron"].split()
    assert (day, month) == ("*", "*") and minute.isdigit() and hour.isdigit() and weekday.isdigit(), schedule
    for event in ("push", "pull_request"):
        paths = on[event]["paths"]
        assert "tests/interop/thread-radio/**" in paths and "packaging/otbr/**" in paths, paths
        assert any("ble" in path for path in paths), paths
        # Nothing that every change touches.
        assert not any(path in ("**", "crates/**", "Cargo.lock") for path in paths), paths
    assert on["push"]["paths"] == on["pull_request"]["paths"]


def test_no_other_workflow_runs_the_device_scenario() -> None:
    for workflow in WORKFLOWS.glob("*.yml"):
        if workflow.name != "thread-device.yml":
            text = workflow.read_text(encoding="utf-8")
            assert "--device" not in text and "chip-device" not in text, workflow.name


def test_the_scripts_a_workflow_starts_are_executable_in_the_repository() -> None:
    """The mode git keeps, not the one of the file: a checkout that ignores file modes shows
    every script as executable, and the runner then cannot start it."""
    if shutil.which("git") is None:
        pytest.skip("git is not installed")
    scripts = ["thread-radio/run.sh", "thread-radio/chip-device/build.sh"]
    listed = subprocess.run(
        ["git", "ls-files", "--stage", "--", *scripts],
        cwd=INTEROP_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    if listed.returncode != 0:
        pytest.skip("this is no git checkout")
    modes = {line.split("\t")[1]: line.split()[0] for line in listed.stdout.splitlines()}
    assert modes == dict.fromkeys(scripts, "100755"), modes
