"""Thin helpers around the Docker command line.

The harness never talks to the Docker API; it builds ``docker run`` command lines so that a log
shows exactly what ran, and so that a scenario can be replayed by hand.
"""

from __future__ import annotations

import shutil
import subprocess
from pathlib import Path


def docker_available() -> bool:
    """True when the ``docker`` client exists and a daemon answers."""
    if shutil.which("docker") is None:
        return False
    try:
        result = subprocess.run(
            ["docker", "version", "--format", "{{.Server.Version}}"],
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return False
    return result.returncode == 0 and bool(result.stdout.strip())


def image_present(image: str) -> bool:
    result = subprocess.run(
        ["docker", "image", "inspect", image],
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    return result.returncode == 0


def run_command(
    image: str,
    args: tuple[str, ...] | list[str],
    *,
    name: str,
    network: str = "host",
    interactive: bool = False,
    mounts: tuple[tuple[str, str, bool], ...] = (),
    env: dict[str, str] | None = None,
    workdir: str | None = None,
    entrypoint: str | None = None,
    security_opts: tuple[str, ...] = (),
) -> tuple[str, ...]:
    """Build a ``docker run --rm`` command line.

    ``mounts`` are ``(source, target, read_only)`` triples; a source that is not an absolute path
    is a named volume. ``security_opts`` are passed as ``--security-opt`` values. ``network`` is
    ``host`` or a network made with :func:`create_network`.
    """
    command: list[str] = ["docker", "run", "--rm", "--name", name, "--network", network]
    if interactive:
        command.append("-i")
    for option in security_opts:
        command += ["--security-opt", option]
    for source, target, read_only in mounts:
        spec = f"{source}:{target}"
        if read_only:
            spec += ":ro"
        command += ["-v", spec]
    for key, value in (env or {}).items():
        command += ["-e", f"{key}={value}"]
    if workdir:
        command += ["-w", workdir]
    if entrypoint:
        command += ["--entrypoint", entrypoint]
    command.append(image)
    command.extend(args)
    return tuple(command)


# Containers that talk to the host's Avahi daemon over the mounted D-Bus socket. Docker's default
# AppArmor profile has no D-Bus rules, and an AppArmor-aware dbus-daemon refuses a confined
# client's connection outright, which chip-tool reports as "Open file failed" from its mDNS
# initialisation. Lifting the profile for these containers lets the connection through; they
# still run without extra capabilities.
DBUS_CLIENT_SECURITY_OPTS: tuple[str, ...] = ("apparmor=unconfined",)


def signal_command(name: str, signal: str) -> tuple[str, ...]:
    """The command line that sends ``signal`` to the first process of the container ``name``."""
    return ("docker", "kill", "--signal", signal, name)


def signal_container(name: str, signal: str) -> None:
    """Send ``signal`` to the first process of the container ``name``; a failure is an error.

    ``SIGSTOP`` freezes a device whose program is the container's first process without ending
    it: it keeps its sessions and subscriptions and answers nothing until ``SIGCONT``.
    """
    result = subprocess.run(signal_command(name, signal), capture_output=True, text=True, timeout=60, check=False)
    if result.returncode != 0:
        raise RuntimeError(f"sending {signal} to container {name} failed: {result.stderr.strip()}")


def remove_container(name: str) -> None:
    subprocess.run(
        ["docker", "rm", "-f", name],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
        timeout=60,
    )


def create_network(name: str, interface: str, subnet: str) -> None:
    """Make a bridge network whose containers have an IPv6 address of ``subnet`` each, beside
    an IPv4 address of Docker's choice. ``interface`` is what the host calls its end of it: a
    program of the host that uses this interface is on one link with the containers."""
    command = ["docker", "network", "create", "--driver", "bridge", "--ipv6", "--subnet", subnet]
    command += ["--opt", f"com.docker.network.bridge.name={interface}", name]
    result = subprocess.run(command, capture_output=True, text=True, timeout=60, check=False)
    if result.returncode != 0:
        raise RuntimeError(f"making the network {name} failed: {result.stderr.strip()}")


def remove_network(name: str) -> None:
    subprocess.run(
        ["docker", "network", "rm", name],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
        timeout=60,
    )


def remove_volume(name: str) -> None:
    subprocess.run(
        ["docker", "volume", "rm", "-f", name],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
        timeout=60,
    )


def host_path(path: Path) -> str:
    """A path as Docker wants it in ``-v``: absolute, forward slashes."""
    return str(path.resolve()).replace("\\", "/")
