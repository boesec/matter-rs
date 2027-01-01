# Interop test harness

Scripted interoperability scenarios against a Matter device under test (DUT), driven by the
reference controllers in pinned Linux containers:

- **chip-tool** and the **Python test framework** of connectedhomeip, from the official
  certification image (`connectedhomeip/chip-cert-bins`);
- the **matter.js shell** as a second controller, from a small image built here with the pinned
  `@matter/*` packages.

Two devices under test run side by side, each on its own port and discriminator and each with
its own chip-tool fabric:

- a **matter.js on/off light** from the same image (`dut`, `chiptool`, `commissioned_dut`), the
  reference device that shows the harness itself works;
- the **engine example `onoff_node`** of this repository, built on the runner from
  `crates/engine-rsmatter/examples/onoff_node.rs` and started natively (`engine_dut`,
  `engine_chiptool`, `engine_commissioned_dut`). It takes orders on its standard input, so the
  scenarios can add and remove endpoints while chip-tool watches; see
  [The engine example as device under test](#the-engine-example-as-device-under-test).

The engine's **controller** is under test as well, in the other direction: the probe
`controller_probe` of this repository, built on the runner from
`crates/engine-rsmatter/examples/controller_probe.rs`, commissions a matter.js light and the
`chip-all-clusters-app` of the certification image, which are started for it alone; see
[The engine's controller under test](#the-engines-controller-under-test).

Any other program takes the matter.js light's place by changing one fixture parameter (see
[Swapping the DUT](#swapping-the-device-under-test)); the scenarios do not change.

The runner is pytest. Every scenario has a timeout, every process the harness starts writes its
output to `logs/`, and every assertion that fails on a counterpart carries the last lines of the
relevant log. The workflow `.github/workflows/interop.yml` runs the suite on GitHub Actions and
uploads `logs/` as an artefact.

## Layout

| Path | Purpose |
|---|---|
| `conftest.py` | Fixtures: configuration, redactor, harness log, both DUTs, their chip-tools, the commissioned DUTs |
| `build-next-service.sh` | Builds the service with another version in it, for the scenarios of the self-update |
| `harness/` | The harness: process control with log collection (`process.py`), redaction (`redact.py`), chip-tool with its interactive session (`chiptool.py`), the lookup of bridged devices by id (`devices.py`), the engine DUT driver (`enginedut.py`), the controller probe driver (`controllerprobe.py`), the builder of firmware image files (`otaimage.py`), the stand-in for the ledger's software versions and a vendor's file server (`ledger.py`), signed images, the stand-in for the update helper and the matter.js provider of the self-update (`selfupdate.py`), the registry probe driver (`registryprobe.py`), the plan and the DUT of the scale scenario (`scale.py`), the service DUT (`servicedut.py`), the service in controller mode with its command line and its management API (`controllerservice.py`), the Mosquitto broker (plain, or with TLS and a password on a CA generated at test time) and the service with an MQTT adapter (`mqtt.py`), the shell (`shell.py`), the Python framework runner (`pythontc.py`), pins and configuration (`config.py`), manual pairing code and QR text (`pairing.py`), the Bluetooth mock on a bus of its own and the machine that lends its radio (`bluetooth.py`) |
| `scenarios/test_*.py` | The scenarios (below); `test_engine.py` holds the engine DUT scenarios, `test_engine_restart.py` those of a node that restarts, `test_scale.py` the scenarios with several hundred bridged devices, `test_controller.py`, `test_controller_attestation.py`, `test_controller_subscriptions.py` and `test_controller_update.py` the scenarios of the engine's controller, `test_controller_registry.py` those of the controller's node registry, `test_controller_bluetooth.py` the commissioning over Bluetooth, `test_service.py`, `test_mqtt.py` and `test_mqtt_tls.py` the service scenarios, `test_service_own_product.py` those of the service as a product of one's own, `test_self_update_matterjs.py` and `test_self_update_controller.py` those of an update of the service itself, `test_groups.py` the group scenarios of the bridge, `test_second_fabric.py` those of a second fabric over an existing session, `test_service_controller.py`, `test_service_controller_admins.py`, `test_service_controller_adapters.py`, `test_service_controller_readings.py`, `test_service_controller_scale.py`, `test_service_controller_bluetooth.py`, `test_service_controller_lent_radio.py`, `test_service_controller_thread.py`, `test_service_controller_groups.py` and `test_service_controller_update.py` those of the service in controller mode |
| `probes/` | Programs that run inside the certification image on connectedhomeip's Python controller (`second_fabric.py`) |
| `selftest/test_*.py` | Tests of the harness itself; run without Docker |
| `thread-radio/` | The Thread radio of the machine, end to end: one scenario of its own in a podman container with systemd, the border router agent and OpenThread's simulated radio, and optionally a Matter device of connectedhomeip on that Thread network (`thread-radio/chip-device/` builds it); not part of the pytest run, see [`thread-radio/README.md`](thread-radio/README.md) |
| `containers/images.toml` | Every image with tag and digest; the harness pulls by digest |
| `containers/matterjs/` | `Dockerfile`, `package.json`, `package-lock.json`, `device.mjs` (the matter.js light), `measuring-plug.mjs` (a matter.js plug with power and energy readings), `updatable-light.mjs` (a matter.js light that takes firmware updates), `ota-provider.mjs` (a matter.js controller that gives a firmware update) and `group-controller.mjs` (a matter.js controller that forms a group and switches it) of the matter.js image |
| `pics/` | Hand-written PICS files, one per DUT (`matterjs-onoff.pics`, `engine-onoff-node.pics`, `service-bridge-groups.pics`) |
| `requirements.txt`, `pyproject.toml` | Pinned Python tools; pytest and ruff configuration |
| `logs/` | Collected logs of the last run (git-ignored) |

## Pinned revisions

| Component | Pin |
|---|---|
| connectedhomeip certification image | `connectedhomeip/chip-cert-bins:e91ea83caae4adb1871aa4bbe93c4be2dd9e1abf`, manifest digest `sha256:81a2b68f46e52e8352527a67c6487e0da57fdb166490e6af091d6e4f3974d9db`, `linux/arm64`, built 2026-08-19 |
| Eclipse Mosquitto (MQTT scenarios) | `eclipse-mosquitto:2.0.23`, index digest `sha256:6a332cc7a8dbe011cbc076180cbb76b37c6f0f55809682ea08e7980ef0112ad9` (multi-architecture; the harness pulls it on first use) |
| connectedhomeip commit | `e91ea83caae4adb1871aa4bbe93c4be2dd9e1abf` ("Update DM at 1.6.1"), the SDK tag of the official Matter 1.6.1 Test Harness |
| matter.js | `@matter/main` and `@matter/nodejs-shell` **0.18.0** (`containers/matterjs/package-lock.json`) |
| Node base image | `node:22-bookworm-slim`, digest `sha256:4b150b48b4116e2a22f2c39cc27025fbf4f153e2078fd3b14d159fdb5c7279da` |
| Python tools | `requirements.txt`: pytest 9.2.0, pytest-timeout 2.4.0, PyYAML 6.0.3, ruff 0.17.3, bluezoo 1.0.2 (the BlueZ mock of the Bluetooth scenario) |

Why this connectedhomeip commit and not the tip of `v1.6-branch` that rs-matter pins for its own
integration tests (`f3af82eb6fd1aed968e04642cb8d2ac305f5a371`): the certification image is only
published for the commits the Test Harness releases use; there is none for that commit, and
building the image (chip-tool plus some 35 example apps plus the Python wheels) takes hours on a
hosted runner. The Test Harness 1.6.1 tag is the closest published image on the 1.6 line. Moving
the pin means changing `containers/images.toml` (and this table).

The digests were read from the registries' manifests on 2026-11-01. The self-test
`selftest/test_config.py` checks that every image has a digest and that the matter.js
`Dockerfile` uses the same Node digest as `images.toml`.

## Scenarios

| Test | What it proves |
|---|---|
| `test_chiptool_commission_and_toggle` | chip-tool commissions the DUT over IP (`pairing onnetwork-long`), toggles `OnOff` on the light endpoint and the read-back value flipped |
| `test_matterjs_shell_commission_and_toggle` | chip-tool opens an enhanced commissioning window on the same DUT; the matter.js shell commissions it as a **second fabric** with the fresh pairing code, toggles it, reads it back; chip-tool then reads the same value through the first fabric |
| `test_python_tc_smoke` | chip-tool opens another window; `TC_CGEN_2_1.py` (General Commissioning attributes) runs through the connectedhomeip Python framework with `pics/matterjs-onoff.pics` as a third fabric; the Mobly `test_summary.yaml` is parsed and the test's record must be `PASS` with zero failures and errors, in addition to the exit code |
| `test_harness_detects_failure` | a DUT that starts but never prints its ready pattern fails within its 10 s ready timeout; the assertion message contains the DUT's last log lines and the container is gone afterwards |
| `test_logs_contain_no_passcode` | runs last; no file under `logs/` contains the configured passcode, the manual pairing code or an onboarding payload (`MT:...`); the DUT log shows that redaction took place |

The scenarios share one DUT and one chip-tool fabric (session fixtures), in this order: chip-tool
first, then the shell, then the Python test. If chip-tool's commissioning fails, every scenario
that builds on it reports that same error.

### The engine example as device under test

`scenarios/test_engine.py` runs against the engine example, started natively from the binary
`INTEROP_ENGINE_DUT` names, on a temporary state directory, port `INTEROP_ENGINE_DUT_PORT`
(5541) and discriminator `INTEROP_ENGINE_DISCRIMINATOR` (3841), with the same passcode as the
matter.js light. The example starts with its aggregator at endpoint 1 and one on/off light at
endpoint 2 and takes a line protocol on standard input (documented in full in the example's
source): `add <endpoint> <device-type> [parent=<endpoint>] [tag=<namespace>:<tag>[:<label>]]...`
(a part of a composed device under `parent`, with semantic tags of a standard namespace in its
Descriptor `TagList`), `remove <endpoint>`,
`set <endpoint> <cluster> <attribute> <value>`, `reachable <endpoint> true|false`, `pairing`
and `quit`, each answered `ok` or `err <reason>`; every engine event is printed as an
`event <kind> ...` line. Device types: `on-off-light`, `dimmable-light`, `contact-sensor`,
`temperature-sensor` and `bridged-node` (Bridged Node with Bridged Device Basic Information
only, the parent of a composed device; its parts carry only their own device type). `harness/enginedut.py` sends the commands, waits for the answers and the
events, and restarts the process on the same state directory. The example prints no secret
unless asked with `pairing`; the harness never asks, it derives the pairing code itself.

The scenarios run in file order on one engine DUT and one chip-tool fabric; every scenario that
adds endpoints removes them again, except the composed device of the tag scenario, which stays
so that the conformance scripts at the end check its tags with `TC_DESC_2_2`. chip-tool subscriptions live in an interactive session (`chip-tool interactive start`
in a long-lived container on the same fabric), because a plain `subscribe` command exits as soon
as the subscription is established.

| Test | What it proves |
|---|---|
| `test_engine_chiptool_commission_and_toggle` | chip-tool commissions the node over IP; a toggle reaches the product as a `CommandInvoked` event (printed by the DUT) and the read-back value flipped |
| `test_engine_write_accept_and_reject` | a write of `NodeLabel` the product accepts is stored and read back; one it refuses with `ConstraintError` reaches chip-tool as that status and leaves the value |
| `test_engine_restart_keeps_fabric` | after `quit` and a restart on the same state directory the node reports itself commissioned and chip-tool reads and toggles without commissioning again |
| `test_engine_subscription_reports_set_attribute` | with chip-tool subscribed to `OnOff` (max interval 10 s), a `set` on the DUT produces a report within 30 s |
| `test_engine_runtime_added_endpoint_is_served` | an endpoint added while commissioned answers reads, appears in the aggregator's and the root's `PartsList`, and `ConfigurationVersion` increased |
| `test_engine_wildcard_subscription_sees_added_endpoint` | with a wildcard subscription running, `add` produces a report for the new endpoint |
| `test_engine_removed_endpoint_is_unsupported` | after `remove`, a read answers `UnsupportedEndpoint`, `PartsList` no longer lists the endpoint, and a subscription to it is told |
| `test_engine_composed_siblings_carry_tags` | a composed device (a `bridged-node` at endpoint 10 with two on/off lights at 11 and 12, tagged `Common Number` 1 and 2 with label `Left`) serves the parts in the parent's `PartsList`, each child's `TagList` as given and the `TagList` feature in its Descriptor `FeatureMap`; the untagged parent has neither and answers a `TagList` read `UNSUPPORTED_ATTRIBUTE` |
| `test_engine_python_conformance` | `TC_DeviceBasicComposition.py` (with `TC_DESC_2_1`, and `TC_DESC_2_2` on the composed device the tag scenario leaves) and `TC_BRBINFO_2_1.py` run through the framework with `pics/engine-onoff-node.pics`; the first commissions the node as another fabric, the second runs on that fabric; the parsed summaries must show no failure or error, the named cases `PASS`, and every skipped record is listed with the framework's reason |

All nine engine scenarios pass on the runner; none is marked as an expected failure. Two
findings from the first runs shape how the conformance scenario is arranged:

- **The framework reuses its PASE session.** When the Python framework commissions the node
  itself and runs the composition script in the same process, its controller keeps using the
  PASE session (`Using PASE connection`), and `TC_IDM_10_1`'s event subscription over it fails
  with `Not connected`, because the node has dropped that session by then; the test tolerates
  the reference SDK's `UnsupportedAccess` on the same session. The scenario therefore
  commissions with `TC_BRBINFO_2_1` and runs `TC_DeviceBasicComposition` on the established
  fabric over CASE, where `TC_IDM_10_1` passes.
- **The framework removes other administrators' fabrics.** At the end of every test the
  framework's cleanup removes every fabric that was not in the baseline it captured at setup,
  which after its own commissioning means every other fabric, chip-tool's included (the same
  happens on the matter.js device after `TC_CGEN_2_1`). The conformance scenario runs last on
  the engine DUT for that reason; a scenario that needs chip-tool's fabric on this node after a
  framework run would fail at session setup.

With `INTEROP_ENGINE_CONTROLLER=1` (set by the workflow) the example is started with
`--controller`: the node then also runs the engine's controller and carries the controller's
own fabric from the start. Every scenario of this section must pass unchanged on such a node:
it is commissionable although its fabric table is not empty, and what the example prints about
its commissioning (`commissioned`, the window) does not count the controller's fabric. The
binary must be built with the feature `controller` for this.

### A node that restarts

`scenarios/test_engine_restart.py` shows what a controller sees of a node that is stopped or
killed and started again on the same state directory. chip-tool holds a session in an
interactive session, with or without a subscription, and sends a command as soon as the node
is back. The scenarios run on a node and a chip-tool fabric of their own (port 5570,
discriminator 3850, node id 21), once as `[bridge]` without and once as `[controller]` with
the engine's controller on the node (skipped without `INTEROP_ENGINE_CONTROLLER=1`), and in
file order: the scenarios without a subscription come first, because a stored subscription
brings the node back to that controller. `EngineDut.kill()` ends the process with `SIGKILL`.

A restarted node knows none of the sessions it had, and a message on a session the receiver
does not know is dropped without an answer, by this node as by the reference implementations.
chip-tool notices after its retransmissions, 10.7 s on the runner, and does not send the
command again. The node prevents that in two ways: when it stops it tells every peer that the
session is closed, and when it starts it comes back to its subscribers, with the subscriptions
they had, over sessions it sets up itself (chip-tool's interactive session announces itself
over DNS-SD and answers a session setup).

| Test | What it proves |
|---|---|
| `test_first_command_after_a_clean_restart_with_a_session_only` | chip-tool reads once, the node is stopped with `quit` and started; the toggle chip-tool sends next reaches the node within 8 s, which it only can at the first attempt |
| `test_first_command_after_a_kill_with_a_session_only` | measures what cannot be prevented: the node is killed, and it does not know a controller that only held a session. The first toggle is lost, chip-tool gives it up, and the second one arrives. Passes when a command gets through at the second attempt at the latest |
| `test_first_command_after_a_clean_restart_with_a_subscription` | with chip-tool subscribed to `OnOff` (max interval 10 s), the toggle after the restart reaches the node within 8 s, and its effect is reported on the subscription chip-tool had: chip-tool does not subscribe again |
| `test_first_command_after_a_kill_with_a_subscription` | the killed node reports to its subscriber again within 20 s of its start without any action of chip-tool; the toggle sent then reaches the node within 8 s, and chip-tool does not subscribe again |

The measured times are in the harness log as lines starting with `restart timing`.

### The engine's controller under test

`scenarios/test_controller.py` turns the roles around: the party under test is the engine's
controller, the counterparts are devices. The controller runs in the probe `controller_probe`,
started natively from the binary `INTEROP_CONTROLLER_PROBE` names on a temporary state
directory. The probe is a node of the engine (a bridge without devices, port
`INTEROP_CONTROLLER_PORT`, 5560) with the controller on a fabric of its own, and takes a line
protocol on standard input (documented in full in the probe's source): every command carries a
tag and is answered `<tag> ok [<result>]` or `<tag> err <kind> <reason>`, the controller's
events are printed as `event ...` lines. Commands run at the same time, which is how a
scenario cancels a commissioning in progress. `harness/controllerprobe.py` drives it.

Two devices are started for the controller alone, each factory-new, with their logs in
`logs/controller/`:

| Device | Where it runs | Port, discriminator | Light |
|---|---|---|---|
| matter.js on/off light (`device.mjs`) | the matter.js image | 5550, `0x555` | endpoint 1 |
| `chip-all-clusters-app` | the certification image | 5551, `0xAAA` | endpoint 1 |

Their discriminators differ from each other and from every other device of the run in the
upper four bits, which is all a manual pairing code carries, so a commissioning by manual code
finds exactly one device. The harness computes the manual pairing code and the QR text of both
devices itself (`harness/pairing.py`) and treats them as secrets.

Both devices carry test attestation certificates, and the probe of these scenarios trusts no
attestation root: the controller reports the finding `unknown-root` for both (and
`test-declaration-signer` for a device whose certification declaration the SDKs' test key
signed), and only a policy that accepts these findings (`accept` in the probe's `commission`
command) lets a device in.

The scenarios run once per device, in file order:

| Test | What it proves |
|---|---|
| `test_strict_policy_refuses_then_manual_code_commissions` | with the default policy (`strict`) the commissioning is refused as `attestation-rejected` and the refusal names `unknown-root`; right after, without a wait, the same device is commissioned by its **manual pairing code**, the probe reports the device's vendor and product id, `Toggle` is answered with success and the read-back `OnOff` flipped |
| `test_restarted_controller_reaches_the_device_over_case` | the probe is stopped and started on the same state directory: it reports the same compressed fabric id, reads the `OnOff` value the device had, toggles it and reads the change, and no commissioning step was reported since the restart (the session is CASE on the stored fabric) |
| `test_cancelled_commissioning_then_qr_text_commissions` | the device is made factory-new (stopped, state volume removed, started); a commissioning by **QR text** is cancelled when the controller reports the step `ArmingFailSafe` and ends as `cancelled` (the controller lets the exchanges on the passcode session end and then disarms the fail-safe); right after, without a wait, the device is commissioned by the same QR text, toggled and read back |

`scenarios/test_controller_attestation.py` shows the attestation check on the
`chip-all-clusters-app`, factory-new for each scenario, with a probe of its own per scenario
(what a controller trusts is given when it starts; `--paa-dir` of the probe). The device attests
with the example credentials of the SDK, whose chain ends at the test root
`paa/Chip-Test-PAA-FFF1-Cert.der`. Logs are in `logs/attestation/`.

| Test | What it proves |
|---|---|
| `test_trusted_root_commissions_without_findings` | with `paa/` as the controller's trust directory the default policy (`strict`) commissions the device: the steps `RequestingAttestation` and `VerifyingAttestation` are reported, no findings event is, and the device is toggled and read back |
| `test_untrusted_root_is_refused_and_the_device_stays_commissionable` | without a trust directory the default policy refuses the same device as `attestation-rejected`, the refusal and the findings event name exactly `unknown-root`, and no step after the attestation was reported; right after, without a wait, the device is commissioned with the accepting policy, toggled and read back |

### What keeping a subscription alive relies on

`scenarios/test_controller_subscriptions.py` uses the same probe and the same two devices,
commissioned once per device by a probe of its own, with the logs in `logs/subscriptions/`.
The controller role keeps subscriptions alive by subscribing again when the engine reports one
lost; that logic is tested against the fake engine in `crates/controller`. These scenarios
check what it relies on with a real device. **The harness plays the resubscriber**: the probe
speaks the engine facade only (`subscribe <node> <endpoint> <cluster> <attribute> <max
interval>`, one attempt, and `unsubscribe <id>`), and the scenario sends the second
`subscribe` itself. The subscriptions ask for a maximum interval of 5 s (the restart scenario 30 s, so that a slow
container restart cannot end the subscription by liveness); the liveness window
is computed from the interval the device agreed to plus the engine's allowance of 10 s.

| Test | What it proves |
|---|---|
| `test_restarted_device_reports_again` | the device's container is stopped and started on the same state volume (`Device.restart`). The harness reads until the device answers again, then toggles the light twice. The subscription must go on without any loss: matter.js and the all-clusters app resume their subscriptions themselves over a new session, and a request that times out on the session from before the restart drops that session only |
| `test_frozen_device_is_lost_once_unreachable_and_subscribed_again` | the device's process is stopped with `SIGSTOP` (`harness.docker.signal_container`) for longer than the liveness window: the subscription is reported lost once, by `LivenessTimeout`; a `subscribe` while the device is frozen ends as `unreachable`; after `SIGCONT` the harness reads until the device answers (the first attempt may still end as `unreachable`), then a new `subscribe` primes, is established and reports a toggle, and the first subscription was lost exactly once |
| `test_restarted_device_is_announced` | a restarted device is announced (`NodeAnnounced`). The engine takes announcements of one node less than three seconds apart for one, so the restart waits until the device has been quiet for longer than that |

### The controller gives a firmware update

`scenarios/test_controller_update.py` uses the same probe (`update <node> <version> <path>`,
which follows the update to its end and prints its steps and its progress as events) and a
device of its own, with the logs in `logs/controller-update/`: the matter.js light that takes
updates (`containers/matterjs/updatable-light.mjs`, port 5590, discriminator `0x222`, product
`0x8004`). It is the light of `device.mjs` with matter.js's OTA Requestor on a second endpoint.
matter.js asks the provider that announced itself (after one second, where a device may take
ten minutes), fetches the image over BDX and checks its header and digest; applying the image
is the script's part: it writes the version of the image down and starts again, and reports
that version as its `SoftwareVersion` from then on. The image files are built by the harness
(`harness/otaimage.py`, with self-tests), not by the code under test, so the controller reads
and the device checks a file neither of them wrote.

| Test | What it proves |
|---|---|
| `test_image_for_another_product_is_refused_before_the_device_hears_of_it` | an image whose header names another product ends as `image-refused` with `WrongProduct`; the update got no further than its first step, the device was not announced to, and still runs version 1 |
| `test_device_fetches_the_image_and_comes_back_with_the_new_version` | the update ends as `updated`; every step was reported once and in order, the progress never went back and ended at the size of the file; the device said that it applies version 2, started again with it, and the controller reads version 2 from it |
| `test_restarted_controller_updates_the_device_again` | the restarted controller reads version 2 and gives the device version 3 the same way: an update leaves nothing behind that keeps the next one from working |

The scenarios need no image of their own and no new build: the script is one more file in the
matter.js image, and the probe is built already. Measured on a workstation, the three of them
take about ten seconds, with the start of the device and its commissioning.

### The controller's node registry under test

`scenarios/test_controller_registry.py` runs the registry of commissioned nodes on the real
engine. The registry keeps the structure and the last values of every node, on disk and
current through one subscription per node that the controller's subscription manager keeps
alive; its logic is tested against the fake engine in `crates/controller`. The probe is
`registry_probe`, an example of the service package (`crates/matter-rs/examples`, built with
the feature `role-controller`), started natively from the binary `INTEROP_REGISTRY_PROBE`
names: a node like the controller probe (port 5561, discriminator 3861) that loads the
registry from its state directory and speaks the same tagged line protocol with the
registry's commands (`commission`, `nodes`, `node`, `endpoint`, `get`, `remove`, documented in
the probe's source). Its events name nodes, endpoints and paths, never a value.
`harness/registryprobe.py` drives it. The registry asks its devices for a maximum interval of
5 s. Logs are in `logs/registry/`.

Here nobody plays the resubscriber: the probe runs the subscription manager, and the scenarios
only watch. A device is made silent with `SIGSTOP`, the engine example with the same signal to
its process.

A bridge under control is the engine example `onoff_node` as a node of its own (port 5547,
discriminator 3847), commissioned by a chip-tool of its own first (node id 51). The probe
joins as a second administrator through a commissioning window whose discriminator (`0x333`)
differs from every other one of the run in the upper four bits.

| Test | What it proves |
|---|---|
| `test_registry_holds_the_structure_and_the_values_of_a_bridge` | after the commissioning the node is subscribed without a further step; the registry lists the root, the aggregator and the light, the aggregator's parts, the light's device type and clusters; the `OnOff` it holds is what the device answers to a read, and a toggle arrives |
| `test_registry_follows_a_bridge_that_adds_and_removes_an_endpoint` | the bridge adds an on/off light: the registry reports a structure change that names the new endpoint, then serves its device type, clusters and `OnOff`, and a toggle of the new endpoint arrives over the node's one subscription; the bridge removes it: the change names it as removed, and the endpoint and its values are gone |
| `test_restarted_registry_serves_the_bridge_as_last_known_then_current` | the bridge is stopped where it stands and the probe restarted: the registry has its node, the same endpoints and attributes and the `OnOff` from before, all marked last known, although the bridge cannot have answered; when the bridge goes on, the node is subscribed again without a step and the values are current |
| `test_removing_a_reachable_bridge_removes_the_fabric_from_it` | chip-tool reads the bridge's fabric list with both fabrics; the removal is answered `fabric=removed`; chip-tool then reads its own fabric only; the registry has no node and no record of it on disk, also after a restart; the bridge is commissioned again and gets another node id |

The matter.js light and the `chip-all-clusters-app` of the controller scenarios are started
factory-new and commissioned by the probe, one after the other:

| Test | What it proves |
|---|---|
| `test_registry_serves_a_commissioned_device` | the whole device is in the registry and current; the root's parts are the node's other endpoints; a toggle arrives. The test logs the number of attributes and the size of the node's records on disk |
| `test_restarted_registry_serves_last_known_then_current` | as for the bridge, with the device frozen during the restart |
| `test_subscription_keeps_its_handle_over_a_device_restart` | the device's container is restarted on its state: without a step of the harness the node is subscribed, a change made after the restart arrives and is current, and the node's subscription has the handle it had before |
| `test_subscription_keeps_its_handle_over_a_silence_beyond_the_liveness_window` | the device is frozen until the registry reports the node as no longer subscribed: everything is still served, as last known, under the same handle; after `SIGCONT` the node is subscribed again by the manager's own retry, current, under the same handle, and a toggle arrives |
| `test_removing_a_silent_device_forgets_it_and_says_the_fabric_may_remain` | the frozen device is removed: the answer is `fabric=may-remain` with the engine's reason, the registry has no node and no record of it, also after a restart |

### The controller commissions over Bluetooth

`scenarios/test_controller_bluetooth.py` runs the engine's Bluetooth radio against the D-Bus
interface of BlueZ, the Bluetooth service of Linux, without Bluetooth hardware. The harness
(`harness/bluetooth.py`) starts a private `dbus-daemon` on a socket in a temporary directory
and on it [`bluezoo`](https://github.com/Samsung/BlueZoo), the BlueZ mock connectedhomeip's own
tests use, with two virtual adapters that see each other. The system bus is never named, so the
Bluetooth of the machine is not touched; no privileges and no kernel Bluetooth are needed.

The two ends of the link are in one test of the engine crate, which a normal test run ignores
and which takes its bus from the variable `MATTER_RS_TEST_BLUEZ_BUS` (it fails without one and
never falls back to the system bus); the scenario provides the bus and runs that test with
`cargo test --release`:

- the device is an on/off light that is on no network yet, built from rs-matter's device stack
  with rs-matter's BTP and its GATT peripheral for BlueZ on the adapter `hci0`, the parts
  rs-matter's own Bluetooth test device consists of;
- the controller is the engine with its BlueZ radio on the adapter `hci1`.

| Test | What it proves |
|---|---|
| `test_controller_commissions_a_light_over_bluetooth` | the engine finds the light by the discriminator of its pairing code in what it advertises over the mock's adapters, connects, discovers the Matter service and its two characteristics, establishes the passcode session over Bluetooth with segmented messages in both directions, hands the light its Wi-Fi network, finds it on the network, completes the commissioning there and reads its `OnOff` over the network; exactly that one test ran and passed |

Without `dbus-daemon` or `bluezoo` the scenario skips, and fails with `INTEROP_REQUIRE_DOCKER=1`.
`bluezoo` comes with `requirements.txt`. Its log and the bus's are `logs/bluezoo-1.log` and
`logs/bluetooth-bus.log`, the test's output is `logs/bluetooth-commissioning.log`.

### The service commissions over Bluetooth

`scenarios/test_service_controller_bluetooth.py` runs the service binary, built with the
feature `ble` and configured with a `[bluetooth]` section, against the same mock. The service
takes the private bus for the system bus (`DBUS_SYSTEM_BUS_ADDRESS` in its environment only),
so the Bluetooth of the machine is not touched here either.

The device is the engine's Bluetooth test lamp in a process of its own: an ignored test of
the engine crate hosts it on the adapter `hci0`, writes its pairing code into a directory of
the harness and waits until it is told to end; then it passes when it is on its network and
holds a fabric. The lamp is on no network. It is told its Wi-Fi network over Bluetooth
(the network of the world the engine's tests give it) and is then reached over the network
of the machine. The service is told to accept `unknown-root`, the finding of the lamp's test
credentials.

| Test | What it proves |
|---|---|
| `test_the_service_commissions_a_lamp_over_bluetooth[cli-default-network]` | the state says Bluetooth is available on the configured adapter; `nodes discover --over bluetooth` finds the lamp with the medium `bluetooth`; `nodes commission` with the pairing code on standard input commissions it with the network of `[controller.wifi]`, whose password is in a file; the steps `connecting-bluetooth`, `configuring-network` and `joining-network` are reported; the node is then subscribed over the network and its on/off state is read; the lamp confirms that it joined and holds a fabric; neither the pairing code nor the name or password of the network is in a line of the service's log or in an answer |
| `test_the_service_commissions_a_lamp_over_bluetooth[cli-own-network]` | the same with `--wifi-ssid` and `--wifi-password-file` |
| `test_the_service_commissions_a_lamp_over_bluetooth[api-own-network]` | the same through `POST /controller/discover` and `POST /controller/commissioning` with `wifi` in the body |
| `test_a_wrong_wifi_password_is_refused_by_name[cli-own-network]`, `[api-own-network]` | a password the lamp's network does not have ends the commissioning with `network_refused` (kind `wifi`), no node is left, the lamp still advertises over Bluetooth, and nothing of it was logged. The commissioning after a refusal is not shown here: `bluezoo` cannot connect a second time to a device it was connected to; the engine's own tests have it |
| `test_bluetooth_that_is_not_there_is_named_and_used_when_it_comes` | on a bus without a Bluetooth service the service starts, logs once that Bluetooth is not available, and its state says `service-unreachable` through the command line and the API; a search goes on over the network, and a search or a commissioning over Bluetooth alone is refused with `bluetooth_unavailable` and the reason (exit code 1, `503`); when the Bluetooth service starts without an adapter the reason becomes `no-adapter`; when an adapter is added Bluetooth is available and a search over it runs, all without a restart of the service; when the adapter is removed and the Bluetooth service stops, the reasons come back; the service stops cleanly |
| `test_a_lamp_is_commissioned_after_bluetooth_and_the_bus_restarted` | the Bluetooth service stops and starts again, then the whole bus does, which ends the connection of the service: each time the state says `service-unreachable` and then that Bluetooth is available, without a restart of the service; afterwards the service commissions the lamp over Bluetooth and subscribes to it |
| `test_a_bus_that_refuses_the_service_is_named` | on a bus whose policy lets nobody call the Bluetooth service the state says `access-denied`, a search goes on over the network and Bluetooth alone is refused with that reason |

The binary is `INTEROP_SERVICE_DUT`, which must then have been built with
`--features role-controller,mgmt-api,ble`; without the variable the fixture builds it. Ports:
5566 (UDP) and 5567 (API). The scenario needs `dbus-daemon`, `dbus-send` and `bluezoo`; without
them it skips, and fails with `INTEROP_REQUIRE_DOCKER=1`. Logs:
`logs/controller-service-bluetooth/`.

### The service gives a device its Thread network

`scenarios/test_service_controller_thread.py` runs the service binary, built with the
features `ble` and `thread` and configured with a `[bluetooth]` and a `[thread]` section,
against the same mock. The device is the same lamp in its Thread form
(`MATTER_RS_TEST_LAMP_NETWORK=thread` for the test that hosts it): it asks for a Thread
network and accepts exactly the dataset of the world the engine's tests give it, which the
harness holds as `LAMP_THREAD_DATASET` (a self-test compares it with the engine's sources).

| Test | What it proves |
|---|---|
| `test_the_service_gives_a_lamp_its_thread_network_over_bluetooth[cli-default-network]` | the state and `thread list` say that no network is known; `thread import` takes the dataset on standard input, never as an argument, and answers the network with the channel, the PAN ids and the network name of the dataset and with `has_network_key`, without the key; the network is the default; `nodes commission` gives it to the lamp over Bluetooth, the steps `connecting-bluetooth`, `configuring-network` and `joining-network` are reported, the node is subscribed and its on/off state is read; the lamp confirms that it was given its own network and holds a fabric; neither the pairing code nor a dataset or a key of one is in a line of the service's log or in an answer |
| `test_the_service_gives_a_lamp_its_thread_network_over_bluetooth[api-named-network]` | the same through `POST /controller/thread/networks` and `POST /controller/commissioning`, with another network imported first, so that it is the default, and the lamp's network named by `thread` in the request |
| `test_a_thread_network_the_lamp_does_not_find_is_refused_by_name[cli-default-network]`, `[api-named-network]` | a name no network has is refused at once with `unknown_thread_network` (exit code 1, `404`); with the dataset of another network the commissioning ends with `network_refused` (kind `thread`), no node is left and the lamp still advertises over Bluetooth; the network is forgotten again, and nothing of a dataset was logged or answered |
| `test_a_lamp_that_asks_for_a_thread_network_when_none_is_known_is_told_so` | with no network imported the commissioning ends with `network_credentials_missing` (kind `thread`) and no node is left |

**What these scenarios do not show.** The lamp has no Thread radio and there is no border
router: once it was given its dataset it is reached over the network of the machine. The way
of a dataset from the import through the store and the engine over Bluetooth to a device that
checks it is covered, and the commissioning to its end; that a device on a Thread mesh is
reached through a border router is not. That is shown by the scenario in
[`thread-radio/`](thread-radio/README.md) when it runs with a device: an example application
of connectedhomeip with a simulated Thread radio joins the network the service's own border
router formed, is commissioned over the same Bluetooth mock and switched through the border
router. The pinned certification image has no such application, so that scenario builds one
from the pinned sources; it runs in the workflow *Thread device*, weekly and when the Thread or
Bluetooth path changes, not with this harness. What the service says when a border router or
the route to the Thread network is missing is tested in the service's own test suite against a
described local network.

The binary is `INTEROP_SERVICE_DUT`, which must then have been built with
`--features role-controller,mgmt-api,ble,thread`; without the variable the fixture builds it.
Ports: 5572 (UDP) and 5573 (API). The scenario needs `dbus-daemon`, `dbus-send` and `bluezoo`;
without them it skips, and fails with `INTEROP_REQUIRE_DOCKER=1`. Logs:
`logs/controller-service-thread/`.

### The service commissions with a radio another machine lends it

`scenarios/test_service_controller_lent_radio.py` runs the service binary, built with the
feature `ble-proxy` and configured with `[bluetooth.proxy]`, without a radio of its own. The
machine that lends one is the unchanged program `matter-ble-proxy` of matterjs-server as PyPI
has it (pinned in `requirements.txt`; it needs Python 3.12): it connects to the service over
a WebSocket and does on its adapter what the service asks for. Its Bluetooth is the same
mock: the client takes the private bus for the system bus. The service is given a system bus
that does not exist, so a binary that also has the feature `ble` touches no Bluetooth of the
machine. The device is the engine's Bluetooth test lamp on the adapter `hci0`, as above.

The client has no option for its adapter, and the mock shows an adapter no device of its
own. Its Bluetooth library takes the first of a set of adapter paths, whose order follows the
hash seed of the interpreter: the harness asks the client's interpreter for a seed with
which `hci1` comes first and starts the client with `PYTHONHASHSEED` set to it
(`harness.bluetooth.adapter_seed`). Nothing else of the client is touched.

The address the client is given ends in the secret of the way in. It becomes a secret of
the redactor the moment the harness reads it from the answer, before anything of the answer
is stored; the client logs it on its side, and its log is stored redacted.

| Test | What it proves |
|---|---|
| `test_the_service_commissions_a_lamp_over_a_lent_radio[cli]` | without a lending machine the state says Bluetooth is on and unavailable with the reason `no-remote-radio` (a binary that also has `ble` names its own radio's reason, `service-unreachable`); `nodes radio open` answers with the path and its secret; the unchanged client connects with it, without the token of the API, and the state shows one lent radio; `nodes discover --over bluetooth` finds the lamp through it; the lamp is commissioned with its Wi-Fi network over the lent radio, the steps `connecting-bluetooth`, `configuring-network` and `joining-network` are reported, and it is then subscribed over the network; the lamp confirms that it joined and holds a fabric; `nodes radio close` disconnects the client and the node stays; neither the secret of the address nor the pairing code or the network is in a line of the service's log or in a later answer |
| `test_the_service_commissions_a_lamp_over_a_lent_radio[api]` | the same with `POST` and `DELETE /controller/bluetooth/proxy` and `POST /controller/discover` |
| `test_nobody_connects_without_the_secret_after_its_time_or_after_a_restart` | the client is turned away, and ends by itself, before the way in is open, with a guess while it is open, at the path without a secret, with the right secret after the way in was closed (which also disconnected the client that was in), and with the secret of a way in that was open when the service restarted; the state shows no lent radio after any of them |
| `test_a_lending_machine_that_vanishes_ends_its_commissioning_by_name` | the client is killed the moment the service tells it to connect to the lamp: the commissioning ends with `commissioning_failed`, its message says that the Bluetooth radio went away, its step is the one it was in; no node is left, the state shows no lent radio and no connection and the reason of a service without a radio again; the service still searches the network and stops cleanly. (The commissioning after it is not shown here: `bluezoo` cannot connect a second time to a device it was connected to; the engine's own tests take the radio away in every step and commission afterwards) |

The binary is `INTEROP_SERVICE_DUT`, which must then have been built with
`--features role-controller,mgmt-api,ble-proxy` (CI builds one binary with `ble` and
`ble-proxy`); without the variable the fixture builds it. Ports: 5568 (UDP) and 5569 (API).
The scenario needs `dbus-daemon`, `dbus-send`, `bluezoo` and `matter-ble-proxy`; without them
it skips, and fails with `INTEROP_REQUIRE_DOCKER=1`. Logs: `logs/controller-service-lent-radio/`.

### A node with several hundred bridged devices

`scenarios/test_scale.py` starts the engine example a second time as its own device under test
(`harness/scale.py`): port `INTEROP_SCALE_DUT_PORT` (5546), discriminator
`INTEROP_SCALE_DISCRIMINATOR` (3846), chip-tool node id 41, without the initial light. Before any
controller connects, the harness adds `INTEROP_SCALE_DEVICES` bridged devices (250 by default)
with consecutive endpoint ids from 2 on: four single device types in turn (`on-off-light`,
`dimmable-light`, `contact-sensor`, `temperature-sensor`) and, as every fifth device, a composed
one (a `bridged-node` with two tagged on/off lights as its parts). 250 devices are 350 endpoints
below the aggregator. The example runs with `--endpoint-capacity` set to the plan plus the four
endpoints the scenarios add at run time, so the node is exactly full when they are added, and
with `--heap-stats`.

| Scenario | What it shows |
|---|---|
| `test_scale_chiptool_commissions_and_reads_every_device` | chip-tool commissions the node; the aggregator's `PartsList` is exactly the planned endpoints, the root's the same plus the aggregator, a composed device lists its two parts, and the light at the highest endpoint id answers a read |
| `test_scale_chiptool_wildcard_subscription_reports_changes_adds_and_removals` | one wildcard subscription in an interactive chip-tool session: the priming report names every endpoint; a single change is reported with its new value; a burst of 40 changes spread over the node (more than the engine tracks one by one, so it falls back to reporting whole endpoints or the whole node) delivers all 40 new values; a single and a composed device added at run time are reported, listed and readable, and `ConfigurationVersion` increased; one device more than the capacity is refused by the DUT with a capacity error while the subscription keeps reporting and the endpoint answers `UnsupportedEndpoint`; removing the composed device removes its parts, shortens the lists, and frees the capacity |
| `test_scale_matterjs_subscribes_and_follows_changes` | the matter.js shell joins through an enhanced commissioning window as a second fabric, subscribes to everything and knows every endpoint; it prints a changed value, a device added at run time (its endpoint and the new `PartsList`), a change on that device, and the shorter `PartsList` after each of two removals; chip-tool then reads the aggregator's `PartsList` as planned again |
| `test_scale_node_reports_its_memory_use` | the node stops cleanly; its resident set (`VmRSS`, `VmHWM` from `/proc`) and the heap peak its counting allocator prints on exit are written to the test output and `logs/harness.log`. The numbers are recorded, not judged |

The device count follows `INTEROP_SCALE_DEVICES`; a run with fewer devices uses the same
scenarios. The reports of chip-tool are matched attribute by attribute (`ReportScanner` in
`harness/chiptool.py`): a value counts only below the report header of its own endpoint, cluster
and attribute.

### The service binary as device under test

**Both modes.** Every scenario of `test_service.py`, `test_mqtt.py` and `test_mqtt_tls.py` that
runs the service runs twice, `[bridge]` and `[controller]`: the same scenario with the same
assertions, the second time on a configuration with `mode = "controller"` (and the ledger off, so
no scenario talks to a public service). In controller mode the node is the bridge and a
controller on the same port, and nothing the bridge shows may differ. Each mode has its own
service state, chip-tool fabric and broker; the logs of the controller pass carry the mode in
their names (`service-controller-1.log`, `service-chip-tool-controller/`). The pass needs a
binary with `role-controller` and is skipped without one (a failure with
`INTEROP_REQUIRE_DOCKER=1`).

`scenarios/test_service.py` runs the service binary `matter-rs run` itself, as a third device
under test next to the others: port `INTEROP_SERVICE_DUT_PORT` (5542), discriminator
`INTEROP_SERVICE_DISCRIMINATOR` (3842), the harness passcode, the interface of
`INTEROP_ENGINE_INTERFACE`, its own chip-tool fabric (node id 21) and a temporary state
directory. `harness/servicedut.py` writes the configuration file (outside `logs/`, because it
holds the passcode), starts the binary, waits for its `node is running` line and stops it with
`SIGTERM`. The fixtures live in the scenario file. The binary is `INTEROP_SERVICE_DUT` when that
names a file; otherwise the fixture runs `cargo build --release -p matter-rs` in the repository
and logs how long it took (`service DUT: release build of matter-rs took ... s` in the pytest
output and `harness.log`). On the runner the cargo cache of the workflow already holds the
engine's dependencies, so only the binary's own crates are compiled.

| Test | What it proves |
|---|---|
| `test_service_commission_restart_keeps_fabric` | chip-tool commissions the service; the aggregator's `PartsList` is empty (no adapters yet); `SIGTERM` stops it with exit code 0 within the 20-second stop timeout; restarted on the same state directory, the node reports itself commissioned and chip-tool reads `PartsList` and the configured `NodeLabel` without commissioning again |
| `test_service_config_text_is_complete` | the generated configuration holds the passcode, discriminator, port, interface, state directory and the bridge role (no Docker needed) |

### The service as a product of one's own

`scenarios/test_service_own_product.py` runs the service binary with what a product of one's own
configures: the attestation credentials from four files (`[node.attestation]`), the details of the
product, and the verifier of the harness passcode in place of the passcode
(`[node.passcode_verifier]`). The credentials are a published test vector of the Matter SDK for
vendor `0xFFF1`, product `0x8000` (`crates/engine-rsmatter/tests/vectors/attestation`), written
to files when the scenario starts; the verifier is computed in the scenario from the passcode. The
service has the port and discriminator of `test_service.py` and a chip-tool fabric of its own (node
id 22); it runs in bridge mode only, because attestation and identity do not depend on the mode.
Logs are in `logs/own-product/`.

| Test | What it proves |
|---|---|
| `test_own_credentials_are_what_the_commissioner_sees` | chip-tool, which refuses a device whose attestation is not in order, commissions the service by the passcode although the service has only its verifier; the DAC and the PAI the service answers to `CertificateChainRequest` are the files, byte for byte; the log says that there is no pairing code to show and does not hold the private key |
| `test_own_product_details_are_read_back` | vendor and product id, serial number, hardware version and its text, manufacturing date, part number, product URL and label are read back as configured, and the numeric software version is not 0 |
| the others | the verifier the scenario computes is the published one of the SDK for the same input; the generated configuration; how chip-tool's octet strings are read (no Docker needed) |

### A second fabric over the session of the first

An ecosystem that keeps its accessories on a fabric of their own adds that fabric over the
operational session it has right after the commissioning: `ArmFailSafe` with 30 seconds,
`CSRRequest`, 1.2 seconds later `AddTrustedRootCertificate`, `AddNOC`. When something it was told
is not in order it stops without a word. `scenarios/test_second_fabric.py` goes that way with
`probes/second_fabric.py`, an administrator on connectedhomeip's Python controller that runs in
the certification image and judges every answer and what can be read in between, about 250 checks
a run (`harness/secondfabric.py` starts it and reads its report).

It runs against the service in both modes (port 5548, discriminator `0x666`) and against the
engine example with 171 endpoints (the port of the scale scenario), each factory-new, and always
with a wildcard subscription of the first administrator. One run joins on the session of the
commissioning with a chain without an intermediate certificate, gives up after the root
certificate until the fail-safe ends, and joins on a new session, set up by a request to resume the
old one, with an intermediate certificate and a CASE authenticated tag as administrator, while the
second administrator tries to interfere. Then come single rules and a row of root certificates with
unusual fields, each expected to be taken or refused as the reference device does. The same follows
with whole chains up to `AddNOC`: not valid yet, expired, with one key for root and intermediate
certificate, and one of another root.

| Test | What it proves |
|---|---|
| `test_second_fabric_over_the_first_ones_session` | both fabrics are added, and no check fails that no known defect explains: signature and form of the attestation answers, the certificate signing request, form, time and number of the answers, the lists of fabrics and certificates filtered and not, `Breadcrumb`, a read of the whole node while the fail-safe is armed, the subscription, access of the other administrator |
| `test_second_fabric_known_defect` | one strict expected failure per entry of `KNOWN_DEFECTS`, whose reason says what is wrong; it turns red when the defect is gone, and then the entry is removed; skipped while there is no entry |
| `test_python_tc_opcreds_3_2` | the certification test `TC_OPCREDS_3_2` passes against the service |

`INTEROP_CHIP_PYTHON` names an interpreter that has the controller installed (the wheel
`home-assistant-chip-core`, for example) and runs the probe without the image, which is the way on
an amd64 machine; the certification test needs the image. The times of the answers and the facts
the probe noted are in `harness.log`, everything else in `logs/second-fabric/`.

### The service in controller mode

`scenarios/test_service_controller.py` runs `matter-rs run` with `mode = "controller"` and
operates its controller the two ways an operator can: with the command line `matter-rs nodes`
(over the control socket in the state directory) and with the management API under
`/api/v1/controller`. `harness/controllerservice.py` writes the configuration, starts and stops
the service and offers both ways behind one interface, so the same steps run through either. A
pairing code is never an argument of a command: the command line reads it from its standard
input, the API takes it in a request body.

The service trusts the SDK's test roots in `paa/`, accepts the findings a development device
may have, asks its devices for a maximum interval of 5 seconds and holds one node at most
(`max_nodes = 1`), which makes the limit observable with one further device. A second service
on its own port trusts nothing, for the attestation scenario. The ledger is switched off in
both: no scenario talks to the public ledger. The binary is `INTEROP_SERVICE_DUT`, which must
have been built with `--features role-controller,mgmt-api` (CI adds `ble` and `ble-proxy` for the
Bluetooth scenarios; without a `[bluetooth]` section that changes nothing); without the variable the fixture
builds it. Ports: 5562 (UDP) and 5563 (API on the loopback address) for the service, 5564 for
the strict one.

The controller has no command that changes a value on a device. Values change because
chip-tool changes them (the bridge) or because the device counts on its own: its reboot counter
or the events of its start after a restart, its uptime after a silence.

| Test | What it proves |
|---|---|
| `test_bridge_is_commissioned_shown_and_removed[cli]`, `[api]` | the engine example as a bridge, commissioned by a chip-tool first, is found through a commissioning window, commissioned, listed, shown with its structure and its values, labelled and removed; chip-tool reads the bridge's fabric list with the controller's fabric in it and without it; a value chip-tool changes is shown; a commissioning beyond `max_nodes` is refused at once as `too_many_nodes`, and the device was not touched: its fabric list and its open window are as before |
| `test_failed_commissionings_leave_the_device_commissionable[matterjs]`, `[all-clusters]` | a wrong pairing code fails as `commissioning_failed` with its step; a text that is no code as `invalid_pairing_code` through both ways in; a controller that does not trust the device's root refuses it as `attestation_rejected` and names `unknown-root`; a second commissioning while one runs is `commissioning_in_progress` with the id of the first; a cancelled one ends as `cancelled` (`requested`), one whose command line was killed as `cancelled` (`client-gone`), Ctrl-C cancels; no node is left, and the next scenario commissions the device without a wait |
| `test_device_lives_its_whole_life_through_the_command_line[...]` | discover, commission (manual code on standard input), list, show (vendor and product id as the device has them), label; the device lists our fabric as `matter-rs` (`controller.fabric_label`, set with `UpdateFabricLabel`); remove; the device confirms that the fabric is gone by announcing itself as commissionable again, or in its log |
| `test_device_is_commissioned_and_shown_through_the_api[...]` | the same through the API with the QR text: `202` with the address of the commissioning, followed there to its end; both ways in show the same node; nothing is answered without the token |
| `test_restarted_service_serves_last_known_then_current[...]` | the device is frozen, the service restarted: the node is there at once from disk, marked last known, on the same fabric; when the device goes on, the node is subscribed to again without a step and current |
| `test_mode_changes_keep_the_controller_and_its_nodes[...]` | the service is stopped and started in bridge mode on the state of the controller, which holds a node: the bridge is not commissioned, counts no fabric and has its window open, no controller answers through the API, the socket or the command line; back in controller mode the fabric is the same, the node is there with what was known of it and becomes current again |
| `test_subscription_survives_a_restart_of_the_device[...]` | after a restart of the device the node is subscribed and current again under the same subscription handle, and shows what only the restarted device can have reported: a higher reboot count, or the events of its start (the all-clusters app keeps its reboot count in the temporary directory of its container, so it does not grow there) |
| `test_subscription_survives_a_silence_beyond_the_liveness_window[...]` | a frozen device turns last known with everything still served; when it is back the node is current again under the same handle and shows a later uptime |
| `test_stopping_during_a_removal_leaves_no_entry[...]` | a removal of a frozen device is answered `202`; the service is stopped while it runs, exits with 0 within the stop timeout, and has neither the node nor a record of it after the restart |
| `test_control_socket_refuses_another_user` | the command line run as `nobody` (through `sudo -n`) does not reach the controller: with the socket's mode `0600` the kernel refuses the connection, and with the mode loosened to `0666` on purpose the service answers `forbidden` and logs the refusal; the service's own user is served before and after. Skipped where `sudo -n -u nobody` does not work; a failure with `INTEROP_REQUIRE_SUDO=1` |
| `test_service_logged_no_secret` | nothing either service printed at `debug` during all of the above carries a passcode, a pairing code, an onboarding payload or the API token; checked on the lines as the services printed them, before redaction |

`scenarios/test_service_controller_admins.py` shares one device between two administrators:
the controller of a service of its own (ports 5568 and 5569, two nodes at most) and a chip-tool
with a fabric of its own. The device is a `chip-all-clusters-app` started for this alone (port
5552, discriminator 3003). The scenarios run in file order on that one device and hand the node
on to each other. The pairing codes of the windows the controller opens are the answers to
`matter-rs nodes window open` and to `POST /controller/nodes/{node}/window`; the harness reads
them before redaction (`reveal`), registers them as secrets at once and hands them to
chip-tool.

| Test | What it proves |
|---|---|
| `test_controller_joins_a_device_of_chip_tool` | chip-tool commissions the factory-new device and opens an enhanced commissioning window; the controller commissions the device with that code as its second administrator. chip-tool reads both fabrics on the device; the controller lists both administrators through the command line and the API, with exactly its own entry marked and chip-tool's node id on the other; a value chip-tool toggles is shown by the controller |
| `test_controller_removes_the_other_administrator` | a removal of the controller's own entry is `own_fabric` through both ways in; without the vendor id and the fabric id, or with one of them, it is `confirmation_missing`, also on the command line without `--yes` where nobody can be asked; with another fabric id or vendor id than the entry has it is `admin_changed`; an index the device does not have is `unknown_admin`; none of them removed anything and chip-tool still reads the device. The confirmed removal leaves the controller as the only administrator, chip-tool no longer reaches the device, and the controller's node is current |
| `test_chip_tool_joins_through_a_window_of_the_controller` | with no window open, closing is `no_window_open`; 2 and 16 minutes are refused (`invalid_request`, wrong usage on the command line). The command line opens a window for the default 15 minutes and gets a manual code of eleven digits and a QR text; a second window is `window_already_open` through both ways in; the API closes it early. The API opens the next one for 3 minutes with other codes; chip-tool commissions the device with the QR text of that window (`pairing code`; the QR text names the window by its whole discriminator), both fabrics are on the device, the window is closed by the commissioning, and a value chip-tool toggles is shown by the controller. The code of the window that was closed early lets chip-tool in no more. The API removes the administrator that joined, with the confirmation in its query |
| `test_window_codes_are_nowhere_but_in_their_answers` | no later answer repeats a window code; the service is stopped, and no line it printed at `debug` held a registered secret, an onboarding payload or one of the manual codes (the watch keeps a digest of every number of that shape the service printed, so a code is found that was printed before the harness knew it); no file of the state directory and no file the harness stored holds a code. The restarted controller still has the device and removes it in the end |

`scenarios/test_service_controller_scale.py` commissions `INTEROP_CONTROLLER_NODES` (50)
simulated devices, each the engine example as a process of its own on ports from 5600 and
discriminators from 2048, to one service through its API. All of them are subscribed to at the
same time; a change on the first and on the last device arrives; after a restart of the service
every node is served from disk at once and all of them are subscribed to again. The service is
then restarted once more with two fifths of the devices stopped, the ones with the lowest node
ids: the nodes whose devices are there are subscribed to again within 40 s, where one DNS-SD
lookup of 5 s after the other for the 20 absent ones would take 100 s, and the others are not
shown as subscribed. It records what
a node costs: the resident memory of the service with all devices subscribed, less its memory
before the first one, per device, and the bytes of the records on disk. The numbers are printed,
logged, written to `logs/controller-scale/measurements.txt` and shown in the step summary of
the workflow; they are not compared with a budget. Every party is a native process, so the
scenario needs no Docker. Where Docker is there, the service also gets an MQTT adapter on a
Mosquitto of its own (port 1887), as a controller usually runs: every node is then mirrored,
the scenario waits for all of them to be reachable on the broker before and after the restart,
and the service's log at `info` must not hold a value it published. With
`INTEROP_CONTROLLER_BRIDGE_ALL=1` every device is commissioned with all its parts bridged on.

`scenarios/test_service_controller_adapters.py` shows a device of the controller to the outside:
a service of its own in controller mode (ports 5574 and 5575, two nodes at most) with the MQTT
adapter and the configured devices of the MQTT scenarios on a Mosquitto of its own (port 1886),
a factory-new matter.js light (port 5576, because chip-tool binds 5550 itself), and a chip-tool with a fabric of its own that
commissions the node of the service. The scenarios run in file order and hand the node on to
each other.

| Test | What it proves |
|---|---|
| `test_commissioned_light_appears_on_the_broker` | the command line commissions the light with a topic name and all parts bridged on in one step; both ways in show the settings and the light as a part; `reachable` and `on_off` are retained on the broker as status objects with what the device reported; `info` names no node and nothing is announced to Home Assistant; a topic name that is no topic level is refused |
| `test_set_changes_the_device_and_the_status_follows` | a `set`, plain and as an object, changes the light, and the retained status follows the device's report |
| `test_refused_sets_warn_and_publish_nothing` | a payload that is no boolean, an item the part does not have, an endpoint and a node that do not exist, and a `set` for a node that was made read-only: each leaves a warning with the topic and the reason and without the payload; a retained `set` is ignored without a word; the device and the retained status are unchanged |
| `test_chip_tool_finds_the_light_as_a_bridged_device` | chip-tool commissions the node of the service and finds the light by its id `node:<node>:<endpoint>`, with the node's label as its name, its value and `Reachable` true; a configured MQTT device of the same instance is there beside it with the values of its source |
| `test_commands_go_both_ways` | chip-tool's toggle changes the light and the broker follows; a `set` on the broker is what chip-tool reads afterwards |
| `test_bridged_light_keeps_its_endpoint_over_a_restart` | after a restart of the service the light has the same endpoint, its items are on the broker again and chip-tool reaches it |
| `test_a_new_topic_name_moves_the_items` | a new topic name through the API deletes the old retained items and publishes the new ones; a new label changes nothing; a node that is not mirrored has no items and takes no `set`; mirrored again, the items are back |
| `test_a_device_that_is_off_is_unreachable_everywhere` | with the device stopped `reachable` turns `false` on the broker while the last value stays, chip-tool reads `Reachable` false and gets a failure for its command, and a `set` is not carried out with a warning; when the device is back everything follows |
| `test_bridging_switched_off_takes_the_bridged_device_away` | `--bridge none` removes the bridged device from the node, the endpoint number brings it back, an endpoint that is no part is refused, and the mirror is untouched |
| `test_leftovers_are_deleted_at_the_start_and_the_items_with_the_node` | retained items of nodes an earlier run left are deleted when the restarted service connects, topics outside the nodes of the instance stay; removing the node deletes its items and its bridged device |
| `test_service_logged_no_secret_and_no_value` | no line of the service at `debug` carries a secret, and no line above `debug` carries MQTT traffic or a value of a node |

The harness broker keeps nothing over a restart of its own, so that items are deleted after the
broker was away during a removal is shown in the adapter's own tests, with a broker that keeps
its retained messages behind a proxy that cuts the connection.

`scenarios/test_service_controller_readings.py` shows the power and energy readings of a
controlled plug to another fabric: a service of its own in controller mode (ports 5580 and
5581, discriminator `0x999`, two nodes at most, no MQTT adapter), a factory-new matter.js plug that measures
(`measuring-plug.mjs`, port 5582, discriminator `0x777`: one endpoint that is an On/Off Plug-in
Unit and an Electrical Sensor with a power topology that is the set of this one endpoint, as plugs are sold, whose power grows by one milliwatt and whose energy by one watt
hour every two seconds, both above 32 bits, with a current that is null), and a matter.js shell
with a fabric of its own that commissions the node of the service. It needs the matter.js image
only, so it also runs on an amd64 machine. The scenarios run in file order and hand the node on
to each other.

| Test | What it proves |
|---|---|
| `test_measuring_plug_is_commissioned_with_its_readings` | the command line commissions the plug with all parts bridged on; the controller holds the device's power and voltage as the numbers they are, and the log says that the part is bridged on with its electrical sensor |
| `test_shell_finds_the_plug_with_its_electrical_sensor` | the shell commissions the node of the service and finds exactly one bridged device: the plug, the Electrical Sensor and the Bridged Node on one endpoint without parts of its own, with the three clusters of the sensor, the features of the device's measuring clusters, and the power topology of a sensor that measures its own endpoint where the device listed a set of endpoints that holds its plug alone |
| `test_shell_reads_the_readings_of_the_device` | the shell reads the voltage, the current as a null, the power between two values the controller held of the device before and after, the cumulative energy as a structure with a 64-bit energy, the exported energy as zero and the periodic energies as nulls, and the accuracies with their ranges as the device has them |
| `test_shell_is_reported_what_changes_and_nothing_else` | a subscription of the shell is reported the new power and energy readings in ascending order and the `CumulativeEnergyMeasured` event with its measurement; the voltage, the current and the accuracies, which never change, are not reported again |
| `test_bridged_plug_keeps_its_endpoint_and_its_sensor_over_a_restart` | after a restart of the service the plug has the same endpoint with the same device types, and its power goes on growing for the shell |
| `test_service_logged_no_secret` | no line of the service at `debug` carries a secret |

### The service finds and installs a firmware update

`scenarios/test_service_controller_update.py` runs the service in controller mode (ports 5592
and 5593, discriminator `0xDDD`) with `[controller.updates]`: a folder of update files and a
ledger. The ledger is a stand-in on the loopback interface (`harness/ledger.py`, port 5595,
with self-tests): it answers the two requests the service sends in the shape the Distributed
Compliance Ledger answers them and serves the update files a version names; nothing talks to
the public ledger. The service shows its nodes on a Mosquitto of its own (port 1888), with Home
Assistant's discovery on. The device is the matter.js light that takes updates, as in
[The controller gives a firmware update](#the-controller-gives-a-firmware-update), on port
5594; the image files are built by the harness. The logs are in
`logs/controller-service-update/`.

| Test | What it proves |
|---|---|
| `test_a_device_without_an_entry_has_no_information` | the light is commissioned with `matter-rs nodes commission`; `nodes update check` asks the stand-in for the light's product, which has no entry, and the folder is empty: the node is `no-information`, not `up-to-date`, with the version the device reports as installed; the broker says the same, and the entity announced to Home Assistant has nothing to press |
| `test_an_update_file_of_the_folder_is_installed_on_request` | an image file put into the folder is found without a restart, and a file that is no image is named and left out; `nodes update install` with another version than the one found is refused (`update_not_found`) and the device hears nothing; with the version found the command follows the update to `updated`, the device says that it applies version 2 and starts again with it, the controller shows version 2 as installed, the files of the folder are byte for byte as before and the service kept no copy |
| `test_an_update_of_the_ledger_is_downloaded_and_installed_on_request` | the next version is entered in the stand-in; `POST /controller/updates/check` finds it with its size and release notes, and the file was not fetched; `POST /controller/nodes/{node}/update` with another version is `409 update_not_found`, with the version found `202`; the update is followed with `GET` to `updated`, the file was fetched exactly once, the device runs version 3 and the service's folder of copies is empty |
| `test_an_update_is_installed_over_mqtt_only_as_the_version_that_was_found` | a request for version 4 is retained while the service is stopped, and a file of version 4 is put into the folder: the service finds it after its start, ignores the retained request with a warning and announces the version on the broker, without the name of the file; other versions, a structure with an address, a word, and a request while the node's `set` is off are refused with a warning, and the device hears nothing; what the announced button of Home Assistant sends (`payload_install`) installs version 4, the broker shows how it ended, and the button is gone |

### The service is updated itself

The service takes an update of itself from a provider
([`doc/self-update.md`](../../doc/self-update.md)). Two files of scenarios; both build what
they need unless it is named (see [Configuration](#configuration)):

- the service with the feature `self-update`,
- the same source as version 1.0.0 (`build-next-service.sh`), because a service tells its
  provider that it is updated only when it runs the version it was given,
- a signing key of the run and images signed with it, made with `cargo xtask` in a temporary
  directory. `RELEASE_KEYS` in the source is not touched, and no build is told to trust the
  key: a build without release keys leaves the signatures to the update helper and takes an
  image when the helper lists the key it is signed with.

The helper is a stand-in (`harness/selfupdate.py`): it writes the status file the service reads
(`MATTER_RS_UPDATE_STATUS`) and takes the image, and installs nothing. The real one is tested in
`crates/updater/tests/container/run.sh` and, with the packages and a matter-rs as the provider,
in `packaging/deb/test-update.sh`.

`scenarios/test_self_update_matterjs.py`: a matter.js controller commissions the service in
bridge mode and is the provider (`containers/matterjs/ota-provider.mjs`, which takes its steps
on standard input; it never asks the public ledger). Ports 5596 to 5599, discriminators `0x0E1`
and `0x1E2`, logs in `logs/self-update-administrator/` and `logs/self-update-local/`.

| Test | What it proves |
|---|---|
| `test_nothing_is_offered_without_the_agreement_of_the_administrator` | the root endpoint lists the requestor cluster; the node asks when the provider announces itself and says that it cannot ask for a consent; matter.js, whose user agreed to nothing, answers `NotAvailable`, and nothing is fetched; the same when matter.js has made itself the default provider and `self-update check` asks it |
| `test_an_image_signed_with_an_unknown_key_is_never_handed_over` | with the agreement the image is downloaded and refused as `unknown key`; it never lies where the helper takes images, and matter.js is not asked whether it may be applied |
| `test_an_image_that_is_not_newer_is_never_handed_over` | an offer of the version that runs, which the scenario makes matter.js send, is not downloaded; a good image in a file that claims a newer version is refused as `wrong version` after the download |
| `test_an_agreed_image_is_handed_over_unchanged_and_the_end_is_reported` | the image the helper takes is the file matter.js has, byte for byte; the service of the next version gives its sign of life; matter.js gets `NotifyUpdateApplied` only after the helper made the update final, has seen the node querying, downloading, applying and idle, and offers nothing to the new version |
| `test_an_offer_waits_for_the_operator_and_matterjs_wants_its_own_agreement_too` | with `confirm = "local"` the offer waits, `self-update install` of another version is refused, and with the version offered the image is downloaded; matter.js then answers `Discontinue`, because its own user did not agree, and nothing is handed over |
| `test_with_both_agreements_the_image_is_handed_over_and_the_way_back_is_reported` | with both agreements the image is handed over; when the helper goes back to the old version, matter.js sees the node idle and is not told that anything was applied; the version is not downloaded again |
| `test_switched_off_the_node_shows_no_requestor` | started without `[self_update]`, the node lists no requestor cluster |

A limit of matter.js 0.18.0 that the fifth test holds on to: its provider offers an image to a
node that asks its own operator, and lets it be downloaded, without the agreement of its own
user, but it lets nobody apply it without that. So with `confirm = "local"` an update from
matter.js needs both agreements. It also offers only what is newer, so the offer of a version
that is not comes from an override in the script.

`scenarios/test_self_update_controller.py`: the service in controller mode is the provider of a
second one (ports 5600 and 5601, discriminators `0x2E3` and `0x3E4`, a Mosquitto on port 1890,
logs in `logs/self-update-controller/`). Only what `packaging/deb/test-update.sh` does not cover:

| Test | What it proves |
|---|---|
| `test_an_offer_is_shown_and_installed_over_mqtt_and_the_late_word_is_heard` | with `confirm = "local"` and `mqtt_start = true` the offer is on `<name>/status/update`; `<name>/set/update` installs nothing without an offer, with another number or with the version as text, and the offered version with its number; the image arrives byte for byte; the controller ends the update when it sees the new version, takes the later word of the node that it is updated, and the broker shows the end at once |

### Groups of the controller

`scenarios/test_service_controller_groups.py` runs the service in controller mode with a
matter.js light and the `chip-all-clusters-app` as members of the same groups. The binary needs
the feature `groups` next to those of the other controller scenarios; the default build has it.

A controller sends a message for a group to the multicast address of the group and to port
5540, and a device joins that address on the socket of its own port. On one machine exactly one
device can have port 5540, so the scenarios run twice: once with each make on that port (the
"listener"), the other one on a port of its own. The other device is a member all the same and
takes everything the controller writes; that it switches is not expected and not checked.

| Test | What it proves |
|---|---|
| `test_both_makes_take_a_group_and_one_command_switches_it` | both devices are commissioned and made members of a group, one through `matter-rs groups add`, one through the management API: each takes the key set, the key map entry, the membership and the access control entry and is `done`. `on`, `off` and `toggle` for the group, through both ways in, answer `sent` and switch the listener, which is read from what the light reports. Adding the same member again changes nothing |
| `test_an_endpoint_without_groups_is_refused_with_a_reason` | an endpoint that does not serve the Groups cluster (the root endpoint of the matter.js light; the all-clusters app serves it there too, so the scenario looks one up) is refused with `no_groups_cluster` and a message that names the cluster, once on each device and once through each way in; the group is as before |
| `test_a_device_that_was_off_gets_the_group_when_it_is_back` | the listener's container is stopped and it is made a member of a second group: the answer says `pending` with a reason, the state of the controller counts one pending member, and a command for that group names it as not ready. The service is restarted and still knows what is owed. The container starts again on its state: without a further request the member turns `done`, and the second group switches the light both ways |
| `test_a_member_that_left_does_not_follow_the_group_any_more` | the listener is taken out of the first group: the device that stays is `done` again (it has the new key), nothing is left to drop, a command for the first group does not switch the listener over several report intervals, and one for the second group still does |
| `test_a_removed_node_is_in_no_group` | the other device is removed from the controller and is a member of no group; the group it shared with the listener has a new key, the listener is `done` again and still switches. Deleting a group needs the confirmation |
| `test_service_logged_no_secret` | the `debug` log of the service holds no passcode, pairing code or token |

`scenarios/test_service_controller_groups_addresses.py` shows what the host network cannot: one
command that switches both. Both devices are on a bridge network of Docker, each with an address
of its own and on port 5540, and the service on the host serves the host's end of that bridge
(`[network] interface`).

| Test | What it proves |
|---|---|
| `test_one_group_command_switches_two_makes_on_addresses_of_their_own` | the matter.js light and the all-clusters app are members of one group; `on`, `off` and `toggle` are one message each, and both devices report the new state every time |

The devices log what they are sent, at their own `debug` level: the log of the matter.js light
in `logs/` contains the key of a group as the device received it. It is a random key of a
fabric that exists for one run.

### The service with the MQTT adapter

`scenarios/test_mqtt.py` runs the service a second time with an `mqtt` adapter and six devices
(`harness/mqtt.py`): port `INTEROP_MQTT_SERVICE_DUT_PORT` (5543), discriminator
`INTEROP_MQTT_DISCRIMINATOR` (3843), chip-tool node id 31, and an Eclipse Mosquitto broker in a
container with host networking on port `INTEROP_MQTT_PORT` (1884, so it never clashes with a
broker of the machine), anonymous and without persistence. The broker container is not removed
on stop, because the restart scenario stops and starts it under the same name. The scenarios play
the source adapter `source` with the image's own `mosquitto_pub` and `mosquitto_sub` (through
`docker exec`, or a throw-away container for a long-lived subscriber); no Python MQTT client is
needed. Before the service starts, the source's retained state is on the broker
(`source/connected` `2`, the lamp's `on_off` and `level`, the thermometer's temperature), so both
devices are reachable from the first moment. The devices: `lamp`, a dimmable light
whose level is a percentage (`scale = [0, 100]`), and `thermometer`, a temperature sensor
whose source publishes degrees (`factor = 100`); `wall-button`, a generic switch whose
action values arrive under the topic convention (`source/status/wall-button/action`), and
`wall-remote`, a composed device with two generic switches that read the `action` of one JSON
document on `source/wall-remote`; `window-blind`, a window covering whose source counts its
position in percent open (`scale = [0, 100]`, `invert = true`) and has no retained position when
the service starts; `valve`, a thermostat whose source speaks degrees (`factor = 100`)
and whose heating setpoint has the fixed limits 5 and 30 degrees, with nothing retained when the
service starts. The scenarios never use an endpoint number for a
bridged device: the bridge numbers the devices in the order of their ids, so a device added
before another would shift it. `harness/devices.py` (`BridgedDevices`) finds a device by its
configured id instead: it reads the aggregator's `PartsList` and the `UniqueID` of the Bridged
Device Basic Information cluster of each part (the bridge serves the id itself there when it is
at most 32 characters of letters, digits and `-_.:`), caches the result per commissioned node,
and finds a part of a composed device (a button of the remote) by the label of its semantic tag
(`endpoint("wall-remote", "2")`). The contract the scenarios check is [`doc/mqtt.md`](../../doc/mqtt.md).

| Test | What it proves |
|---|---|
| `test_mqtt_bridge_publishes_its_state` | the bridge is an mqtt-smarthome instance: retained `matter/connected` `2`, `matter/info` with `name`, `spec` `2.0`, `maintenance` `true` and the vendor id, the commissioning items (`commissioned` false, `window_open` true for the basic window of an uncommissioned node, `fabric_count` 0 before pairing), both devices' `reachable` true, `matter/maintenance/stats` with numbers only (memory, endpoints and their limit, one healthy adapter, a count of nodes in controller mode only); nothing under `matter/#` carries a pairing code or an onboarding payload |
| `test_mqtt_status_reaches_the_controller` | after chip-tool commissioned the node (`commissioned` true, `window_open` false, `fabric_count` 1 on the broker), `CurrentLevel` shows the retained 50 % as 128 and a published 75 % as 191, `MeasuredValue` shows 21.5 degrees as 2150, `Reachable` is true |
| `test_mqtt_command_becomes_a_set` | chip-tool's `on` is published as `source/set/lamp/on_off true`, plain; no `source/status/...` message follows from the adapter (no echo); the bridge serves `OnOff` true meanwhile |
| `test_mqtt_reachability_follows_the_source` | `source/connected` `0` makes `Reachable` false and `matter/status/devices/lamp/reachable` false; `2` brings both devices back |
| `test_mqtt_action_becomes_switch_events` | a button's action value published on MQTT reaches chip-tool as events of the Switch cluster, read with `switch read-event-by-id`: `single` as `InitialPress`, `ShortRelease`, `MultiPressComplete` with one press; `double` (as a `{val}` object) as the six events of a double press with the counts 2; `hold` as `InitialPress` and `LongPress` with `CurrentPosition` 1, `release` as `LongRelease` with `CurrentPosition` 0 again; every event carries position 1. The action retained before the service started, an empty value, a value outside the table and a release without a long press are no events. `FeatureMap` follows each button's table: 30 (0x1E) for the wall button with every gesture, 22 (0x16) for the remote's first button (press and triple press), 6 (0x06) for its second button (press only); `MultiPressMax` follows the table (2 and 3). On the remote `2_single` is reported by the second button only, as `InitialPress` and `ShortRelease` without `MultiPressComplete`; a document without `action` by none, and `1_triple` reaches the first button as the whole nine-event sequence of a triple press (three `InitialPress` and `ShortRelease`, `MultiPressOngoing` with the counts 2 and 3, `MultiPressComplete` with three presses) |
| `test_mqtt_window_covering` | the blind has `FeatureMap` 5 (lift, position aware) and a null position until its source reports one; 75 % open published on MQTT is `CurrentPositionLiftPercent100ths` 2500 with the target following and `OperationalStatus` 0; chip-tool's `go-to-lift-percentage 6000` is published as `source/set/window-blind/position 40`, the bridge serves the target 6000 and `OperationalStatus` 10 (closing) while the position stays 2500, and the source's `40` makes the position 6000 and ends the movement; `up-or-open` and `stop-motion` are published as `open` and `stop` on `source/set/window-blind/command`, the stop leaving the target at the reported position; `go-to-lift-percentage 10001` is answered `CONSTRAINT_ERROR` and nothing is published |
| `test_mqtt_thermostat` | the valve has `FeatureMap` 1 (heating), `ControlSequenceOfOperation` 2, the limits of its mapping and a null `LocalTemperature` until its source reports one; `21.5` published on MQTT is `LocalTemperature` 2150, the published setpoint and mode are `OccupiedHeatingSetpoint` 2000 and `SystemMode` 4, and the valve is reachable with them; chip-tool's write of `OccupiedHeatingSetpoint` 2250 is published as `source/set/valve/heating_setpoint 22.5`; a write above the limit is answered `CONSTRAINT_ERROR`, nothing is published and the setpoint stays; `setpoint-raise-lower 0 -10` is published as `21.5` |
| `test_mqtt_broker_restart_recovers` | after `docker stop` the service logs the lost connection and keeps the devices reachable; after `docker start` it reconnects, `matter/connected` `2`, `matter/info` and the commissioning items are on the broker again (the broker lost its retained state with the restart), and a new level flows to `CurrentLevel` (the subscriptions were made anew) |
| `test_mqtt_sections_are_complete` | the appended configuration names the adapter, the broker port and the devices with the events tables of the switches, the blind's position mapping and the valve's setpoint mapping; the percentage-to-level and percentage-to-position arithmetic the scenarios use (no Docker needed) |

### Groups on the bridge

`scenarios/test_groups.py` runs the service with an `mqtt` adapter and five devices of its own:
three lights (`hall`, `desk`, `porch`), a plug (`heater`) and a temperature sensor, on a broker
of its own (port 1889), discriminator 3852, chip-tool node id 51. The node has UDP port **5540**:
a controller sends every message for a group to the group's IPv6 multicast address and to that
port, whatever port the members use, so a node on another port never receives one. No other
device of a run uses 5540 (the matter.js light has 5571). The binary needs the feature `groups`,
which the default build has: a run with a service binary without it builds one with
`--features groups` in a target directory of its own (`target/interop-groups`).

| Test | What it proves |
|---|---|
| `test_groups_cluster_is_on_the_lights_and_the_plug` | the lights and the plug list the Groups cluster with the group-names feature and `NameSupport`; the sensor does not |
| `test_groups_chiptool_forms_a_group` | chip-tool writes its group key set and the group key map, adds two lights and the plug to a group and adds an access control entry for the group: `ViewGroup` answers with the name and the group table lists the three members |
| `test_groups_chiptool_switches_its_group` | chip-tool sends `on` to its group, as it sends every group message: privacy-enhanced (the P flag of the message header, with the counter and the node ids obfuscated). The three members get `set/<device>/on_off true` on the broker, the other light nothing |
| `test_groups_matterjs_forms_a_group` | the matter.js controller (`containers/matterjs/group-controller.mjs`) joins as a second fabric through a commissioning window, writes its own key set, key map and access control entry and adds a light and the plug to a group of its fabric; `ViewGroup` answers with the name, and chip-tool's fabric still sees only its own group |
| `test_groups_matterjs_switches_its_group` | matter.js sends `on` to its group, privacy-enhanced as well: the two members of its group are switched and nobody else |
| `test_groups_a_message_without_privacy_switches_the_group` | the same message with its header in the clear (`--privacy=off`), which a controller may send too, switches the same two members |
| `test_groups_a_restart_keeps_the_groups` | after a stop and a start on the same state both fabrics' groups answer `ViewGroup` with their names, the group table lists the members, and a message for the matter.js group switches its members |
| `test_groups_a_removed_member_is_left_alone` | an endpoint that left its group with `RemoveGroup` is gone from the group table and is not switched with the group any more |
| `test_groups_certification_scripts` | `TC_G_2_2.py` (the commands of the Groups cluster, on one light), `TC_SC_5_1.py` (adding a member, once for every endpoint with the cluster) and `TC_SC_5_2.py` (receiving group messages: members and groups added with group messages) pass through the connectedhomeip Python framework with `pics/service-bridge-groups.pics`, on a fabric the framework commissions itself. Runs last: the other fabrics leave their groups before it, and the framework's cleanup removes them |

chip-tool loads the group data of the SDK's tests at every start and forgets what `groupsettings`
changed in the run before, so its group is the one it has (0x0101) and the node is given the key
set chip-tool sends with (0x01A1, three public test keys). The key of the matter.js group is made
for each run and registered with the redactor before a command line that carries it is logged,
like every other secret of the harness.

### The MQTT adapter over TLS

`scenarios/test_mqtt_tls.py` runs the service with an `mqtts://` adapter against a second
Mosquitto container that listens with TLS only on `INTEROP_MQTT_TLS_PORT` (8884) and requires a
user name and password (`allow_anonymous false`, a password file in Mosquitto's PBKDF2 format
written by the harness). When the module starts, `harness/mqtt.py` generates with `openssl` in a
temporary directory a throw-away CA, a broker certificate signed by it for `localhost` and
`127.0.0.1`, and a second, unrelated CA; the CA keys are deleted right after signing and the
directory is removed with the broker, so no key or certificate is committed. The broker's own
clients connect with `--cafile` and the login. No controller is needed: the round trip runs
between the broker and the bridge. The services run on ports 5544 and 5545 (discriminators 3844
and 3845) with their logs in `logs/dut-mqtt-tls/` and `logs/dut-mqtt-tls-wrong-ca/`.

| Test | What it proves |
|---|---|
| `test_mqtt_tls_round_trip` | with `tls_ca` naming the right CA the adapter connects to `mqtts://localhost:8884` with its password; `matter/connected` `2` and `matter/info` arrive over TLS; the source's retained items reach the bridge and make both devices reachable, which it publishes back; `source/connected` `0` makes the lamp unreachable (a value published after the start flows too); `SIGTERM` stops the service with exit code 0 |
| `test_mqtt_tls_wrong_ca_is_refused` | with `tls_ca` naming the unrelated CA the service starts, but the adapter never connects: every attempt is logged at `warn` as `connection to mqtts://localhost:8884 failed: TLS: ...` with the rustls reason (`invalid peer certificate: UnknownIssuer`), the same text the adapter's health carries |
| `test_mqtt_tls_logs_carry_no_password` | no file under `logs/` contains the broker password (a test value the redactor does not mask, so a leak would show) |
| `test_mqtt_tls_sections_are_complete` | the TLS adapter table names `mqtts://localhost`, an absolute `tls_ca` and the login (no Docker needed) |

`selftest/` covers the harness without Docker: the manual pairing code against the well-known
development vector (`20202021`/`3840` gives `34970112332`), the QR text against the one every
SDK example prints (`MT:-24J042C00KA0648G00`), the controller probe driver against a scripted
stand-in (tags, refusals, a commissioning cancelled by a second command, restart, the pairing
code in neither log nor message), redaction and secret capture, process
control with timeouts, configuration and DUT swapping, parsing of the framework summary, the plan
of the scale scenario and the scanner for chip-tool's reports, the TLS
material of the MQTT TLS broker (the broker certificate checks against its CA only; needs
`openssl`) and its password file format.

## The runner on GitHub Actions

**Runner:** `ubuntu-24.04-arm`, a GitHub-hosted arm64 runner (free for public repositories), not
`ubuntu-latest`. The certification image is published for `linux/arm64` only (every tag on Docker
Hub has an arm64 manifest and no amd64 one; checked on 2026-11-01). On an amd64 runner the image
would run under QEMU user emulation, which is slow and an unverified configuration for a Matter
stack; building an amd64 image ourselves is the hours-long job named above. The arm64 runner runs
it natively. The runner image has Docker, Python 3.12 and passwordless `sudo`.

**Networking (the configuration the workflow sets up):**

1. IPv6 is enabled in the kernel; the default-route interface has a link-local address only. The
   workflow enables IPv6 on all interfaces (`net.ipv6.conf.*.disable_ipv6=0`) and adds a
   unique-local address `fd12:3456:789a::1/64` to the default-route interface, so the DUT and the
   controllers have a non-link-local IPv6 address to advertise and to connect to. The chip-tool
   and Python controller builds in the certification image are `ipv6only`.
2. `avahi-daemon` is installed from Ubuntu's packages with `use-ipv6=yes` and `use-ipv4=yes` and
   restarted. The certification image's chip-tool and Python controller use platform mDNS: they
   are Avahi clients and need the host's D-Bus socket, which the harness mounts into every
   container (`/var/run/dbus/system_bus_socket`).
3. Every container runs with `--network host`, so the containers, Avahi and the DUT share one
   network namespace and multicast DNS stays on the host.
4. The matter.js shell and device use matter.js's own mDNS stack (no Avahi); they bind UDP 5353
   next to Avahi with address reuse.

**Verified on the runner** (`ubuntu-24.04-arm`, first green run on 2026-11-01): the whole job
takes about two minutes, of which the scenarios themselves take about 40 seconds (image pull
about 40 seconds, matter.js image build about 15 seconds). What had to be true for the four
scenarios to pass, each found by a red run before it:

- IPv6 enabled in the kernel plus a unique-local address on the default interface, and
  `avahi-daemon` with `use-ipv6=yes`: the certification image's chip-tool and Python controller
  are IPv6-only and resolve the device through Avahi.
- The containers that talk to Avahi run with `--security-opt apparmor=unconfined`. Under Docker's
  default profile the host's D-Bus answers "Access denied" and chip-tool fails before any
  networking with "Open file failed" from its mDNS initialisation; the workflow's probe step
  shows both variants.
- The Python framework gets `--paa-trust-store-path /paa` with the test roots from `paa/`;
  its default store next to its scripts is empty in the image, and attestation fails.
- Each enhanced commissioning window is revoked before a new one is opened, so one scenario's
  leftover window cannot make the next answer Busy.
- The matter.js shell is started by its ESM entry point; the package's bin link points to a
  CommonJS build the published tarball does not contain.

**The engine example on the runner:** the job installs the pinned toolchain from
`rust-toolchain.toml` (rustup is on the image), restores the cargo registry, git and
`target/release` caches keyed on `Cargo.lock` and the toolchain (the sources as a secondary key),
builds `onoff_node` and `controller_probe` with `cargo build --release --features controller`
and `registry_probe` of the service package with the feature `role-controller`,
and hands their paths (`INTEROP_ENGINE_DUT`, `INTEROP_CONTROLLER_PROBE`, `INTEROP_REGISTRY_PROBE`) and the default-route
interface (`INTEROP_ENGINE_INTERFACE`) to the harness; `INTEROP_ENGINE_CONTROLLER=1` makes the
engine example start the controller too. The example runs
natively with host networking next to Avahi; its built-in mDNS responder shares port 5353 through
address reuse, like the matter.js device.

**Triggers:** pull requests, pushes to every branch, a nightly schedule (03:17 UTC) and manual
dispatch. One job runs both device sets in about 7 minutes without a warm cargo cache (measured
2026-11-02: 429 s in all, of which the release build of the example takes 186 s, the scenarios
136 s, the certification image pull 41 s); with the cache restored the build shrinks to the
changed crates. The step summary prints the build and scenario durations of every run. Were the pull-request trigger to exceed 20 minutes, it would
keep only the chip-tool scenarios of both devices and move the rest to the schedule; that split
is not needed.

**Diagnosing a run:** the step "Run the interop scenarios" shows the pytest output (live log
lines of the harness are redacted like the files). The step "Print the last lines of every
collected log" prints the tail of each file under `logs/` in collapsible groups, the step summary
lists the per-test results and the runner's IPv6 addresses, and the artefact
`interop-logs-<run id>-<attempt>` holds the complete `logs/` directory.

## Running locally

The harness runs on Linux with Docker (for this project: Debian in WSL with Docker Engine).
Windows is not a target; only `selftest/` runs there.

The certification image is arm64. On an amd64 machine Docker runs it under QEMU user emulation
after `docker run --privileged --rm tonistiigi/binfmt --install arm64`; this is untested and
slow, so expect to raise `INTEROP_READY_TIMEOUT` and the per-command timeouts. On an arm64
machine (Raspberry Pi 4 or 5 with a 64-bit OS, an Apple-silicon Linux VM) it runs natively.

```bash
cd tests/interop
python3 -m venv .venv && . .venv/bin/activate
pip install -r requirements.txt

# host services: IPv6 on the interface, Avahi with IPv6
sudo sysctl -w net.ipv6.conf.all.disable_ipv6=0
sudo apt-get install -y avahi-daemon avahi-utils
sudo sed -i -E 's/^#?use-ipv6=.*/use-ipv6=yes/' /etc/avahi/avahi-daemon.conf
sudo systemctl restart avahi-daemon

# images: the certification image by digest, the matter.js image built here
docker pull "$(PYTHONPATH=. python -c 'from harness.config import load_images; print(load_images()["chip"].pinned)')"
docker build -t matter-rs-interop-matterjs:local containers/matterjs

# the whole suite (self-tests, then the scenarios), logs in ./logs
INTEROP_REQUIRE_DOCKER=1 python -m pytest -v

# only the self-tests, or only one scenario
python -m pytest selftest
INTEROP_REQUIRE_DOCKER=1 python -m pytest scenarios/test_chiptool.py

# the engine example as second device: build it, then name it
cargo build --release -p matter-rs-engine-rsmatter --example onoff_node
INTEROP_ENGINE_DUT=../../target/release/examples/onoff_node INTEROP_ENGINE_INTERFACE=eth0 \
INTEROP_REQUIRE_DOCKER=1 python -m pytest -v
```

The controller scenarios need the probe and, per device, only that device's image, so the
matter.js half runs without the certification image:

```sh
cargo build --release -p matter-rs-engine-rsmatter --features controller --example controller_probe
INTEROP_CONTROLLER_PROBE=../../target/release/examples/controller_probe INTEROP_ENGINE_INTERFACE=eth0 \
python -m pytest -v scenarios/test_controller.py -k matterjs
```

The registry scenarios take their own probe; the bridge half also needs the engine example and
the certification image (chip-tool):

```sh
cargo build --release -p matter-rs --features role-controller --example registry_probe
INTEROP_REGISTRY_PROBE=../../target/release/examples/registry_probe INTEROP_ENGINE_INTERFACE=eth0 \
python -m pytest -v scenarios/test_controller_registry.py -k matterjs
```

The scenarios of the self-update need the matter.js image and build the rest, which takes two
release builds of the service. To build it beforehand, in an order in which the second build
leaves the service in place:

```sh
F=role-controller,mgmt-api,self-update
./build-next-service.sh 1.0.0 $F ../../target/interop-next/matter-rs ../../target
cargo build --release -p matter-rs --features $F
INTEROP_SERVICE_DUT=../../target/release/matter-rs \
INTEROP_SERVICE_DUT_NEXT=../../target/interop-next/matter-rs INTEROP_ENGINE_INTERFACE=eth0 \
python -m pytest -v scenarios/test_self_update_matterjs.py scenarios/test_self_update_controller.py
```

Without Docker (or without the images) the Docker scenarios are skipped; `INTEROP_REQUIRE_DOCKER=1`
turns that into a failure, which is what the workflow sets.

WSL note: Docker Engine inside the Debian WSL distribution shares the WSL network namespace;
`systemctl` needs systemd enabled in `/etc/wsl.conf`. Avahi inside WSL has not been verified by
the project yet.

## Configuration

All settings are environment variables with defaults (`harness/config.py`):

| Variable | Default | Meaning |
|---|---|---|
| `INTEROP_PASSCODE` | `20202021` | Setup passcode of the DUT (a secret for the logs) |
| `INTEROP_DISCRIMINATOR` | `3840` | Long discriminator of the DUT |
| `INTEROP_VENDOR_ID`, `INTEROP_PRODUCT_ID` | `0xFFF1`, `0x8000` | Test vendor and product id |
| `INTEROP_DUT_PORT` | `5571` | UDP port of the DUT. Not 5540: the node of the group scenarios needs that port, because group messages are always sent to it |
| `INTEROP_CHIP_IMAGE` | from `images.toml` | Certification image reference |
| `INTEROP_MATTERJS_IMAGE` | `matter-rs-interop-matterjs:local` | The matter.js image built from `containers/matterjs` |
| `INTEROP_DBUS_SOCKET` | `/var/run/dbus/system_bus_socket` | Host D-Bus socket for Avahi |
| `INTEROP_LOGS_DIR` | `tests/interop/logs` | Where logs are collected (emptied at session start) |
| `INTEROP_READY_TIMEOUT` | `90` | Seconds to wait for the DUT's ready pattern |
| `INTEROP_REQUIRE_DOCKER` | unset | `1`: missing Docker or images fail instead of skip |
| `INTEROP_REQUIRE_SUDO` | unset | `1`: the scenario that needs a second user fails instead of skips when `sudo -n -u nobody` does not work |
| `INTEROP_CHIP_PYTHON` | unset | A Python interpreter with connectedhomeip's controller that runs `probes/` in place of the certification image |
| `INTEROP_RUN_ID` | random | Suffix of container and volume names (`interop-<id>-<component>`) |
| `INTEROP_ENGINE_DUT` | unset | Path of the built `onoff_node` example; without it the engine scenarios skip (fail with `INTEROP_REQUIRE_DOCKER=1`) |
| `INTEROP_ENGINE_INTERFACE` | unset | Network interface the engine example announces on (`--interface`); the engine chooses one when unset |
| `INTEROP_ENGINE_DUT_PORT` | `5541` | UDP port of the engine example |
| `INTEROP_ENGINE_DISCRIMINATOR` | `3841` | Long discriminator of the engine example |
| `INTEROP_ENGINE_CONTROLLER` | unset | `1`: the engine example is started with `--controller` (needs a build with the feature `controller`) |
| `INTEROP_CONTROLLER_PROBE` | unset | Path of the built `controller_probe` example; without it the controller scenarios skip (fail with `INTEROP_REQUIRE_DOCKER=1`) |
| `INTEROP_BLUETOOTH_CARGO` | `cargo test --release` | The cargo command the Bluetooth scenario runs the engine's test with, for example `cargo test` to use the development profile |
| `INTEROP_CONTROLLER_PORT`, `INTEROP_CONTROLLER_DISCRIMINATOR` | `5560`, `3860` | UDP port and long discriminator of the probe's own node |
| `INTEROP_REGISTRY_PROBE` | unset | Path of the built `registry_probe` example; without it the registry scenarios skip (fail with `INTEROP_REQUIRE_DOCKER=1`) |
| `INTEROP_SERVICE_DUT` | unset | Path of the built `matter-rs` binary; without it the service scenarios build it with `cargo build --release -p matter-rs`. The scenarios of the controller need a build with the features `role-controller` and `mgmt-api` and build one when the variable is unset. Those of the self-update build one with the feature `self-update` when this one is without it |
| `INTEROP_SERVICE_DUT_NEXT` | unset | Path of the service as version 1.0.0 for the scenarios of the self-update; without it `build-next-service.sh` builds it |
| `INTEROP_CONTROLLER_NODES` | `50` | Number of simulated devices of the controller's scale scenario |
| `INTEROP_CONTROLLER_BRIDGE_ALL` | unset | `1`: the scale scenario commissions every simulated device with all its parts bridged on |
| `INTEROP_SERVICE_DUT_PORT`, `INTEROP_SERVICE_DISCRIMINATOR` | `5542`, `3842` | UDP port and long discriminator of the service DUT |
| `INTEROP_MQTT_PORT` | `1884` | Port of the Mosquitto broker of the MQTT scenarios |
| `INTEROP_MQTT_TLS_PORT` | `8884` | Port of the TLS-only Mosquitto broker of the MQTT TLS scenarios |
| `INTEROP_MQTT_SERVICE_DUT_PORT`, `INTEROP_MQTT_DISCRIMINATOR` | `5543`, `3843` | UDP port and long discriminator of the service with the MQTT adapter |
| `INTEROP_SCALE_DUT_PORT`, `INTEROP_SCALE_DISCRIMINATOR` | `5546`, `3846` | UDP port and long discriminator of the engine example in the scale scenarios |
| `INTEROP_SCALE_DEVICES` | `250` | Number of bridged devices of the scale scenarios (every fifth one composed of three endpoints) |

### Swapping the device under test

The DUT is a command line plus a ready pattern. The default starts the matter.js light in its
container. Any other program, for example our own binary running natively on the runner, takes
its place through three variables:

```bash
INTEROP_DUT_COMMAND="target/debug/matter-rs --config tests/interop/dut.toml" \
INTEROP_DUT_READY_PATTERN="bridge is online" \
INTEROP_DUT_ENDPOINT=1 \
INTEROP_REQUIRE_DOCKER=1 python -m pytest scenarios
```

The command is split like a shell would; the ready pattern is a regular expression matched against
each output line; the endpoint is the one with the On/Off cluster the scenarios toggle. The DUT
must announce itself with the configured passcode and discriminator. A PICS file for the new DUT
goes into `pics/` and is referenced from the Python scenario.

## Logs and secrets

Every process the harness starts writes to a file under `logs/` (`dut/` for both devices,
`chip-tool/`, `matterjs-shell/`, `python-tc/`, `broken-dut/`, and for the engine device
`engine-chip-tool/` with the interactive sessions and `engine-python-tc/`, for the scale node
`scale-chip-tool/` and `scale-matterjs-shell/`, for the controller probe and its devices
`controller/`), the harness itself
to `logs/harness.log`, and the workflow adds `logs/pytest.log`. All of it passes through one
redactor:

- the configured passcode and the manual pairing codes derived from it are masked as
  `<redacted>`, and so are the QR texts of the devices the controller commissions; the harness
  logs a command to the controller probe only after that masking;
- onboarding payloads (`MT:...`) and any 11- or 21-digit number (the shape of a manual pairing
  code) are masked without configuration;
- a pairing code that a tool creates at run time (chip-tool's enhanced commissioning window) is
  captured from the raw output line, registered as a secret and handed to the next controller
  without ever being written;
- the files the Python framework writes itself (`python-tc/framework/`) are redacted in place
  after the run.

`test_logs_contain_no_passcode` checks the result at the end of every run.

## Troubleshooting

- *chip-tool pairing times out, no device discovered:* check that `avahi-daemon` runs on the host
  with `use-ipv6=yes`, that the D-Bus socket path exists, and that the DUT log shows an IPv6
  address being announced. `avahi-browse -a -t` on the host must list `_matterc._udp` while the
  DUT is commissionable.
- *the shell hangs after `commission pair`:* the shell downloads the Distributed Compliance
  Ledger's certificates on first use; the run needs outbound internet access. The matter.js device
  uses the Matter test PAA: chip-tool trusts it from its built-in test store, the Python
  framework from the roots in `paa/` (mounted as `/paa`, see `paa/README.md`), and the shell
  reports it as a "PaaNotTrusted" finding and continues.
- *the Python framework fails with "Failed Device Attestation":* its trust store is not set or
  empty; the harness passes `--paa-trust-store-path /paa`. A device with another test chain needs
  its root added to `paa/`.
- *chip-tool or the framework fail at start with "Open file failed" from the mDNS code:* the
  container could not connect to the host's D-Bus (Avahi answers "Access denied" under Docker's
  default AppArmor profile). The harness starts those containers with `apparmor=unconfined`; the
  workflow's probe step shows both variants.
- *`docker rm` or `volume rm` errors at teardown:* harmless, the names are per run; stale ones
  are listed by `docker ps -a --filter name=interop-` and `docker volume ls --filter name=interop-`.
