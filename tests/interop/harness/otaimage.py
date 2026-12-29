"""Build Matter OTA software image files for the update scenarios.

The file format is the one of the Matter specification (section 11.21, "OTA Software Image
File Format"): a fixed prefix (file identifier, total size, header size, all little-endian),
a header that is one TLV structure with context tags 0 to 9, and the payload. The digest in
the header is the SHA-256 of the payload.

The builder is written for the harness alone, so that the image the controller under test
reads and the device checks does not come from the code under test.
"""

from __future__ import annotations

import hashlib
import struct
from dataclasses import dataclass

FILE_IDENTIFIER = 0x1BEEF11E
# The IANA "Named Information Hash Algorithm" id of SHA-256.
SHA_256 = 1

_STRUCTURE = 0x15
_END = 0x18
_CONTEXT = 0x20
_UINT = 0x04
_UTF8 = 0x0C
_OCTETS = 0x10


def _unsigned(tag: int, value: int) -> bytes:
    """An unsigned integer with a context tag, in the shortest of the four widths."""
    for width, code in ((1, "<B"), (2, "<H"), (4, "<I"), (8, "<Q")):
        if value < 1 << (8 * width):
            return bytes([_CONTEXT | (_UINT + (width.bit_length() - 1)), tag]) + struct.pack(code, value)
    raise ValueError(f"{value} does not fit an unsigned integer of 64 bits")


def _string(kind: int, tag: int, value: bytes) -> bytes:
    """A UTF-8 or octet string with a context tag and a length of one or two bytes."""
    if len(value) < 0x100:
        return bytes([_CONTEXT | kind, tag, len(value)]) + value
    if len(value) < 0x10000:
        return bytes([_CONTEXT | (kind + 1), tag]) + struct.pack("<H", len(value)) + value
    raise ValueError("the string is longer than a header holds")


@dataclass(frozen=True)
class OtaImage:
    """What an image file says about itself, and its payload."""

    vendor_id: int
    product_id: int
    software_version: int
    payload: bytes
    software_version_string: str | None = None
    min_applicable_version: int | None = None
    max_applicable_version: int | None = None

    @property
    def version_string(self) -> str:
        return self.software_version_string or f"{self.software_version}.0"

    def header(self) -> bytes:
        """The header: one anonymous TLV structure."""
        fields = [
            _unsigned(0, self.vendor_id),
            _unsigned(1, self.product_id),
            _unsigned(2, self.software_version),
            _string(_UTF8, 3, self.version_string.encode()),
            _unsigned(4, len(self.payload)),
        ]
        if self.min_applicable_version is not None:
            fields.append(_unsigned(5, self.min_applicable_version))
        if self.max_applicable_version is not None:
            fields.append(_unsigned(6, self.max_applicable_version))
        fields.append(_unsigned(8, SHA_256))
        fields.append(_string(_OCTETS, 9, hashlib.sha256(self.payload).digest()))
        return bytes([_STRUCTURE]) + b"".join(fields) + bytes([_END])

    def build(self) -> bytes:
        """The whole file."""
        header = self.header()
        total = 16 + len(header) + len(self.payload)
        return struct.pack("<IQI", FILE_IDENTIFIER, total, len(header)) + header + self.payload


def pattern(size: int) -> bytes:
    """``size`` bytes that are no run of one value and the same in every run."""
    return bytes((index * 31 + (index >> 8)) & 0xFF for index in range(size))
