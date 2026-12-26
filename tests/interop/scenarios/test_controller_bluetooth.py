"""The engine's controller commissions a device over Bluetooth, through the BlueZ interface.

The commissioning flow over Bluetooth is tested in the engine crate against a radio that
exists only in the test. What that cannot show is the radio of a Linux machine: the D-Bus
calls to BlueZ that scan, connect, write to the device and hear its indications. Here they run
for real against ``bluezoo``, a mock of BlueZ with two virtual adapters on a bus of its own
(:mod:`harness.bluetooth`), so the scenario needs no Bluetooth hardware and touches none.

The two ends of the link are

- the device: an on/off light that is not on any network yet, built from rs-matter's device
  stack, with rs-matter's BTP and its GATT peripheral for BlueZ on the adapter ``hci0``: the
  parts rs-matter's own Bluetooth test device consists of;
- the controller: this repository's engine with its BlueZ radio on the adapter ``hci1``.

The controller finds the light by the discriminator of its pairing code in what it advertises,
connects, establishes the session over Bluetooth, hands the light its Wi-Fi network, finds it
on the network and completes the commissioning there; in the end it reads the light's state
over the network.

Both ends are in one test of the engine crate, which is ignored in a normal test run and takes
the bus from the environment; this scenario provides the bus and runs that test. Building the
test takes most of the time.
"""

from __future__ import annotations

import logging
from pathlib import Path

import pytest

from harness.bluetooth import MockBluetooth, engine_test_command, missing_tools
from harness.config import HarnessConfig
from harness.process import ManagedProcess
from harness.redact import Redactor

pytestmark = [pytest.mark.timeout(3000)]

# A cold build of the engine with its tests, then the test itself.
RUN_TIMEOUT = 2700.0


@pytest.fixture
def bluetooth(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger):
    missing = missing_tools()
    if missing:
        message = "the Bluetooth mock needs: " + ", ".join(missing)
        # A run that must not skip its containers must not skip this either.
        if config.require_docker:
            pytest.fail(message)
        pytest.skip(message)
    with MockBluetooth(config.logs_dir, redactor, harness_logger) as mock:
        yield mock


def test_controller_commissions_a_light_over_bluetooth(
    bluetooth: MockBluetooth, config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger
) -> None:
    run = ManagedProcess(
        "bluetooth-commissioning",
        engine_test_command(bluetooth.address),
        Path(config.logs_dir) / "bluetooth-commissioning.log",
        redactor,
        harness_logger,
    )
    run.run(RUN_TIMEOUT)
    # Exactly this test ran and passed: a filter that matches nothing also exits with 0.
    run.expect_pattern(r"^test result: ok\. 1 passed; 0 failed")
