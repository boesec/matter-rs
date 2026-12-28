"""The Docker command lines the harness builds for a running container."""

from __future__ import annotations

from harness.config import HarnessConfig
from harness.docker import run_command, signal_command


def test_a_signal_goes_to_the_named_container() -> None:
    stop = signal_command("interop-1-device", "SIGSTOP")
    assert stop == ("docker", "kill", "--signal", "SIGSTOP", "interop-1-device")
    assert signal_command("interop-1-device", "SIGCONT")[3] == "SIGCONT"


def test_a_container_is_on_the_host_network_unless_another_one_is_named() -> None:
    def network(command: tuple[str, ...]) -> str:
        assert command.count("--network") == 1, command
        return command[command.index("--network") + 1]

    assert network(run_command("image", (), name="one")) == "host"
    assert network(run_command("image", (), name="one", network="apart")) == "apart"
    config = HarnessConfig.from_env({})
    for device in (config.controlled_matterjs, config.controlled_all_clusters):
        assert network(device().spec.command) == "host"
        assert network(device(network="apart").spec.command) == "apart"
