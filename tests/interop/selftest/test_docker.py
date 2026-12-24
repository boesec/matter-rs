"""The Docker command lines the harness builds for a running container."""

from __future__ import annotations

from harness.docker import signal_command


def test_a_signal_goes_to_the_named_container() -> None:
    stop = signal_command("interop-1-device", "SIGSTOP")
    assert stop == ("docker", "kill", "--signal", "SIGSTOP", "interop-1-device")
    assert signal_command("interop-1-device", "SIGCONT")[3] == "SIGCONT"
