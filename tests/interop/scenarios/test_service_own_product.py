"""The service as a product of one's own: attestation credentials from files, what the product
says about itself, and the verifier of a passcode the service does not know.

The credentials are a published test vector of the Matter SDK (the engine crate's
``tests/vectors/attestation``), written to files when the scenario starts; its chain ends at one
of the test roots chip-tool trusts. The verifier is computed here from the harness passcode, so
a commissioning proves that the service needs nothing but the verifier.
"""

from __future__ import annotations

import base64
import hashlib
import json
import logging
import os
import re
import shutil
import tempfile
import tomllib
from pathlib import Path

import pytest

from harness.chiptool import ChipTool
from harness.config import INTEROP_ROOT, HarnessConfig
from harness.docker import remove_volume
from harness.process import HarnessError, ManagedProcess
from harness.redact import MASK, Redactor
from harness.servicedut import ServiceDut, build_service_binary, service_discriminator, service_port

pytestmark = pytest.mark.timeout(1800)

NODE_ID = 22
VECTOR = INTEROP_ROOT.parent.parent / (
    "crates/engine-rsmatter/tests/vectors/attestation/struct_cd_version_number_match.json"
)
PRODUCT_ID = 0x8000
# The key of `[node.attestation]` for each field of the vector.
FILES = {
    "certification_declaration": "certification_declaration",
    "pai": "pai_cert",
    "dac": "dac_cert",
    "dac_key": "dac_private_key",
}
PRODUCT = {
    "serial_number": "SN-0001",
    "hardware_version": 7,
    "hardware_version_string": "rev-C",
    "manufacturing_date": "20261224",
    "part_number": "PN-42",
    "product_url": "https://example.org/product",
    "product_label": "Interop-bridge",
}
SALT = b"interop salt 0123456789"
ITERATIONS = 2000

# The curve P-256: y^2 = x^3 - 3x + b over the field of P, and its base point of order N.
P = 0xFFFFFFFF00000001000000000000000000000000FFFFFFFFFFFFFFFFFFFFFFFF
N = 0xFFFFFFFF00000000FFFFFFFFFFFFFFFFBCE6FAADA7179E84F3B9CAC2FC632551
BASE = (
    0x6B17D1F2E12C4247F8BCE6E563A440F277037D812DEB33A0F4A13945D898C296,
    0x4FE342E2FE1A7F9B8EE7EB4A7C0F9E162BCE33576B315ECECBB6406837BF51F5,
)


def _add(a: tuple[int, int] | None, b: tuple[int, int] | None) -> tuple[int, int] | None:
    if a is None or b is None:
        return b if a is None else a
    if a[0] == b[0] and (a[1] + b[1]) % P == 0:
        return None
    rise, run = (3 * a[0] * a[0] - 3, 2 * a[1]) if a == b else (b[1] - a[1], b[0] - a[0])
    slope = rise * pow(run, -1, P) % P
    x = (slope * slope - a[0] - b[0]) % P
    return x, (slope * (a[0] - x) - a[1]) % P


def _multiply(scalar: int) -> tuple[int, int]:
    result, addend = None, BASE
    while scalar:
        if scalar & 1:
            result = _add(result, addend)
        addend = _add(addend, addend)
        scalar >>= 1
    assert result is not None
    return result


def passcode_verifier(passcode: int, salt: bytes, iterations: int) -> bytes:
    """The verifier of a setup passcode as the Matter specification defines it: ``w0`` and the
    uncompressed point ``L = w1 * P``, both from PBKDF2 over the passcode."""
    secret = hashlib.pbkdf2_hmac("sha256", passcode.to_bytes(4, "little"), salt, iterations, 80)
    w0 = int.from_bytes(secret[:40], "big") % N
    x, y = _multiply(int.from_bytes(secret[40:], "big") % N)
    return w0.to_bytes(32, "big") + b"\x04" + x.to_bytes(32, "big") + y.to_bytes(32, "big")


def own_product_config(text: str, files: dict[str, Path], verifier: bytes) -> str:
    """The configuration ``text`` of the harness with the credentials in ``files``, the product
    details, and the verifier in place of the passcode."""
    lines = [line for line in text.splitlines() if not line.startswith("passcode = ")]
    details = [f"{key} = {json.dumps(value)}" for key, value in PRODUCT.items()]
    at = lines.index("[node]") + 1
    lines[at:at] = [f"product_id = {PRODUCT_ID}", *details]
    lines += [
        "[node.passcode_verifier]",
        f'verifier = "{base64.b64encode(verifier).decode()}"',
        f'salt = "{base64.b64encode(SALT).decode()}"',
        f"iterations = {ITERATIONS}",
        "",
        "[node.attestation]",
        *(f"{key} = '{path}'" for key, path in files.items()),
        "",
    ]
    return "\n".join(lines)


def printed_bytes_match(lines: list[str], label: str, expected: bytes) -> bool:
    """Whether chip-tool printed ``expected`` as the octet string ``label``.

    It prints upper-case hexadecimal digits over several lines, the later ones with dots in
    place of the label. The harness masks what looks like a manual pairing code, which some runs
    of digits in a certificate do; such a run matches any digits."""
    line_pattern = re.compile(rf"\b{label}: (\S+)\s*$")
    more_pattern = re.compile(rf"\s\.{{{len(label)}}}: (\S+)\s*$")
    start = next((at for at, line in enumerate(lines) if line_pattern.search(line)), None)
    if start is None:
        return False
    printed = line_pattern.search(lines[start]).group(1)
    for line in lines[start + 1 :]:
        match = more_pattern.search(line)
        if match is None:
            break
        printed += match.group(1)
    pattern = "[0-9]{11}(?:[0-9]{10})?".join(re.escape(part) for part in printed.split(MASK))
    return re.fullmatch(pattern, expected.hex().upper()) is not None


@pytest.fixture(scope="module")
def vector() -> dict[str, bytes]:
    fields = json.loads(VECTOR.read_text(encoding="utf-8"))
    return {key: bytes.fromhex(fields[field]) for key, field in FILES.items()}


@pytest.fixture(scope="module")
def own_product(
    config: HarnessConfig,
    redactor: Redactor,
    harness_logger: logging.Logger,
    docker: bool,
    vector: dict[str, bytes],
):
    """The service with the vector's credentials in files, on a fresh state directory."""
    try:
        build = build_service_binary(harness_logger)
    except HarnessError as error:
        if config.require_docker:
            pytest.fail(str(error))
        pytest.skip(str(error))
    work_dir = Path(tempfile.mkdtemp(prefix="interop-own-product-"))
    verifier = passcode_verifier(config.passcode, SALT, ITERATIONS)
    redactor.add_secret(base64.b64encode(verifier).decode())
    dut = ServiceDut(
        build.binary,
        config,
        work_dir,
        config.logs_dir / "own-product",
        redactor,
        harness_logger,
        port=service_port(),
        discriminator=service_discriminator(),
    )
    files = {}
    for key, content in vector.items():
        files[key] = work_dir / f"{key}.der"
        files[key].touch(mode=0o600)
        files[key].write_bytes(content)
    text = own_product_config(dut.config_path.read_text(encoding="utf-8"), files, verifier)
    dut.config_path.write_text(text, encoding="utf-8")
    yield dut.start()
    dut.stop()
    shutil.rmtree(work_dir, ignore_errors=True)


@pytest.fixture(scope="module")
def chiptool(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger, own_product: ServiceDut):
    """A chip-tool with its own fabric that has commissioned the service."""
    tool = ChipTool(
        config,
        redactor,
        harness_logger,
        config.logs_dir / "own-product",
        component="own-product-chip-tool",
        discriminator=own_product.discriminator,
    )
    tool.pair(NODE_ID)
    yield tool
    remove_volume(tool.volume)


def _certificate(tool: ChipTool, kind: int) -> ManagedProcess:
    return tool.run(
        f"certificate-{kind}",
        ("operationalcredentials", "certificate-chain-request", str(kind), str(NODE_ID), "0"),
        60.0,
    )


@pytest.mark.docker
def test_own_credentials_are_what_the_commissioner_sees(
    own_product: ServiceDut, chiptool: ChipTool, vector: dict[str, bytes]
) -> None:
    """chip-tool, which refuses a device whose attestation is not in order, commissions the
    service with the passcode although the service has the verifier only; asked for its
    certificates, the service gives those of the files."""
    log = own_product.running()
    log.expect_pattern(r"cannot show the pairing codes")
    log.wait_for(r"joined a fabric", 30.0)

    # CertificateChainTypeEnum: 1 is the DAC, 2 the PAI.
    for kind, key in ((1, "dac"), (2, "pai")):
        lines = _certificate(chiptool, kind).lines
        assert printed_bytes_match(lines, "certificate", vector[key]), f"another {key} than the file"

    output = "\n".join(own_product.running().lines).lower()
    assert vector["dac_key"].hex() not in output, "the private key is in the log"


@pytest.mark.docker
def test_own_product_details_are_read_back(own_product: ServiceDut, chiptool: ChipTool) -> None:
    """What the configuration says about the product is what chip-tool reads."""
    for attribute, label, key in (
        ("vendor-id", "VendorID", None),
        ("product-id", "ProductID", None),
        ("serial-number", "SerialNumber", "serial_number"),
        ("hardware-version", "HardwareVersion", "hardware_version"),
        ("hardware-version-string", "HardwareVersionString", "hardware_version_string"),
        ("manufacturing-date", "ManufacturingDate", "manufacturing_date"),
        ("part-number", "PartNumber", "part_number"),
        ("product-url", "ProductURL", "product_url"),
        ("product-label", "ProductLabel", "product_label"),
    ):
        expected = {"VendorID": 0xFFF1, "ProductID": PRODUCT_ID}.get(label) or PRODUCT[key]
        value = chiptool.read_value("basicinformation", attribute, label, NODE_ID, 0)
        assert value == str(expected), f"{label}: {value}"
    version = chiptool.read_value("basicinformation", "software-version", "SoftwareVersion", NODE_ID, 0)
    assert int(version) > 0


def test_passcode_verifier_matches_the_published_one() -> None:
    """The verifier the Matter SDK publishes for its examples: passcode 20202021, 1000 rounds."""
    verifier = passcode_verifier(20202021, b"SPAKE2P Key Salt", 1000)
    assert len(verifier) == 97
    assert base64.b64encode(verifier).decode() == (
        "uWFwqugDNGiEck/po7KHwwMwwqZgN10XuyBajPGuyzUEV/iree4lOrao5GuwnlQ65CJzbeUB49s31EH+NEkg0JVI"
        "5MGCQGMMT/SRPFNRODm3wH/MBiehuFc6FJ/NH6Rmzw=="
    )


def test_own_product_config_text() -> None:
    """The configuration holds the verifier and not the passcode, and names the four files."""
    config = HarnessConfig.from_env({})
    text = f"[node]\npasscode = {config.passcode}\ndiscriminator = 1\n\n[bridge]\n"
    files = {key: Path(os.sep) / "keys" / key for key in FILES}
    parsed = tomllib.loads(own_product_config(text, files, b"\x01" * 97))
    node = parsed["node"]
    assert "passcode" not in node and str(config.passcode) not in own_product_config(text, files, b"")
    assert node["attestation"] == {key: str(path) for key, path in files.items()}
    assert base64.b64decode(node["passcode_verifier"]["verifier"]) == b"\x01" * 97
    assert node["product_id"] == PRODUCT_ID and node["product_label"] == PRODUCT["product_label"]


def test_printed_bytes_match() -> None:
    """The octet string is put together from chip-tool's lines, with masked runs of digits."""
    expected = bytes.fromhex("AB12345678901CDDEF00")
    lines = [
        "[1] [TOO]   CertificateChainResponse: {",
        f"[1] [TOO]     certificate: AB{MASK}CD",
        "[1] [TOO]     ...........: DEF00",
        "[1] [TOO]    }",
    ]
    assert printed_bytes_match(lines, "certificate", expected)
    assert not printed_bytes_match(lines, "certificate", expected + b"\x00")
    assert not printed_bytes_match(lines[:2], "certificate", expected)
    assert not printed_bytes_match([], "certificate", expected)
