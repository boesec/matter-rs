# Adapters in other languages: the process adapter

An adapter does not have to be a Rust crate. With the adapter kind `process`, matter-rs starts
a program of yours, in any language, and talks to it over its standard input and output: one
JSON object per line. The program announces devices, reports their values and gets the commands
of the Matter controllers. This page is the contract of that protocol, version 1.

The process adapter is in builds with the Cargo feature `adapter-process`, which is off by
default (see [builds.md](builds.md)). A complete program is
[`examples/process-adapter/lamp.py`](../examples/process-adapter/lamp.py): a lamp in a hundred
lines of Python without any dependency.

## 1. What you configure

```toml
[adapters.garden]
kind = "process"
command = "/usr/bin/python3"
args = ["/opt/garden/adapter.py", "--port", "/dev/ttyUSB0"]
cwd = "/opt/garden"

[adapters.garden.env]
LANG = "C.UTF-8"
API_TOKEN = { file = "/etc/matter-rs/garden.token" }
```

| Key | Meaning |
|---|---|
| `command` | The program, as an absolute path. It is started directly; there is no shell, so nothing is expanded, searched on a `PATH` or split at spaces. |
| `args` | Its arguments, each passed as it is written. At most 256. |
| `env` | Its environment: these variables and no others. A value is a text, `{ env = "NAME" }` (taken from the environment of the service) or `{ file = "/path" }` (the content of a file, without surrounding whitespace; a relative path is relative to the configuration file). Values are treated as secrets: they are never logged, and the management API shows them redacted. At most 256. |
| `cwd` | The directory the program runs in, as an absolute path. The directory of the service when absent. |

The full reference is in [config.md](config.md). The devices of a process adapter come from the
program, not from the configuration: a `[devices.<id>]` table cannot name a process adapter.

## 2. What the service does with the program

- **It starts it** when the service starts, and again whenever the program has ended or was
  ended, after a pause that grows: one second, then twice as long each time, up to five
  minutes. After a run that lasted ten minutes the pause starts at one second again.
- **It supervises it.** A program that ends, cannot be started, does not greet in time, does
  not answer a `ping`, does not read its input or writes a line that is too long is ended and
  started again. While it is away its devices stay on the node and are shown as unreachable;
  they come back, on the same endpoints, when the next run announces them.
- **It ends it** when the service stops or the adapter is taken out of the configuration: the
  program gets a `stop` message, its standard input is closed, and after three seconds it is
  killed together with every process it started (on Windows: the program itself; what it
  started is its own to end).
- **Nothing a program does harms the service or another adapter.** Every input has a bound
  (section 6); what is beyond a bound is not read, or read slowly, never collected.

### What the program is, and is not, given

The program runs **with the rights of the service, on the same machine**: as the same user,
with the same access to files and network. There is no sandbox. Configure only programs you
would run as that user yourself.

Whoever may change the configuration decides which programs run. That includes everybody who
has the token of the management API: with this feature in the build the token is as powerful as
a login as the user of the service. Keep the API on the loopback address or behind TLS, and
leave the feature out where nobody needs it. It is off by default.

It is not handed the secrets of the service:

- Its environment holds the variables of `env` alone. Nothing of the environment of the
  service is passed on (on Windows `SystemRoot` is, because programs do not start without it).
- It gets three open files: standard input, output and error. The service opens every file,
  socket and pipe of its own so that a started program does not inherit it. Should the service
  itself have been started with further open descriptors by whatever started it, it says so as
  a warning in the log, because those would be inherited.
- Nothing of the service's state is told to it: no pairing code, no keys, no configuration
  beyond its own table, and the protocol has no message that asks for any.

## 3. The protocol

- A **message** is one JSON object on one line, encoded in UTF-8, ended by a line feed. A
  message never contains a line feed, so write compact JSON. Flush after every message.
- What the program writes to its **standard output** goes to the service; what the service
  sends arrives on its **standard input**. **Standard error** is the log: every line is
  written to the log of the service with the adapter's id, cut at 1024 bytes, with control
  characters escaped, at `info`.
- Every message has a `type`. **Unknown fields are ignored, and so are messages of an unknown
  type and blank lines**, on both sides: that is how the protocol grows within a version. A
  program must ignore what it does not know as well.
- Field names are written `snake_case`, the values of enumerations `kebab-case`.
- A line the service cannot use (no JSON, no object, no `type`, a known type with wrong
  fields, a value the device cannot have) is **refused on its own**: the service answers with
  an `error` message, writes a warning to the log, and goes on with the next line.

### The order of a session

1. The program sends `hello` as its first message, within 10 seconds after its start. The
   service sends its own `hello` at the start, without waiting for the program's.
2. The program announces its devices with `device` messages and ends the list with `ready`.
3. From then on the program sends `values`, `event`, `reachable`, `health` and further
   `device` or `remove` messages as things happen, answers every `ping` with a `pong`, and
   every `command` that carries an `id` with a `result`.
4. On `stop`, or when its standard input ends, the program ends.

Anything but a greeting as the first message ends the run. A greeting with a version the
service does not speak ends the adapter for good, with the reason as its health, until its
configuration changes or the service is started again: a program does not become another one
by being started again.

## 4. Messages of the program

### `hello`

```json
{"type":"hello","protocol":1}
```

`protocol` is the version of this contract the program speaks: `1`.

### `device`

Announces a device, or replaces the device of the same key.

```json
{"type":"device","key":"lamp","name":"Garden lamp","kind":"dimmable-light","values":{"on-off":false,"level":128}}
```

| Field | | Meaning |
|---|---|---|
| `key` | required | The stable identity of the device: 1 to 64 characters of `a-z`, `A-Z`, `0-9`, `-`, `_`, `.`. The endpoint numbers of the device are remembered under it, across restarts of the program and of the service. Keys are unique on the whole node; a key another adapter uses is refused. |
| `name` | required | The name controllers show, at most 32 bytes. |
| `kind` | this or `parts` | The kind of a device with one part (below). |
| `features` | optional | Features of that part, as a list of names (below). |
| `values` | optional | The current values of that part, by attribute name (below). The values a kind needs must be here or in `unknown`. |
| `unknown` | optional | Attributes whose value the program does not know yet, each with a stand-in the node serves meanwhile. A device with such an attribute is shown as unreachable until a `values` message has brought every one of them. |
| `parts` | this or `kind` | The parts of a device with several: a list of objects with `kind`, `features`, `values`, `unknown` as above, and optionally `label` (tells parts of one kind apart, for example `"left"`) and `name`. At most 64. |
| `layout` | optional | For a device with several parts: `"composed"` (default; one device with child endpoints) or `"split"` (each part a device of its own). |
| `confirm` | optional | `true`: the program answers the commands of this device itself (see `command`). Default `false`. |
| `reachable` | optional | Whether the program can reach the device right now. Default `true`. |

A device that is announced again as it was (the same name, kinds, features, labels, layout and
`confirm`, and no `unknown`) stays on the node and takes the values of the announcement: that
is what happens after a restart of the program. One that is announced differently is replaced:
controllers see it leave and come back, on the same endpoint numbers.

**Kinds:** `on-off-light`, `dimmable-light`, `color-temperature-light`,
`extended-color-light`, `on-off-plug-in-unit`, `contact-sensor`, `temperature-sensor`,
`humidity-sensor`, `pressure-sensor`, `light-sensor`, `occupancy-sensor`, `generic-switch`,
`window-covering`, `thermostat`.

**Features:** `lift-position`, `tilt-position`, `movement-reports` (window covering);
`heating`, `cooling`, `auto-mode`, `running-state`, `system-mode-off`, `system-mode-heat`,
`system-mode-cool` (thermostat); `switch-release`, `switch-long-press`, `switch-multi-press`
(generic switch).

### `values`

New values of one part of a device.

```json
{"type":"values","key":"lamp","values":{"on-off":true,"level":40}}
```

`key` and `values` are required; `part` is the index of the part, `0` when absent. Each value
is taken on its own: one that the device cannot have is refused and the others are used.

A value is `true`, `false`, `null` (where the attribute can be without a value) or a whole
number, in the unit Matter uses for the attribute. The names:

| Attributes | Unit and range |
|---|---|
| `on-off` | boolean |
| `level`, `on-level`, `start-up-level` | 1 to 254 |
| `hue`, `saturation` | 0 to 254 |
| `color-x`, `color-y` | 0 to 65279 (the CIE coordinate times 65536) |
| `color-temperature`, `color-temperature-min`, `color-temperature-max`, `start-up-color-temperature` | mireds |
| `color-mode`, `color-options`, `level-options` | as in the Matter clusters |
| `on-time`, `off-wait-time`, `level-remaining-time`, `color-remaining-time` | tenths of a second |
| `start-up-on-off` | 0 off, 1 on, 2 toggle |
| `state` | boolean (contact sensor: `true` is closed) |
| `temperature`, `temperature-min`, `temperature-max` | hundredths of a degree Celsius, may be negative |
| `humidity`, `humidity-min`, `humidity-max` | hundredths of a percent |
| `pressure`, `pressure-min`, `pressure-max` | tenths of a kilopascal, may be negative |
| `illuminance`, `illuminance-min`, `illuminance-max` | Matter's logarithmic value: 10000 × log10(lux) + 1 |
| `occupancy`, `occupancy-sensor-type`, `occupancy-sensor-type-bitmap` | as in the Matter cluster (`occupancy`: bit 0 is occupied) |
| `number-of-positions`, `current-position`, `multi-press-max` | positions and presses of a switch |
| `position`, `tilt`, `target-position`, `target-tilt` | hundredths of a percent closed, 0 to 10000 |
| `operational-status` | as in the Matter cluster |
| `local-temperature`, `heating-setpoint`, `cooling-setpoint`, `heating-setpoint-min`, `heating-setpoint-max`, `cooling-setpoint-min`, `cooling-setpoint-max` | hundredths of a degree Celsius, may be negative |
| `dead-band` | tenths of a degree Celsius |
| `system-mode`, `running-state` | as in the Matter cluster (`system-mode`: 0 off, 1 auto, 3 cool, 4 heat) |
| `identify-time`, `identify-type` | seconds; as in the Matter cluster |

Which attributes a kind has, and which of them it needs at the announcement, is what the
bridge says for that kind; an announcement that lacks one is refused with its name.

### `event`

Something a part did that is no state: the press of a button (`generic-switch`).

```json
{"type":"event","key":"button","event":"initial-press","position":1}
```

| `event` | Fields |
|---|---|
| `initial-press`, `long-press` | `position` |
| `short-release`, `long-release` | `previous_position` |
| `multi-press-ongoing` | `position`, `count` |
| `multi-press-complete` | `previous_position`, `count` |

`part` as for `values`.

### `reachable`

```json
{"type":"reachable","key":"gate","reachable":false}
```

Whether the program can reach the device. The node shows a device as reachable when the
program says so and none of its values is still unknown.

### `remove`

```json
{"type":"remove","key":"lamp"}
```

Takes the device off the node. Its endpoint numbers and remembered values are kept, so that
it comes back as the same device when it is announced again. With `"forget":true` they are
given up, and the key is free.

### `ready`

```json
{"type":"ready"}
```

The program has announced every device it has. The service then removes the devices of earlier
runs that were not announced again, shows the adapter as healthy, and, at the start of the
service, lets the node answer its controllers. Until `ready` the node waits for the adapter,
for at most 30 seconds, so that controllers do not see devices missing. Send it once per run,
as soon as the list is complete, also when the list is empty.

### `health`

```json
{"type":"health","state":"degraded","message":"the gate does not answer"}
```

`state` is `healthy` or `degraded`; `message` says why, and is cut at 200 characters. It is
shown where the health of adapters is shown. That the program runs at all is the service's own
knowledge and needs no message.

### `result`

The answer to a `command` that carried an `id`.

```json
{"type":"result","id":1,"ok":true}
```

With `"ok":false` the controller is told that the command failed; `status` may say how:
`"busy"`, `"timeout"`, `"constraint-error"`, anything else is a plain failure. A result
whose `id` awaits no answer is ignored.

### `pong`

```json
{"type":"pong","id":1}
```

The answer to a `ping`, with its `id`.

## 5. Messages of the service

### `hello`

```json
{"type":"hello","protocols":[1],"instance":"garden"}
```

`protocols` are the versions the service speaks; `instance` is the id of the adapter in the
configuration. A program that speaks none of the versions ends.

### `command`

A Matter controller asked a device to do something.

```json
{"type":"command","key":"lamp","part":0,"command":"set-on-off","on":true}
```

`key`, `part` and `command` name the device, its part and what to do; the other fields belong
to the command:

| `command` | Fields |
|---|---|
| `set-on-off` | `on` |
| `set-level` | `level`; optional `transition_ms`; optional `on_off`: the command also switches the device |
| `set-color-temperature` | `mireds`; optional `transition_ms` |
| `set-hue` | `hue`; optional `transition_ms` |
| `set-saturation` | `saturation`; optional `transition_ms` |
| `set-hue-and-saturation` | `hue`, `saturation`; optional `transition_ms` |
| `set-color-xy` | `x`, `y`; optional `transition_ms` |
| `open-covering`, `close-covering`, `stop-covering` | none |
| `set-lift-position`, `set-tilt-position` | `percent100ths` |
| `set-heating-setpoint`, `set-cooling-setpoint` | `temperature` |
| `set-system-mode` | `mode`: `off`, `auto`, `cool`, `heat` |
| `identify` | `duration_ms`; `0` ends it |
| `trigger-effect` | `effect`, `variant` |
| `rename` | `name`: a controller gave the device another name |
| `written` | `attribute`, `value`: a controller wrote a setting, for example `start-up-on-off` |

Numbers are in the units of section 4. Expect commands this list does not have, and ignore
them.

**Without `confirm`** (the default) the service has already answered the controller with
success and set the values the command defines (`on-off` for `set-on-off`). The program acts
and reports with `values` what the device does then.

**With `confirm`** the command carries an `id`, and the controller gets its answer when the
program sends the `result` for it: with `"ok":true` success, and the values the command
defines are set; otherwise the failure, and nothing changes. Without a `result` within 3
seconds the controller is told that the command failed. At most 64 commands wait for their
result at a time; one more is answered as busy.

A command for a device that the current run has not announced is not passed on.

### `ping`

```json
{"type":"ping","id":1}
```

Sent every 15 seconds. The program answers with `pong` and the same `id` within 10 seconds, or
it is taken to hang, ended and started again.

### `error`

```json
{"type":"error","message":"`toaster` is not a device kind"}
```

A line of the program was not used; `message` says why, in at most 300 characters. It is meant
for the log of the program and its author, not for a reaction of the program.

### `stop`

```json
{"type":"stop"}
```

The service stops the adapter. The standard input ends after it. The program has 3 seconds to
end.

## 6. Limits

| What | Bound | Beyond it |
|---|---|---|
| The first message of the program | within 10 s | ended and started again |
| A line on standard output | 65 536 bytes | ended and started again; the line is not read further |
| Messages of the program | 500 at once, then 100 per second | read no faster: the program waits in its `write` |
| A line on standard error | 1024 bytes logged | the rest of the line is dropped |
| Log lines the program causes (standard error, refused lines) | 30 at once, then 60 per minute | left out; their number is logged |
| The answer to a `ping` | within 10 s, not counting the time the program waited to be read | ended and started again |
| A line of the service waiting to be read | 10 s | ended and started again |
| Lines of the service waiting to be written | 256 | a command without `id` is dropped, one with `id` answered as busy |
| Commands waiting for their `result` | 64 | answered as busy |
| The `result` of a command | within 3 s | the controller is told that the command failed |
| The end after `stop` | within 3 s | killed, with everything it started |
| The text of an `error` message | 300 characters | cut |
| The text of a `health` message | 200 characters | cut |
| `args`, `env` | 256 entries each, 32 768 bytes per text | the configuration is refused |
| Parts of a device | 64 | the announcement is refused |

The endpoints of the node are counted as for every device: when `[node] max_endpoints` is
absent, the node has room for the devices of the configuration files and a reserve of at least
16 endpoints, which is where the devices of programs go. A program with more devices needs
`max_endpoints` set; a device beyond the limit is refused on its own.

## 7. What version 1 does not carry

- Devices of a process adapter that are defined in the configuration file.
- Clusters beyond those of the kinds above (the bridge's extra clusters).
- Anything about the node itself: commissioning, fabrics, the devices of a controller.
- Programs that connect to the service instead of being started by it.

## A whole session

`>` is a line of the program, `<` a line of the service. A test of the repository plays
exactly these lines against the adapter.

```text
> {"type":"hello","protocol":1}
< {"type":"hello","protocols":[1],"instance":"garden"}
> {"type":"device","key":"lamp","name":"Garden lamp","kind":"dimmable-light","values":{"on-off":false,"level":128}}
> {"type":"device","key":"gate","name":"Gate","kind":"on-off-plug-in-unit","values":{"on-off":false},"confirm":true}
> {"type":"ready"}
< {"type":"command","key":"lamp","part":0,"command":"set-on-off","on":true}
> {"type":"values","key":"lamp","values":{"on-off":true}}
< {"type":"command","key":"gate","part":0,"command":"set-on-off","on":true,"id":1}
> {"type":"result","id":1,"ok":true}
< {"type":"ping","id":1}
> {"type":"pong","id":1}
> {"type":"values","key":"lamp","values":{"level":40}}
> {"type":"reachable","key":"gate","reachable":false}
> {"type":"health","state":"degraded","message":"the gate does not answer"}
< {"type":"stop"}
```

The program greets and is greeted. It announces a lamp and a gate and says that this is all.
A controller switches the lamp on: the service has answered the controller, tells the program,
and the program reports the new state. A controller switches the gate, which was announced
with `confirm`: the controller has its answer when the program has sent the `result`. The
service asks whether the program is alive. Later the lamp is dimmed by hand, the gate stops
answering, and the program says so. At the end the service stops the program.
