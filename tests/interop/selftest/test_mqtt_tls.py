"""The TLS material and the password file of the TLS broker (no Docker needed; ``openssl`` is)."""

from __future__ import annotations

import base64
import hashlib
import shutil
import subprocess
from pathlib import Path

import pytest

from harness.mqtt import generate_tls_material, mosquitto_password_line

needs_openssl = pytest.mark.skipif(shutil.which("openssl") is None, reason="openssl is not on PATH")


def verify(ca: Path, cert: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["openssl", "verify", "-CAfile", str(ca), "-verify_hostname", "localhost", str(cert)],
        capture_output=True,
        text=True,
        check=False,
    )


@needs_openssl
def test_broker_certificate_checks_against_its_ca_only(tmp_path: Path) -> None:
    material = generate_tls_material(tmp_path / "tls")
    assert verify(material.ca, material.cert).returncode == 0
    assert verify(material.wrong_ca, material.cert).returncode != 0
    # The CA keys are gone; only the broker's own key is left for the container.
    keys = sorted(path.name for path in material.directory.iterdir() if path.suffix == ".key")
    assert keys == ["server.key"]
    for path in (material.ca, material.wrong_ca, material.cert):
        assert "BEGIN CERTIFICATE" in path.read_text(encoding="ascii")
        assert "PRIVATE KEY" not in path.read_text(encoding="ascii")


@needs_openssl
def test_broker_certificate_names_localhost_and_the_loopback_address(tmp_path: Path) -> None:
    material = generate_tls_material(tmp_path / "tls")
    text = subprocess.run(
        ["openssl", "x509", "-in", str(material.cert), "-noout", "-ext", "subjectAltName"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    assert "DNS:localhost" in text
    assert "IP Address:127.0.0.1" in text


def test_password_line_is_mosquittos_pbkdf2_format() -> None:
    line = mosquitto_password_line("bridge", "secret")
    user, _, hashed = line.partition(":")
    assert user == "bridge"
    empty, kind, iterations, salt, digest = hashed.split("$")
    assert (empty, kind, iterations) == ("", "7", "101")
    salt_bytes = base64.b64decode(salt)
    assert len(salt_bytes) == 12
    expected = hashlib.pbkdf2_hmac("sha512", b"secret", salt_bytes, 101)
    assert base64.b64decode(digest) == expected
    assert "secret" not in line
    assert mosquitto_password_line("bridge", "secret") != line, "the salt is random"
