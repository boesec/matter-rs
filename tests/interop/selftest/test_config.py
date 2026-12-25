"""Pins and configuration: every image by digest, the DUT swappable through the environment."""

from __future__ import annotations

import re
from pathlib import Path

import pytest

from harness.config import INTEROP_ROOT, REGISTRY_WINDOW_DISCRIMINATOR, HarnessConfig, load_images

DIGEST = re.compile(r"^sha256:[0-9a-f]{64}$")
COMMIT = re.compile(r"^[0-9a-f]{40}$")


def test_every_image_is_pinned_by_digest() -> None:
    images = load_images()
    assert set(images) >= {"chip", "node"}
    for name, image in images.items():
        assert DIGEST.match(image.digest), f"{name}: digest {image.digest!r} is not a sha256 digest"
        assert image.pinned == f"{image.name}@{image.digest}"
    assert images["chip"].commit is not None and COMMIT.match(images["chip"].commit)
    assert images["chip"].tag == images["chip"].commit, "the certification image tag encodes its commit"


def test_matterjs_dockerfile_uses_the_pinned_node_digest() -> None:
    dockerfile = (INTEROP_ROOT / "containers" / "matterjs" / "Dockerfile").read_text(encoding="utf-8")
    from_line = next(line for line in dockerfile.splitlines() if line.startswith("FROM "))
    node = load_images()["node"]
    assert from_line == f"FROM {node.tagged}@{node.digest}"


def test_matterjs_lockfile_pins_the_packages_exactly() -> None:
    import json

    lock = json.loads((INTEROP_ROOT / "containers" / "matterjs" / "package-lock.json").read_text(encoding="utf-8"))
    packages = lock["packages"]
    assert packages["node_modules/@matter/main"]["version"] == "0.18.0"
    assert packages["node_modules/@matter/nodejs-shell"]["version"] == "0.18.0"
    manifest = json.loads((INTEROP_ROOT / "containers" / "matterjs" / "package.json").read_text(encoding="utf-8"))
    for name, version in manifest["dependencies"].items():
        assert re.match(r"^\d+\.\d+\.\d+$", version), f"{name} is not pinned to an exact version: {version}"


def test_default_dut_is_the_matterjs_device_with_the_configured_parameters() -> None:
    config = HarnessConfig.from_env({"INTEROP_PASSCODE": "12345678", "INTEROP_DISCRIMINATOR": "1234"})
    dut = config.dut()
    assert dut.name == "matterjs-onoff-light"
    assert dut.command[:3] == ("docker", "run", "--rm")
    assert "--passcode=12345678" in dut.command
    assert "--discriminator=1234" in dut.command
    assert dut.container_name == config.container_name("dut")
    assert dut.endpoint == 1


def test_dut_can_be_swapped_through_the_environment() -> None:
    config = HarnessConfig.from_env(
        {
            "INTEROP_DUT_COMMAND": "target/debug/matter-rs --config 'my config.toml'",
            "INTEROP_DUT_READY_PATTERN": "bridge is online",
            "INTEROP_DUT_ENDPOINT": "3",
        }
    )
    dut = config.dut()
    assert dut.name == "custom"
    assert dut.command == ("target/debug/matter-rs", "--config", "my config.toml")
    assert dut.ready_pattern == "bridge is online"
    assert dut.endpoint == 3
    assert dut.container_name is None


def test_dut_command_without_ready_pattern_is_rejected() -> None:
    config = HarnessConfig.from_env({"INTEROP_DUT_COMMAND": "./something"})
    with pytest.raises(ValueError, match="INTEROP_DUT_READY_PATTERN"):
        config.dut()


def test_require_docker_flag() -> None:
    assert HarnessConfig.from_env({}).require_docker is False
    assert HarnessConfig.from_env({"INTEROP_REQUIRE_DOCKER": "0"}).require_docker is False
    assert HarnessConfig.from_env({"INTEROP_REQUIRE_DOCKER": "1"}).require_docker is True


def test_engine_dut_runs_natively_on_its_own_port_and_discriminator(tmp_path: Path) -> None:
    config = HarnessConfig.from_env(
        {
            "INTEROP_ENGINE_DUT": str(tmp_path / "onoff_node"),
            "INTEROP_ENGINE_INTERFACE": "eth0",
            "INTEROP_PASSCODE": "12345678",
        }
    )
    dut = config.engine_dut(tmp_path / "state")
    assert dut.name == "engine-onoff-node"
    assert dut.command[0] == str((tmp_path / "onoff_node").resolve())
    assert dut.command[1:] == (
        "--state-dir",
        str(tmp_path / "state"),
        "--port",
        "5541",
        "--discriminator",
        "3841",
        "--passcode",
        "12345678",
        "--interface",
        "eth0",
    )
    assert dut.ready_pattern == "onoff_node: ready"
    assert dut.endpoint == 2
    assert dut.stdin is True
    assert dut.container_name is None
    assert config.engine_port != config.dut_port
    assert config.engine_discriminator != config.discriminator


def test_engine_dut_needs_the_binary() -> None:
    config = HarnessConfig.from_env({})
    assert config.engine_dut_binary is None
    with pytest.raises(ValueError, match="INTEROP_ENGINE_DUT"):
        config.engine_dut(Path("state"))
    custom = HarnessConfig.from_env({"INTEROP_ENGINE_DUT_PORT": "6000", "INTEROP_ENGINE_DISCRIMINATOR": "0x123"})
    assert (custom.engine_port, custom.engine_discriminator) == (6000, 0x123)


def test_engine_dut_starts_its_controller_on_request(tmp_path: Path) -> None:
    binary = str(tmp_path / "onoff_node")
    assert "--controller" not in HarnessConfig.from_env({"INTEROP_ENGINE_DUT": binary}).engine_dut(tmp_path).command
    config = HarnessConfig.from_env({"INTEROP_ENGINE_DUT": binary, "INTEROP_ENGINE_CONTROLLER": "1"})
    assert config.engine_dut(tmp_path).command[-1] == "--controller"


def test_controller_probe_runs_natively_on_its_own_port_and_discriminator(tmp_path: Path) -> None:
    config = HarnessConfig.from_env(
        {"INTEROP_CONTROLLER_PROBE": str(tmp_path / "controller_probe"), "INTEROP_ENGINE_INTERFACE": "eth0"}
    )
    probe = config.controller_probe(tmp_path / "state")
    assert probe.command == (
        str((tmp_path / "controller_probe").resolve()),
        "--state-dir",
        str(tmp_path / "state"),
        "--port",
        "5560",
        "--discriminator",
        "3860",
        "--passcode",
        "20202021",
        "--interface",
        "eth0",
    )
    assert probe.stdin is True
    assert re.search(probe.ready_pattern, "controller_probe: ready fabric=0A1B node=0xC1 port=5560").group("fabric")
    # The directory of the attestation roots the controller trusts is passed on when given.
    trusting = config.controller_probe(tmp_path / "state", tmp_path / "paa")
    assert trusting.command == (*probe.command, "--paa-dir", str(tmp_path / "paa"))
    with pytest.raises(ValueError, match="INTEROP_CONTROLLER_PROBE"):
        HarnessConfig.from_env({}).controller_probe(tmp_path)


def test_registry_probe_and_its_bridge_are_nodes_of_their_own(tmp_path: Path) -> None:
    config = HarnessConfig.from_env(
        {
            "INTEROP_REGISTRY_PROBE": str(tmp_path / "registry_probe"),
            "INTEROP_ENGINE_DUT": str(tmp_path / "onoff_node"),
            "INTEROP_ENGINE_INTERFACE": "eth0",
        }
    )
    probe = config.registry_probe(tmp_path / "state", 5)
    assert probe.command == (
        str((tmp_path / "registry_probe").resolve()),
        "--state-dir",
        str(tmp_path / "state"),
        "--port",
        "5561",
        "--discriminator",
        "3861",
        "--passcode",
        "20202021",
        "--max-interval",
        "5",
        "--interface",
        "eth0",
    )
    assert probe.stdin is True
    assert "--max-interval" not in config.registry_probe(tmp_path / "state").command
    ready = re.search(probe.ready_pattern, "registry_probe: ready fabric=0A1B node=0xC1 port=5561 nodes=2 problems=0")
    assert (ready.group("fabric"), ready.group("nodes")) == ("0A1B", "2")

    bridge = config.registry_bridge(tmp_path / "bridge")
    engine = config.engine_dut(tmp_path / "engine")
    port = bridge.command[bridge.command.index("--port") + 1]
    assert port == "5547" and port != engine.command[engine.command.index("--port") + 1]
    assert bridge.command[bridge.command.index("--discriminator") + 1] == "3847"
    assert (bridge.stdin, bridge.endpoint) == (True, engine.endpoint)
    # The window the registry probe commissions through is found by a manual pairing code,
    # which carries the upper four bits of the discriminator only.
    others = (config.discriminator, config.engine_discriminator, config.controller_discriminator, 3847, 3861)
    devices = (config.controlled_matterjs().discriminator, config.controlled_all_clusters().discriminator)
    assert REGISTRY_WINDOW_DISCRIMINATOR >> 8 not in {value >> 8 for value in (*others, *devices)}

    with pytest.raises(ValueError, match="INTEROP_REGISTRY_PROBE"):
        HarnessConfig.from_env({}).registry_probe(tmp_path)
    with pytest.raises(ValueError, match="INTEROP_ENGINE_DUT"):
        HarnessConfig.from_env({}).registry_bridge(tmp_path)


def test_controlled_devices_are_told_apart_by_a_manual_pairing_code() -> None:
    config = HarnessConfig.from_env({})
    matterjs, all_clusters = config.controlled_matterjs(), config.controlled_all_clusters()
    # A manual pairing code carries the upper four bits of the discriminator only.
    short = [
        value >> 8
        for value in (
            config.discriminator,
            config.engine_discriminator,
            config.controller_discriminator,
            matterjs.discriminator,
            all_clusters.discriminator,
        )
    ]
    assert short.count(matterjs.discriminator >> 8) == 1
    assert short.count(all_clusters.discriminator >> 8) == 1
    ports = [config.dut_port, config.engine_port, config.controller_port]
    ports += [int(next(a for a in matterjs.spec.command if a.startswith("--port=")).split("=")[1])]
    ports += [int(all_clusters.spec.command[all_clusters.spec.command.index("--secured-device-port") + 1])]
    assert len(set(ports)) == len(ports)


def test_controlled_devices_keep_their_state_in_volumes_of_their_own() -> None:
    config = HarnessConfig.from_env({})
    matterjs, all_clusters = config.controlled_matterjs().spec, config.controlled_all_clusters().spec
    assert matterjs.volumes == (config.volume_name("controlled-matterjs"),)
    assert f"{matterjs.volumes[0]}:/state" in matterjs.command
    assert matterjs.container_name != config.matterjs_dut().container_name
    assert all_clusters.volumes == (config.volume_name("controlled-all-clusters"),)
    assert all_clusters.command[-9:] == (
        "/root/chip-all-clusters-app",
        "--discriminator",
        "2730",
        "--passcode",
        "20202021",
        "--secured-device-port",
        "5551",
        "--KVS",
        "/state/kvs",
    )
    assert config.chip_image in all_clusters.command
    assert all_clusters.endpoint == 1
