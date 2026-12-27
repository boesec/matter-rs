#!/usr/bin/env python3
"""A commissioner that enters a second fabric over an operational session of its first.

This program runs inside the certification image, on its Python controller (the package
``matter``; ``chip`` in older builds of the same controller). It commissions the device, and then
adds further fabrics over CASE sessions of the first one, the way an ecosystem does that joins
twice: ``ArmFailSafe`` with 30 seconds, ``CSRRequest``, a pause, ``AddTrustedRootCertificate``,
and then ``AddNOC`` and ``CommissioningComplete``, or silence until the fail-safe ends.

The controller itself carries on after answers a stricter one would refuse, so this program
checks every answer by the rules of the Matter Core specification, as the device side of
connectedhomeip implements them, and writes what it found to a JSON file: one record per check
with its name, the outcome and what was seen. It ends with 0 when it came to its end, whatever
the checks say; judging them is up to the scenario that started it.

The setup passcode comes from the environment (``PROBE_PASSCODE``), so that no command line
shows it.
"""

from __future__ import annotations

import argparse
import asyncio
import contextlib
import datetime
import importlib
import json
import logging
import os
import re
import sys
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.asymmetric.utils import encode_dss_signature

try:
    SDK = importlib.import_module("matter").__name__
except ModuleNotFoundError:
    SDK = importlib.import_module("chip").__name__


def sdk(name: str) -> Any:
    """A module of the controller, under whichever name its package has here."""
    return importlib.import_module(f"{SDK}.{name}")


Clusters = sdk("clusters")
OpCreds = Clusters.OperationalCredentials
GenComm = Clusters.GeneralCommissioning
Acl = Clusters.AccessControl
Status = sdk("interaction_model").Status
InteractionModelError = sdk("interaction_model").InteractionModelError
TLVReader = sdk("tlv").TLVReader

LOG = logging.getLogger("probe")

# What the first commissioner of an ecosystem was seen to do.
FAIL_SAFE_SECONDS = 30
PAUSE_SECONDS = 1.2
# Enough for the four commands up to ``AddNOC`` when nobody waits in between.
CHAIN_FAIL_SAFE_SECONDS = 5
# Long enough for every answer of a small device over a quiet network, short enough that a
# message that had to be sent again (300 ms and more later) shows.
ANSWER_LIMIT_SECONDS = 2.0

NODE_ID = 0x1001
ADMIN_ID = 0x2001
OK = GenComm.Enums.CommissioningErrorEnum.kOk
BUSY = GenComm.Enums.CommissioningErrorEnum.kBusyWithOtherAdmin
NOC_OK = OpCreds.Enums.NodeOperationalCertStatusEnum.kOk
NOC_INVALID = OpCreds.Enums.NodeOperationalCertStatusEnum.kInvalidNOC


class NativeLog(logging.Handler):
    """Keeps what the controller's own stack logs: its messages on the wire are only there."""

    def __init__(self) -> None:
        super().__init__(logging.DEBUG)
        self.lines: list[str] = []

    def emit(self, record: logging.LogRecord) -> None:
        self.lines.append(record.getMessage())

    def mark(self) -> int:
        return len(self.lines)

    def since(self, mark: int, pattern: str) -> list[str]:
        return [line for line in self.lines[mark:] if re.search(pattern, line)]


@dataclass
class Report:
    """The outcome of every check, in the order they ran."""

    checks: list[dict[str, Any]] = field(default_factory=list)
    seconds: dict[str, float] = field(default_factory=dict)
    facts: dict[str, Any] = field(default_factory=dict)

    def check(self, name: str, passed: bool, seen: Any = "") -> bool:
        self.checks.append({"name": name, "passed": bool(passed), "seen": str(seen)[:2000]})
        LOG.info("CHECK %s %s: %s", "ok  " if passed else "FAIL", name, seen)
        return bool(passed)

    def equal(self, name: str, seen: Any, expected: Any) -> bool:
        return self.check(name, seen == expected, f"{seen!r}, expected {expected!r}")


def octets(tag: int, value: bytes) -> bytes:
    """``value`` as a TLV octet string with a context tag, in the shortest form."""
    if len(value) < 0x100:
        return bytes([0x30, tag, len(value)]) + value
    return bytes([0x31, tag]) + len(value).to_bytes(2, "little") + value


def certificate_fields(certificate: bytes) -> dict[int, Any]:
    """The fields of a certificate in Matter's TLV form, by their context tag."""
    return TLVReader(certificate).get()["Any"]


@dataclass
class Root:
    """A root certificate made here, to see which ones the device takes."""

    name: str
    not_before: datetime.datetime
    not_after: datetime.datetime | None = None
    path_length: int | None = None
    extra_names: tuple[x509.NameAttribute, ...] = ()
    serial: int = 0x1234567
    also_signs: bool = False
    # A further extension the format has no field for.
    unknown_extension: bool = False
    # Whether the reference device takes it.
    accepted: bool = True

    def certificate(self) -> bytes:
        """The self-signed certificate in Matter's TLV form."""
        key = ec.generate_private_key(ec.SECP256R1())
        root_id = x509.NameAttribute(x509.ObjectIdentifier("1.3.6.1.4.1.37244.1.4"), "00000000CACACAC1")
        name = x509.Name([*self.extra_names, root_id])
        no_end = datetime.datetime(9999, 12, 31, 23, 59, 59)
        key_id = x509.SubjectKeyIdentifier.from_public_key(key.public_key())
        usage = x509.KeyUsage(
            digital_signature=self.also_signs,
            content_commitment=False,
            key_encipherment=False,
            data_encipherment=False,
            key_agreement=False,
            key_cert_sign=True,
            crl_sign=True,
            encipher_only=False,
            decipher_only=False,
        )
        builder = (
            x509.CertificateBuilder()
            .subject_name(name)
            .issuer_name(name)
            .public_key(key.public_key())
            .serial_number(self.serial)
            .not_valid_before(self.not_before)
            .not_valid_after(self.not_after or no_end)
            .add_extension(x509.BasicConstraints(ca=True, path_length=self.path_length), critical=True)
            .add_extension(usage, critical=True)
            .add_extension(key_id, critical=False)
            .add_extension(x509.AuthorityKeyIdentifier(key_id.digest, None, None), critical=False)
        )
        if self.unknown_extension:
            extension = x509.UnrecognizedExtension(x509.ObjectIdentifier("1.3.6.1.4.1.37244.9.9"), b"\x04\x02hi")
            builder = builder.add_extension(extension, critical=False)
        der = builder.sign(key, hashes.SHA256()).public_bytes(serialization.Encoding.DER)
        return sdk("credentials.cert").convert_x509_cert_to_chip_cert(der)


def roots() -> list[Root]:
    """Roots an ecosystem may have: each is allowed by the certificate format of the
    specification, unless ``accepted`` says otherwise."""
    now = datetime.datetime.now(datetime.UTC).replace(tzinfo=None, microsecond=0)
    day = datetime.timedelta(days=1)
    minute = datetime.timedelta(minutes=1)
    common_name = x509.NameAttribute(x509.NameOID.COMMON_NAME, "Home of a family")
    organization = x509.NameAttribute(x509.NameOID.ORGANIZATION_NAME, "An ecosystem")
    fabric = x509.NameAttribute(x509.ObjectIdentifier("1.3.6.1.4.1.37244.1.5"), "000000000000F00D")
    domain = x509.NameAttribute(x509.NameOID.DOMAIN_COMPONENT, "example", _type=x509.name._ASN1Type.IA5String)
    return [
        Root("root-id-only", now - day),
        Root("without-end", datetime.datetime(2021, 1, 1), None),
        Root("ends-after-2050", now - day, now + 40 * 365 * day),
        Root("path-length-0", now - day, path_length=0),
        Root("path-length-1", now - day, path_length=1),
        Root("path-length-2", now - day, path_length=2, accepted=False),
        Root("with-fabric-id", now - day, extra_names=(fabric,)),
        Root("with-common-name", now - day, extra_names=(common_name, organization)),
        Root("with-domain-component", now - day, extra_names=(domain,)),
        Root("with-long-serial-number", now - day, serial=(1 << 159) - 1),
        Root("with-digital-signature", now - day, also_signs=True),
        Root("with-unknown-extension", now - day, unknown_extension=True),
        # The reference device does not look at the validity of a root when it is installed.
        Root("made-this-second", now),
        # The clock of the one who made it is a minute ahead of the device's.
        Root("begins-in-a-minute", now + minute),
        Root("ended-yesterday", now - 30 * day, now - day),
    ]


MATTER_NAME = "1.3.6.1.4.1.37244.1"
NODE_NAME, INTERMEDIATE_NAME, ROOT_NAME, FABRIC_NAME = 1, 3, 4, 5


def matter_name(**numbers: int) -> x509.Name:
    """A name of Matter's own attributes: ``node``, ``intermediate``, ``root`` and ``fabric``."""
    kinds = {"node": NODE_NAME, "intermediate": INTERMEDIATE_NAME, "root": ROOT_NAME, "fabric": FABRIC_NAME}
    return x509.Name(
        [
            x509.NameAttribute(x509.ObjectIdentifier(f"{MATTER_NAME}.{kinds[kind]}"), f"{number:016X}")
            for kind, number in numbers.items()
        ]
    )


@dataclass
class Chain:
    """The certificates for a node, made here, to see which ones the device takes in ``AddNOC``."""

    name: str
    not_before: datetime.datetime
    not_after: datetime.datetime | None = None
    # The authority has one key for its root and its intermediate certificate.
    one_key: bool = False
    # The intermediate certificate is of an authority the device was not told about.
    foreign: bool = False
    # Whether the reference device takes it.
    accepted: bool = True

    def certificates(self, node_key: ec.EllipticCurvePublicKey) -> tuple[bytes, bytes, bytes]:
        """Root, intermediate and node certificate in Matter's TLV form."""
        root_key = ec.generate_private_key(ec.SECP256R1())
        key = root_key if self.one_key else ec.generate_private_key(ec.SECP256R1())
        root = matter_name(root=0xCA, fabric=0xFAB)
        intermediate = matter_name(intermediate=0x1CA, fabric=0xFAB)
        node = matter_name(node=NODE_ID, fabric=0xFAB)
        signer = ec.generate_private_key(ec.SECP256R1()) if self.foreign else root_key
        return (
            self.certificate(root, root, root_key.public_key(), root_key),
            self.certificate(intermediate, root, key.public_key(), signer, path_length=0),
            self.certificate(node, intermediate, node_key, key, authority=False),
        )

    def certificate(
        self,
        subject: x509.Name,
        issuer: x509.Name,
        public_key: ec.EllipticCurvePublicKey,
        signer: ec.EllipticCurvePrivateKey,
        *,
        authority: bool = True,
        path_length: int | None = None,
    ) -> bytes:
        usage = x509.KeyUsage(
            digital_signature=not authority,
            content_commitment=False,
            key_encipherment=False,
            data_encipherment=False,
            key_agreement=False,
            key_cert_sign=authority,
            crl_sign=authority,
            encipher_only=False,
            decipher_only=False,
        )
        signer_id = x509.SubjectKeyIdentifier.from_public_key(signer.public_key()).digest
        builder = (
            x509.CertificateBuilder()
            .subject_name(subject)
            .issuer_name(issuer)
            .public_key(public_key)
            .serial_number(1)
            .not_valid_before(self.not_before)
            .not_valid_after(self.not_after or datetime.datetime(9999, 12, 31, 23, 59, 59))
            .add_extension(x509.BasicConstraints(ca=authority, path_length=path_length), critical=True)
            .add_extension(usage, critical=True)
        )
        if not authority:
            purposes = [x509.OID_CLIENT_AUTH, x509.OID_SERVER_AUTH]
            builder = builder.add_extension(x509.ExtendedKeyUsage(purposes), critical=True)
        builder = builder.add_extension(x509.SubjectKeyIdentifier.from_public_key(public_key), critical=False)
        builder = builder.add_extension(x509.AuthorityKeyIdentifier(signer_id, None, None), critical=False)
        der = builder.sign(signer, hashes.SHA256()).public_bytes(serialization.Encoding.DER)
        return sdk("credentials.cert").convert_x509_cert_to_chip_cert(der)


def chains() -> list[Chain]:
    """Chains an ecosystem may have. The reference device does not look at the validity of
    certificates when they are installed; it does when a session is set up with them."""
    now = datetime.datetime.now(datetime.UTC).replace(tzinfo=None, microsecond=0)
    day = datetime.timedelta(days=1)
    return [
        # The clock of the one who made it is a minute ahead of the device's.
        Chain("begins-in-a-minute", now + datetime.timedelta(minutes=1)),
        Chain("ended-yesterday", now - 30 * day, now - day),
        Chain("one-key-for-root-and-intermediate", now - day, one_key=True),
        Chain("of-another-root", now - day, foreign=True, accepted=False),
    ]


class Probe:
    """The first administrator of the device, and the fabrics it adds."""

    def __init__(self, args: argparse.Namespace, native: NativeLog) -> None:
        self.args = args
        self.native = native
        self.report = Report()
        sdk("native").Init()
        storage = sdk("storage")
        stack = sdk("ChipStack").ChipStack
        path = str(args.storage)
        if hasattr(storage, "PersistentStorageJSON"):
            self.stack = stack(persistentStorage=storage.PersistentStorageJSON(path))
        else:
            self.stack = stack(persistentStoragePath=path)
        sdk("logging").RedirectToPythonLogging()
        self.authorities = sdk("CertificateAuthority").CertificateAuthorityManager(chipStack=self.stack)
        self.admin = self.administrator(1)
        self.supported = 0
        self.endpoints = 0
        self.dac: x509.Certificate | None = None

    def administrator(self, number: int, *, intermediate: bool = False, tag: int | None = None) -> Any:
        """A controller on a fabric of its own, with a root of its own."""
        authority = self.authorities.NewCertificateAuthority(maximizeCertChains=intermediate)
        # Without this the controller of some builds adds an intermediate certificate by itself.
        if hasattr(type(authority), "alwaysOmitIcac"):
            authority.alwaysOmitIcac = not intermediate
        fabric = authority.NewFabricAdmin(vendorId=0xFFF0 + number, fabricId=0xF000 + number)
        return fabric.NewController(
            nodeId=ADMIN_ID + number, paaTrustStorePath=str(self.args.paa_dir), catTags=[tag] if tag else []
        )

    # -- access to the device --------------------------------------------------------------

    async def read(self, admin: Any, attribute: Any, *, filtered: bool = True) -> Any:
        """One attribute of the root endpoint."""
        answer = await admin.ReadAttribute(NODE_ID, [(0, attribute)], fabricFiltered=filtered)
        for cluster, values in answer[0].items():
            if cluster.id == attribute.cluster_id:
                value = values[attribute]
                if type(value).__name__ == "ValueDecodeFailure":
                    raise RuntimeError(f"{attribute.__name__}: {value.Reason}")
                return value
        raise RuntimeError(f"{attribute.__name__} is not in the answer")

    async def send(self, admin: Any, command: Any, label: str = "", **options: Any) -> Any:
        """Sends a command to the root endpoint and returns its answer. With a ``label`` the
        time and the messages of the exchange are checked."""
        mark = self.native.mark()
        started = time.monotonic()
        try:
            return await admin.SendCommand(NODE_ID, 0, command, **options)
        finally:
            seconds = time.monotonic() - started
            if label:
                # What acknowledges the answer goes out after the answer was handed over.
                await asyncio.sleep(0.3)
                self.exchange(label, mark, seconds)

    def exchange(self, label: str, mark: int, seconds: float) -> None:
        self.report.seconds[label] = round(seconds, 3)
        self.report.check(f"{label}/in-time", seconds < ANSWER_LIMIT_SECONDS, f"{seconds * 1000:.0f} ms")
        again = self.native.since(mark, r"Retransmitting MessageCounter|DUPLICATE|duplicate message")
        self.report.check(f"{label}/sent-once", not again, again)
        replies = self.native.since(mark, r"Msg RX .*InvokeCommandResponse")
        self.report.check(f"{label}/one-response-message", len(replies) == 1, replies)

    async def refusal(self, admin: Any, command: Any, **options: Any) -> Any:
        """The status a command is refused with, or its answer when it is not refused."""
        try:
            return await self.send(admin, command, **options)
        except InteractionModelError as error:
            return error.status

    async def challenge(self, admin: Any) -> bytes:
        """The attestation challenge of the session to the device, which is set up if there is
        none."""
        device = await admin.GetConnectedDevice(NODE_ID, allowPASE=False)
        return device.attestationChallenge

    # -- the steps -------------------------------------------------------------------------

    async def arm(self, admin: Any, breadcrumb: int, label: str = "", seconds: int = FAIL_SAFE_SECONDS) -> Any:
        return await self.send(
            admin, GenComm.Commands.ArmFailSafe(expiryLengthSeconds=seconds, breadcrumb=breadcrumb), label
        )

    async def give_up(self, admin: Any) -> None:
        answer = await self.arm(admin, 0, seconds=0)
        if answer.errorCode != OK:
            raise RuntimeError(f"the fail-safe is not given up: {answer}")

    async def request_csr(self, admin: Any, label: str) -> Any:
        """``CSRRequest``, with every rule for its answer."""
        check = self.report
        challenge = await self.challenge(admin)
        check.equal(f"{label}/challenge-length", len(challenge), 16)
        nonce = os.urandom(32)
        answer = await self.send(admin, OpCreds.Commands.CSRRequest(CSRNonce=nonce), label)

        elements = answer.NOCSRElements
        fields = certificate_fields(elements)
        check.equal(f"{label}/elements-tags-in-order", list(fields), [1, 2])
        csr = fields[1]
        check.equal(f"{label}/nonce", fields[2], nonce)
        # Anonymous structure, shortest lengths, nothing behind it.
        canonical = b"\x15" + octets(1, csr) + octets(2, nonce) + b"\x18"
        check.check(f"{label}/elements-canonical", elements == canonical, elements.hex())
        check.check(f"{label}/elements-length", len(elements) <= 900, len(elements))

        signature = answer.attestationSignature
        check.equal(f"{label}/signature-length", len(signature), 64)
        der = encode_dss_signature(int.from_bytes(signature[:32], "big"), int.from_bytes(signature[32:], "big"))
        try:
            self.device_certificate().public_key().verify(der, elements + challenge, ec.ECDSA(hashes.SHA256()))
            check.check(f"{label}/signature-with-challenge", True)
        except Exception as error:
            check.check(f"{label}/signature-with-challenge", False, repr(error))
        check.check(f"{label}/challenge-not-shown", challenge not in elements)

        request = x509.load_der_x509_csr(csr)
        check.check(f"{label}/csr-self-signature", request.is_signature_valid)
        key = request.public_key()
        check.check(f"{label}/csr-key", isinstance(key.curve, ec.SECP256R1), key.curve.name)
        check.equal(f"{label}/csr-algorithm", request.signature_algorithm_oid._name, "ecdsa-with-SHA256")
        check.equal(f"{label}/csr-subject", request.subject.rfc4514_string(), "O=CSR")
        check.equal(f"{label}/csr-extensions", len(list(request.extensions)), 0)
        check.check(f"{label}/csr-der", request.public_bytes(serialization.Encoding.DER) == csr, f"{len(csr)} bytes")
        return answer

    def device_certificate(self) -> x509.Certificate:
        if self.dac is None:
            raise RuntimeError("the device attestation certificate was not read")
        return self.dac

    async def attestation(self, admin: Any, label: str) -> None:
        """The device attestation over the operational session: an ecosystem may ask again."""
        check = self.report
        kinds = OpCreds.Enums.CertificateChainTypeEnum
        answer = await self.send(admin, OpCreds.Commands.CertificateChainRequest(kinds.kDACCertificate))
        self.dac = x509.load_der_x509_certificate(answer.certificate)
        answer = await self.send(admin, OpCreds.Commands.CertificateChainRequest(kinds.kPAICertificate))
        issuer = x509.load_der_x509_certificate(answer.certificate)
        self.dac.verify_directly_issued_by(issuer)
        nonce = os.urandom(32)
        challenge = await self.challenge(admin)
        answer = await self.send(admin, OpCreds.Commands.AttestationRequest(attestationNonce=nonce))
        elements = answer.attestationElements
        fields = certificate_fields(elements)
        check.equal(f"{label}/attestation-tags-in-order", list(fields), [1, 2, 3])
        check.equal(f"{label}/attestation-nonce", fields[2], nonce)
        raw = answer.attestationSignature
        der = encode_dss_signature(int.from_bytes(raw[:32], "big"), int.from_bytes(raw[32:], "big"))
        try:
            self.dac.public_key().verify(der, elements + challenge, ec.ECDSA(hashes.SHA256()))
            check.check(f"{label}/attestation-signature", True)
        except Exception as error:
            check.check(f"{label}/attestation-signature", False, repr(error))

    async def tables(self, admin: Any, label: str, *, fabrics: list[int], own: int, pending: bytes | None) -> None:
        """What an administrator reads about the fabrics, filtered and not."""
        check = self.report
        attributes = OpCreds.Attributes
        for filtered, expected in ((True, [own]), (False, fabrics)):
            view = "filtered" if filtered else "all"
            entries = await self.read(admin, attributes.Fabrics, filtered=filtered)
            check.equal(f"{label}/fabrics-{view}", sorted(entry.fabricIndex for entry in entries), expected)
            nocs = await self.read(admin, attributes.NOCs, filtered=filtered)
            check.equal(f"{label}/nocs-{view}", sorted(entry.fabricIndex for entry in nocs), expected)
        certificates = await self.read(admin, attributes.TrustedRootCertificates)
        check.equal(f"{label}/root-count", len(certificates), len(fabrics) + (pending is not None))
        if pending is not None:
            check.check(f"{label}/pending-root-is-listed", certificates[-1:] == [pending])
        keys = {entry.rootPublicKey for entry in await self.read(admin, attributes.Fabrics, filtered=False)}
        listed = {certificate_fields(certificate)[9] for certificate in certificates}
        check.check(f"{label}/every-fabric-has-its-root", keys <= listed)
        check.equal(f"{label}/commissioned", await self.read(admin, attributes.CommissionedFabrics), len(fabrics))
        check.equal(f"{label}/supported", await self.read(admin, attributes.SupportedFabrics), self.supported)
        check.equal(f"{label}/current-index", await self.read(admin, attributes.CurrentFabricIndex), own)

    async def everything(self, admin: Any, label: str) -> None:
        """A read of the whole device, which has a value for every attribute it lists."""
        started = time.monotonic()
        device = await admin.ReadAttribute(NODE_ID, [()])
        self.report.seconds[f"{label}/everything"] = round(time.monotonic() - started, 3)
        self.report.check(f"{label}/every-endpoint", len(device) >= self.args.endpoints, len(device))
        broken = [
            f"{endpoint}/{getattr(attribute, '__name__', attribute)}: {value.Reason}"
            for endpoint, clusters in device.items()
            for values in clusters.values()
            for attribute, value in values.items()
            if type(value).__name__ == "ValueDecodeFailure"
        ]
        self.report.check(f"{label}/every-value", not broken, broken)

    async def data_version(self, admin: Any, cluster: Any) -> int:
        """The data version of a cluster of the root endpoint."""
        answer = await admin.ReadAttribute(NODE_ID, [(0, cluster)])
        return answer[0][cluster][Clusters.Attribute.DataVersion]

    async def breadcrumb(self, admin: Any) -> int:
        return await self.read(admin, GenComm.Attributes.Breadcrumb)

    async def fabric_indices(self, admin: Any) -> list[int]:
        entries = await self.read(admin, OpCreds.Attributes.Fabrics, filtered=False)
        return sorted(entry.fabricIndex for entry in entries)

    async def add_root(self, admin: Any, certificate: bytes, label: str) -> bool:
        """``AddTrustedRootCertificate``: a status and nothing else answers it."""
        command = OpCreds.Commands.AddTrustedRootCertificate(certificate)
        mark = self.native.mark()
        try:
            answer = await self.send(admin, command, label)
        except InteractionModelError as error:
            return self.report.check(f"{label}/accepted", False, error)
        # The answer as the controller's stack prints it: one status for the command's path,
        # without a cluster status or a reference to the command, and an answer to it is wanted.
        printed = "".join("".join(self.native.lines[mark:]).split())
        answers = re.findall(r"InvokeResponseMessage=(.*?InteractionModelRevision=\d+)", printed)
        form = (
            r"\{suppressResponse=false,InvokeResponseIBs=\[InvokeResponseIB=\{CommandStatusIB=\{"
            r"CommandPathIB=\{EndpointId=0x0,ClusterId=0x3e,CommandId=0xb,\},"
            r"StatusIB=\{status=0x00\(SUCCESS\),\},\},\},\],InteractionModelRevision=\d+"
        )
        self.report.check(f"{label}/form", len(answers) == 1 and bool(re.fullmatch(form, answers[0])), answers)
        return self.report.check(f"{label}/accepted", answer is None, answer)

    async def join(
        self,
        label: str,
        *,
        number: int,
        intermediate: bool = False,
        resumed: bool = False,
        bystander: Any = None,
        tag: int | None = None,
    ) -> Any:
        """Adds fabric ``number`` over the operational session of the first administrator and
        returns its controller. With a ``tag`` the administrators of the new fabric are the
        holders of that CASE authenticated tag, which is how an ecosystem names a group of its
        own controllers."""
        check = self.report
        admin = self.admin
        before = await self.fabric_indices(admin)
        own = await self.read(admin, OpCreds.Attributes.CurrentFabricIndex)
        challenge = await self.challenge(admin)
        if resumed:
            await self.resume(challenge, label)

        answer = await self.arm(admin, 1, f"{label}/arm")
        check.equal(f"{label}/arm/error-code", answer.errorCode, OK)
        check.equal(f"{label}/arm/breadcrumb", await self.breadcrumb(admin), 1)

        other = self.administrator(number, intermediate=intermediate, tag=tag)
        csr = await self.request_csr(admin, f"{label}/csr")
        chain = await other.IssueNOCChain(csr, NODE_ID)
        has_intermediate = bool(chain.icacBytes)
        check.equal(f"{label}/chain-has-intermediate", has_intermediate, intermediate)
        await asyncio.sleep(PAUSE_SECONDS)

        await self.add_root(admin, chain.rcacBytes, f"{label}/root")
        await self.tables(admin, f"{label}/pending", fabrics=before, own=own, pending=chain.rcacBytes)
        await self.everything(admin, f"{label}/pending")
        # The fail-safe is armed anew before it ends, by the one who holds it.
        answer = await self.arm(admin, 2, f"{label}/arm-again")
        check.equal(f"{label}/arm-again/error-code", answer.errorCode, OK)
        check.equal(f"{label}/arm-again/breadcrumb", await self.breadcrumb(admin), 2)
        again = await self.refusal(admin, OpCreds.Commands.AddTrustedRootCertificate(chain.rcacBytes))
        check.equal(f"{label}/second-root-refused", again, Status.ConstraintError)
        if bystander is not None:
            await self.other_administrator(bystander, chain.rcacBytes, f"{label}/other-admin")

        command = OpCreds.Commands.AddNOC(
            NOCValue=chain.nocBytes,
            ICACValue=chain.icacBytes or None,
            IPKValue=chain.ipkBytes,
            caseAdminSubject=0xFFFF_FFFD_0000_0000 | tag if tag else other.nodeId,
            adminVendorId=other.fabricAdmin.vendorId,
        )
        answer = await self.send(admin, command, f"{label}/noc")
        if not check.equal(f"{label}/noc/status", answer.statusCode, NOC_OK):
            raise RuntimeError(f"AddNOC was answered with {answer}")
        index = answer.fabricIndex
        check.check(f"{label}/noc/new-index", index is not None and index not in before, answer)
        after = sorted([*before, index])
        await self.tables(admin, f"{label}/added", fabrics=after, own=own, pending=None)
        # The fail-safe belongs to the new fabric now.
        answer = await self.arm(admin, 3)
        check.equal(f"{label}/added/fail-safe-moved", answer.errorCode, BUSY)

        answer = await self.send(other, GenComm.Commands.CommissioningComplete(), f"{label}/complete")
        check.equal(f"{label}/complete/error-code", answer.errorCode, OK)
        check.equal(f"{label}/complete/breadcrumb", await self.breadcrumb(other), 0)
        await self.tables(other, f"{label}/new-fabric", fabrics=after, own=index, pending=None)
        await self.tables(admin, f"{label}/first-fabric", fabrics=after, own=own, pending=None)
        await self.access_event(other, own, f"{label}/new-fabric")
        return other

    async def resume(self, challenge: bytes, label: str) -> None:
        """Drops the session and asks the device to resume it. A device may do so, or answer
        with a full handshake: either way the challenge is a new one."""
        mark = self.native.mark()
        self.admin.ExpireSessions(NODE_ID)
        fresh = await self.challenge(self.admin)
        await asyncio.sleep(0.3)
        answers = self.native.since(mark, r"Msg RX .*CASE_Sigma2")
        self.report.check(f"{label}/one-handshake", len(answers) == 1, answers)
        self.report.check(f"{label}/new-challenge", fresh != challenge)
        self.report.facts["resumed"] = bool(self.native.since(mark, r"Msg RX .*CASE_Sigma2Resume"))

    async def access_event(self, other: Any, first: int, label: str) -> None:
        """The event for the access entry that ``AddNOC`` made names who sent it: over an
        operational session that is a node, and no passcode."""
        events = await other.ReadEvent(NODE_ID, [(0, Acl.Events.AccessControlEntryChanged, 0)])
        entries = [event.Data for event in events]
        seen = [(entry.adminNodeID, entry.adminPasscodeID) for entry in entries]
        self.report.equal(f"{label}/access-event", seen, [(self.admin.nodeId, Clusters.Types.NullValue)])

    async def other_administrator(self, other: Any, root: bytes, label: str) -> None:
        """While the fail-safe belongs to one fabric, the administrator of another reads as
        always, and gets nowhere with the commands of a commissioning."""
        check = self.report
        check.equal(f"{label}/reads-breadcrumb", await self.breadcrumb(other), 2)
        answer = await self.arm(other, 7)
        check.equal(f"{label}/arm-refused", answer.errorCode, BUSY)
        check.equal(f"{label}/breadcrumb-untouched", await self.breadcrumb(self.admin), 2)
        answer = await self.refusal(other, OpCreds.Commands.CSRRequest(CSRNonce=os.urandom(32)))
        check.equal(f"{label}/csr-refused", answer, Status.FailsafeRequired)
        answer = await self.refusal(other, OpCreds.Commands.AddTrustedRootCertificate(root))
        check.equal(f"{label}/root-refused", answer, Status.FailsafeRequired)

    async def abandoned(self, label: str) -> None:
        """What was seen of the ecosystem: it stops after the root certificate. The device
        goes back to where it was when the fail-safe ends, not before, and a new attempt has
        everything at its disposal."""
        check = self.report
        admin = self.admin
        before = await self.fabric_indices(admin)
        own = await self.read(admin, OpCreds.Attributes.CurrentFabricIndex)
        armed = time.monotonic()
        await self.arm(admin, 1)
        answer = await self.send(admin, OpCreds.Commands.CSRRequest(CSRNonce=os.urandom(32)))
        await asyncio.sleep(PAUSE_SECONDS)
        chain = await self.administrator(0xD).IssueNOCChain(answer, NODE_ID)
        await self.add_root(admin, chain.rcacBytes, f"{label}/root")
        await asyncio.sleep(FAIL_SAFE_SECONDS - 5 - (time.monotonic() - armed))
        check.equal(f"{label}/still-armed", await self.breadcrumb(admin), 1)
        version = await self.data_version(admin, GenComm)
        await self.tables(admin, f"{label}/still-pending", fabrics=before, own=own, pending=chain.rcacBytes)
        await asyncio.sleep(FAIL_SAFE_SECONDS + 3 - (time.monotonic() - armed))
        check.equal(f"{label}/ended", await self.breadcrumb(admin), 0)
        later = await self.data_version(admin, GenComm)
        check.check(f"{label}/breadcrumb-has-a-new-version", later != version, later)
        await self.tables(admin, f"{label}/rolled-back", fabrics=before, own=own, pending=None)
        answer = await self.refusal(admin, OpCreds.Commands.AddTrustedRootCertificate(chain.rcacBytes))
        check.equal(f"{label}/root-needs-a-fail-safe", answer, Status.FailsafeRequired)

    async def root_certificates(self, label: str) -> None:
        """Every root the reference device takes is taken, and the other way round."""
        for root in roots():
            await self.arm(self.admin, 1)
            answer = await self.refusal(self.admin, OpCreds.Commands.AddTrustedRootCertificate(root.certificate()))
            expected = None if root.accepted else Status.InvalidCommand
            self.report.equal(f"{label}/{root.name}", answer, expected)
            await self.give_up(self.admin)

    async def node_certificates(self, label: str) -> None:
        """Every chain the reference device takes in ``AddNOC`` is taken, and the other way
        round. Nobody completes these fabrics: each is gone when its short fail-safe ends."""
        admin = self.admin
        before = await self.fabric_indices(admin)
        for chain in chains():
            await self.arm(admin, 1, seconds=CHAIN_FAIL_SAFE_SECONDS)
            answer = await self.send(admin, OpCreds.Commands.CSRRequest(CSRNonce=os.urandom(32)))
            request = x509.load_der_x509_csr(certificate_fields(answer.NOCSRElements)[1])
            root, intermediate, node = chain.certificates(request.public_key())
            answer = await self.refusal(admin, OpCreds.Commands.AddTrustedRootCertificate(root))
            self.report.equal(f"{label}/{chain.name}/root", answer, None)
            command = OpCreds.Commands.AddNOC(
                NOCValue=node,
                ICACValue=intermediate,
                IPKValue=os.urandom(16),
                caseAdminSubject=ADMIN_ID,
                adminVendorId=0xFFF1,
            )
            answer = await self.refusal(admin, command)
            status = getattr(answer, "statusCode", answer)
            expected = NOC_OK if chain.accepted else NOC_INVALID
            self.report.equal(f"{label}/{chain.name}/noc", status, expected)
            if status == NOC_OK:
                deadline = time.monotonic() + CHAIN_FAIL_SAFE_SECONDS + ANSWER_LIMIT_SECONDS
                while (left := await self.fabric_indices(admin)) != before and time.monotonic() < deadline:
                    await asyncio.sleep(0.5)
                self.report.equal(f"{label}/{chain.name}/rolled-back", left, before)
            else:
                await self.give_up(admin)

    async def single_rules(self, other: Any, label: str) -> None:
        """Rules a commissioner may lean on that the usual order of the steps does not touch."""
        check = self.report
        admin = self.admin
        csr = OpCreds.Commands.CSRRequest
        check.equal(
            f"{label}/csr-without-fail-safe",
            await self.refusal(admin, csr(CSRNonce=os.urandom(32))),
            Status.FailsafeRequired,
        )
        # The root before the request for a certificate.
        await self.arm(admin, 1)
        root = roots()[0].certificate()
        check.equal(
            f"{label}/root-first", await self.refusal(admin, OpCreds.Commands.AddTrustedRootCertificate(root)), None
        )
        answer = await self.refusal(admin, csr(CSRNonce=os.urandom(32)))
        check.check(f"{label}/csr-after-root", hasattr(answer, "NOCSRElements"), type(answer).__name__)
        check.equal(
            f"{label}/short-nonce-refused",
            await self.refusal(admin, csr(CSRNonce=os.urandom(31))),
            Status.InvalidCommand,
        )
        await self.give_up(admin)
        # A lost answer makes a commissioner ask again.
        await self.arm(admin, 1)
        await self.send(admin, csr(CSRNonce=os.urandom(32)))
        answer = await self.refusal(admin, csr(CSRNonce=os.urandom(32)))
        check.check(f"{label}/csr-again", hasattr(answer, "NOCSRElements"), answer if answer else "none")
        await self.give_up(admin)
        # A command with a deadline is answered in the same form.
        await self.arm(admin, 1)
        answer = await self.refusal(admin, OpCreds.Commands.AddTrustedRootCertificate(root), timedRequestTimeoutMs=2000)
        check.equal(f"{label}/timed-root", answer, None)
        # Only the fabric that armed the fail-safe ends it.
        answer = await self.arm(other, 0, seconds=0)
        check.equal(f"{label}/other-admin-cannot-end-it", answer.errorCode, BUSY)
        check.equal(f"{label}/fail-safe-survives-other-admin", await self.breadcrumb(admin), 1)
        await self.give_up(admin)
        check.equal(f"{label}/given-up", await self.breadcrumb(admin), 0)

    async def subscribe(self) -> Any:
        """The subscription an ecosystem has: everything on the device."""
        return await self.admin.ReadAttribute(NODE_ID, [()], reportInterval=(0, 60), autoResubscribe=False)

    async def last_reports(self, reports: list[tuple[str, Any]], label: str) -> None:
        """What the subscription said last is what a read says."""
        await asyncio.sleep(2)
        values = dict(reports)
        count = len(await self.fabric_indices(self.admin))
        self.report.equal(f"{label}/commissioned-fabrics", values.get("CommissionedFabrics"), count)
        self.report.equal(f"{label}/breadcrumb", values.get("Breadcrumb"), await self.breadcrumb(self.admin))

    async def run(self) -> None:
        check = self.report
        LOG.info("commissioning")
        found = sdk("discovery").FilterType.LONG_DISCRIMINATOR
        await self.admin.CommissionOnNetwork(NODE_ID, int(os.environ["PROBE_PASSCODE"]), found, self.args.discriminator)
        self.supported = await self.read(self.admin, OpCreds.Attributes.SupportedFabrics)
        info = await self.read(self.admin, GenComm.Attributes.BasicCommissioningInfo)
        check.check("info/fail-safe-seconds", info.failSafeExpiryLengthSeconds >= FAIL_SAFE_SECONDS, info)
        check.check(
            "info/cumulative-seconds",
            info.maxCumulativeFailsafeSeconds >= max(info.failSafeExpiryLengthSeconds, 180),
            info,
        )
        paths = Clusters.BasicInformation.Attributes.MaxPathsPerInvoke
        check.facts["paths-per-invoke"] = await self.read(self.admin, paths)
        await self.attestation(self.admin, "attestation")

        subscription = None
        reports: list[tuple[str, Any]] = []
        failures: list[int] = []
        if self.args.subscribe:
            started = time.monotonic()
            subscription = await self.subscribe()
            check.seconds["subscribe"] = round(time.monotonic() - started, 3)
            self.endpoints = len(subscription.GetAttributes())

            def changed(path: Any, transaction: Any) -> None:
                name = path.AttributeType.__name__
                reports.append((name, transaction.GetAttribute(path)))

            subscription.SetAttributeUpdateCallback(changed)
            subscription.SetErrorCallback(lambda error, _transaction: failures.append(error))
        check.check("endpoints", self.endpoints >= self.args.endpoints, self.endpoints)

        second = await self.join("first-session", number=2)
        if subscription is not None:
            await self.last_reports(reports, "subscription/added")
            names = {name for name, _ in reports}
            check.check("subscription/fabrics-reported", "Fabrics" in names, sorted(names))
        await self.abandoned("abandoned")
        if subscription is not None:
            await self.last_reports(reports, "subscription/abandoned")
        third = await self.join(
            "resumed-session", number=3, intermediate=True, resumed=True, bystander=second, tag=0x0001_0001
        )
        if subscription is not None:
            await self.last_reports(reports, "subscription/added-again")
        await self.single_rules(second, "rules")
        await self.root_certificates("roots")
        await self.node_certificates("chains")
        if subscription is not None:
            check.check("subscription/alive", not failures, failures)
            subscription.Shutdown()
        for admin, name in ((self.admin, "first"), (second, "second"), (third, "third")):
            check.equal(f"end/{name}-admin-reads", await self.breadcrumb(admin), 0)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--discriminator", type=int, required=True)
    parser.add_argument("--storage", type=Path, required=True)
    parser.add_argument("--paa-dir", type=Path, required=True)
    parser.add_argument("--report", type=Path, required=True)
    parser.add_argument("--endpoints", type=int, default=0, help="how many endpoints the device has at least")
    parser.add_argument("--subscribe", action="store_true", help="subscribe to the whole device meanwhile")
    args = parser.parse_args()

    native = NativeLog()
    logging.basicConfig(level=logging.DEBUG, stream=sys.stdout, format="%(asctime)s.%(msecs)03d %(name)s %(message)s")
    logging.getLogger("asyncio").setLevel(logging.WARNING)
    logging.getLogger().addHandler(native)

    probe = Probe(args, native)
    error = None
    try:
        asyncio.run(probe.run())
    except Exception as failure:
        LOG.exception("the probe stopped")
        error = f"{type(failure).__name__}: {failure}"
    outcome = {
        "error": error,
        "checks": probe.report.checks,
        "seconds": probe.report.seconds,
        "facts": probe.report.facts,
        "endpoints": probe.endpoints,
    }
    args.report.write_text(json.dumps(outcome, indent=1) + "\n", encoding="utf-8")
    LOG.info("the report is written")
    with contextlib.suppress(Exception):
        probe.authorities.Shutdown()
        probe.stack.Shutdown()
    sys.stdout.flush()
    # The controller's own threads may outlive a stack that was shut down in the middle.
    os._exit(0 if error is None else 1)


if __name__ == "__main__":
    main()
