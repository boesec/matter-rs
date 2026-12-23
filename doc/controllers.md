# Pairing with controllers

What was observed when the bridge was commissioned by the ecosystems listed below, in a home lab in
December 2026. These are observations of one test setup, not statements about the controllers'
features or versions.

## General

- The bridge uses the test vendor id `0xFFF1` and a test device attestation certificate. It is not
  certified.
- A commissioned bridge opens no commissioning window by itself. To add another ecosystem, open one
  with `matter-rs commissioning open` (see the README section on adding another controller and
  `matter-rs commissioning --help`), or use the ecosystem's own sharing feature.
- Only one commissioning window can be open at a time. Close the bridge's own window
  (`matter-rs commissioning close`) before using an ecosystem's sharing feature.

## Home Assistant (Matter Server)

- The Matter Server rejects the test certificate with the error "This device uses a test/development
  certificate. To commission it, enable the test-net DCL option of the Matter Server".
- With that option enabled, it commissioned the bridge. The bridge was shared from the Home
  Assistant app on Android through Google's sharing.
- A composed device, for example a thermostat with a plug and a humidity sensor, appears as one
  device with several entities.

## Google Home

- Google Home commissioned the bridge with the bridge's own pairing code.
- Its "Linked Matter apps & services" opens a window for another app. The phone must be on the same
  network as the bridge.
- A composed device is listed as its parts, each as a separate tile.

## Amazon Alexa

- Alexa commissioned a bridge with 99 device endpoints and refused one with 107 endpoints (setup
  error `GS013`). See [Size of the bridge and Amazon Alexa](config.md#size-of-the-bridge-and-amazon-alexa).
- A composed device is shown as a head without a function, with its parts as separate devices named
  by ordinals.

## Apple Home

Not tested yet.
