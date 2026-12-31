# Pairing with controllers

What was observed when the bridge was commissioned by the ecosystems listed below, in a home lab in
December 2026. These are observations of one test setup, not statements about the controllers'
features or versions.

## General

- The bridge uses the test vendor id `0xFFF1` and a test device attestation certificate. It is not
  certified.
- A bridge that is in an ecosystem opens no commissioning window by itself. To add another ecosystem, open one
  with `matter-rs commissioning open` (see the README section on adding another controller and
  `matter-rs commissioning --help`), or use the ecosystem's own sharing feature.
- On a terminal `matter-rs pairing-info` draws the QR code; scan it. For a machine that is
  paired [over Bluetooth](pairing-over-bluetooth.md#the-pairing-code) this matters: only the QR
  code says to look there, and typing the 11 digits was seen to fail both times it was tried,
  with a Pixel and Google Home, where the QR code worked at once.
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
  free a place ([below](#which-ecosystems-the-bridge-is-in)).
- Versions before this limit took five fabrics. An update keeps the ecosystems and their
  subscriptions. After going back to such a version with more than five, it serves the five that
  joined first and leaves out the others; their records stay in the state directory, so they are
  there again after the next update. To be safe, keep a copy of the state directory from before
  an update.

## Which ecosystems the bridge is in

- `matter-rs fabrics list` on the machine of the bridge, the pairing page of the web UI and
  `GET /pairing/fabrics` of the management API list them, in bridge and in controller mode. The
  vendor id is always shown, and a name where it is known for certain: Amazon (4631), Google
  (24582), Apple Home (4937), Home Assistant (4939) and Apple Keychain (4996).
- Apple has two entries for one home, Apple Home and Apple Keychain. To leave Apple, remove both.
- `matter-rs fabrics remove <index>` takes the bridge out of one, after a question. It is meant for
  an ecosystem that is gone or whose app cannot remove the bridge any more; otherwise remove the
  bridge in the app, which then knows about it.
- The ecosystem is not told when the bridge leaves by itself. It may go on showing the devices as
  unreachable until the bridge is removed there as well.
- After the last ecosystem is removed, here or in its app, the bridge is not commissioned any
  more and opens its commissioning window by itself, for 15 minutes. It can be paired again
  without a restart.
- In controller mode the controller's own fabric is listed as well, marked as ours. It cannot be
  removed.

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

## The time of the bridge

- The bridge takes its time from the clock of its host and follows every correction of it. Keep
  that clock synchronised (NTP). The bridge never sets it.
- An ecosystem that sets the time of the bridge (`SetUTCTime`) is told that it is not accepted
  (`TimeNotAccepted`), so an ecosystem with a wrong clock changes nothing. Matter provides for that
  answer, and pairing goes on after it in the Matter SDK. This has been tested with our own
  controller, not with the ecosystems on this page.
- A host clock that is older than the program itself is not used, as on a board without a battery
  that has not reached a time server yet. The log says so with a warning. Until the clock is set the
  bridge takes the time from an ecosystem, and from then on from the host.

## Apple Home

- Over Bluetooth, an iPad paired the bridge with the QR code after one setting of BlueZ was
  changed, which `sudo matter-rs bluetooth setup` does. Without it Apple Home says "unable to connect to network" about a second after it has
  found the bridge: see
  [An iPhone or iPad](pairing-over-bluetooth.md#an-iphone-or-ipad). Typing the 11 digits was
  not tried there.
- On 2026-12-27 Apple Home was paired with this bridge. It adds two fabrics: the second one over the
  connection of the first, right after it. Count two places for it (see above).
- Before the iPad and the HomePod of that home were updated, the pairing failed: the second fabric
  had a root certificate that had expired, and the bridge refused the connection for that reason.
  The successful pairing was made after the updates, with certificates within their validity
  periods. Since then the bridge no longer refuses a connection because of a validity period; this
  has been tested between two nodes of our own, not with Apple Home.
- A device made of a thermostat and a humidity sensor was shown with its humidity as the main
  value, one with an additional plug as a thermostat. Both could be operated as thermostats.
- When a pairing fails, the first fabric can stay on the bridge. Remove it before the next attempt
  (`matter-rs fabrics list` and `remove`).
- The log says at the level `info` what the bridge refuses and what it accepts with a remark:
  - `Command … of cluster … refused`: a command while the bridge is being added. Without such a line
    it was the app that ended the attempt.
  - `NOC chain refused`: the certificate of a new fabric and the check it does not pass.
  - `The … is accepted, but has expired` or `… is not valid yet`: a certificate of a new fabric
    outside its validity period, and by how many seconds. With `CASE:` in front it is one of a
    connection that is being set up. The bridge compares with the clock of its host.
