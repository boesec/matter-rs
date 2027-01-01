# Adding Matter to another system

This guide is for the makers of a smart home gateway, a hub or any other system that has devices
of its own and wants them in Matter: in Alexa, Google Home, Apple Home and Home Assistant.

matter-rs runs beside your system and does everything Matter. The two talk over an MQTT broker.
**Your system only publishes events and listens for events**: it needs no Matter library, no
certificates and no code from this project.

```
 your devices ── your gateway ── MQTT broker ── matter-rs ── Matter ── Alexa, Google Home,
                                                                      Apple Home, Home Assistant
```

| Your system does | matter-rs does |
|---|---|
| Says that it runs | Shows your devices as unreachable when it does not |
| Publishes the values of its devices | Reports them to every ecosystem |
| Carries out what arrives on the `set` topics | Turns the commands of every ecosystem into `set` messages |
| Writes the list of its devices into a file | Pairing, encryption, several ecosystems at once, restarts |

## 1. The events

The topics follow the [mqtt-smarthome](https://github.com/mqtt-smarthome/mqtt-smarthome)
convention. With `gateway` as the name of your system:

| Topic | Direction | Retained | Payload |
|---|---|---|---|
| `gateway/connected` | you publish | yes | `2` while your system runs and reaches its devices, `0` when it does not. Make `0` the Last Will of your MQTT connection |
| `gateway/status/<device>/<item>` | you publish | yes | A value: `true`, `21.5`, or `{ "val": 21.5 }` |
| `gateway/status/<device>/action` | you publish | **no** | What a button did: `single`, `double`, `hold` |
| `gateway/set/<device>/<item>` | you subscribe | no | What an ecosystem wants: `true`, `128` |

Four rules make it work well:

1. **Retain every status, never an action.** After a restart matter-rs then knows all values at
   once, and no old button press is repeated.
2. **Publish the status after every `set`,** once the device has taken it, and whenever a device
   changes by itself. That is how all ecosystems stay in step.
3. **Keep the name of a device on the wire.** It is part of its topics. Use an address or a serial
   number, not the name a user can change.
4. **Ignore `set` messages that are retained.** matter-rs never sends one.

That is the whole interface. A lamp that is switched by voice looks like this:

```
gateway/connected                2          (retained, from you)
gateway/status/lamp-1/on_off     false      (retained, from you)
gateway/set/lamp-1/on_off        true       (from matter-rs: "Alexa, light on")
gateway/status/lamp-1/on_off     true       (retained, from you: the lamp is on)
```

## 2. The configuration

Two files. The first one is written once; the second is the list of your devices, which your
system generates.

`/etc/matter-rs/config.toml`: let matter-rs create it with `matter-rs init` (the Debian package
does that when it is installed), so that every installation gets a setup code of its own. **Never
ship one file with the same code to everybody.** Then put this line before the first `[section]`:

```toml
devices_file = "devices.toml"
```

and add your broker:

```toml
[adapters.gateway]
kind = "mqtt"
url = "mqtt://127.0.0.1:1883"
# username = "matter-rs"
# password = { file = "/etc/matter-rs/mqtt-password" }
```

`/etc/matter-rs/devices.toml`: one table per device. The user `matter-rs` must be able to read it.

```toml
# A plug: topics gateway/status/plug-1/on_off and gateway/set/plug-1/on_off
[devices.plug-1]
name = "Coffee machine"
kind = "on-off-plug-in-unit"
adapter = "gateway"
mapping = { source = "gateway/plug-1" }

# A dimmable lamp whose level is 0 to 100 on your side
[devices.lamp-1]
name = "Hall lamp"
kind = "dimmable-light"
adapter = "gateway"

[devices.lamp-1.mapping]
source = "gateway/lamp-1"
items = { level = { scale = [0, 100] } }

# Temperature and humidity in one device, in °C and %. The parts are counted from 0, and the
# number is part of the topic: gateway/status/climate-1/0/temperature
[devices.climate-1]
name = "Bathroom"
adapter = "gateway"
parts = [{ kind = "temperature-sensor" }, { kind = "humidity-sensor" }]

[devices.climate-1.mapping]
source = "gateway/climate-1"

[[devices.climate-1.mapping.parts]]
items = { temperature = { factor = 100 } }

[[devices.climate-1.mapping.parts]]
items = { humidity = { factor = 100 } }

# A window contact: your side says true for "open", Matter wants true for "closed"
[devices.window-1]
name = "Kitchen window"
kind = "contact-sensor"
adapter = "gateway"

[devices.window-1.mapping]
source = "gateway/window-1"
items = { state = { item = "open", invert = true } }

# A shutter that counts 100 as open
[devices.shutter-1]
name = "Bedroom shutter"
kind = "window-covering"
adapter = "gateway"

[devices.shutter-1.mapping]
source = "gateway/shutter-1"
items = { position = { scale = [0, 100], invert = true } }

# A radiator thermostat, 5 to 30 °C
[devices.radiator-1]
name = "Living room"
kind = "thermostat"
adapter = "gateway"

[devices.radiator-1.mapping]
source = "gateway/radiator-1"

[devices.radiator-1.mapping.items]
local-temperature = { item = "temperature", factor = 100 }
heating-setpoint = { item = "setpoint", factor = 100 }
heating-setpoint-min = { value = 500 }
heating-setpoint-max = { value = 3000 }
system-mode = { value = "heat" }

# A push button
[devices.button-1]
name = "Bedside button"
kind = "generic-switch"
adapter = "gateway"

[devices.button-1.mapping]
source = "gateway/button-1"
events = { map = { single = "press", double = "multi-press-2", hold = "long-press", release = "long-release" } }
```

What your system sends and gets for these devices:

| Device | You publish below `gateway/status/` | You get below `gateway/set/` |
|---|---|---|
| Plug | `plug-1/on_off` `true` | `plug-1/on_off` |
| Lamp | `lamp-1/on_off` `true`, `lamp-1/level` `80` | `lamp-1/on_off`, `lamp-1/level` |
| Climate | `climate-1/0/temperature` `21.5`, `climate-1/1/humidity` `48` | nothing |
| Window | `window-1/open` `false` | nothing |
| Shutter | `shutter-1/position` `100` | `shutter-1/command` (`open`, `close`, `stop`), `shutter-1/position` |
| Radiator | `radiator-1/temperature` `20.5`, `radiator-1/setpoint` `21` | `radiator-1/setpoint` |
| Button | `button-1/action` `single`, not retained | nothing |

**The id** (`plug-1` in `[devices.plug-1]`) is what Matter knows the device by. Keep it for as long
as the device exists: with a new id the ecosystems see a new device, and rooms and routines are
lost. The `name` can change at any time.

Your topics do not have to look like this. Each item can name its own topics, read a value out of
a JSON message and translate words, so a system that is on MQTT already often needs no change at
all: see [transforms](mqtt.md#23-transforms) and, for a system without a `connected` topic,
[availability topics](mqtt.md#availability-topics).

## 3. Starting and pairing

```sh
matter-rs validate /etc/matter-rs/config.toml      # says file, line and column of every mistake
systemctl start matter-rs
matter-rs pairing-info /etc/matter-rs/config.toml  # the QR code and the 11 digits
```

Show the QR code to your users, and only to them: **whoever has it can add the bridge to an
ecosystem of their own.** Do not put it on MQTT or in a log. For a second ecosystem open the window
again with `matter-rs commissioning open`.

matter-rs is not certified and announces itself with a test vendor id. Ecosystems may warn about
that, and the Matter Server of Home Assistant has to be told to accept it: see
[pairing with controllers](controllers.md). A manufacturer can use
[an identity of their own](../README.md#usage).

## 4. When devices come and go

1. Write the new `devices.toml` under another name, then rename it over the old one.
2. Run `matter-rs validate /etc/matter-rs/config.toml`.
3. Run `systemctl reload matter-rs`.

Nobody has to pair again. Devices that did not change are not touched, and a file with a mistake
changes nothing. matter-rs does not watch the file.

## 5. Showing the state in your system

matter-rs publishes its own state on the same broker:

| Topic | Meaning |
|---|---|
| `matter/connected` | `2`: matter-rs runs |
| `matter/status/commissioning/commissioned` | Whether an ecosystem has the bridge |
| `matter/status/commissioning/fabric_count` | How many |
| `matter/status/devices/<id>/reachable` | Whether a device is shown as reachable. The first place to look when one is not |

The values are objects, `{ "val": true, "ts": …, "lc": … }`. For buttons and pages in your own
interface there is an HTTP API on top, off by default: [`mgmt-api.md`](mgmt-api.md).

## 6. The other direction: Matter devices in your system

With `mode = "controller"` matter-rs also takes Matter devices in, and your system gets them over
the same broker:

```
matter/status/nodes/desk_plug/1/on_off     {"val":true,"ts":…,"lc":…}
matter/set/nodes/desk_plug/1/on_off        false
```

So a gateway for one radio standard also gets the Matter plugs and lamps of other makers. Devices
are added with `matter-rs nodes commission`; [`controller.md`](controller.md) has the details and
[the contract](mqtt.md#6-the-devices-of-the-controller) the topics. Values there are in the units
of Matter: a temperature is in hundredths of a degree.

## 7. Before you ship it

- **Broker.** Use a user of its own for matter-rs. It needs to read `gateway/connected` and
  `gateway/status/#`, to write `gateway/set/#`, and to read and write `matter/#`.
- **Network.** matter-rs needs UDP 5540 and multicast DNS (UDP 5353) in the same network as the
  ecosystems. A container needs the network of the host.
- **Number of devices.** Alexa refuses a bridge with much more than 99 endpoints: see
  [the size of the bridge](config.md#size-of-the-bridge-and-amazon-alexa). Let your users choose
  which devices go to Matter.
- **Backup.** `/var/lib/matter-rs` holds the keys of the pairings. Without it every ecosystem has to
  be paired again. Treat it like a password.
- **Size.** The program takes less than 30 MB on disk. Packages exist for `amd64`, `arm64` and
  `armhf` (ARMv7 or newer, [no ARMv6](../README.md#installing)).
- **Licence.** Apache-2.0: you may ship matter-rs with your product.

## Without a broker

A system that has no MQTT broker and wants none can use the
[process adapter](process-adapter.md): matter-rs starts a program of yours and exchanges the same
kind of events with it, one JSON object per line. The program also names the devices, so no
`devices.toml` is needed. It is not in the release packages; it takes a
[build](builds.md) with the feature `adapter-process`.
