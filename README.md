# matter-rs

A Matter bridge and controller written in Rust.

> **Status: 0.5.0, the first release.** The bridge and the controller are usable and run daily in
> a home with Alexa, Google Home, Apple Home and Home Assistant
> ([what was seen with each](doc/controllers.md)). Until 1.0 the interfaces, including the config
> schema and the MQTT contract, may still change between releases. matter-rs is not certified: an
> ecosystem may show it as a test device.

## What it is

matter-rs is a Matter product in Rust from which a **bridge** and a **controller** are
built. It aims to be universal:

- **Adapters.** Data enters and leaves through adapters. MQTT comes first and is the universal
  route for external programs; topics follow the
  [mqtt-smarthome](https://github.com/mqtt-smarthome/mqtt-smarthome) conventions.
- **Config first.** The service is configured through one TOML file and runs headless: as a systemd
  service or in a container on Linux, in the foreground on Linux and Windows. The web UI is strictly optional: everything it does can
  be done through the config file and the command line.
- **Only what you need.** Parts that are not needed can be left out at compile time through Cargo
  features and switched off at run time, so the same code base fits a server, a small Linux board
  and, later, a microcontroller.

Under the hood matter-rs uses [rs-matter](https://github.com/project-chip/rs-matter) as its Matter
engine, behind a facade of its own. rs-matter is a protocol toolkit; matter-rs builds the product
on top of it: a dynamic bridge, the adapter model, configuration, service integration and build
profiles for small targets.

The engine is pinned to one git revision of rs-matter (0.5.1 plus the unreleased changes up to that
commit) in the workspace manifest; only the crate `matter-rs-engine-rsmatter` depends on it. The
revision comes from a [fork](https://github.com/boesec/rs-matter) that carries fixes and additions,
such as larger session tables and group messages, until upstream has them. That
crate runs rs-matter on a dedicated thread, binds a dual-stack UDP socket so that IPv4 works on
Windows too, announces the node with rs-matter's built-in mDNS responder, keeps rs-matter's state
in the same directory as the product's, and turns commands and writes from Matter clients into
events of the facade. Its rustdoc describes the upgrade procedure, what this revision can do for
endpoints that come and go at run time, and the audit of its logs for secrets. A scripted
scenario against the matter.js shell lives in [`tests/interop-local/`](tests/interop-local/).

Why Rust: low overhead, memory safety without a garbage collector, one static binary per target,
and a `no_std` path to embedded devices.

How the crates fit together, who may depend on whom and which conventions every crate follows is
described in [ARCHITECTURE.md](ARCHITECTURE.md).

### What there is, and what comes later

| Part | State |
|---|---|
| Bridge | Devices from MQTT, or from a program of your own, as Matter devices over IP; configured by file, as a systemd service or container on Linux and in the foreground on Linux and Windows. |
| Controller | Commissions Matter devices over the network, Bluetooth and Thread, shows them on MQTT, bridges them on to the ecosystems, groups them, shares them with other ecosystems and updates their firmware: [`doc/controller.md`](doc/controller.md). |
| Web UI | Optional, in a build of your own with the feature `ui`; not in the release packages: [`doc/ui.md`](doc/ui.md). |
| Updates of matter-rs itself | Over Matter with signed images, off until switched on: [`doc/self-update.md`](doc/self-update.md). |
| Later | A microcontroller port, more device types and adapters. |

### Not a goal

- **Certification.** matter-rs uses the test vendor id `0xFFF1` and test attestation
  certificates. The design does not prevent certification later.
- **A Thread stack of our own.** Thread devices are reached through a border router: one that is
  there already, or OpenThread's agent with a radio of this machine.
- **Native plugins loaded at run time.** Adapters are Rust crates selected at compile time.

## Building

The toolchain is pinned in `rust-toolchain.toml`; [rustup](https://rustup.rs) installs it on the
first build. The minimum supported Rust version is 1.92.

```sh
cargo build --workspace
```

The binary comes in several builds, with and without the MQTT adapter and the controller:
[`doc/builds.md`](doc/builds.md) says what each one contains and is for.

Devices can also come from a program of your own, in any language: with the feature
`adapter-process` (off by default) the service starts the program and talks to it over its
standard input and output, one JSON object per line.
[`doc/process-adapter.md`](doc/process-adapter.md) is the contract;
[`examples/process-adapter/lamp.py`](examples/process-adapter/lamp.py) is a complete adapter in
Python without dependencies.

To add Matter to a gateway or another system of your own, start with
[`doc/integration.md`](doc/integration.md): your system exchanges events over MQTT, matter-rs does
the rest.

The engine facade, the adapter contract and the bridge role also build without the standard
library. That `no_std` tier is checked against a bare-metal target, which rustup installs with the
pinned toolchain:

```sh
cargo check -p matter-rs-engine -p matter-rs-adapter-api -p matter-rs-bridge \
    --no-default-features --target thumbv7em-none-eabihf
```

## Usage

The service is configured by one TOML file. The binary `matter-rs` writes, checks and documents
it, and runs the node (see [Running as a service](#running-as-a-service)).

```sh
matter-rs init --output config.toml   # commented starter file with a fresh passcode and discriminator
matter-rs validate config.toml        # every error and warning as <file>:<line>:<column>
matter-rs features                    # roles and adapters compiled into this binary
matter-rs schema                      # JSON schema of the file
matter-rs schema --markdown           # configuration reference
matter-rs pairing-info config.toml    # pairing code, QR code (drawn on a terminal), discriminator
matter-rs mqtt import-z2m            # devices of a Zigbee2MQTT instance into a devices file
matter-rs commissioning open         # open the commissioning window of the running service (Unix)
```

`mqtt import-z2m` is described in [`doc/mqtt.md`](doc/mqtt.md#5-importing-the-devices-of-zigbee2mqtt).

`pairing-info` is the one place the pairing code is shown: it encodes the setup passcode, so
neither `validate` nor the logs ever print it.

Without an explicit path the file is taken from `--config <path>`, then from the environment
variable `MATTER_RS_CONFIG`, then from the platform default (`/etc/matter-rs/config.toml` on
Linux, `%ProgramData%\matter-rs\config.toml` on Windows). `init` refuses to overwrite an existing
file unless `--force` is given. Exit codes: 0 success (warnings allowed), 1 an invalid or
unreadable file or a failed command, 2 wrong usage.

Secrets such as the setup passcode can be written into the file, or read from an environment
variable (`passcode = { env = "MATTER_RS_PASSCODE" }`) or a file
(`passcode = { file = "/etc/matter-rs/passcode" }`). Nothing ever prints them.

**A product of your own.** Without further keys the node is a development device: it attests with
the test credentials of the Matter SDK for the test vendor `0xFFF1`, which production ecosystems
report as untrusted. A manufacturer sets the vendor and product id and names the files with the
product's attestation credentials, all in DER form:

```toml
[node]
vendor_id = 0xFFF1                     # yours, as in the credentials
product_id = 0x8000
discriminator = 3840
hardware_version = 2                   # optional, like the next five
hardware_version_string = "rev B"
manufacturing_date = "20261224"
part_number = "MB-2"
product_url = "https://example.org/bridge"
product_label = "Matter bridge for the hall"

[node.passcode_verifier]               # in place of `passcode`
verifier = { file = "/etc/matter-rs/verifier" }
salt = "<16 to 32 bytes in base64>"
iterations = 10000

[node.attestation]
certification_declaration = "/etc/matter-rs/attestation/cd.der"
pai = "/etc/matter-rs/attestation/pai.der"
dac = "/etc/matter-rs/attestation/dac.der"
dac_key = "/etc/matter-rs/attestation/dac-key.der"
```

`matter-rs validate` and every start check that the credentials belong together and to the
configured ids, and refuse them otherwise. Whether the root behind them is trusted, who signed the
certification declaration and whether a certificate has expired is for the ecosystems to judge. The
private key is never logged or shown; keep its file readable for the service only.

With `[node.passcode_verifier]` the service never learns the setup passcode: it has the value the
passcode is checked with (the tool `spake2p gen-verifier` of the Matter SDK computes it). It then
cannot show a pairing code either; `pairing-info`, the log and the web UI say so. The code belongs
on the label of the device. A verifier is still a secret: there are few enough passcodes to try
them all.

What is not configured is not reported to the ecosystems, except the hardware version and its
text, which Matter requires: they are 0 and empty then. The numeric software version follows from
the version of the program.

Every section and key is described in the [configuration reference](doc/config.md); the
[JSON schema](doc/config.schema.json) lets editors check the file while it is written. Both are
generated from the code, and a test fails when they are out of date.

## Installing

Every release tag `v*` publishes a GitHub Release with a `.deb` and a static tarball per
architecture (musl, no dependencies on the system's libc) and a `SHA256SUMS` file. Replace
`VERSION` by the release version.

| `.deb` | Tarball | For |
|---|---|---|
| `amd64` | `x86_64-unknown-linux-musl` | PCs and servers |
| `arm64` | `aarch64-unknown-linux-musl` | 64-bit ARM, such as a Raspberry Pi 3, 4 or 5 with a 64-bit system |
| `armhf` | `armv7-unknown-linux-musleabihf` | 32-bit ARM with hard float, **ARMv7 or newer**, such as a Raspberry Pi 2 or later with a 32-bit system |

**ARMv6 boards are not supported:** Raspberry Pi 1, Zero and Zero W. Their system calls its
architecture `armhf` too; the `armhf` package refuses to install there, and the programs of the
tarball do not run on them.

The packages contain the bridge with the MQTT adapter, the controller, Bluetooth, the setting up
of the machine's Wi-Fi by the commissioner that pairs the node over Bluetooth
([`doc/pairing-over-bluetooth.md`](doc/pairing-over-bluetooth.md)), lent Bluetooth
radios and the management API they come in through, Thread networks and the support for a Thread
radio of the machine, and updates of the service itself over Matter
([release packages](doc/builds.md#release-packages)), not the web UI. They
run as a bridge until the configuration says `mode = "controller"`, and the management API and the
Thread radio are off until `[management]` and `[thread.radio]` are configured. Updates of the
service itself are off until root runs `matter-rs-update enable` and the configuration says
`[self_update] enabled = true` ([`doc/self-update.md`](doc/self-update.md)); the state is then also
shown over MQTT, and in the web UI of a build that has one.

```sh
sha256sum --check --ignore-missing SHA256SUMS
```

**Debian and Ubuntu (`.deb`, `amd64`, `arm64` or `armhf`).**

```sh
sudo apt install ./matter-rs_VERSION_amd64.deb
```

The package installs `/usr/bin/matter-rs` and the systemd unit, the update helper
`matter-rs-update` with its two units (not enabled, see above), creates the system user and group
`matter-rs`, lets that user talk to the Bluetooth service (a D-Bus policy) and set up Wi-Fi in
NetworkManager (the polkit rule `/usr/share/polkit-1/rules.d/49-matter-rs-wifi.rules`) or in
`wpa_supplicant` (the D-Bus policy `/usr/share/dbus-1/system.d/matter-rs-wifi.conf`), both of
which the service uses only where its configuration asks for it (see
[what the package may do](doc/pairing-over-bluetooth.md#what-the-package-may-do) for what it
allows and how to take it away), and on the first install writes a starter configuration to `/etc/matter-rs/config.toml`
(mode 0640, group `matter-rs`; it holds the setup passcode and is generated on the machine, never
shipped). The first install enables the unit but does not start it: edit the configuration, check it
with `matter-rs validate /etc/matter-rs/config.toml`, then `sudo systemctl start matter-rs`. An
upgrade keeps the configuration and the mode and owner of `/etc/matter-rs`. Removing or purging the
package keeps `/etc/matter-rs` and the state in `/var/lib/matter-rs` (fabrics and keys); it switches
the updates of the service off, and a purge removes the helper's own `/var/lib/matter-rs-update`. Removing
also leaves the unit enabled or disabled as it was, so a reinstall finds it that way. Purge disables
the unit and removes the service user and group, and a later install enables it again and gives what
belonged to a user or group that no longer exists to `matter-rs`. If the old group number has been
given to another group in the meantime, the package changes nothing there;
`sudo chgrp -R matter-rs /etc/matter-rs` gives the configuration back to the service.

**Thread border router agent (`.deb`, optional).** `matter-rs-otbr` brings OpenThread's border router
agent for a Thread radio of your own. It is not needed for matter-rs, starts nothing when it is
installed, and is described in [`doc/otbr-package.md`](doc/otbr-package.md).

**Tarball (any Linux).** It holds the binary, the update helper and its two units (of use only
to a package of your own: without a package manager there is nothing to update), the systemd unit, the example drop-in
`config-write.conf.example`, the D-Bus policy `matter-rs-bluetooth.conf` (needed for Bluetooth
only), the polkit rule `49-matter-rs-wifi.rules` (needed only where a commissioner sets up the
Wi-Fi of the machine) with the example that takes its rights away, the licence and this README.
Unpack it and follow the steps in the header of `matter-rs.service` to create the user and the
configuration:

```sh
tar -xzf matter-rs-VERSION-x86_64-unknown-linux-musl.tar.gz
sudo install -m 0755 matter-rs-VERSION-x86_64-unknown-linux-musl/matter-rs /usr/bin/matter-rs
```

The packaging scripts are in `packaging/deb/`; `packaging/deb/test-install.sh DEB` runs the install
test of the `.deb` in a Debian container (podman or docker), and `packaging/deb/test-update.sh`
an update over Matter from one release to the next in a container with systemd.

## Running as a service

`matter-rs run` starts the node from the configuration file: the Matter engine (rs-matter, on a
thread of its own) with the bridge role on it and the configured adapters under the adapter
supervisor, until it is stopped. Without adapters the bridge serves its aggregator without
bridged devices.

**MQTT.** The MQTT adapter (`[adapters.<id>] kind = "mqtt"`) reads devices of other
[mqtt-smarthome](https://github.com/mqtt-smarthome/mqtt-smarthome) adapters, and of any MQTT
source with configurable topics, as bridged devices: a `[devices.<id>]` table names its kind, its
adapter and, in `mapping`, the source (`hue/lamp` for `hue/status/lamp/...`); deviations from the
convention and a fixed set of transforms (`scale`, `factor`, `map`, `path`, `invert`) cover other
topic layouts and units. Matter commands leave as `set` messages and are never echoed as status,
reachability follows the source's `connected` item, and the bridge itself appears on the broker as
an mqtt-smarthome 2.0 instance (`matter/connected`, `matter/info`, its commissioning state,
every device's reachability and the statistics of the service on `matter/maintenance/stats`;
never a pairing code; on request one `set` item that opens the
commissioning window). The contract, with every deviation from the
specification and its reason, is [`doc/mqtt.md`](doc/mqtt.md); the starter file carries a
commented example.

**Management API.** A build with the Cargo feature `mgmt-api` can serve a local HTTP API for
status, devices, pairing and the configuration file (`[management] enabled = true`); it is off by
default and described in [`doc/mgmt-api.md`](doc/mgmt-api.md).

**Web UI.** A build with the Cargo feature `ui` (which implies `mgmt-api`) also serves a web UI
on the management API's address: status, devices, the pairing QR code, an editor for the
configuration file that validates, saves and reloads through the API, and forms for adapters,
devices and mappings that are generated from the configuration schema and change the same
files; in a build with `self-update` also the updates of matter-rs itself. It is off by default, never required, and described in [`doc/ui.md`](doc/ui.md). Where
the build has to be as small as possible (small boards, a small controller), leave it out: just
do not give the feature. Measured on 2026-12-26 on x86_64 with
`cargo build --profile release-small -p matter-rs`, without and with `--features ui`: the
stripped binary grows from 6,025,344 to 7,745,792 bytes. The embedded browser application itself
(`cat crates/ui/assets/* | wc -c`) is 1,153,080 bytes.

**Reload.** A running service reads its configuration file again with `systemctl reload matter-rs`
(`SIGHUP`), or with `POST /api/v1/config/reload` of the management API; the reload rules are in
[`doc/config.md`](doc/config.md) and [`doc/mgmt-api.md`](doc/mgmt-api.md).

```sh
matter-rs init --output config.toml
matter-rs run --config config.toml
matter-rs pairing-info config.toml    # in another terminal: the codes for the commissioner
```

When the node is not commissioned yet, the log says so and points to `matter-rs pairing-info`;
the log itself never contains the passcode or a pairing code. Fabrics, keys, counters, the
bridge's endpoint numbers and a generated unique id of the node are kept in the state directory
(`[state] dir`, by default `/var/lib/matter-rs` for root and `~/.local/state/matter-rs` otherwise
on Linux, `%ProgramData%\matter-rs` or `%LOCALAPPDATA%\matter-rs` on Windows), so a restart
keeps the fabrics without commissioning again.

After a restart a commissioned node answers its controllers once every configured device is
added, normally within a second, so that none of them sees a node that has lost devices. If an
adapter cannot add its devices, the node waits for it for at most 30 seconds, names what is
missing in the log and goes on without it.

**Adding another controller.** A node that is commissioned keeps its commissioning window
closed. To add a second ecosystem, open a window on the running service and pair within its
time with the setup code of the bridge (`matter-rs pairing-info`):

```sh
matter-rs commissioning open                  # 900 seconds, the longest Matter allows
matter-rs commissioning open --duration 300   # 180 to 900 seconds
matter-rs commissioning close                 # close it at once
systemctl kill -s USR1 matter-rs              # the same by signal: SIGUSR1 opens for 900 seconds,
systemctl kill -s USR2 matter-rs              # SIGUSR2 closes
```

The window is a basic one: no new code comes into being and none is printed, logged or
published. It closes by itself when its time is over or a commissioning completes; opening
again replaces an open window. The command finds the service through `matter-rs.pid` in the
state directory, sends the signal and prints what the node did; run it as root or as the user
of the service (`matter-rs commissioning --help` has the details, and `--state-dir` for when
the command does not see the service's configuration). In a container:
`docker exec matter-rs matter-rs commissioning open`, or `docker kill -s USR1 matter-rs`. It is
not available on Windows. With
`commissioning_set = true` in an MQTT adapter table the window is also opened and closed from
the broker, see [`doc/mqtt.md`](doc/mqtt.md#11-opening-the-commissioning-window-over-mqtt);
that is off by default.

Which ecosystems were tried with the bridge, and what each one showed, is in
[`doc/controllers.md`](doc/controllers.md).

**The controller.** A build with the Cargo feature `role-controller` and
`mode = "controller"` in the configuration is the bridge and, on the same node, a Matter
controller with a fabric of its own. `matter-rs nodes discover|commission|list|show|label|remove`
operates it through a local socket in the state directory, the management API offers the same
under `/api/v1/controller`. The pairing code of a device is asked for or read from standard
input, never given as an argument. Every device of the controller is shown on MQTT with its
values and `set` topics (`matter-rs nodes expose` names it there and switches it off), and its
parts are bridged on to the ecosystems the node is paired with where that is switched on
(`--bridge-all` at the commissioning does it in one step). The state directory then also holds the keys of the
controller's fabric: [`doc/controller.md`](doc/controller.md) says what to back up, how device
attestation is configured and what the controller does not do yet.

**Stopping.** SIGTERM and SIGINT (Unix), Ctrl-C, Ctrl-Break and closing the console (Windows)
stop the node cleanly: the adapters stop, then the bridge, then the engine, which writes its
remaining state before the process exits with code 0. A second signal during the shutdown, or a
shutdown that takes longer than 15 seconds, ends the process with code 1. Exit code 1 also means
the node could not start (invalid configuration, port in use, engine failure); the reason is on
standard error and in the log. `matter-rs run --help` lists all of this.

**Logs.** The log goes to standard error as text, or as one JSON object per line with
`[log] format = "json"`. `[log] level` sets the level; a non-empty `RUST_LOG` replaces it with a
full filter, for example `RUST_LOG=info,rs_matter=debug`. The engine's and rs-matter's own log
lines go through the same log with their targets and levels. On Linux, `[log] journald = true`
writes to the systemd journal directly (the default build contains the Cargo feature `journald`).

**Linux, systemd.** [`packaging/systemd/matter-rs.service`](packaging/systemd/matter-rs.service)
runs `/usr/bin/matter-rs run --config /etc/matter-rs/config.toml` as the system user
`matter-rs`, with `/var/lib/matter-rs` as its state directory (created by systemd), a 20-second
stop timeout, restart on failure, and hardening that keeps UDP 5540 (Matter) and 5353 (multicast
DNS) working without any capability. The comment at the top of the unit lists the installation
steps. Its log is in the journal: `journalctl -u matter-rs`.

Both the unit and the image set `MALLOC_ARENA_MAX=2` to return the free memory that glibc keeps
per thread (a few kB per bridged endpoint); musl builds are unaffected, as musl ignores the variable.

**Container.** [`packaging/container/Dockerfile`](packaging/container/Dockerfile) builds the
binary, with the features of the release packages, with the pinned toolchain and ships it on `debian:bookworm-slim`, running as an
unprivileged user. The configuration is read from `/etc/matter-rs/config.toml`, the state lives
in the volume `/var/lib/matter-rs`. The container needs the host network, because commissioning
finds the node over multicast DNS, which does not cross Docker's bridge network:

```sh
docker build -f packaging/container/Dockerfile -t matter-rs .
docker run -d --name matter-rs --network host \
    -v /srv/matter-rs/config.toml:/etc/matter-rs/config.toml:ro \
    -v matter-rs-state:/var/lib/matter-rs \
    matter-rs
```

The image can run as a bridge or as a controller. Bluetooth does not work in a container, which
sees no adapter; devices that are already on the network are commissioned as usual.

`docker stop` sends SIGTERM and stops the node cleanly. The image is built and smoke-tested for
`linux/amd64` and `linux/arm64` in CI; it is not published.

**Windows.** `matter-rs run` runs in the foreground in a console; there is no Windows service.

## Quality gate

The same checks run locally and in CI: format check, clippy with warnings as errors, tests, a type
check of the fuzz crates, the `no_std` check above, a build of the binary with its default features, with only the bridge
role, as the bridge with programs and as the minimal controller, and a dependency check with [cargo-deny](https://github.com/EmbarkStudios/cargo-deny)
(licences, advisories, duplicate crates, sources).
The parsers we write have fuzz targets that run in a separate workflow, briefly on every push and
for longer every night; see [crates/config/fuzz](crates/config/fuzz/README.md). The lines of the
controller's control socket are fuzzed from `crates/matter-rs/fuzz` (target `control_lines`), the
structures of its devices and the `set` messages for them from `crates/adapter-mqtt/fuzz`
(target `mqtt_nodes`), the `set` messages for its groups from the same crate (target
`mqtt_groups`), the stored record of its groups from `crates/controller/fuzz` (target
`group_records`), the lines of a program of the process adapter from
`crates/adapter-process/fuzz` (target `process_line`), the configuration file of BlueZ that
`matter-rs bluetooth` changes from `crates/matter-rs/fuzz` (target `bluez_conf`).

```sh
cargo install --locked cargo-deny   # once
./scripts/check.sh                  # Linux, macOS
```

```powershell
./scripts/check.ps1                 # Windows
```

The tests start real nodes, which find each other over multicast DNS. On Linux `check.sh` runs
every test binary in a network of its own ([scripts/own-network.sh](scripts/own-network.sh)), so
that neither the traffic of the LAN nor another test run reaches them. That takes no root, only
unprivileged user namespaces with `unshare` and `setpriv` (util-linux) and `ip` (iproute2). Where
the system does not allow it the tests run on the network of the host; the script says at the
start which of the two it does, and `./scripts/check.sh --host-network` chooses the latter. A
single test run gets a network of its own the same way:

```sh
./scripts/own-network.sh cargo test -p matter-rs-engine-rsmatter --features controller
```

## Footprint

The binary is measured against budgets so that it keeps fitting small Linux boards. Five build
profiles of the binary are measured: `minimal-bridge` (`--no-default-features --features
role-bridge`: no MQTT adapter, no journald, no JSON logging, no schema export; about 3.3 MB on
armv7 and aarch64), `minimal-controller` (`--no-default-features --features role-controller`,
run in controller mode), `full-bridge` (the default features), `controller` (the default
features and `role-controller`, run in controller mode) and `release-package` (the feature set of
the release packages, also run in controller mode). Idle memory is measured on x86_64 only, so
there is no figure for aarch64 and armv7. The limit is the same for all of them and
on every platform: 30 MB for the binary and 30 MB of memory. None of them contains the web UI. `cargo xtask footprint` builds them with the Cargo profile `release-small`
(optimised for size, stripped, fat LTO, one codegen unit), measures the binary
size, the idle memory of `matter-rs run`, and the memory and heap peak of the engine example
with 20 bridged devices, and compares the numbers with the budgets in
[`footprint.toml`](footprint.toml). A scale case adds 250 bridged devices of mixed kinds (350
endpoints): the memory and heap peak of the engine example with them, and the memory of
`matter-rs run` (`full-bridge`) with them configured for an MQTT adapter whose broker is absent.
`--cross` adds the binary sizes for
`aarch64-unknown-linux-musl` and `armv7-unknown-linux-musleabihf`, cross-built with
[cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild). The measurement runs on Linux
(memory from `/proc`); the footprint workflow runs it on every push and fails when a budget is
exceeded, with the table in its summary.

`footprint.toml` also keeps a reference value per measurement. A measurement more than 10 % above
its reference is marked in the table and as a warning of the workflow, and does not fail the run;
one without a reference is shown as such. `cargo xtask footprint --bless-references` writes the
measured values as the new references (with `--from-report <report.json>`, the values of a
workflow run), and `cargo xtask footprint --bless` writes the measured values plus 15 % as the
budgets of the engine example, never the fixed limits of the service. Both are refused in CI.

## Licence

Licensed under the [Apache License, Version 2.0](LICENSE). See [NOTICE](NOTICE) for attributions.

Matter is a trademark of the Connectivity Standards Alliance. matter-rs is an independent project
and is neither affiliated with nor certified by the Connectivity Standards Alliance.
