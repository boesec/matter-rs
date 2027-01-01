# Configuration reference

<!-- Generated from the config types. Do not edit by hand: regenerate with
     `MATTER_RS_BLESS=1 cargo test -p matter-rs-config --all-features --test generated_docs`. -->

matter-rs is configured by one TOML file. `matter-rs init` writes a commented starter file,
`matter-rs validate` checks a file and reports every error and warning with its line and column,
and `matter-rs schema` prints the JSON schema of the file (also in
[`config.schema.json`](config.schema.json)).

The file is found in this order: the `--config <path>` option, the environment variable
`MATTER_RS_CONFIG`, then the platform default, `/etc/matter-rs/config.toml` on Linux and
`%ProgramData%\matter-rs\config.toml` on Windows.

Keys that are not listed here are errors, so that a mistyped key cannot be silently ignored.
Relative paths are relative to the directory of the configuration file. A long device list can
be kept in a second file, [the devices file](#the-devices-file).

**Secrets** such as the setup passcode accept three forms: the value itself, `{ env = "NAME" }`
to read it from an environment variable, or `{ file = "PATH" }` to read it from a file
(surrounding whitespace is ignored). `matter-rs validate` checks that the variable or file exists
but never prints a secret. On Unix, a secret written into a configuration file that other users
can read is reported as a warning.

**Reloading.** A running service reads the file again on `SIGHUP` (Unix) and on
`POST /api/v1/config/reload` of the management API; it never watches the file. The new file, with
its devices file, is checked as a whole first, and an invalid one changes nothing. A reload
applies the `[adapters.<id>]` and `[devices.<id>]` tables: an adapter that was added is started,
one that was removed is stopped, one whose table changed is restarted, and devices are added,
removed and replaced the same way. An adapter whose table and devices are the same is not
touched, and neither are its devices. When only devices of an adapter differ, an adapter kind
that takes such a change while it runs keeps its other devices untouched. The MQTT adapter does
that: it adds, removes and replaces the named devices and keeps its broker connection; a device of
which only the `name` changed it renames where it is, without taking it off the node. An
adapter kind that does not is restarted, which takes all devices of that instance off the node
for a moment.
The devices must fit into the endpoint limit the node started with, or the reload is refused as
a whole. Every other key keeps the value the service started with; a reload that finds one of
them changed says that a restart is required and names it:

`mode`, `node.vendor_id`, `node.product_id`, `node.vendor_name`, `node.product_name`,
`node.node_label`, `node.serial_number`, `node.hardware_version`, `node.hardware_version_string`,
`node.manufacturing_date`, `node.part_number`, `node.product_url`, `node.product_label`,
`node.passcode`, `node.passcode_verifier`, `node.attestation`, `node.discriminator`,
`node.max_endpoints`, `network.interface`, `network.ipv4`, `network.ipv6`, `network.port`,
`state.dir`, `log.engine_level`, `log.format`, `log.journald`, `bridge.enabled`,
`management.enabled`, `management.listen`, `management.token`, `controller.max_nodes`,
`controller.report_interval`, `controller.fabric_label`, `controller.attestation`,
`controller.wifi`, `controller.updates`, `bluetooth.enabled`, `bluetooth.adapter`,
`bluetooth.advertise`, `bluetooth.host_wifi`, `bluetooth.proxy`, `thread.enabled`, `thread.radio`,
`self_update`.

## Top-level keys

Keys of the file itself. TOML reads a key as part of the table whose header precedes it, so
these stand before the first `[section]` header.

| Key | Type | Default | Description |
|---|---|---|---|
| `mode` | one of `"bridge"`, `"controller"` | `"bridge"` | What the service runs as. `bridge` is the bridge alone. `controller` is the bridge and, on the same node and the same UDP port, a Matter controller with a fabric of its own: it commissions Matter devices, keeps them in its registry and is operated with `matter-rs nodes` and the management API. `controller` needs a build with the Cargo feature `role-controller` and the `[bridge]` section; its settings are in `[controller]`. As a top-level key it has to stand before the first table header. Changing it takes a restart. |
| `devices_file` | string | – | A second file with more `[devices.<id>]` tables, for a long device list that is kept apart from the settings (`devices_file = "devices.toml"`). A relative path is relative to the directory of this file. The file holds `[devices.<id>]` tables and nothing else; they follow the same rules as the tables of this file, are checked with it, and count towards the endpoint capacity. An id that both files define is an error. As a top-level key it has to stand before the first table header. Needs the bridge role. |

## `[node]`

Identity and commissioning data of the Matter node.

This section is required.

| Key | Type | Default | Description |
|---|---|---|---|
| `vendor_id` | integer, 1 to 65535 | `65521` | Vendor id announced by the node. The default is the test vendor id `0xFFF1`. |
| `product_id` | integer, 1 to 65535 | `32769` | Product id announced by the node. |
| `vendor_name` | string, 1 to 32 characters | `"matter-rs"` | Vendor name shown by controllers. |
| `product_name` | string, 1 to 32 characters | `"matter-rs bridge"` | Product name shown by controllers. |
| `node_label` | string, at most 32 characters | `"matter-rs"` | User-visible label of the node. |
| `serial_number` | string, 1 to 32 characters | – | Serial number announced by the node, if any. |
| `hardware_version` | integer, 0 to 65535 | – | Version number of the hardware. Matter requires a node to have one; without this key it is reported as 0. |
| `hardware_version_string` | string, 1 to 64 characters | – | Version of the hardware as text, up to 64 bytes. Matter requires a node to have one; without this key it is reported empty. |
| `manufacturing_date` | string, 8 to 16 characters | – | Date of manufacture as `YYYYMMDD`; up to 8 characters of the vendor's own may follow. Not reported when absent. |
| `part_number` | string, 1 to 32 characters | – | Part number of the product, up to 32 bytes. Not reported when absent. |
| `product_url` | string, 1 to 256 characters | – | Address of a page about the product, starting with `https://`. Not reported when absent. |
| `product_label` | string, 1 to 64 characters | – | A more detailed name of the product, up to 64 bytes. Not reported when absent. |
| `passcode` | integer, at least 0, or a table with `env`, or a table with `file` | – | Setup passcode for commissioning: 1 to 99999998, without the trivial values the Matter specification forbids. A secret: write it here, or read it with `{ env = "NAME" }` or `{ file = "PATH" }`. Required, unless `[node.passcode_verifier]` stands in its place; both at once are refused. |
| `passcode_verifier` | a table with `verifier`, `salt`, `iterations` | – | The verifier of a passcode the node is not to know, in place of `passcode`. |
| `attestation` | a table with `certification_declaration`, `pai`, `dac`, `dac_key` | – | The attestation credentials of a product of your own. When absent the node attests with the test credentials of vendor `0xFFF1`. |
| `discriminator` | integer, 0 to 4095 | required | Discriminator that commissioners use to find the node, 0 to 4095. |
| `max_endpoints` | integer, 2 to 65535 | – | The most endpoints the node serves, with endpoint 0 and the aggregator counted. A single device takes one endpoint; a composed device takes one per part and one for itself, a split one (`layout = "split"`) one per part. When absent the limit follows the configured devices: what they need plus a quarter of that, at least 16, as room for devices that are added while the node runs. In `controller` mode this limit has 32 endpoints more, for the parts of controlled devices that are bridged on; a value set here counts as it is, parts included. A file whose devices need more endpoints than the limit is refused. A device added beyond the limit while the node runs is refused on its own; the others keep working. |

#### `node.passcode_verifier`

What a node needs to be commissioned with a passcode it does not know: the SPAKE2+ verifier computed from the passcode, with the salt and the iteration count it was computed with. The tool `spake2p` of the Matter SDK writes all three (`spake2p gen-verifier`). The node cannot show a pairing code then: the code is where the passcode is, for example on a label.

| Key | Type | Default | Description |
|---|---|---|---|
| `verifier` | string, or a table with `env`, or a table with `file` | required | The verifier, 97 bytes as base64. A secret: write it here, or read it with `{ env = "NAME" }` or `{ file = "PATH" }`. |
| `salt` | string | required | The salt, 16 to 32 bytes as base64. |
| `iterations` | integer, 1000 to 100000 | required | The iteration count, 1000 to 100000. |

#### `node.attestation`

The device attestation credentials of a product of your own, each in a file in DER form. The section needs all four keys; every path is absolute. The files are read and checked when the configuration is loaded: they must belong together and be issued for `vendor_id` and `product_id`. A changed file takes effect with the next start.

| Key | Type | Default | Description |
|---|---|---|---|
| `certification_declaration` | string | required | The certification declaration (CD). |
| `pai` | string | required | The certificate of the product attestation intermediate (PAI). |
| `dac` | string | required | The device attestation certificate (DAC). |
| `dac_key` | string | required | The private key of the DAC: a DER `ECPrivateKey`, also inside PKCS#8, or the 32 bytes of the key itself. Keep the file readable for the service only; a file every user can read is warned about. The key is never logged or shown. |

## `[network]`

How the node is reached on the network.

This section is optional.

| Key | Type | Default | Description |
|---|---|---|---|
| `interface` | string, not empty | – | Network interface to use, by name. When absent the node chooses one as it starts: the first with an IPv4 and a link-local IPv6 address. The node announces the addresses of this interface over DNS-SD and follows them while it runs: a new IPv6 prefix or a new IPv4 address is announced within some seconds, without a restart. An interface chosen by the node is given up for another one only after five minutes without an address, and only until it has one again; a named one never. |
| `ipv4` | boolean | `true` | Use IPv4. |
| `ipv6` | boolean | `true` | Use IPv6. |
| `port` | integer, 0 to 65535 | `5540` | UDP port of the Matter protocol. Port `0` takes a free port, which the log names and the node announces over DNS-SD; it changes with every start, so commissioned controllers have to find the node again by DNS-SD after a restart. |

## `[state]`

Where the service keeps its state (fabrics, keys, counters).

This section is optional.

| Key | Type | Default | Description |
|---|---|---|---|
| `dir` | string | – | State directory. A relative path is relative to the directory of the configuration file. When absent: `/var/lib/matter-rs` for root and `$XDG_STATE_HOME/matter-rs` (or `~/.local/state/matter-rs`) otherwise on Linux; `%ProgramData%\matter-rs` when elevated and `%LOCALAPPDATA%\matter-rs` otherwise on Windows. |

## `[log]`

Logging. `level` applies to the service itself and its adapters. At `debug` they add the details for troubleshooting: MQTT topics and payloads, mapped values, read requests per endpoint, adapter health. The Matter engine (rs-matter, log targets `rs_matter` and `rs_matter_*`) is capped at `info` whatever `level` says, because its `debug` and `trace` records describe every command and message, and what they carry can be a secret: keys of the fabrics (the Identity Protection Key of `AddNOC`, the epoch keys of a group key set), the PAKE verifier and the salt of a commissioning window, the credentials of a network. `engine_level` lifts the cap on purpose. A non-empty `RUST_LOG` replaces both keys with a full filter (`RUST_LOG=debug`); the cap stays unless that filter names an engine target itself (`RUST_LOG=debug,rs_matter=debug`).

This section is optional.

| Key | Type | Default | Description |
|---|---|---|---|
| `level` | one of `"error"`, `"warn"`, `"info"`, `"debug"`, `"trace"` | `"info"` | Lowest level that is logged. |
| `engine_level` | one of `"error"`, `"warn"`, `"info"`, `"debug"`, `"trace"` | – | Lowest level of the Matter engine's own records, in place of `level` capped at `info`. **Warning:** at `debug` and `trace` the engine may log secrets. These kinds are known: keys of the fabrics (the Identity Protection Key, the epoch keys of a group key set), the PAKE verifier and the salt of a commissioning window, from which the passcode of that window can be computed, and the credentials of a network. The log then holds key material of every controller that commissions or configures the node, and of every window that was opened on the node or by its controller. Set it for a short diagnosis only, then remove it and delete the log lines. A loaded configuration with `debug` or `trace` here warns. Changing it takes a restart. |
| `format` | one of `"text"`, `"json"` | `"text"` | Format of log lines. |
| `journald` | boolean | `false` | Log to the systemd journal. Linux only; ignored with a warning elsewhere. |

## `[bridge]`

The bridge role. The section's presence enables the role. It needs a build with the Cargo feature `role-bridge`.

This section is optional.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `true` | Run the bridge role. Set to `false` to switch the role off without removing the section. |

## `[adapters.<id>]`

Adapter instances, one table `[adapters.<id>]` per instance. `kind` selects the adapter; the other keys depend on the kind. A kind needs a build with the Cargo feature `adapter-<kind>`.

This section is optional.

### `adapters` of kind `"mqtt"`

An MQTT broker; see the MQTT contract in `doc/mqtt.md`.

| Key | Type | Default | Description |
|---|---|---|---|
| `kind` | string | required |  |
| `url` | string, not empty | required | Broker URL: `mqtt://host[:port]` (port 1883 when absent), or `mqtts://host[:port]` for TLS (port 8883 when absent; needs a build with the Cargo feature `mqtt-tls`, which the default build has). With TLS the broker's certificate must be issued for the URL's host. The URL may carry `user:password@`, but the `username` and `password` keys are the recommended place for credentials and win over the URL. |
| `username` | string, not empty | – | User name for the broker. |
| `password` | string, or a table with `env`, or a table with `file` | – | Password for the broker. A secret: write it here, or read it with `{ env = "NAME" }` or `{ file = "PATH" }`. |
| `client_id` | string, not empty | – | MQTT client id. Default `matter-rs-<id>` with the id of this adapter table. |
| `name` | string, not empty | `"matter"` | The instance name of the bridge on this broker: the first topic level of its own items, `<name>/connected`, `<name>/info`, `<name>/status/...`. Must not contain `/`, `+` or `#`. |
| `tls_ca` | string | – | CA certificate file for `mqtts://`: an absolute path to a PEM file with one or more `CERTIFICATE` blocks and nothing else. `mqtts://` then trusts these certificates only; without the key it trusts the system's root certificates. Read when the adapter starts, so a renewed CA takes effect at the next start. |
| `json_payloads` | boolean | `true` | Publish the bridge's status items as `{ "val": ..., "ts": ..., "lc": ... }` objects (the mqtt-smarthome default). `false` publishes plain values. |
| `set_json` | boolean | `false` | Publish `set` messages for the devices as `{ "val": ... }` objects instead of plain values. |
| `commissioning_set` | boolean | `false` | Let MQTT clients open and close the commissioning window of the node: with `true` the bridge subscribes to `<name>/set/commissioning/window_open` and takes `true` or `1` (open for 900 seconds), a number of seconds from 180 to 900 (open for that long) and `false` or `0` (close). Off by default: everybody who may publish on the broker can then make the node commissionable. A controller still needs the setup code to join, which is never published. |
| `confirm_commands` | boolean | `false` | Answer a controller's command for a device only once the device confirmed it: the bridge waits until the device's source reports the commanded value (or, for a level, a colour or a window covering, that the device is on its way there) on its status topic, and answers `Failure` without changing anything when that does not happen within the bridge's response timeout of 3 seconds, or at once when the device is unreachable. Off by default: the bridge answers at once and sends the command afterwards. On, a controller learns when a command did not reach the device, and every command takes as long as the device needs to report. `confirm_commands` in a device's `mapping` overrides this for the device. What counts as the confirmation is listed in `doc/mqtt.md`. |
| `mirror_nodes` | boolean | `true` | In controller mode: show the devices the controller commissioned ("nodes") on the broker, below `<name>/status/nodes/` and `<name>/set/nodes/`. A node is shown unless its own settings switch that off. With `false` no node is shown and what an earlier run left on the broker is deleted. Without effect in bridge mode. |
| `ha_discovery` | boolean | `false` | Announce the nodes that are shown on the broker to Home Assistant: one retained discovery message per node on `<ha_prefix>/device/<id>/config`, and one for matter-rs itself where it takes updates of itself (`[self_update] enabled = true`). Off by default; with `false` the messages of an earlier run are deleted. The ids carry `name` with every character other than letters, digits, `-` and `_` turned into `_`: two adapters on one broker with one `ha_prefix` whose names give the same id are refused when at least one of them has this on. |
| `ha_prefix` | string, not empty | `"homeassistant"` | The discovery prefix of Home Assistant. Must not be empty, begin or end with `/`, or contain `+` or `#`. |
| `keep_alive` | integer, 0 to 65535 | `30` | Seconds between keep-alive pings when nothing else is sent; `0` switches them off. |
| `stats_interval` | integer, at least 0 | `60` | Seconds between two messages with the statistics of the service (memory, processor use, uptime, counts of fabrics, endpoints, nodes and adapters), one retained JSON object on `<name>/maintenance/stats`. `0` switches them off and deletes the message of an earlier run. The fields are listed in `doc/mqtt.md`. |
| `reconnect` | a table | – | How the adapter reconnects after the broker connection was lost. |

#### `adapters.reconnect`

Reconnect delays after a lost broker connection: the delay starts at `initial`, doubles with every failed attempt and never exceeds `max`. A successful connection resets it.

| Key | Type | Default | Description |
|---|---|---|---|
| `initial` | number | `1.0` | The delay before the first reconnect attempt, in seconds. |
| `max` | number | `60.0` | The longest delay between two attempts, in seconds. |

### `adapters` of kind `"process"`

A program the service starts and talks to over its standard input and output; see the contract in `doc/process-adapter.md`. Its devices come from the program.

| Key | Type | Default | Description |
|---|---|---|---|
| `kind` | string | required |  |
| `command` | string | required | The program: the absolute path of an executable file. It is started directly, never through a shell, so there is no search path, no expansion and no redirection; a script is started by naming its interpreter here and the script in `args`. |
| `args` | array | `[]` | The arguments of the program, each handed over as it is written. Do not put secrets here: other users of the machine can see the arguments of a running program. |
| `env` | a table | – | The environment of the program: these variables and no others. Nothing is inherited from the service, not even `PATH` or `HOME`. Every value is treated as a secret: write it here, or read it with `{ env = "NAME" }` (a variable of the service) or `{ file = "PATH" }`. |
| `cwd` | string | – | The working directory of the program: an absolute path. Without the key the program starts in the working directory of the service. |


## `[devices.<id>]`

Bridged devices, one table `[devices.<id>]` per device. The id is the device's stable key; every device names the adapter that feeds it and, in `mapping`, where the adapter finds it. Needs the bridge role.

This section is optional.

| Key | Type | Default | Description |
|---|---|---|---|
| `kind` | string, not empty | – | The device kind: `on-off-light`, `dimmable-light`, `color-temperature-light`, `extended-color-light`, `on-off-plug-in-unit`, `contact-sensor`, `temperature-sensor`, `humidity-sensor`, `pressure-sensor`, `light-sensor`, `occupancy-sensor`, `generic-switch`, `window-covering` or `thermostat`. A composed device lists its kinds in `parts` instead. |
| `adapter` | string, not empty | required | The id of the `[adapters.<id>]` table that feeds the device. |
| `name` | string, 1 to 32 characters | – | The label controllers show; the table's id when absent. |
| `parts` | array | – | The parts of a composed device, in order, each a kind with an optional label (a power strip with two sockets and a sensor). Replaces `kind`. |
| `layout` | one of `"composed"`, `"split"` | `"composed"` | How controllers see a device with several `parts`: `composed` is one device with a part per kind, `split` is one device per part, named after the device and the part's `label` (or the part's own `name`), without the endpoint of the composed device. The parts of a split device keep its adapter, its mapping and its reachability. Changing the layout gives controllers a new set of devices. Meaningless for a device with one kind. |
| `mapping` | a table | required | Where the adapter finds the device. The keys depend on the adapter's kind and are listed per kind in the reference. |

### `mapping` for adapter kind `"mqtt"`

Where the device lives on the broker: its `source`, the two leading topic levels `<adapter>/<device>` of an mqtt-smarthome source, and the deviations from the convention.

| Key | Type | Default | Description |
|---|---|---|---|
| `source` | string, at least 3 characters | required | The source adapter instance and the device's name on it, `<adapter>/<device>`: the device reads `<adapter>/status/<device>/<item>` and writes `<adapter>/set/<device>/<item>`, and is reachable while `<adapter>/connected` is `2` (unless `source_availability` names another topic for that). |
| `source_availability` | a table with `topic`, `map` | – | For a source adapter that is no mqtt-smarthome instance: the topic on which it says whether it runs, and the payloads that say so. It replaces the `<adapter>/connected` check for this device; the device is unreachable until the topic says "available". |
| `availability` | a table with `topic`, `map` | – | The topic on which the source says whether this device is there, and the payloads that say so. The device is reachable only while its source is available and this topic says "available"; it is unreachable until the topic has said so. Not read when absent. |
| `online` | string, not empty | – | The item that reports whether the device itself is reachable (`<adapter>/status/<device>/<online>`, a boolean); the device is unreachable while it is false. Not read when absent. |
| `query` | a table with `topic` | – | A message that makes the source publish the device's current state. The bridge sends it once after every connect to the broker and when a reload adds the device, as soon as the device's source is available, so that a source that does not retain its state is known without waiting for its next report. Nothing is asked when absent. |
| `items` | a table | – | Deviations per attribute, by the attribute's name (`on-off`, `level`, `temperature`, ..., and `name` for the device label). For a composed device only `name` may appear here; its parts map their attributes in `parts`. A `window-covering` has `position`, `tilt` and `moving` only when they are named here (an empty table `{}` takes the convention's topics), and can do what is named. A `thermostat` heats with `heating-setpoint` and cools with `cooling-setpoint`, each with its `-min` and `-max` limits, and has an auto mode with `dead-band` and the word `auto` among those of `system-mode`. |
| `events` | a table with `map` | – | For a single `generic-switch` device: where the source publishes the button's action value and which values are which presses. A composed device names the table of each switch part in `parts`. |
| `travel_timeout` | integer, 1 to 3600 | – | For a `window-covering` part without a `moving` item: how many seconds, from 1 to 3600, the covering may move after a command or its last position report before it is shown as stopped. 120 when absent. The target then follows the last reported position, or stays as commanded when no position was reported. |
| `parts` | array | – | For a composed device: one entry per part, in the order of the device's `parts`. The default item of attribute `x` of part `i` is `<i>/<x>`, or `<prefix>/<x>`. |
| `confirm_commands` | boolean | – | Whether a controller's command for this device is answered only once the device confirmed it on its status topic; overrides `confirm_commands` of the adapter for this device. The adapter's setting when absent. |

#### `mapping.source_availability`

An availability topic: where a source adapter or a device says whether it is there, and which payloads mean what. A payload the `map` does not list changes nothing.

| Key | Type | Default | Description |
|---|---|---|---|
| `topic` | string, not empty | required | The full topic the availability is published on. |
| `path` | string | – | A JSON pointer (`/state`) to the value inside a payload that is a JSON object. A payload that is a plain value is still matched as it is, so one mapping reads both forms. Without it an object is read as the mqtt-smarthome form (its `val`). |
| `map` | a table | required | Payload text to available (`true`) or unavailable (`false`), for example `{ online = true, offline = false }`; matched case-insensitively. At least one payload must map to `true`. |

#### `mapping.availability`

An availability topic: where a source adapter or a device says whether it is there, and which payloads mean what. A payload the `map` does not list changes nothing.

| Key | Type | Default | Description |
|---|---|---|---|
| `topic` | string, not empty | required | The full topic the availability is published on. |
| `path` | string | – | A JSON pointer (`/state`) to the value inside a payload that is a JSON object. A payload that is a plain value is still matched as it is, so one mapping reads both forms. Without it an object is read as the mqtt-smarthome form (its `val`). |
| `map` | a table | required | Payload text to available (`true`) or unavailable (`false`), for example `{ online = true, offline = false }`; matched case-insensitively. At least one payload must map to `true`. |

#### `mapping.query`

The message that asks a source for the current state of a device. The answer is whatever the source then publishes on the device's status topics; the bridge does not wait for it.

| Key | Type | Default | Description |
|---|---|---|---|
| `topic` | string, not empty | required | The full topic the message is published to, for example `zigbee/<device>/get`. |
| `payload` | string | `""` | The payload, published as it is, for example `{"state":""}`; empty when absent. |

#### `mapping.items.<name>`

How one attribute deviates from the convention: another item name or topic, a fixed value, or a transform (see the transforms table of the contract).

| Key | Type | Default | Description |
|---|---|---|---|
| `item` | string, not empty | – | The item name under the convention, replacing the attribute's `snake_case` name. |
| `status` | string, not empty | – | The full status topic, replacing `<adapter>/status/<device>/<item>`. |
| `set` | string, not empty | – | The full `set` topic, replacing `<adapter>/set/<device>/<item>`. |
| `value` | a value | – | A fixed value instead of a topic; the attribute is never read from or written to the broker. |
| `scale` | array | – | The payload range `[min, max]`, mapped linearly onto the attribute's range. |
| `invert` | boolean | `false` | Negate a boolean, or reverse the direction of `scale`. |
| `map` | a table | – | Payload text to attribute value, for example `{ "ON" = true, "OFF" = false }`; matched case-insensitively, the key is published for a `set`. |
| `path` | string | – | A JSON pointer into the payload (`/state/on`), instead of the `val` unwrapping. |
| `factor` | number | – | Attribute value = payload × factor (`100` turns degrees into hundredths). |

#### `mapping.events`

The events table of a `generic-switch` part: the topic on which the source publishes an action value when the button is used, and what each value means. A message is one event; a retained message, a message without an action value and a value the `map` does not list are none.

| Key | Type | Default | Description |
|---|---|---|---|
| `item` | string, not empty | – | The item name of the action value under the convention (`<adapter>/status/<device>/<item>`, below the part's prefix for a composed device); `action` when absent. |
| `status` | string, not empty | – | The full topic of the action value, replacing the convention's. |
| `path` | string | – | A JSON pointer (`/action`) to the action value inside a payload that is a JSON document. Without it the payload is the value, plain or as the mqtt-smarthome object (its `val`). |
| `map` | a table | required | Action value to event, for example `{ single = "press", double = "multi-press-2", hold = "long-press", release = "long-release" }`. The events are `press`, `multi-press-<n>` (n from 2 to 255), `long-press` and `long-release`; action values are matched case-insensitively. At least one entry. |

#### `mapping.parts[]`

The mapping of one part of a composed device.

| Key | Type | Default | Description |
|---|---|---|---|
| `prefix` | string, not empty | – | The item level of this part's attributes; the part's index when absent. |
| `items` | a table | – | Deviations per attribute of this part, as in the device's `items`. |
| `events` | a table with `map` | – | For a `generic-switch` part: its events table, as the `events` of a single device. |
| `travel_timeout` | integer, 1 to 3600 | – | For a `window-covering` part without a `moving` item: how many seconds, from 1 to 3600, the covering may move after a command or its last position report before it is shown as stopped. 120 when absent. The target then follows the last reported position, or stays as commanded when no position was reported. |

### The devices file

A long device list can live in a file of its own. The configuration file names it with the
top-level key `devices_file`:

```toml
devices_file = "devices.toml"

[node]
# ...
```

The devices file holds `[devices.<id>]` tables and nothing else, with the keys described above;
any other key in it is an error. A relative path is relative to the directory of the
configuration file. The file is part of the configuration: `matter-rs validate` checks it with
the configuration file and reports its errors and warnings with the devices file's name, line
and column; its devices name the `[adapters.<id>]` tables of the configuration file and count
towards the endpoint limit (`node.max_endpoints`). A device id that both files define is an
error that names both places. A devices file that is named but cannot be read is an error; an
empty one is valid.

### Size of the bridge and Amazon Alexa

The devices of both files and their parts take endpoints: one for a single device, one per part
and one for itself for a composed device, one per part for a split device. Amazon Alexa limits their number: measured against an Echo Dot in December 2026, a bridge whose devices take 99
endpoints is commissioned, one with 107 is refused. The Echo gives up right after it has read the
list of endpoints, and the Alexa app shows a setup error (`GS013`). A configuration whose devices
take more than 99 endpoints is therefore valid but gets a warning from `matter-rs validate` and
in the log at every start.

To pair a large installation with Alexa, keep to 99 endpoints or fewer. Leaving devices out is
one way; the other is `layout = "split"` on composed devices (see below), which saves the
endpoint of the parent. Alexa shows only the name of a device, never a name for its parts: it
lists them below the device with ordinal names such as *fourth plug* or *fifth thermostat*.
Parts of a split device get their own names there. Alexa keeps the entries of devices that have
gone from the bridge (they stay in its list), so after a change of layout remove the bridge
from Alexa and pair it again for a clean list.

`matter-rs mqtt import-z2m` writes such a file from the device list of Zigbee2MQTT and only ever
appends to it, so the file can be edited by hand afterwards (see [the MQTT contract](mqtt.md)).

### Split devices

A device with several `parts` is composed by default: controllers see one bridged device with
one part per kind. With `layout = "split"` they see one bridged device per part instead, and
no device for the whole:

```toml
[devices.strip]
adapter = "home"
name = "Kitchen strip"
layout = "split"
parts = [
    { kind = "on-off-plug-in-unit", label = "Left" },
    { kind = "on-off-plug-in-unit", label = "Right", name = "Coffee machine" },
    { kind = "temperature-sensor" },
]
```

- **Names.** A part is named after the device and its `label`, separated by a space
  (`Kitchen strip Left`); a part without a label gets its position, counted from 1
  (`Kitchen strip 3`). A part with its own `name` is called that (`Coffee machine`). Matter
  allows 32 characters: a longer name keeps the label whole and shortens the device's name at
  the last space that leaves room for it, or within its first word when that alone is too long.
  Labels and names are shown as written; nothing is translated. A controller may rename a
  part; the bridge keeps that name across restarts, but does not pass it on to the source.
- **Identity.** Every part has its own `UniqueID`, derived from the device's id and the part's
  position in `parts`, and keeps it across restarts. The endpoint numbers stay those of the
  parts: switching the layout of a device keeps the numbers of its parts, and the number of the
  composed device stays reserved for it.
- **Reachability.** The parts share the device's adapter, `mapping` and reachability: when the
  source or the device becomes unavailable, all of its parts become unreachable together.
- **A layout switch is a new set of devices for controllers.** Switching a device from
  `composed` to `split` or back removes the devices controllers knew and adds others with new
  unique ids; rooms, names and automations a controller kept for the old ones do not carry
  over, and some controllers (Alexa) keep the old entries until the bridge is paired again.
  Nothing is migrated.

`matter-rs mqtt import-z2m --layout split` writes `layout = "split"` into the tables of the
devices with several parts it adds.

## `[management]`

The local management API: an HTTP interface to read the status, the devices and the pairing information of the node and to read, check and write this file. It needs a build with the Cargo feature `mgmt-api`; the API itself is described in `doc/mgmt-api.md`.

This section is optional.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `false` | Serve the management API. `false` keeps the section without serving it. |
| `listen` | string, not empty | `"127.0.0.1:8080"` | The address and port to listen on, an IP address with a port: `127.0.0.1:8080`, `[::1]:8080`, `0.0.0.0:8080`. An address that is not a loopback address needs a token. Port `0` takes a free port, which the log names. |
| `token` | string, or a table with `env`, or a table with `file` | – | The bearer token clients present (`Authorization: Bearer <token>`): printable ASCII without spaces. A secret: write it here, or read it with `{ env = "NAME" }` or `{ file = "PATH" }`. With a token every endpoint needs it. |
| `token_file` | string | – | A file that holds the token; surrounding whitespace is ignored. The same as `token = { file = "PATH" }`; only one of `token` and `token_file` may be set. |

## `[controller]`

The controller: how many devices it holds and how devices that are commissioned to this node are checked. The section is used with `mode = "controller"`; in bridge mode it has no effect and the validation says so. It needs a build with the Cargo feature `role-controller`; a build without it does not contain the section's types, so that it is not larger for them.

This section is optional.

| Key | Type | Default | Description |
|---|---|---|---|
| `max_nodes` | integer, 1 to 200 | `128` | The most devices the controller holds. A commissioning beyond it is refused before the device is touched. Every device takes a session and a subscription, and after a power cut every device also opens a session of its own while the controller subscribes again: the node has 256 sessions, so beyond about 120 devices such a recovery can need more sessions than there are and then takes longer. Changing it takes a restart. |
| `report_interval` | integer, 5 to 300 | `300` | The longest time without a report the controller asks its devices for, in seconds. A device that falls silent is noticed after this time plus the engine's allowance, and its values then count as last known. A shorter time notices a dead device sooner and costs battery-powered devices more reports; a device may settle on a longer time. Changing it takes a restart. |
| `fabric_label` | string, at most 32 characters | `"matter-rs"` | The name the controller gives its fabric on the devices it commissioned, which their other administrators (Home Assistant, Apple Home, Google Home) show. At most 32 bytes of UTF-8 without control characters; give each controller of a household a name of its own, because a device takes a label once. `""` leaves the devices' labels alone. A device gets the label with its next subscription. Changing it takes a restart. |
| `attestation` | a table | – | Device attestation: which devices the controller commissions. |
| `wifi` | a table with `ssid` | – | The Wi-Fi network devices are given that are commissioned over Bluetooth, unless a commissioning names its own. Needs a build with the Cargo feature `ble`. Changing it takes a restart. |
| `updates` | a table | – | Firmware updates for the devices of the controller: where they are looked for. |

#### `controller.attestation`

Device attestation. Before a device is commissioned it proves its origin: a certificate chain up to the root certificate of a Product Attestation Authority (PAA), and a Certification Declaration signed by the Connectivity Standards Alliance. Everything that does not hold is a *finding*, and a device with a finding is not commissioned. The trusted root certificates come from the Distributed Compliance Ledger (`[controller.attestation.dcl]`) and from `trust_dir`; nothing is built into the program.

| Key | Type | Default | Description |
|---|---|---|---|
| `trust_dir` | string | – | A directory with further trusted root certificates: `*.der` files with one certificate each and `*.pem` files with one or more. The place for the test roots of development devices. A file that is not a self-signed attestation authority is skipped with a warning. A relative path is relative to the directory of the configuration file. |
| `accept` | array | `[]` | Kinds of findings that are accepted, for development devices: a device whose findings are all of these kinds is commissioned and each finding is logged as a warning. Only findings about whom the controller trusts can be accepted: `unknown-root` (the chain ends in a root that is not trusted), `certificate-expired` (a certificate of the chain is not valid now), `test-declaration-signer` (the Certification Declaration is signed with the published test key) and `unknown-declaration-signer` (it is signed with a key the controller does not know). A finding that says the proof itself is broken is never accepted, and naming one here is an error. |
| `dcl` | a table | – | The Distributed Compliance Ledger as the source of trusted root certificates. |

#### `controller.wifi`

The Wi-Fi network a device is given when it is commissioned over Bluetooth and no other network is named for that commissioning. A device that is not on a network yet needs one to be reached after its commissioning: the controller hands it the name and the password over the encrypted Bluetooth session. A device that is on the network already, or has a cable, is given nothing.

| Key | Type | Default | Description |
|---|---|---|---|
| `ssid` | string, 1 to 32 characters | required | The name of the network (SSID), 1 to 32 bytes. |
| `password` | string, or a table with `env`, or a table with `file` | – | The password of the network, at most 64 bytes. Leave it out for an open network. What a file or an environment variable holds is used without its surrounding whitespace. |

#### `controller.updates`

Firmware updates for the devices of the controller. The controller looks for updates in two places. Vendors may enter their software versions and an update file for each in the Distributed Compliance Ledger; the controller asks it for the products of its devices when it starts and then once per `refresh`. And `dir` is a folder of update files of your own, which needs no internet. Nothing is ever installed by itself: an update is installed when it is asked for, for one device and one version (`matter-rs nodes update install`), and only then is a file downloaded. Changing any key takes a restart.

| Key | Type | Default | Description |
|---|---|---|---|
| `check` | boolean | `true` | Ask the ledger which software versions there are for the products of the controller's devices. The requests name vendor id, product id and version, nothing of the installation. With `false` the ledger is never asked for updates and no file is downloaded; `dir` works as before. |
| `refresh` | string | `"24h"` | How often the ledger is asked again: a whole number with a unit, `m` (minutes), `h` (hours) or `d` (days), such as `"12h"`; from `"1h"` to `"30d"`. |
| `testnet` | boolean | `false` | Also ask the test ledger (`TestNet`), where vendors enter development devices. For development only: what is entered there is not what vendors release. |
| `ledger_url` | string, 1 to 256 characters | – | Ask a ledger at this address instead of the public ones: a stand-in, for tests. An `https://` address, or `http://` on the loopback interface (`127.0.0.1`, `[::1]`, `localhost`), without credentials, query or fragment. Whoever answers there decides which files are offered to your devices. |
| `dir` | string | – | A folder with update files (`*.ota`, the Matter OTA image format). Each file says in its header which product and version it is for; a file that cannot be read is named in the state of the updates and skipped. Files that are added are found within a minute, without a restart. The service only reads here: it never changes or deletes a file. For the same version the file of the folder is used, not the one of the ledger. A relative path is relative to the directory of the configuration file. |
| `max_image_size` | integer, 1 to 4096 | `256` | The largest update file that is downloaded or taken from `dir`, in megabytes (1,000,000 bytes). A larger file is not offered, and the state says why. |
| `max_cache_size` | integer, 1 to 16384 | `512` | The most space the service's own copies of update files take in the state directory, in megabytes; at least `max_image_size`. A file is copied there while it is installed and deleted afterwards. |

#### `controller.attestation.dcl`

The Distributed Compliance Ledger (DCL) of the Connectivity Standards Alliance. The approved root certificates are fetched over HTTPS when the service starts and then once per `refresh`, and kept in the state directory. Without a network the roots of the last successful fetch are used. Each certificate is checked to be a self-signed attestation authority before it is trusted.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `true` | Fetch the approved root certificates of the production ledger (`MainNet`). With `false` the service makes no request to the ledger and trusts the roots of `trust_dir` only. |
| `testnet` | boolean | `false` | Also trust the approved root certificates of the test ledger (`TestNet`), where vendors register development devices. For development only. |
| `refresh` | string | `"24h"` | How often the root certificates are fetched again: a whole number with a unit, `m` (minutes), `h` (hours) or `d` (days), such as `"12h"`; from `"1h"` to `"30d"`. |

## `[bluetooth]`

Bluetooth LE: the radio the controller finds and commissions devices with that are not on a network yet, and the node itself advertises with where `advertise` says so. The section's presence switches Bluetooth on. The radio is the one of the machine itself, one that another machine lends (`[bluetooth.proxy]`), or both. The machine's own radio needs a build with the Cargo feature `ble` and, on Linux, the Bluetooth service of the system (`bluetoothd`), which the service talks to over D-Bus; a lent radio needs a build with the Cargo feature `ble-proxy`. The service starts and runs without a usable radio: `matter-rs nodes status` and the management API say why Bluetooth is not available, and a radio that appears later is used without a restart. In bridge mode the section has no effect and the validation says so. Changing it takes a restart.

This section is optional.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `true` | Whether Bluetooth is used. `false` keeps the section and switches Bluetooth off. |
| `adapter` | string, 1 to 32 characters | – | The Bluetooth adapter to use, by the name the system gives it, such as `"hci0"` (`bluetoothctl list` and `hciconfig` show the adapters). Without it the first adapter the Bluetooth service has is used. Needs a build with the Cargo feature `ble`. |
| `advertise` | boolean | `false` | Whether the node itself advertises over Bluetooth while its commissioning window is open and the machine has no network, so that a commissioner in radio range finds a node that cannot be found on a network; the QR code then names Bluetooth too. For the bridge and the controller alike. While the machine has a network the node does not advertise: it is found there, as a device on Ethernet. What a commissioner does with a node it found by radio is set by `host_wifi`; without that the node offers no network, a commissioner gives up on it, and the file is warned. It advertises with the radio of this machine (`adapter`), never with one that is lent, and a radio that is missing or switched off only leaves the node to the network. `false`, the default, is a node that is found on the network only. Needs a build with the Cargo feature `ble`. |
| `host_wifi` | one of `"off"`, `"auto"`, `"network-manager"`, `"wpa-supplicant"` | `"off"` | Whether the commissioner that pairs the node over Bluetooth sets up the Wi-Fi of this machine, for a machine that is on no network yet. While the machine has no network, the node then describes itself as a Wi-Fi device: the commissioner names a network and its password, as it does for any Wi-Fi device, and the node has the network service of the machine join it. A commissioning that is not completed takes the network back. `"off"`, the default, leaves the network of the machine alone. `"auto"` uses the network service that runs the Wi-Fi of the machine: `NetworkManager` where it manages the Wi-Fi interface, `wpa_supplicant` otherwise, never both. `"network-manager"` and `"wpa-supplicant"` name one of the two. `wpa_supplicant` is supported where it runs with its D-Bus interface and a configuration file it may write (`update_config=1`), and a DHCP client serves the interface; `iwd` and `ConnMan` are not supported, and the service says so. The service makes one network of its own there, marked `matter-rs-wifi`, and changes no other. The password goes to the network service, which keeps it in its own files, and is kept nowhere else. Needs `advertise = true`, a build with the Cargo feature `host-wifi`, and the right to change the network connections of the machine. |
| `proxy` | a table | – | A radio that another machine lends: a laptop or a small board next to the new device runs the program `matter-ble-proxy` and connects to the management API, and the controller scans and commissions through that machine's Bluetooth. The table's presence allows it; nobody can connect until the operator opens the way in for a limited time (`matter-rs nodes radio open`). Needs a build with the Cargo feature `ble-proxy` and a served management API (`[management]`). |

## `[thread]`

Thread networks: the controller keeps the datasets of the Thread networks its operator imports (`matter-rs thread import`) and hands the right one to a Thread device while it commissions it over Bluetooth. The section's presence switches that on. The datasets are not part of this file: they hold the network keys and are kept in the state directory. Without a `[thread.radio]` table the service has no Thread radio and forms no network; the devices are reached through a border router of the network. It needs a build with the Cargo feature `thread`. In bridge mode the section has no effect and the validation says so. Changing it takes a restart.

This section is optional.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `true` | Whether Thread networks are used. `false` keeps the section and the stored networks and switches them off. |
| `radio` | a table with `device` | – | A Thread radio of this machine: a radio stick with a radio co-processor (RCP) firmware, driven by the border router agent `otbr-agent`, which runs beside the service as a service of its own (package `matter-rs-otbr`). The unit of the agent reads this table and starts the agent with it; the service asks the agent for its state and tells it to form, join or leave a network (`matter-rs thread radio`). Nothing is formed or joined by itself. Needs a build with the Cargo feature `thread-radio`. |

## `[self_update]`

Updates of matter-rs itself over Matter: with `enabled = true` the node is an OTA requestor, so that an ecosystem or another controller it is paired with can offer it a newer release, and the service downloads an offered image and hands it to the update helper of the package (`matter-rs-update`), which checks its signature and installs it. The service itself never changes its program. Two switches are needed: this section and the helper, which root switches on with `matter-rs-update enable`. With only this one the service starts as always, says so in its log, and the node is no requestor. Only releases signed with the keys the helper was built with are installed, and only newer ones. `enabled = true` needs a build with the Cargo feature `self-update`. Changing the section takes a restart.

This section is optional.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `false` | Take updates of matter-rs over Matter. `false`, the default, keeps the section and changes nothing on the node. |
| `confirm` | one of `"administrator"`, `"local"` | `"administrator"` | Whose confirmation an installation needs. `"administrator"`: the node tells the provider that it cannot ask anybody, so the provider offers only what its own user agreed to, and an offer counts as the confirmation: the install button of an ecosystem is enough. `"local"`: nothing is installed unless it was allowed here, with `matter-rs self-update allow` (a window of some minutes) or `matter-rs self-update install <version>` for an offer that was seen, with the management API, or over MQTT with `mqtt_start`. |
| `mqtt_start` | boolean | `false` | Allow the installation of an update that is offered to be started over MQTT, with its version on `<name>/set/update` of every MQTT adapter instance. Off by default: whoever may write that topic on the broker can then start the update. It needs `confirm = "local"`, as `matter-rs self-update install` does; without it, or without an MQTT adapter, it has no effect and the validation says so. The state of an update is shown on `<name>/status/update` whatever this says. |
| `check` | boolean | `true` | Ask the default providers the ecosystems set once a day whether there is a newer release. With `false` a provider is asked only when it announces itself or when `matter-rs self-update check` asks. |
| `max_image_size` | integer, 1 to 1024 | `64` | The largest update image that is downloaded, in megabytes (1,000,000 bytes). A larger one is refused before it is fetched. |
