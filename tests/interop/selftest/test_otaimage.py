"""The image files the update scenarios hand to the controller must be what the format says."""

from __future__ import annotations

import hashlib
import struct

import pytest

from harness.otaimage import FILE_IDENTIFIER, OtaImage, pattern


def test_a_small_image_is_laid_out_byte_by_byte() -> None:
    payload = b"\x01\x02\x03"
    image = OtaImage(vendor_id=0xFFF1, product_id=0x8004, software_version=2, payload=payload).build()

    header = (
        b"\x15"  # structure
        b"\x25\x00\xf1\xff"  # 0: vendor id, 16 bits
        b"\x25\x01\x04\x80"  # 1: product id, 16 bits
        b"\x24\x02\x02"  # 2: software version, 8 bits
        b"\x2c\x03\x032.0"  # 3: version string
        b"\x24\x04\x03"  # 4: payload size
        b"\x24\x08\x01"  # 8: digest type, SHA-256
        b"\x30\x09\x20" + hashlib.sha256(payload).digest() + b"\x18"  # 9: digest, end of structure
    )
    assert image == struct.pack("<IQI", FILE_IDENTIFIER, 16 + len(header) + 3, len(header)) + header + payload


def test_the_range_of_versions_stands_between_the_size_and_the_digest() -> None:
    image = OtaImage(
        vendor_id=1,
        product_id=2,
        software_version=0x0102_0304,
        payload=b"x",
        software_version_string="1.2.3.4",
        min_applicable_version=300,
        max_applicable_version=0x0102_0303,
    )
    header = image.header()
    assert b"\x26\x02\x04\x03\x02\x01" in header
    assert b"\x2c\x03\x071.2.3.4" in header
    assert header.index(b"\x24\x04\x01") < header.index(b"\x25\x05\x2c\x01") < header.index(b"\x26\x06\x03\x03\x02\x01")
    assert header.index(b"\x26\x06\x03\x03\x02\x01") < header.index(b"\x24\x08\x01")


def test_the_total_size_counts_prefix_header_and_payload() -> None:
    payload = pattern(5000)
    image = OtaImage(vendor_id=0xFFF1, product_id=0x8004, software_version=3, payload=payload).build()
    identifier, total, header_size = struct.unpack_from("<IQI", image)
    assert identifier == FILE_IDENTIFIER
    assert total == len(image)
    assert image[16 + header_size :] == payload


def test_the_pattern_is_no_run_of_one_value() -> None:
    assert len(set(pattern(4096))) == 256
    assert pattern(100) == pattern(200)[:100]


def test_a_number_beyond_64_bits_is_refused() -> None:
    with pytest.raises(ValueError):
        OtaImage(vendor_id=1, product_id=2, software_version=1 << 64, payload=b"x").build()
