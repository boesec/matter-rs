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

## How many ecosystems fit

- A node takes 16 fabrics. An ecosystem usually needs one. In controller mode the node's own
  controller has one of the 16.
- Apple Home was seen to begin a second fabric right after its first, over the connection of the
  first one. Count two places for it.
- Every fabric is granted at least three subscriptions (48 in all) and three connections at the
  same time. Reports go to four subscribers at a time; with more of them, one that is slow to
  answer can hold up the others for up to about 45 seconds.
- When all places are taken, a further ecosystem fails late in its setup: the bridge accepts its
  root certificate and answers the next step, `AddNOC`, with the status `TableFull`. What the app
  makes of that is up to the app. Remove the bridge from an ecosystem that no longer needs it to
  free a place.
- Versions before this limit took five fabrics. An update keeps the ecosystems and their
  subscriptions. After going back to such a version with more than five, it serves the five that
  joined first and leaves out the others; their records stay in the state directory, so they are
  there again after the next update. To be safe, keep a copy of the state directory from before
  an update.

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

- Not working yet. In December 2026, with a version that took five fabrics, Apple Home joined a
  bridge and then began a second fabric over the connection of the first. It stopped after the
  bridge had taken the root certificate of the second one, and the app said that the accessory
  could not be added. The bridge rolled the second one back; the first one stays and has to be
  removed before the next attempt.
- This happened with a full table and with one free place, so the number of fabrics is not the
  only reason. The cause is not known.
- What is known: a test that goes the same way with the controller of the Matter SDK enters a
  second and a third fabric over the connection of the first. It found faults of the bridge on
  that way, which are fixed: among others, the bridge refused a root certificate with a domain
  component in its name, and one made by a clock ahead of its own.
- With these fixed, Apple Home came one step further later in December 2026. The bridge took the
  root certificate of the second fabric and then refused the certificate for itself (`AddNOC`,
  status `InvalidNOC`), without saying why. One difference to the Matter SDK is a likely cause,
  but not a proven one: the bridge refused certificates that are not valid yet by its own clock,
  which it has from an ecosystem and not from the host. It takes them now, and also a chain whose
  root and intermediate certificate have the same key. When a connection is set up the validity
  still counts. Apple Home has not been tried again since.
- A refusal of the bridge did not show in its log then. Now every command that the bridge refuses
  while it is being added has a line `Command … of cluster … refused` at the level `info`, so the
  log of an attempt says whether the bridge or the app ended it.
- When the bridge refuses such a certificate, a line `NOC chain refused` at the level `info` names
  the certificate and the check it does not pass. When it takes one that is outside its validity
  period, a line says which one and by how many seconds.
