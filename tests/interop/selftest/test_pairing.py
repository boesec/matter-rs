"""The manual pairing code the harness treats as a secret must be the one the tools print."""

from __future__ import annotations

import pytest

from harness.pairing import manual_pairing_code, qr_text, verhoeff_check_digit


def test_manual_pairing_code_matches_the_well_known_development_vector() -> None:
    # Passcode 20202021 with discriminator 3840 is the development default of every Matter SDK;
    # its manual pairing code is printed by all of them.
    assert manual_pairing_code(20202021, 3840) == "34970112332"


def test_verhoeff_check_digit_of_the_development_vector() -> None:
    assert verhoeff_check_digit("3497011233") == "2"


@pytest.mark.parametrize(("passcode", "discriminator"), [(0, 3840), (2**27, 3840), (20202021, 4096), (20202021, -1)])
def test_out_of_range_inputs_are_rejected(passcode: int, discriminator: int) -> None:
    with pytest.raises(ValueError):
        manual_pairing_code(passcode, discriminator)


def test_qr_text_matches_the_well_known_development_vector() -> None:
    # The QR text every Matter SDK example prints for its development defaults: vendor 0xFFF1,
    # product 0x8001, discoverable over BLE (bit 1), discriminator 3840, passcode 20202021.
    assert qr_text(20202021, 3840, 0xFFF1, 0x8001, discovery_capabilities=0x02) == "MT:-24J042C00KA0648G00"


def test_qr_text_says_on_network_by_default() -> None:
    assert qr_text(20202021, 3840, 0xFFF1, 0x8001) == "MT:-24J0AFN00KA0648G00"


@pytest.mark.parametrize(
    ("passcode", "discriminator", "vendor", "product"),
    [
        (0, 3840, 0xFFF1, 0x8001),
        (20202021, 4096, 0xFFF1, 0x8001),
        (20202021, 3840, 0x10000, 1),
        (20202021, 3840, 1, -1),
    ],
)
def test_qr_text_rejects_out_of_range_inputs(passcode: int, discriminator: int, vendor: int, product: int) -> None:
    with pytest.raises(ValueError):
        qr_text(passcode, discriminator, vendor, product)
