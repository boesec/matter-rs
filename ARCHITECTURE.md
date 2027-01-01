# Architecture

How matter-rs is put together: the crates, who may depend on whom, how the Matter engine is
driven, what builds without the standard library, and the conventions every crate follows.

## 1. Purpose and reading order

matter-rs is a Matter product in Rust: a bridge first, then a controller, fed through adapters
(MQTT first), configured by one TOML file, running headless as a service. The Matter protocol
itself comes from [rs-matter](https://github.com/project-chip/rs-matter), which matter-rs uses
behind a facade of its own so that the product never depends on one engine's types.

Read in this order:

1. Section 2, the crate map, for what exists and where.
2. Section 3, the dependency rules, before adding a dependency between crates.
3. Section 4, the executor model, before writing anything asynchronous.
4. Sections 5 to 8 for the conventions (`no_std`, allocation, errors, secrets).
5. Section 9 for the Cargo features, and section 10 before adding a crate or an adapter.

The Matter specification is published by the Connectivity Standards Alliance at
<https://csa-iot.org/developer-resource/specifications-download-request/>. The MQTT topic
conventions the MQTT adapter follows are those of
[mqtt-smarthome](https://github.com/mqtt-smarthome/mqtt-smarthome).

## 2. Crate map

All crates live under `crates/`; packages are named `matter-rs-<name>` and live in
`crates/<name>`. The service binary is the package `matter-rs` in `crates/matter-rs` and builds
the executable `matter-rs`. Layers are numbered from the bottom; a crate may depend only on
lower layers (section 3).

| Package | Directory | Layer | `no_std` | Responsibility | Status |
|---|---|---|---|---|---|
| `matter-rs-engine` | `crates/engine` | 0 engine facade | yes | Engine-neutral contract: ids, dynamic values, endpoint descriptions with semantic tags, events, storage contract, errors, `Secret<T>`; the controller contract (commission, read, write, invoke, subscribe on other nodes, with per-path results and attestation findings decided by a policy; open and close a commissioning window on a node, list and remove the fabrics of other administrators; give a node a firmware update from an image that is read in pieces, with its steps, its progress and a named result for every end, and the reader and the checks of an image header for the product); fake engines behind the `testing` feature | contract in place for the device node and for the controller, each with an engine-agnostic contract suite and a fake engine; the fake controller simulates devices on a clock the test moves |
| `matter-rs-engine-rsmatter` | `crates/engine-rsmatter` | 1 engine implementation | no | The only crate that depends on rs-matter; runs it on a dedicated thread | engine in place: node bring-up, dual-stack socket, built-in mDNS, storage over the facade, endpoints and values, commissioning and up to 16 fabrics, pairing info, the time of the node from the clock of the host; dynamic endpoints as far as the pinned revision allows (see its rustdoc); behind its feature `controller`, the controller on the same node: one UDP port, the controller's fabric is one more fabric of the node's table (the bridge's commissioned state ignores it), commissioning, CASE, read, write and invoke, commissioning windows on its nodes with a passcode per window, the list of a node's fabrics with the removal of one, and firmware updates for its nodes: the node is the OTA provider for one device and one version at a time, with access for that device for the time of its update, and sends the image over BDX block by block from its source; it receives through its own socket wrapper, so a peer that vanished cannot hold the shared receive buffer; behind its feature `ble-transport`, Bluetooth LE as a second transport of the same node for commissioning a device that is not on the network yet: the device is found by what it advertises, given its Wi-Fi or Thread network over Bluetooth and completed over IP, one such commissioning at a time, with the radio behind a seam (`ble::Radio`) so that the radio of the machine, a radio elsewhere and a fake in tests are interchangeable; its feature `ble` adds the radio of a Linux machine (BlueZ over D-Bus); a radio that goes away while it is used is an error of its own (`RadioError::RadioLost`), and two radios can be one (`ble::Both`) |
| `matter-rs-bridge` | `crates/bridge` | 2 role | yes | Aggregator, bridged devices, endpoint numbering, device types | bridge role in place: stable endpoint numbering, composed devices, Bridged Device Basic Information, the twelve device kinds of the first release with pass-through cluster semantics, semantic tags in the Descriptor `TagList`, further device types beside a part's kind (a plug that is an Electrical Sensor too), typed device API |
| `matter-rs-controller` | `crates/controller` | 2 role | yes | Controller role: commission and control devices | in place: node-id allocation, the mapping from configuration terms to the attestation policy, the subscription manager (subscriptions kept alive behind a stable handle, on the resubscription schedule of the Matter SDK) and the node registry (structure and last values of every commissioned node, kept current through one subscription per node, stored under `controller/` in the engine's storage, served after a restart as last known until the device answers) and the rule for removing another administrator from a device (confirmed by vendor id and fabric id against a list read just before, never the controller's own fabric); the settings of how a node is shown to the outside (its name in topics, mirrored, `set`, the parts bridged on), kept with the node; behind the feature `thread` the Thread networks (a tolerant reader of operational datasets, the store of the known ones, whose datasets are secrets, and what border routers announce); the rule for which firmware update there is for a device, from what a ledger lists and what a folder holds, with the folder winning for the same version; the service runs them in controller mode |
| `matter-rs-paa` | `crates/paa` | 2 role support | no | What the controller fetches over HTTPS (`reqwest` with rustls, the only HTTP client of the project): the attestation trust roots, that is the approved root certificates of the Distributed Compliance Ledger, their cache and a configured directory, and the software versions the ledger lists for a product with the download of an update file; hands DER certificates to the engine and knows nothing of rs-matter | in place: fetch from the production ledger and, by a switch, the test ledger, cache per ledger, directory of `.der` and `.pem` files, refresh loop; the service wires it in with the controller: the roots on disk at the start, the ledger beside the running node; a tolerant reader of the ledger's software versions, and a download that is given up past a stated size, with the limits of the one client (time, size, redirects that never leave HTTPS) |
| `matter-rs-ble-proxy` | `crates/ble-proxy` | 2 role support | no | A Bluetooth radio on another machine for the controller: the server side of the BLE proxy protocol of matterjs-server, version 1, so that its existing clients (`matter-ble-proxy` from PyPI) work unchanged. Knows the facade's `Secret` and nothing of rs-matter or of an HTTP stack; described in `doc/controller.md` | in place: the parser of what a client sends, with a fuzz target; the hub of the clients with the admission (a route opened for a limited time under a one-time secret, compared in constant time and kept in memory only), scanning on every client, a device owned by the client that saw it first, links with the write to C1 and the indications of C2, limits on message size, clients, devices and queues, and a lost client ending only what ran over it; the management API serves its WebSocket route and the service makes it the engine's radio |
| `matter-rs-thread-radio` | `crates/thread-radio` | 2 role support | no | The Thread radio of this machine for the controller: the settings of the radio and the arguments of the border router agent they become, the state of the radio with the named reasons why it cannot be used, and the client that asks the agent and the service manager over the system bus | in place: settings and their validation, `Agent` as the seam (state, scan, dataset, form, join, leave), the client over D-Bus behind the feature `dbus` (Linux; zbus, never the C library), which reads the unit of the agent to say why it does not run, and behind `testing` a bus of its own with an agent that says what a test tells it to. It contains no Thread stack: the agent is OpenThread's `otbr-agent`, a program of its own with a unit of its own |
| `matter-rs-adapter-api` | `crates/adapter-api` | 3 adapter contract | yes | Trait and types every adapter implements | contract in place: adapter trait, context with device registrar, command stream and the statistics of the service (counts, no names), health, factory trait, tokio supervisor with isolation, restart with backoff and routing by ownership, mock adapter behind `testing`; behind its feature `role-controller` the second direction of the contract: the devices a controller commissioned as the adapters see them (`controlled`: a snapshot, a stream of changes, `set`, and the firmware of a device with the one request to install the version that was found), with the reverse mapping from a device's structure to parts of the bridge's kinds (and the Electrical Sensor a part's endpoint carries, passed through with the device's own clusters) and from a command back to the requests for the device; author guide in `doc/adapters.md` |
| `matter-rs-adapter-mqtt` | `crates/adapter-mqtt` | 4 adapter | no | MQTT adapter along mqtt-smarthome; public contract in `doc/mqtt.md` | adapter in place: declarative device mapping with the mqtt-smarthome convention as default and a fixed set of transforms, status to attributes and commands to `set` messages, reachability from the source's `connected`, the bridge as an mqtt-smarthome 2.0 instance with the statistics of the service, reconnect with backoff; behind its feature `role-controller` the nodes of a controller as topics of the instance (state, `set`, their firmware with an installation that names the version, clean-up of retained items) and their Home Assistant discovery messages, taken from the adapter contract alone; TLS (`mqtts://`) with rustls and the ring provider behind the feature `tls`, trusting a CA file or the system roots, without client certificates or an insecure mode; fuzz target for the parsers |
| `matter-rs-adapter-process` | `crates/adapter-process` | 4 adapter | no | Process adapter: a program the service starts and supervises feeds the bridge over JSON lines on its standard input and output, so that an adapter can be written in any language; public contract in `doc/process-adapter.md` | adapter in place, off by default: the program is started without a shell, with the environment of its table alone and in a process group of its own, greeted, asked whether it is alive, restarted with backoff by the supervisor and ended with everything it started; protocol version 1 for devices, values, events, reachability, commands with their answer and health; every input bounded (line length, message rate, log lines, waiting commands); a reference adapter in Python under `examples/process-adapter`; fuzz target for the parser |
| `matter-rs-config` | `crates/config` | 5 config | no | TOML config model, validation, schema; generated reference in `doc/` | config model, validation, schema and reference in place; the `mqtt` adapter kind with its secrets and the `[devices]` section, whose mappings are checked against the rules of the adapter's kind with locations |
| `matter-rs-mgmt-api` | `crates/mgmt-api` | 6 optional | no | Local management API over HTTP (`/api/v1`): status, devices, pairing, reading and writing the configuration file and its devices file, the schemas of both; contract in `doc/mgmt-api.md` and `doc/mgmt-api.openapi.yaml` | API in place: axum on the service's runtime, off by default, bearer token compared in constant time, read-only on loopback without a token, secrets redacted in the configuration it shows, atomic write of the file with a backup; starts no runtime and holds no global state; behind its feature `controller` the routes under `/controller`, which hand every request to the same service-side interface as the control socket; behind its feature `ble-proxy` the WebSocket a machine that lends its Bluetooth radio connects to, admitted by a secret in its path and by nothing else, and indistinguishable from an unknown path without it |
| `matter-rs-ui` | `crates/ui` | 6 optional | no | The web UI as the service serves it: the built browser application, embedded, handed to the management API as a static site; described in `doc/ui.md` | in place: served under `/` on the management API's address with a strict content security policy and behind the API's gate; the bundle is committed and CI rebuilds it from the sources and compares |
| `matter-rs-ui-core` | `crates/ui-core` | 6 optional, browser side | no | The logic of the web UI in plain Rust, tested natively: the client side of the management API, the state of the configuration editor, the forms for adapters, devices and mappings (generated from the schemas the service hands out; they change the TOML text in place), the pairing QR code, the pages | in place for status, devices, pairing and the configuration editor |
| `matter-rs-ui-app` | `crates/ui-app` | 6 optional, browser side | no | The web UI as a browser application: Leptos components (client-side rendering) over `matter-rs-ui-core`, compiled to WebAssembly by `cargo xtask ui`; never linked into the service | in place: status, devices, pairing with the QR code, configuration editor |
| `matter-rs` | `crates/matter-rs` | 7 service binary | no | Wires everything by features, runs as a service | command line for the configuration in place; `run` starts the engine with the bridge role, logs through `tracing` (text, JSON or the journal), stops cleanly on a signal and reloads the configuration on `SIGHUP` and through the management API; opens and closes the node's commissioning window on `SIGUSR1` and `SIGUSR2`, which `matter-rs commissioning` sends, and on the request of an adapter; systemd unit and container image in `packaging/`; the adapter supervisor starts the configured adapters and feeds their devices to the bridge; in controller mode (`role-controller`) it also runs the controller on the same node: one task owns the node registry and the one commissioning there is at a time, one interface takes every request of the control socket (`control.sock` in the state directory, Unix, peer credentials checked) and of the management API, and a controller that fails leaves the bridge running; it finds firmware updates for the controller's devices in the ledger and in a folder of update files and installs one on request, one at a time, from a copy in a folder of its own in the state directory, with one state per node that every interface reads and one entry point for installing; the nodes are handed to the adapters through the adapter contract, and a built-in adapter of the service, a consumer of the same contract, bridges the parts that are switched on to the fabrics the node is paired with |
| `matter-rs-update-image` | `crates/update-image` | 0 update image | no | The signed update image of matter-rs: a Matter OTA image whose payload is a manifest, its signatures (ECDSA over P-256 with SHA-256, by the crate `p256`) and the package; reads and verifies it against a list of trusted keys given by the caller, with the keys of official releases as constants, and, behind the feature `sign`, builds and signs it and makes a key pair. Depends on no crate of the workspace and installs nothing | format, verification and signing in place; the list of release keys is empty and nothing in the service reads an image yet |
| `matter-rs-updater` | `crates/updater` | 0 update helper | no | The helper that installs a signed update, the program `matter-rs-update`: run as root by a unit of its own, it takes the file the service put down (treated as hostile: opened through directory handles without following a link, a regular file with one name and a bounded size only), copies it into a directory of its own and verifies the copy, builds a package of the installed version as the way back, lets the new program check the configuration as the user of the service, installs with `dpkg`, watches the new version and installs the version before again when it does not start. A journal lets it go on after a power loss at any step. The steps are written against a trait, so that tests run them on a machine that loses power where they want; the real one is Linux only. The new program is never run as root | steps, journal, file handling and the real machine in place, tested in a container with systemd; in the `.deb` and the tarball, switched off until root switches it on |
| `matter-rs-xtask` | `crates/xtask` | tooling | no | Development tasks run as `cargo xtask <task>`: `footprint` builds the build profiles, measures binary size and memory and compares them with the budgets in `footprint.toml`; `ui` rebuilds the web UI's bundle from the sources of the browser application, or checks the committed bundle against them; `update-image` wraps a package into a signed update image or checks one, and `update-key` makes a key pair for signing them | `footprint`, `ui`, `update-image` and `update-key` in place |

A skeleton crate compiles, documents its responsibility and layer at the crate root, forbids
unsafe code, inherits the workspace lints, is `publish = false`, and exports its `Error` type
(section 7) and nothing else of substance. The "Status" column is read by a test: a package that
exists must not be called `planned`, and a planned package must not exist.

## 3. Dependency rules

Direct dependencies between workspace crates. "Direct" means named in `[dependencies]`,
`[dev-dependencies]` or `[build-dependencies]` of the crate's manifest, optional or not. Lower
layers never depend on higher ones.

| Crate | May depend on |
|---|---|
| `matter-rs-engine` | nothing in the workspace |
| `matter-rs-engine-rsmatter` | `matter-rs-engine`; the only crate allowed to depend on `rs-matter` and `rs-matter-*` |
| `matter-rs-bridge` | `matter-rs-engine` |
| `matter-rs-controller` | `matter-rs-engine` |
| `matter-rs-paa` | `matter-rs-engine` |
| `matter-rs-ble-proxy` | `matter-rs-engine` |
| `matter-rs-thread-radio` | `matter-rs-engine` |
| `matter-rs-adapter-api` | `matter-rs-engine`, `matter-rs-bridge`, `matter-rs-controller` |
| `matter-rs-adapter-mqtt` | `matter-rs-adapter-api`, `matter-rs-engine`, `matter-rs-bridge`, `matter-rs-controller` |
| `matter-rs-adapter-process` | `matter-rs-adapter-api`, `matter-rs-engine`, `matter-rs-bridge` |
| `matter-rs-config` | `matter-rs-adapter-api`, `matter-rs-adapter-mqtt`, `matter-rs-adapter-process`, `matter-rs-engine`, `matter-rs-bridge`, `matter-rs-controller`, `matter-rs-thread-radio` |
| `matter-rs-mgmt-api` | `matter-rs-config` and everything below it, and `matter-rs-ble-proxy`, whose route it serves |
| `matter-rs-ui` | `matter-rs-mgmt-api` and everything below it; `matter-rs-ui-core` for its tests |
| `matter-rs-ui-core` | nothing in the workspace; it is compiled for the browser |
| `matter-rs-ui-app` | `matter-rs-ui-core` |
| `matter-rs` | everything |
| `matter-rs-update-image` | nothing in the workspace |
| `matter-rs-updater` | `matter-rs-update-image` only: the helper runs as root and is built from as little as possible |
| `matter-rs-xtask` | `matter-rs-update-image`, whose images it builds and checks, and `matter-rs-engine` for the header of a Matter OTA image; everything else it builds and runs as processes |

Two rules deserve their own sentence:

- **rs-matter isolation.** Only `matter-rs-engine-rsmatter` names `rs-matter` or any `rs-matter-*`
  crate as a direct dependency. No other crate sees an rs-matter type; the engine implementation
  translates everything into facade types and wraps rs-matter errors in its own error type.
- **The engine implementation is reserved for the binary.** "Everything below" in the rows above
  excludes `matter-rs-engine-rsmatter`: roles, adapters, configuration, management API and UI
  program against the facade only, and the service binary is the one place where an engine is
  chosen and wired in. That is what keeps the engine replaceable.

External crates are not restricted by these rules; cargo-deny (`deny.toml`) checks their licences,
advisories and sources.

**How the rules are enforced.** The tests in `crates/matter-rs/tests/` read the workspace
manifests on every test run:

- `dependency_rules.rs` holds the rule table above as code and fails when a workspace crate has a
  direct workspace dependency outside its allowed set, when a crate is missing from the table, or
  when any crate other than the engine implementation depends on rs-matter. The checker is a pure
  function that is unit-tested with fabricated violations, so it is known to fail when it should.
- `architecture_doc.rs` fails when a workspace package is missing from the crate map above, when
  its directory differs, or when the dependency table and the crate map name different crates.
- `workspace_policy.rs` checks the per-crate conventions of section 2 and the `no_std` tier of
  section 5.

## 4. Executor model

rs-matter is built from futures that are not `Send` by default; its optional `send-sync` feature,
which would allow them on a work-stealing executor, is marked work in progress upstream. The
product side (the binary, adapters with network I/O, the management API) runs on tokio. The two
meet like this:

- **The engine runs on a dedicated OS thread** owned by `matter-rs-engine-rsmatter`. That thread
  drives the rs-matter futures (transport, mDNS, responder, interaction model) with a
  single-threaded `block_on`, exactly as rs-matter's own examples do. The thread, its executor
  and the channels into and out of it are implementation details of the engine crate and never
  show in the facade.
- **The facade is async but executor-neutral.** `matter-rs-engine` uses `core::future` only: it
  names no runtime, spawns nothing and holds no runtime handle. Its asynchronous operations are
  plain futures that any executor can poll, so the same contract works on tokio, on an embedded
  executor, or in a test that polls by hand.
- **Calls cross the boundary through the facade.** A product-side task that writes an attribute,
  reports a changed value or raises an event calls the facade; the engine implementation hands
  the call over to the engine thread and returns the result as a future. Nothing on the engine
  thread blocks on the product side, and nothing on the product side holds an engine lock.
- **Library crates depend on tokio only where they do I/O.** The roles and the adapter contract
  are runtime-free; an adapter that opens sockets uses tokio and says so in its manifest. The
  skeleton has no tokio dependency anywhere yet.

A microcontroller target later gets its own engine implementation crate on an embedded executor;
it keeps the same facade.

## 5. The `no_std` tier

Four crates build without the standard library: `matter-rs-engine`, `matter-rs-adapter-api`,
`matter-rs-bridge` and `matter-rs-controller`. Each is `#![cfg_attr(not(feature = "std"), no_std)]` with
`extern crate alloc`, and each has a `std` feature that is on by default. Product crates on the
std tier depend on them with `std` enabled; an embedded build turns the default features off.
`matter-rs-engine-rsmatter` is a std crate (threads, sockets, files); a microcontroller engine is
a separate crate, not a feature of it.

**How it is checked.** The pinned toolchain in `rust-toolchain.toml` lists the bare-metal target
`thumbv7em-none-eabihf`, so rustup installs it with the toolchain, and the quality gate runs

```sh
cargo check -p matter-rs-engine -p matter-rs-adapter-api -p matter-rs-bridge \
    -p matter-rs-controller --no-default-features --target thumbv7em-none-eabihf
```

locally (`scripts/check.sh`, `scripts/check.ps1`) and in CI. A std dependency that slips into one
of the three crates fails this check. `cargo check` needs no linker for the target, so the check
runs anywhere the toolchain does.

## 6. Allocation and buffer strategy

- `alloc` is allowed everywhere, including the `no_std` tier: `Vec`, `String`, `Box` and `Arc`
  are the normal tools, so that the facade can carry dynamic values and endpoint descriptions
  without const-generic capacities leaking into every signature.
- Collections that grow with external input (endpoints, devices, subscriptions, queued messages)
  are bounded. The bound is a capacity that comes from configuration or from a named constant,
  never implicit, and the footprint of each bound is measured as part of the build profiles.
- Library crates make no global choices: no `#[global_allocator]`, no `static mut`, no unsafe.
  The binary and, later, an embedded target choose the allocator.
- Packet and record buffers that rs-matter needs are rs-matter's own and stay inside the engine
  implementation; the facade exchanges owned values, not buffers.
- What describes a device is kept once, because it is multiplied by the number of endpoints:
  - The description of an endpoint (device types, cluster ids, tags) is with the engine. The
    bridge plans it, hands it over and keeps no copy; the engine implementation moves the
    initial values out of it into its value table.
  - What a cluster looks like (attribute types, ranges, defaults, access) is the same for every
    endpoint of a device kind. The bridge builds these specifications once per kind and the
    endpoints share them; only the extra clusters a device names are allocated for the device.
  - A device's definition is shared, not copied, by those who keep it: its adapter-specific
    settings (for MQTT the mapping) by the configuration, the supervisor and the adapter, and
    its specification by the adapter and the bridge, each behind an `Arc`.
  - An adapter keeps a topic or address string once and shares it between the places that name
    it (the MQTT adapter: the item of a device and the route of its topic).
  - Vectors that live as long as a device are sized to what they hold, and the few values and
    data versions of an endpoint sit in a sorted vector instead of a tree map.
  - The attribute values themselves are held twice, by the bridge (which applies the cluster
    semantics to them without waiting for the engine) and by the engine (which answers reads
    from them without waiting for the product), in line with section 4.

## 7. Error model

- Every library crate has exactly one public error type, `Error`, an enum marked
  `#[non_exhaustive]` that implements `core::error::Error` and `core::fmt::Display`. In the
  `no_std` tier it does so without the standard library (`thiserror` with default features off).
  Adding a variant is therefore not a breaking change.
- A crate wraps the errors of the crates below it in a variant (`Error::Engine(engine::Error)`),
  with the wrapped error as `source`. It never re-exports a lower error as its own, so a caller
  always matches on the error of the crate it called.
- Errors are `Send + Sync + 'static`, because they cross the boundary between the engine thread
  and the product side.
- The binary may use a boxed dynamic error (`Box<dyn std::error::Error>`) at its top level, where
  the only thing left to do with an error is to report it and exit.
- Every library crate pins the contract with a compile-time test (`error_is_core_error`).

## 8. Secrets

Setup passcodes, keys, pairing codes, broker passwords and the credentials of a network a
device is given (Wi-Fi name and password, Thread dataset) never appear in logs, error messages,
panics, trace files or user-visible output. `matter-rs-engine` provides `Secret<T>` for them:

- `Debug` and `Display` print the fixed marker `[REDACTED]`, which reveals neither the value nor
  its length, so a secret cannot leak by being formatted by accident, including inside a struct
  that derives `Debug`.
- The value is reachable only through the explicit `expose()` method, which makes every use
  visible in the code.
- `Clone` and `PartialEq` are derived; the comparison is not constant-time. Serialisation is added
  with the configuration model.

Where a secret may be shown at all (for example the pairing code on the command line at
commissioning time) is a deliberate `expose()` at that one place.

## 9. Cargo features

Features select what is compiled in, so that a build contains only what it needs. Names are
kebab-case: roles are `role-<name>`, adapters `adapter-<name>`, cluster groups `clusters-<group>`,
and optional parts go by their own name. A feature of the binary forwards to the crates it
selects: `role-bridge` on the binary enables the bridge crate and the `role-bridge` feature of the
adapter contract, of each adapter and of the config crate, which in turn enable their bridge
specific parts.

Features of the binary package `matter-rs`:

| Feature | Default | Selects |
|---|---|---|
| `role-bridge` | on | `matter-rs-bridge` and the bridge parts of the adapter contract, the adapters and the config |
| `adapter-mqtt` | on | `matter-rs-adapter-mqtt` and its config section |
| `mqtt-tls` | on | TLS for the MQTT adapter (`mqtts://`, `tls_ca`): rustls with the ring provider; implies `adapter-mqtt`; without it the validation refuses both, naming the feature, and never connects in the clear |
| `z2m-import` | on | `matter-rs mqtt import-z2m`: writes the devices of a Zigbee2MQTT instance into a devices file, read from the broker of the MQTT adapter; implies `adapter-mqtt` and `role-bridge`; without it the subcommand exits with code 2, naming the feature. A devices file is read the same in every build with the bridge role |
| `adapter-process` | off | `matter-rs-adapter-process` and its config section (`kind = "process"`): the service starts a program named in the configuration and takes its devices from it over JSON lines; implies `role-bridge`. Off by default, so that a build without it cannot be told by its configuration to start anything; the program runs with the rights of the service. Contract in `doc/process-adapter.md` |
| `journald` | on | Logging to the systemd journal (`[log] journald = true`, Linux) |
| `log-json` | on | JSON log lines (`[log] format = "json"`); without it the validation refuses the format, naming the feature |
| `schema` | on | `matter-rs schema`: the JSON schema and the Markdown reference of the configuration file; without it the subcommand exits with code 2, naming the feature. Loading and validating a file work the same without it |
| `role-controller` | off | `matter-rs-controller` and the controller parts above it (release 2), and the engine's `controller` feature: the controller runs on the bridge's own node. It also brings `matter-rs-paa` with the only HTTP client of the project (`reqwest` with rustls), which fetches the attestation root certificates and asks the ledger for firmware updates of the controller's devices (`[controller.updates]`), and the `[controller]` section of the config with the attestation policy; without the feature the validation refuses the section, naming the feature. The engine verifies device attestation before it commissions a device. With `mode = "controller"` the service starts the controller beside the bridge and serves the control socket of `matter-rs nodes`; with `mgmt-api` the routes under `/controller` come with it. The devices of the controller are shown to the adapters (the `role-controller` feature of the adapter contract and of the MQTT adapter: node topics, `set`, Home Assistant discovery) and bridged on where the operator switches it on. Implies `role-bridge`. Experimental; a build without the feature is unchanged by it, contains no HTTP client and knows `matter-rs nodes` only to say which feature is missing |
| `mgmt-api` | off | `matter-rs-mgmt-api`, the local management API, and the `[management]` section of the config; without it the validation refuses the section, naming the feature, and no HTTP stack is built |
| `ui` | off | `matter-rs-ui`, the web UI: the management API also serves a browser application under `/` on its address; implies `mgmt-api`. Without it nothing of the UI is compiled into the binary; with it the build gains that one crate, which embeds the committed bundle, so the feature needs no WebAssembly toolchain |
| `ble` | off | Bluetooth for the controller: the engine's `ble` feature (the radio of this machine through BlueZ over D-Bus, Linux), the `[bluetooth]` section with its `adapter` and `[controller.wifi]` of the config, and `--over` and the Wi-Fi network in `nodes discover` and `nodes commission`, and `matter-rs bluetooth`, the command that makes two settings of BlueZ, run by hand and as root, never by the service. Implies `role-controller`. It brings the only D-Bus code of the project (`zbus`); a build without it contains none, which the dependency-graph test checks, and its validation refuses the adapter, and both sections unless `ble-proxy` is built, naming the feature. See `doc/controller.md` |
| `ble-proxy` | off | A Bluetooth radio lent by another machine: `matter-rs-ble-proxy`, the management API's `ble-proxy` feature (the WebSocket route and the WebSocket support of the HTTP stack), the engine's `ble-transport` feature, `[bluetooth.proxy]` of the config and `matter-rs nodes radio`. Implies `role-controller` and `mgmt-api`. It works without `ble` and then contains no D-Bus code, which the dependency-graph test checks; with both, the controller uses the radio of the machine and the lent ones as one. A build without it contains none of it and its validation refuses the table, naming the feature. See `doc/controller.md` |
| `thread` | off | Thread networks for the controller: the `thread` feature of `matter-rs-controller` (the reader of datasets, the store of known networks, the reader of the DNS-SD answers of border routers and of the host's IPv6 routes; `no_std` with `alloc` like the rest of that crate), the `[thread]` section of the config, `matter-rs thread`, `--thread-network` in `nodes commission`, and the management API's `thread` feature with the routes under `/controller/thread`. Implies `role-controller`. It contains no Thread stack and no radio and forms no network: a device is given the dataset of an existing network over Bluetooth (`ble` or `ble-proxy`) and is reached through a border router of that network. It brings no crate the workspace does not have already. A build without it contains none of it, its validation refuses the section, naming the feature, and it knows `matter-rs thread` only to say which feature is missing. See `doc/controller.md` |
| `thread-radio` | off | A Thread radio of this machine for the controller: `matter-rs-thread-radio` with its D-Bus client (Linux), the `[thread.radio]` table of the config, `matter-rs thread radio`, `form`, `join` and `leave`, `matter-rs thread agent` (the command the unit of the border router agent starts the agent with, which turns the table into the agent's arguments), and the management API's `thread-radio` feature with the routes under `/controller/thread/radio`. Implies `thread`. A feature of its own and not part of `thread`, because keeping the datasets of networks that other border routers run needs neither a bus client nor a command that runs as root. The radio is driven by OpenThread's `otbr-agent`, a companion service with its own unit (package `matter-rs-otbr`); the service asks it over the system bus as its own user and has no capability for it. Nothing is formed by itself: forming and leaving need a confirmation. It brings no crate the workspace does not have already (`zbus`, which `ble` uses). A build without it contains none of it and its validation refuses the table, naming the feature. See `doc/controller.md` and `doc/otbr-package.md` |
| `self-update` | off | Updates of the service itself over Matter: the engine's `self-update` feature (the node is an OTA requestor), the `[self_update]` section of the config, `matter-rs self-update`, and with `mgmt-api` the routes under `/self-update`. The service asks the providers its ecosystems name, downloads an offered image into its state directory, looks at it with `matter-rs-update-image` and puts it where the update helper (`matter-rs-updater`, a program of its own run as root) finds it; it never changes its program itself. Both are needed at run time: the section switched on and a helper that says it is switched on, else the node is no requestor. Implies `role-bridge`. In controller mode the updates of devices and the update of the service take turns. Without the feature the validation refuses `enabled = true`, naming the feature, and the subcommand exits with code 2. In the release packages, where it stays off until root runs `matter-rs-update enable` and the section is switched on; the container image has no helper and takes no updates this way. See `doc/self-update.md` |
| `groups` | on | Matter groups in the bridge role, and the engine's `groups` feature: the lights and plugs serve the Groups cluster, the node keeps the group keys its administrators write (Group Key Management) and joins the multicast addresses of its groups, and a command for a group switches every member. Implies `role-bridge`. With `role-controller` it also brings the groups of the controller (the `groups` feature of `matter-rs-controller`: groups of commissioned devices, their record with the group keys in the state directory, and what a member device is given), `matter-rs groups`, the routes under `/controller/groups` of the management API and the `set/groups` topics of the MQTT adapter. Without it the bridge leaves the Groups cluster out and nothing of group messaging is built: no group command, route or topic. The engine's group tables are rs-matter's largest: 32 groups for a fabric, 128 endpoints of the node in one group, and 5 group key sets for a fabric, or 32 with `role-controller`: every group of the controller has a key of its own |
| `clusters-<group>` | per group | A group of cluster implementations in the bridge role; the groups are defined with the bridge |

Library crates carry only the features that the binary forwards to them, plus `std` on the
`no_std` tier. The engine facade and the rs-matter engine have one more each, `controller`: the controller
contract, which the controller role crate turns on, and its implementation on the node, which
`role-controller` turns on, so that a build without `role-controller` contains nothing of
either. The rs-matter engine also has `groups`, which the binary's `groups` turns on; the facade
needs no feature for it, because an engine says in its capabilities whether it has groups and
the bridge asks for the cluster only then. The rs-matter engine has two more for Bluetooth, both off by default:
`ble-transport`, the commissioning over Bluetooth and the radio seam, without a new
dependency, and `ble`, the radio of this machine through BlueZ over D-Bus (Linux; elsewhere the
feature adds nothing beyond `ble-transport`), which the binary's `ble` turns on. The facade and
the rs-matter engine have `self-update`, off by default: the contract of a node that takes updates
of its own software over Matter (`SelfUpdate`) and the OTA requestor behind it. No feature of the
binary turns it on yet, and a node of a build with it takes no updates unless the engine is told
so. The binary builds with its defaults, with
`--no-default-features --features role-bridge` and with
`--no-default-features --features role-controller`; CI tests all three, so that a minimal build
selects only its own features.

**Build profiles.** Named feature sets of the binary, listed with their budgets in
`footprint.toml` and measured by `cargo xtask footprint` with the Cargo profile `release-small`
(the `release` profile plus `opt-level = "z"`, `strip`, fat LTO and one codegen unit; `panic`
stays `unwind`, because the adapter supervisor catches the panics of an adapter task):

| Profile | Features | Status |
|---|---|---|
| `minimal-bridge` | `--no-default-features --features role-bridge` (no MQTT adapter, journald, JSON logging or schema export) | measured; about 3.3 MB on armv7 and aarch64 |
| `full-bridge` | the defaults | measured |
| `controller` | the defaults and `role-controller`, run with `mode = "controller"` and the ledger off | measured |
| `minimal-controller` | `--no-default-features --features role-controller` (no adapter, journald, JSON logging or schema export), run with `mode = "controller"` and the ledger off | measured; no MQTT and no D-Bus crate |
| `release-package` | the defaults and `role-controller,ble,host-wifi,ble-proxy,thread-radio,self-update`, the feature set of the release packages, run with `mode = "controller"` and the ledger off | measured; idle memory on x86_64 only |

What each build is for is described in [`doc/builds.md`](doc/builds.md).

## 10. Adding a crate or an adapter

**A new crate:**

1. Create `crates/<name>` with package name `matter-rs-<name>`, `publish = false`,
   `[lints] workspace = true`, and the workspace `version`, `edition`, `rust-version`,
   `license` and `authors`.
2. Put `#![forbid(unsafe_code)]` and `#![doc(test(attr(forbid(unsafe_code))))]` at the crate root,
   with a doc comment that states the crate's responsibility and layer. On the `no_std` tier add
   `#![cfg_attr(not(feature = "std"), no_std)]`, `extern crate alloc;` and the default `std`
   feature, and add the crate to the `no_std` check in both scripts and in CI.
3. Define the crate's `Error` as in section 7, with a variant per lower crate it wraps, and the
   `error_is_core_error` test.
4. Add the crate to the crate map (section 2), to the dependency table (section 3) and to the rule
   table in `crates/matter-rs/tests/dependency_rules.rs`. The tests fail until all three agree.
5. Add a path entry under `[workspace.dependencies]` and, if the binary selects the crate, a
   feature on the binary that forwards to it (section 9).

**A new adapter** is a crate `matter-rs-adapter-<name>` on layer 4 that implements the adapter
contract of `matter-rs-adapter-api`, depends on nothing above that contract, carries the `role-*`
features it supports, and is selected by a feature `adapter-<name>` on the binary that also
enables its config section in `matter-rs-config`. Adapters are compiled in, never loaded at run
time.
