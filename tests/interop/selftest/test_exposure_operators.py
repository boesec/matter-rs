"""How the two operators of the controller service say how a node is shown to the outside."""

from __future__ import annotations

from typing import Any

import pytest

from harness.controllerservice import CliOperator
from harness.process import HarnessError


def test_command_line_maps_the_exposure() -> None:
    """The command line gets the exposure as options; it has no way to bridge single
    endpoints at a commissioning."""

    class Recorder(CliOperator):
        def __init__(self) -> None:
            self.asked: list[tuple[str, ...]] = []

        def _ask(self, *arguments: str, **_: Any) -> Any:
            self.asked.append(arguments)
            return {}

    cli = Recorder()
    cli.commission("code", "light", {"topic": "lamp", "mirrored": False, "set": False, "bridged": "all"})
    cli.expose(7, {"topic": "flur", "mirrored": True, "set": False, "bridged": [1, 2]})
    cli.expose(7, {"bridged": "none"})
    cli.exposure(7)
    assert cli.asked == [
        ("commission", "--label", "light", "--topic", "lamp", "--no-mirror", "--read-only", "--bridge-all"),
        ("expose", "7", "--topic", "flur", "--mirror", "on", "--set", "off", "--bridge", "1,2"),
        ("expose", "7", "--bridge", "none"),
        ("expose", "7"),
    ]
    with pytest.raises(HarnessError):
        cli.commission("code", None, {"bridged": [1]})
