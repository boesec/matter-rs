"""Matter onboarding payload helpers.

The harness computes the manual pairing code and the QR text from the configured passcode and
discriminator: it treats both as secrets before any tool prints them, and it hands them to the
controller under test, which takes a device by either.
"""

from __future__ import annotations

# Verhoeff check digit tables (multiplication, permutation and inverse).
_D = (
    (0, 1, 2, 3, 4, 5, 6, 7, 8, 9),
    (1, 2, 3, 4, 0, 6, 7, 8, 9, 5),
    (2, 3, 4, 0, 1, 7, 8, 9, 5, 6),
    (3, 4, 0, 1, 2, 8, 9, 5, 6, 7),
    (4, 0, 1, 2, 3, 9, 5, 6, 7, 8),
    (5, 9, 8, 7, 6, 0, 4, 3, 2, 1),
    (6, 5, 9, 8, 7, 1, 0, 4, 3, 2),
    (7, 6, 5, 9, 8, 2, 1, 0, 4, 3),
    (8, 7, 6, 5, 9, 3, 2, 1, 0, 4),
    (9, 8, 7, 6, 5, 4, 3, 2, 1, 0),
)
_P = (
    (0, 1, 2, 3, 4, 5, 6, 7, 8, 9),
    (1, 5, 7, 6, 2, 8, 3, 0, 9, 4),
    (5, 8, 0, 3, 7, 9, 6, 1, 4, 2),
    (8, 9, 1, 6, 0, 4, 3, 5, 2, 7),
    (9, 4, 5, 3, 1, 2, 6, 8, 7, 0),
    (4, 2, 8, 6, 5, 7, 3, 9, 0, 1),
    (2, 7, 9, 3, 8, 0, 6, 4, 1, 5),
    (7, 0, 4, 6, 9, 1, 3, 2, 5, 8),
)
_INV = (0, 4, 3, 2, 1, 5, 6, 7, 8, 9)


def verhoeff_check_digit(digits: str) -> str:
    """Return the Verhoeff check digit for a string of decimal digits."""
    c = 0
    for i, ch in enumerate(reversed(digits)):
        c = _D[c][_P[(i + 1) % 8][int(ch)]]
    return str(_INV[c])


def manual_pairing_code(passcode: int, discriminator: int) -> str:
    """Return the 11-digit manual pairing code for a passcode and a 12-bit discriminator.

    Layout (Matter core specification, manual pairing code): digit 1 carries the
    vendor/product-present flag and the top two bits of the discriminator, digits 2 to 6 carry the
    next two discriminator bits and the low 14 bits of the passcode, digits 7 to 10 the remaining
    13 passcode bits, digit 11 is the Verhoeff check digit.
    """
    if not 0 <= discriminator <= 0xFFF:
        raise ValueError(f"discriminator out of range: {discriminator}")
    if not 0 < passcode < 2**27:
        raise ValueError(f"passcode out of range: {passcode}")
    digit1 = (discriminator >> 10) & 0x3
    digits_2_6 = ((discriminator >> 8) & 0x3) << 14 | (passcode & 0x3FFF)
    digits_7_10 = passcode >> 14
    body = f"{digit1:01d}{digits_2_6:05d}{digits_7_10:04d}"
    return body + verhoeff_check_digit(body)


# The alphabet of the QR text, 38 characters (Matter core specification, onboarding payload).
_BASE38 = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ-."
# How many characters a group of one, two or three bytes becomes.
_BASE38_CHARS = {1: 2, 2: 4, 3: 5}
# Bit 2 of the discovery capabilities: the device is found on the IP network.
ON_NETWORK = 0x04
QR_PREFIX = "MT:"


def qr_text(
    passcode: int,
    discriminator: int,
    vendor_id: int,
    product_id: int,
    *,
    discovery_capabilities: int = ON_NETWORK,
    commissioning_flow: int = 0,
) -> str:
    """Return the QR text (``MT:...``) of a device without optional data.

    Layout (Matter core specification, QR code): 88 bits, least significant first: 3 bits
    version (0), 16 bits vendor id, 16 bits product id, 2 bits commissioning flow, 8 bits
    discovery capabilities, 12 bits discriminator, 27 bits passcode, 4 bits padding. The eleven
    bytes are written in groups of three, each group as base-38 digits, least significant first.
    """
    if not 0 <= discriminator <= 0xFFF:
        raise ValueError(f"discriminator out of range: {discriminator}")
    if not 0 < passcode < 2**27:
        raise ValueError(f"passcode out of range: {passcode}")
    if not (0 <= vendor_id <= 0xFFFF and 0 <= product_id <= 0xFFFF):
        raise ValueError("vendor or product id out of range")
    if not (0 <= commissioning_flow <= 3 and 0 <= discovery_capabilities <= 0xFF):
        raise ValueError("commissioning flow or discovery capabilities out of range")
    bits = 0
    offset = 3  # the version, zero
    for value, width in (
        (vendor_id, 16),
        (product_id, 16),
        (commissioning_flow, 2),
        (discovery_capabilities, 8),
        (discriminator, 12),
        (passcode, 27),
    ):
        bits |= value << offset
        offset += width
    data = bits.to_bytes(11, "little")
    text = []
    for start in range(0, len(data), 3):
        group = data[start : start + 3]
        number = int.from_bytes(group, "little")
        for _ in range(_BASE38_CHARS[len(group)]):
            number, digit = divmod(number, 38)
            text.append(_BASE38[digit])
    return QR_PREFIX + "".join(text)
