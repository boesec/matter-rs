"""The driver of the second fabric probe: its command lines, its report and the known defects."""

from __future__ import annotations

import ast
import json
import logging
import sys
from pathlib import Path

import pytest

from harness import secondfabric
from harness.config import HarnessConfig
from harness.process import HarnessError
from harness.redact import Redactor
from harness.secondfabric import KNOWN_DEFECTS, PROBE, PROBES_DIR, KnownDefect, SecondFabricProbe, SecondFabricReport

LOGGER = logging.getLogger("interop.selftest")
DEFECT = KnownDefect("late", ("*/late", "never"), "it is late")

# Stands in for the probe: writes a report, or none when the device has another discriminator.
FAKE_PROBE = """
import json, os, sys
options = dict(zip(sys.argv[1::2], sys.argv[2::2]))
print('commissioning with', os.environ['PROBE_PASSCODE'])
open(options['--storage'], 'w').write('keys')
if options['--discriminator'] == '7':
    checks = [{'name': 'a', 'passed': True, 'seen': os.environ['PROBE_PASSCODE']}]
    outcome = {'error': None, 'checks': checks, 'seconds': {'a': 0.1}, 'facts': {}, 'endpoints': 3}
    open(options['--report'], 'w').write(json.dumps(outcome))
"""


def report(*checks: tuple[str, bool]) -> SecondFabricReport:
    entries = [{"name": name, "passed": passed, "seen": ""} for name, passed in checks]
    outcome = {"error": None, "checks": entries, "seconds": {}, "facts": {}, "endpoints": 0}
    return SecondFabricReport.parse(json.dumps(outcome))


@pytest.fixture
def config(tmp_path: Path) -> HarnessConfig:
    return HarnessConfig.from_env({"INTEROP_LOGS_DIR": str(tmp_path / "logs"), "INTEROP_RUN_ID": "test"})


def probe(config: HarnessConfig) -> SecondFabricProbe:
    return SecondFabricProbe(config, Redactor([str(config.passcode)]), LOGGER, "bridge")


def test_a_failed_check_is_unexpected_unless_a_known_defect_names_it() -> None:
    found = report(("one/late", False), ("two/late", True), ("early", False), ("fine", True), ("never", True))
    assert [check.name for check in found.unexpected((DEFECT,))] == ["early"]
    assert [check.name for check in found.of(DEFECT)] == ["one/late", "two/late", "never"]
    assert found.missing((DEFECT,)) == ()


def test_a_known_defect_without_a_check_is_noticed() -> None:
    assert report(("one/late", True)).missing((DEFECT,)) == ("never",)


@pytest.mark.parametrize("text", ["", "[]", "{}", '{"checks": [{}]}'])
def test_an_unreadable_report_is_an_error(text: str) -> None:
    with pytest.raises(HarnessError, match="not readable"):
        SecondFabricReport.parse(text)


def test_known_defects_have_a_name_of_their_own_and_a_reason() -> None:
    assert len({defect.name for defect in KNOWN_DEFECTS}) == len(KNOWN_DEFECTS)
    assert all(defect.reason and defect.checks for defect in KNOWN_DEFECTS)


def test_the_probe_is_a_python_file_the_image_can_parse() -> None:
    ast.parse((PROBES_DIR / PROBE).read_text(encoding="utf-8"), feature_version=(3, 12))


def test_the_container_gets_the_device_and_the_passcode_apart(config: HarnessConfig) -> None:
    command = probe(config).command(0x666, 171, None)
    assert command[:3] == ("docker", "run", "--rm")
    assert command[command.index("--discriminator") + 1] == "1638"
    assert command[command.index("--endpoints") + 1] == "171"
    image = command.index(config.chip_image)
    assert f"PROBE_PASSCODE={config.passcode}" in command[:image]
    assert not any(str(config.passcode) in argument for argument in command[image:])
    assert any(mount.endswith(":/probes:ro") for mount in command)


def test_a_local_interpreter_runs_the_probe(
    config: HarnessConfig, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / PROBE).write_text(FAKE_PROBE, encoding="utf-8")
    monkeypatch.setattr(secondfabric, "PROBES_DIR", tmp_path)
    monkeypatch.setenv("INTEROP_CHIP_PYTHON", sys.executable)
    found = probe(config).run(7)
    assert found.endpoints == 3 and [check.passed for check in found.checks] == [True]

    logs = config.logs_dir / "second-fabric" / "bridge"
    assert not (logs / "storage.json").exists()
    for path in logs.iterdir():
        assert str(config.passcode) not in path.read_text(encoding="utf-8")


def test_a_probe_without_a_report_is_an_error(
    config: HarnessConfig, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / PROBE).write_text(FAKE_PROBE, encoding="utf-8")
    monkeypatch.setattr(secondfabric, "PROBES_DIR", tmp_path)
    monkeypatch.setenv("INTEROP_CHIP_PYTHON", sys.executable)
    with pytest.raises(HarnessError, match="no report"):
        probe(config).run(8)
