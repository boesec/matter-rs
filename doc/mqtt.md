# MQTT contract

How matter-rs looks on an MQTT broker and how it reads devices from one. The contract follows the
**mqtt-smarthome specification 2.0**
(<https://github.com/mqtt-smarthome/mqtt-smarthome/blob/master/SPEC.md>, version 2.0 of
2026-09-16). Section numbers below refer to that document. Every deliberate deviation from it is
listed in [Deviations from the specification](#deviations-from-the-specification) with its reason.

The MQTT adapter is configured in the one configuration file: an `[adapters.<id>]` table of kind
`mqtt` per broker, and one `[devices.<id>]` table per device read from it. The keys are listed in
the [configuration reference](config.md); this document says what they mean on the wire.

## 1. The bridge as an instance

Every MQTT adapter instance presents the bridge on its broker as one mqtt-smarthome instance with
the name `<name>` (`name` of the adapter table, default `matter`). It implements sections 3, 4, 5
and 6 of the specification, publishes the statistics of section 7, and states `spec` `2.0` in its `info`.

| Topic | Retained | Payload | Meaning |
|---|---|---|---|
| `<name>/connected` | yes | plain `0`, `1` or `2` | `0`: not connected to the broker (set by the Last Will and published on a clean stop); `1`: connected, the Matter node is not running; `2`: connected and the node runs (section 3.1) |
| `<name>/info` | yes | JSON object | `name` `matter-rs`, `version` (the matter-rs version), `spec` `2.0`, `host`, `pid`, `started` (ISO 8601, UTC), `maintenance` (`true` while the instance publishes its [statistics](#12-the-statistics-of-the-service)), `matter` `{ "vendor_id", "product_id" }` (section 6; `host` is left out when the host name is unknown) |
| `<name>/status/commissioning/commissioned` | yes | status object with a boolean | Whether the node is part of at least one fabric |
| `<name>/status/commissioning/window_open` | yes | status object with a boolean | Whether a commissioning window is open |
| `<name>/status/commissioning/fabric_count` | yes | status object with an integer | How many fabrics the node is part of |
| `<name>/status/devices/<id>/reachable` | yes | status object with a boolean | Whether the bridged device `<id>` (the `[devices.<id>]` table) is reachable, as the bridge reports it to controllers |
| `<name>/status/update` | yes | status object with a structure | The [updates of matter-rs itself](#13-updates-of-matter-rs-itself); only where the service is configured to take them |
| `<name>/maintenance/stats` | yes | JSON object | The [statistics of the service](#12-the-statistics-of-the-service), every 60 seconds |

In controller mode the instance has more items, one set per commissioned device; see
[The devices of the controller](#6-the-devices-of-the-controller).

Status objects are `{ "val": ..., "ts": ..., "lc": ... }` (section 5.2) with `ts` and `lc` in
milliseconds since the epoch; `lc` keeps the time of the last change when a value is republished
unchanged. With `json_payloads = false` the same items carry plain values. `connected` is always
plain.

Everything is published with QoS 0 (section 4). On every broker connect the instance publishes
`connected`, `info`, the commissioning items, every device's `reachable` and the statistics, so that the broker's
retained state is complete after a reconnect (section 3.2). On a clean stop it publishes
`connected` `0` before it disconnects; the Last Will publishes the same `0` when the connection
is lost.

**No pairing code and no QR text is ever published on MQTT.** The setup passcode, the manual
pairing code and the onboarding payload are secrets; `matter-rs pairing-info` is the one place
they are shown. The instance publishes the commissioning *state* only.

### 1.1 Opening the commissioning window over MQTT

A node that is commissioned keeps its commissioning window closed; a further controller (a
second ecosystem) can only join while one is open. With `commissioning_set = true` in the
adapter table the instance takes requests for that from the broker:

| Topic | Retained | Payload | Meaning |
|---|---|---|---|
| `<name>/set/commissioning/window_open` | never | `true` or `1` | Open a commissioning window for 900 seconds |
| | | an integer from `180` to `900` | Open a commissioning window for that many seconds |
| | | `false` or `0` | Close the commissioning window |

- **Off by default.** Without `commissioning_set = true` the instance does not have this `set`
  item and does not subscribe to the topic. The key is per adapter table, so with several brokers each
  one is switched on by itself. The window can also be opened without MQTT, with
  `matter-rs commissioning open` and by signal; see `matter-rs commissioning --help`.
- **Security.** Everybody who may publish on the broker can make the node commissionable with
  this item, as often and for as long as they like. To join, a controller still needs the
  setup code, which is never published. Switch the item on only on a broker that requires
  authentication, and where the broker has access control, give write access on this topic to
  the clients that are meant to use it.
- The payload is accepted plain and as `{ "val": ... }` (section 5.3), numbers also as text;
  a boolean may be any of the words of section 5.3 (`on`/`off`, `yes`/`no`, in any case).
- The window is a **basic** one: it uses the bridge's own setup passcode and discriminator, the
  codes `matter-rs pairing-info` prints. No new code comes into being, and none is published
  or logged.
- **A window that is open already is replaced**: it is closed and opened again, so that the
  duration counts from the request. `window_open` may show `false` for a moment in between.
  That also replaces a window a controller opened (an ecosystem's "share with another
  assistant"), together with the temporary code of that window. Closing when no window is
  open does nothing.
- The window closes by itself when its time is over and when a commissioning completes.
- The request is not echoed: `<name>/status/commissioning/window_open` shows what the node
  did, as for every other change of the window.
- A payload that is none of the above, a duration outside 180 to 900 and a request the node
  refuses are logged at `warn` with topic and payload, and change nothing. A **retained**
  message on the topic is ignored with a warning; a `set` message must not be retained
  (section 3.3).

The instance itself has one other `set` item, which is off by default as well: `<name>/set/update`
starts an [update of matter-rs itself](#13-updates-of-matter-rs-itself).

### 1.2 The statistics of the service

`<name>/maintenance/stats` carries what a dashboard wants to know about the service, as one
retained JSON object (section 7 of the specification). It is a plain object also with
`json_payloads = true`, and stays one with `false`:

```json
{
  "rss": 9216000,
  "cpu": 0.4,
  "uptime": 86412,
  "ts": 1798355400000,
  "fabrics": 2,
  "endpoints": 14,
  "endpoints_max": 32,
  "nodes": 3,
  "nodes_reachable": 2,
  "adapters": 2,
  "adapters_healthy": 2
}
```

| Field | Meaning | Absent |
|---|---|---|
| `rss` | Resident memory of the process in bytes | when the system does not tell, as on everything but Linux |
| `cpu` | Processor time the process used since the message before, in percent of one core with one decimal; more than 100 when several cores were busy | as `rss`; also when less than a second has passed to compute it over, usually in the first message after a start |
| `uptime` | Seconds since the service started its node | |
| `ts` | When the object was made, in milliseconds since the epoch | |
| `fabrics` | How many fabrics the node is part of, the same number as `status/commissioning/fabric_count` | while the state of the node is not known |
| `endpoints` | How many endpoints the bridged devices take on the node; a composed device takes one for each part and one for itself | |
| `endpoints_max` | How many they can take at most. The key `node.max_endpoints` counts the two endpoints of the bridge itself as well, so this is two less | |
| `nodes` | In controller mode: how many devices the controller has, those that are not shown on the broker included | in bridge mode, and until the controller has loaded its devices |
| `nodes_reachable` | How many of them answer | with `nodes` |
| `adapters` | How many adapter instances the configuration has (`[adapters.<id>]` tables) | |
| `adapters_healthy` | How many of them are healthy. The log and the management API say which one is not, and why | |

- **The interval** is `stats_interval` in the adapter table, in seconds, 60 by default. The first
  message comes with every broker connect, the next one a whole interval later. Nothing is
  sent while the broker is away, and what was due meanwhile is not made up for.
- **`stats_interval = 0`** switches the statistics off: nothing is published, the retained
  message of an earlier run is deleted at the first connect, and `info.maintenance` is `false`.
- **A value that is not known is left out**, never sent as zero. A reader takes every field as
  optional and ignores fields it does not know: more may follow.
- **Numbers only.** No node id, no fabric id, no address, no name and no reason of a failure is
  in the object.
- After a clean stop the last object stays on the broker; `<name>/connected` says that the
  service is gone, and `ts` how old the numbers are.
- The sessions and subscriptions of the controllers of the node are not in it: the Matter engine
  does not count them for the service.

### 1.3 Updates of matter-rs itself

A service that is configured to [take updates of matter-rs over Matter](self-update.md)
(`[self_update] enabled = true`) says on every broker what it knows about them, in bridge and in
controller mode. Where the configuration allows it, an update that is offered can be started
with one `set`:

| Topic | Retained | Payload |
|---|---|---|
| `<name>/status/update` | yes | status object whose `val` is the structure below |
| `<name>/set/update` | **no** | the number of the version to install: `10300` or `{ "val": 10300 }`, also as a string of digits. Only with `[self_update] mqtt_start = true` |

> **With `mqtt_start = true`, whoever may write to `<name>/set/update` on the broker can start the
> update that is offered**, which restarts the service. Nobody asks again. Switch it on only on a
> broker that requires authentication, and allow writing to the topic to nobody but the clients
> that are meant to use it. The switch holds for every `mqtt` adapter of the configuration: with
> a second, less trusted broker, close the topic in the access rules there. What can be installed
> that way is limited all the same: only the version an ecosystem of the node offers at that
> moment, and only when the update helper accepts its signature.

For a broker with an access list (Mosquitto), where only the user `operator` may start updates
and the instance is called `matter`:

```
# The service, and what its devices and the discovery need besides.
user matter-rs
topic readwrite matter/#

user operator
topic read matter/#
topic write matter/set/update

user homeassistant
topic read matter/#
topic write matter/set/nodes/#
```

A rule such as `topic write matter/set/#` includes the topic.

```
matter/status/update  {"val":{
  "enabled":true,"reason":null,"confirm":"local",
  "installed":{"version":10200,"version_string":"1.2.0"},
  "found":{"version":10300,"version_string":"1.3.0"},
  "failure":null,"in_progress":null,"last":null},"ts":1798365600000,"lc":1798365600000}
```

| Member | Meaning |
|---|---|
| `enabled` | Whether the node takes updates of matter-rs |
| `reason` | Why not, by its name in the [table of reasons](self-update.md#switching-it-on) (`helper-not-enabled`, ...); `null` while it takes them |
| `confirm` | Whose confirmation an installation needs: `local` or `administrator` |
| `installed` | What runs: `version`, the number versions are compared by, and `version_string` |
| `found` | The offer that waits for a confirmation here: `version` and `version_string` as the provider names it (or `null`). `null` when none waits; that is **not** the same as up to date, and with `confirm = "administrator"` it is always `null`, because such an offer is installed at once |
| `failure` | Why the last update did not succeed, as one line of at most 255 characters to show to people; or `null`. It is gone while another update runs, when that version or a newer one runs, and when a newer one is offered |
| `in_progress` | The update that is running: `version`, `version_string`, `step` (`downloading`, `checking`, `delayed-on-apply`, `applying`, `rolling-back`) and `percent` of the download (`null` in other steps and when the size is not known); or `null` |
| `last` | How the last update ended since the service started: `version`, `version_string`, `ended`, `end` and `reason`; or `null`. `end` is `updated`, `rolled-back`, `refused`, `failed`, `discarded`, `not-confirmed` or `cancelled`, `unknown` for anything else; `reason` is a fixed name such as `bad signature`, or `null` |

Times are milliseconds since 1970. A member that has no value is `null`, never left out; ignore
members you do not know. Who offers the update, where its file is, the words of the update helper
and everything that belongs to the exchange with the provider are not on the broker: the command
line, the management API and the web UI show what of it may be shown.

- **Where updates are not switched on** (`enabled` is not `true`, or a build without the Cargo
  feature `self-update`) there is no such topic, and the instance deletes what an earlier run left
  at every connect. Where they are switched on and not possible, the topic is there and
  `enabled` is `false` with the `reason`.
- **While the service restarts for an update** it is away from the broker like after any stop:
  `connected` is `0`, and the topic keeps what was said last (`in_progress` with `applying`) until
  the new version, or the one before, is back.

**The `set`** goes the same way as `matter-rs self-update install` and the management API, with
the same refusals:

- It names the version, and it is refused unless exactly that version is offered at that moment.
  An address, a path, a file name, a version as text (`1.3.0`) or a word like `install` is no
  version number and is refused. There is no "install whatever is newest".
- **It needs `confirm = "local"`.** With `"administrator"`, the default, an update is confirmed in
  the ecosystem that offers it and nowhere else, so the `set` is refused like the command; the
  validation of the configuration warns that `mqtt_start` has no effect.
- A **retained** message is ignored with a warning.
- With `mqtt_start = false`, the default, the instance does not subscribe to the topic.
- It is not echoed. What came of it is in `in_progress`, `installed` and `last`; a refusal is
  logged at `warn` with its reason.

Asking for updates now, allowing them for a while and cancelling one are not possible over MQTT.

**Home Assistant.** With `ha_discovery = true` the instance announces a device of its own for
this, `matter-rs (<name>)`, with one [`update`
entity](https://www.home-assistant.io/integrations/update.mqtt/) named `Update`, on
`<ha_prefix>/device/matter-rs_<name>_service/config`. It follows the [firmware entity of a
device](#64-firmware-updates):

- **The entity is unavailable while nothing is offered, running or failed.** Home Assistant has
  only "up to date" for that, and a provider that offers nothing does not say so.
- **The button is there only with `mqtt_start = true`, `confirm = "local"` and an offer**, and
  installs the version that is shown: its number is in the message, which is published again when
  another version is offered.
- A failed update is in the summary of the entity.
- The message is deleted when `ha_discovery` or the updates are switched off. One case is left: in
  bridge mode, when both are switched off in the same step, the instance writes nothing below
  `ha_prefix` and the message of before stays, with an entity that is unavailable. Delete it by
  publishing an empty retained message on the topic.

## 2. Devices read from the broker

A `[devices.<id>]` table with `adapter = "<mqtt adapter id>"` reads one device from the broker.
Its `mapping` says where the device lives; the mqtt-smarthome convention is the default, so a
device of another mqtt-smarthome adapter needs three lines:

```toml
[devices.lamp]
kind = "dimmable-light"
adapter = "home"
mapping = { source = "hue/lamp" }
```

`source` is `<adapter>/<device>`: the first two topic levels of the source, the instance name of
the adapter that publishes the device and the device's name on it. With it the device:

- reads attribute `x` from `<adapter>/status/<device>/<item>`,
- controls it through `<adapter>/set/<device>/<item>`,
- reports the presses of a button from `<adapter>/status/<device>/action`
  (see [Buttons](#27-buttons-actions-become-switch-events)),
- is reachable while `<adapter>/connected` is `2` (or while the availability topics the mapping
  names say so, see [Reachability](#24-reachability)),

where `<item>` is the attribute's snake_case name from the table below.

### 2.1 Attributes and their default items

| Attribute (`items.<name>`) | Default item | Matter attribute | Payload type and range | Device kinds | Mapped by default |
|---|---|---|---|---|---|
| `on-off` | `on_off` | On/Off `OnOff` | boolean | every light, the plug | yes |
| `level` | `level` | Level Control `CurrentLevel` | integer 1 to 254, or null | `dimmable-light`, `color-temperature-light`, `extended-color-light` | yes |
| `color-temperature` | `color_temperature` | Color Control `ColorTemperatureMireds` | integer 0 to 65279 (mireds) | `color-temperature-light`, `extended-color-light` | yes |
| `color-temperature-min` | `color_temperature_min` | Color Control `ColorTempPhysicalMinMireds` | integer 0 to 65279 | `color-temperature-light`, `extended-color-light` | **no**: give a topic or a fixed `value` |
| `color-temperature-max` | `color_temperature_max` | Color Control `ColorTempPhysicalMaxMireds` | integer 0 to 65279 | `color-temperature-light`, `extended-color-light` | **no**: give a topic or a fixed `value` |
| `hue` | `hue` | Color Control `CurrentHue` | integer 0 to 254 | `extended-color-light` | yes |
| `saturation` | `saturation` | Color Control `CurrentSaturation` | integer 0 to 254 | `extended-color-light` | yes |
| `color-x` | `color_x` | Color Control `CurrentX` | integer 0 to 65279 | `extended-color-light` | yes |
| `color-y` | `color_y` | Color Control `CurrentY` | integer 0 to 65279 | `extended-color-light` | yes |
| `state` | `state` | Boolean State `StateValue` | boolean (`true` is closed) | `contact-sensor` | yes |
| `temperature` | `temperature` | Temperature Measurement `MeasuredValue` | integer -27315 to 32767 (hundredths of a degree Celsius), or null | `temperature-sensor` | yes |
| `humidity` | `humidity` | Relative Humidity Measurement `MeasuredValue` | integer 0 to 10000 (hundredths of a percent), or null | `humidity-sensor` | yes |
| `pressure` | `pressure` | Pressure Measurement `MeasuredValue` | integer -32768 to 32767 (tenths of a kilopascal), or null | `pressure-sensor` | yes |
| `illuminance` | `illuminance` | Illuminance Measurement `MeasuredValue` | integer 0 to 65534 (`10000 * log10(lux) + 1`), or null | `light-sensor` | yes |
| `occupancy` | `occupancy` | Occupancy Sensing `Occupancy` | boolean or `0`/`1` | `occupancy-sensor` | yes |
| `command` | `command` | none: what the Window Covering commands `UpOrOpen`, `DownOrClose` and `StopMotion` tell the covering | one of `open`, `close`, `stop`; `set` only | `window-covering` | yes |
| `position` | `position` | Window Covering `CurrentPositionLiftPercent100ths` | integer 0 to 10000 (hundredths of a percent, 0 is open, 10000 is closed), or null | `window-covering` | **no**: list `items.position`; that makes the covering position aware |
| `tilt` | `tilt` | Window Covering `CurrentPositionTiltPercent100ths` | integer 0 to 10000 (as `position`), or null | `window-covering` | **no**: list `items.tilt`; that gives the covering a tilt |
| `moving` | `moving` | Window Covering `OperationalStatus` | one of `stopped`, `opening`, `closing`; status only | `window-covering` | **no**: list `items.moving` when the source says whether the covering moves |
| `local-temperature` | `local_temperature` | Thermostat `LocalTemperature` | integer -27315 to 32767 (hundredths of a degree Celsius), or null | `thermostat` | yes |
| `system-mode` | `system_mode` | Thermostat `SystemMode` | one of `off`, `auto`, `cool`, `heat` | `thermostat` | yes |
| `running-state` | `running_state` | Thermostat `ThermostatRunningState` | one of `idle`, `heating`, `cooling`; status only | `thermostat` | **no**: list `items.running-state` when the source says what the thermostat does |
| `heating-setpoint` | `heating_setpoint` | Thermostat `OccupiedHeatingSetpoint` | integer -27315 to 32767 (hundredths of a degree Celsius) | `thermostat` | **no**: list `items.heating-setpoint`; that makes the thermostat heat |
| `heating-setpoint-min`, `heating-setpoint-max` | `heating_setpoint_min`, `heating_setpoint_max` | Thermostat `AbsMinHeatSetpointLimit`, `AbsMaxHeatSetpointLimit` | integer -27315 to 32767 (hundredths of a degree Celsius) | `thermostat` with `heating-setpoint` | **no**: give a topic or a fixed `value` |
| `cooling-setpoint` | `cooling_setpoint` | Thermostat `OccupiedCoolingSetpoint` | integer -27315 to 32767 (hundredths of a degree Celsius) | `thermostat` | **no**: list `items.cooling-setpoint`; that makes the thermostat cool |
| `cooling-setpoint-min`, `cooling-setpoint-max` | `cooling_setpoint_min`, `cooling_setpoint_max` | Thermostat `AbsMinCoolSetpointLimit`, `AbsMaxCoolSetpointLimit` | integer -27315 to 32767 (hundredths of a degree Celsius) | `thermostat` with `cooling-setpoint` | **no**: give a topic or a fixed `value` |
| `dead-band` | `dead_band` | Thermostat `MinSetpointDeadBand` | integer 0 to 127 (tenths of a degree Celsius) | `thermostat` with both setpoints | **no**: give a topic or a fixed `value`; that gives the thermostat its auto mode |
| `name` | `name` | the device label (Bridged Device Basic Information `NodeLabel`) | string, `set` only | every kind | **no**: list `items.name` to publish renames |

The ranges and units are those of the Matter clusters; a source that publishes other units uses
a transform (section 2.3). The `generic-switch` kind has no attributes to map: its presses are
events, not values, and its mapping names an `events` table instead
([Buttons](#27-buttons-actions-become-switch-events)). What a `window-covering` can do follows
from the items its mapping lists ([Window coverings](#28-window-coverings)), and so does what a
`thermostat` heats and cools ([Thermostats](#29-thermostats)).

**Composed devices** (`parts` instead of `kind`) map every part under `mapping.parts`, one entry
per part in the order of `parts`. The default item of attribute `x` of part `i` is `<i>/<x>`,
or `<prefix>/<x>` when the entry names a `prefix`. Only `name` may appear in the device's own
`items`. A `generic-switch` part names its `events` table in its entry.

A composed device with `layout = "split"` ([configuration](config.md#devicesid)) is shown to
controllers as one bridged device per part, but it is still one device for the adapter: one
`mapping` with the same `source` and `parts`, one reachability, one
`<name>/status/devices/<id>/reachable`. When the source goes away, every part becomes
unreachable at once.

### 2.2 What the adapter accepts

Status payloads are read tolerantly (section 5):

- A **plain value**: the text of a boolean, a number or a string.
- A **status object** `{ "val": ..., "ts": ..., "lc": ... }`: `val` is taken, `ts` and `lc` are
  ignored (the bridge keeps no timestamps), every other field is ignored.
- Booleans accept `true`/`false`, `1`/`0`, `on`/`off` and `yes`/`no`, case-insensitive, and the
  numbers `1` and `0` (section 5.3). Numbers accept numeric text and are rounded to the nearest
  integer and clamped to the attribute's range.
- An **empty payload** means "no value": an attribute that may be null (the measurements,
  `level`) becomes null, any other attribute keeps its last value.
- Anything the mapping cannot read (`bright` for a level, an array, a missing JSON pointer) is
  logged at debug level and ignored; the last good value stands. No payload makes the adapter
  fail.

### 2.3 Transforms

An item may name one of these in `items.<name>`; they turn the source's value into the
attribute's and back for a `set`:

| Key | Attribute type | Meaning |
|---|---|---|
| `item = "<name>"` | any | Another item name under the convention (`power` instead of `on_off`) |
| `status = "<topic>"`, `set = "<topic>"` | any | Full topics, replacing the convention's; either or both |
| `value = ...` | any | A fixed value: the attribute is never read from or written to the broker (the physical colour temperature bounds, say) |
| `path = "/state/on"` | any | A JSON pointer (RFC 6901) into the payload, instead of the `val` unwrapping; a `set` builds the nested object |
| `map = { "ON" = true, "OFF" = false }` | any | Payload text to attribute value, matched case-insensitively; a `set` publishes the key whose value matches |
| `factor = 100` | number | Attribute value = payload × factor (degrees Celsius to hundredths); a `set` divides |
| `scale = [0, 100]` | number | The payload range mapped linearly onto the attribute's range (a percentage to 1 to 254); a `set` maps back and rounds when the bounds are integers |
| `invert = true` | boolean, or number with `scale` | Negates a boolean; reverses the direction of a scale |

`map` excludes `factor` and `scale`; `factor` excludes `scale`; a `value` takes no transform.
An item whose value is one of a few words (`command` and `moving` of a window covering,
`system-mode` and `running-state` of a thermostat) takes `path` and `map` only, or a fixed
`value`; its `map` gives the source's words for ours
(`map = { OPEN = "open", CLOSE = "close", STOP = "stop" }`), and a word the map leaves out is
neither read nor published. Without a `map` the words are read and published as they are.
The order inbound is `path` (or `val`), `map`, `factor` or `scale`, `invert`, then rounding and
clamping. A transform that does not fit the attribute's type (a `scale` on `on-off`) is a
configuration error reported at its key by `matter-rs validate`.

### 2.4 Reachability

A device is reachable (`Reachable` true for controllers, `<name>/status/devices/<id>/reachable`
true on the broker) while all of this holds:

- the bridge is connected to the broker (this counts for every device);
- its **source is available**: `<adapter>/connected` of its source is `2` (section 3.1); `0`,
  `1` and "never published" are unreachable. A mapping with `source_availability` reads the
  topic named there instead and does not look at `<adapter>/connected`;
- when the mapping names `availability`, **the device is available**: that topic says so;
- when the mapping names an `online` item, `<adapter>/status/<device>/<online>` is true;
- every attribute the device kind requires **and that cannot be null** has a value: a fixed
  one, one the source has reported, or one the bridge remembers from an earlier run (see
  [Values that are not known yet](#values-that-are-not-known-yet)). A required attribute that
  may be null does not hold the device back.

In short: reachable = broker connection up ∧ source available ∧ (if named) device available,
plus the two conditions on `online` and the required values that cannot be null. Without `source_availability` and
`availability` a mapping behaves exactly as the mqtt-smarthome convention says.

#### Availability topics

Sources that are not mqtt-smarthome instances have no `connected` item. They say on a topic of
their own whether they run, and often on one topic per device whether that device is there.
Two keys of the mapping read such topics; both are tables with the same three keys:

| Key of `mapping` | Says | Without it |
|---|---|---|
| `source_availability` | whether the source adapter of this device runs | `<adapter>/connected` must be `2` |
| `availability` | whether this device is there | not checked |

| Key | Required | Meaning |
|---|---|---|
| `topic` | yes | The full topic. No wildcards. |
| `map` | yes | The payload map: payload text to `true` (available) or `false` (unavailable), for example `{ online = true, offline = false }`. Matched case-insensitively, surrounding whitespace ignored; numbers and booleans are matched by their text (`"2" = true`). At least one payload must map to `true`. |
| `path` | no | A JSON pointer (RFC 6901, `/state`) to the value when the payload is a JSON object or array. A payload that is a plain value is still matched as it is, so one mapping reads a source that publishes `online` in one version and `{"state": "online"}` in another. Without `path` an object is read in the mqtt-smarthome form: its `val` is matched. |

```toml
[devices.plug]
kind = "on-off-plug-in-unit"
adapter = "home"

[devices.plug.mapping]
source = "zigbee2mqtt/plug"
source_availability = { topic = "zigbee2mqtt/bridge/state", path = "/state", map = { online = true, offline = false } }
availability = { topic = "zigbee2mqtt/plug/availability", path = "/state", map = { online = true, offline = false } }

[devices.plug.mapping.items.on-off]
status = "zigbee2mqtt/plug"
set = "zigbee2mqtt/plug/set"
path = "/state"
map = { ON = true, OFF = false }
```

How the state of such a topic is kept:

- **Before the first message it is unknown, and unknown is unreachable.** The topics should be
  retained by their source, so that the state is there right after the bridge subscribes.
- **A payload the map does not list changes nothing**: another word, an empty payload, a JSON
  document without the value at `path`, an array or an object where a word is expected. The
  state stays what it was and the payload is logged at debug level. No state is ever derived
  from a payload the map does not name.
- **When the broker connection is lost the state is unknown again**, for the availability
  topics and for `<adapter>/connected` alike, so every device is unreachable while the broker
  is away. After the reconnect reachability is derived again only from what arrives (a
  retained topic arrives with the subscription); a device stays unreachable until its source
  has said so anew.
- One unavailable device does not touch another: each device follows its own `availability`
  topic, and all devices that name the same `source_availability` follow that one topic
  together.

`source_availability` belongs to the device's mapping, not to the adapter table: a
configuration with many devices of one such source repeats the line in every device. The
tables are independent, so devices of one source may name different topics, and a device
without the key keeps following `<adapter>/connected`. The
[Zigbee2MQTT import](#5-importing-the-devices-of-zigbee2mqtt) writes both keys for every device.

#### Values that are not known yet

The device exists on the bridge from the start, so controllers see it at once. A source that
retains its status items (as mqtt-smarthome requires for state) is known as soon as the bridge
has subscribed. A source that does not, such as Zigbee2MQTT without `retain`, says nothing
until a device reports again, which a plug or a light may only do when it is switched. What the
bridge serves until then depends on the attribute:

| Attribute | Until the first value arrives | Reachable meanwhile |
|---|---|---|
| may be null: the measured value of a sensor, `level`, the positions of a covering, `local-temperature` | null | yes, when the other conditions hold |
| cannot be null and was reported in an earlier run: `on-off`, `state` (contact), `occupancy`, `system-mode`, the setpoints and their limits, `running-state`, `dead-band`, `color-temperature` and its bounds | the value the source reported last | yes |
| cannot be null and was never reported | the cluster's "off" value (`false`, `0`, the first word of a choice) as a placeholder | **no**: the device stays unreachable until the value arrives |
| has a fixed `value` in the mapping | that value | yes |
| is not required by the device kind (hue, saturation and the colour coordinates of a colour light) | the cluster's default | yes; it never decided reachability |

Nothing is made up: a placeholder is only ever served by a device that is marked unreachable,
and a remembered value is one the source really reported.

**The remembered values.** The bridge keeps the last reported value of every required
attribute that cannot be null, and of no other, in its state directory (`bridge/remembered`),
and starts with it after a restart. So a plug that was on when the service stopped is reachable
and on as soon as its source is available again. The value may be stale when the device was
switched while the service was down; the next report, or the answer to a
[state query](#asking-for-the-state-query), corrects it.

- The values are written **when the service stops cleanly and, while it runs, at most every
  5 minutes** and only when one of them changed since the last write. A report itself never
  writes, to spare the flash memory of small boards. A service that is killed starts with the
  values of its last write; what changed since then counts as it was then.
- The values belong to the device id and to its parts. A device that is removed from the
  configuration loses them. A device whose parts changed (another `kind`, more or fewer parts,
  another order, a thermostat that now cools as well) starts without them, because the same
  attribute would be another thing's value. A changed label or mapping keeps them.
- A file that cannot be read is dropped as a whole and written anew; the devices then wait
  for their sources as on a first start.
- Values that may be null are never stored: they are null after every start until the source
  reports.

#### Asking for the state: `query`

A mapping may name a message that makes the source publish the device's state, for sources
that read a device when asked:

```toml
[devices.plug.mapping]
source = "zigbee2mqtt/plug"
query = { topic = "zigbee2mqtt/plug/get", payload = '{"state":""}' }
```

| Key | Required | Meaning |
|---|---|---|
| `topic` | yes | The full topic the message is published to. No wildcards, and not below the instance's own name. |
| `payload` | no | The payload, published as it is; empty when absent. |

The instance publishes it, not retained and with QoS 0,

- **once after every connect to the broker** (the start and every reconnect), for every device
  with a `query`, and **when a reload adds or changes the device**;
- **as soon as the device's source is available** (section 2.4): nobody would hear the question
  before. A source that becomes available later in the same connection is asked then; a
  source that goes away and comes back while the connection stands is not asked a second
  time;
- **behind the subscriptions** of the connect or the reload, so that the answer finds the
  instance listening;
- **one device after the other, at least 100 ms apart**, in the order of the configuration. A
  query usually makes the source talk to the device over its own network, and a hundred
  devices asked at once would flood it; a hundred devices are asked within ten seconds.

The bridge does not wait for an answer and does not know one: whatever the source publishes on
the device's status topics is read like any other report, replaces a remembered value and
makes a device that waited for its first value reachable. A device that does not answer (a
battery device that sleeps, a device that is switched off) stays as it was.

**A broker that refuses the query.** A broker whose access rules do not let the instance
publish on the topic usually drops the message without a word (MQTT 3.1.1 has no way to refuse
a publish); the instance cannot see that, logs nothing and works as without the `query`. Some
brokers close the connection instead. When the connection is lost within 5 seconds after a
query on two connections in a row, the instance stops asking until it is started again and
says so once at `warn`, so that it does not lose its connection at every attempt. The devices
are bridged as before.

An mqtt-smarthome source retains its state and needs no query. Where such a source offers the
reserved `<name>/get/<item>` topic of the specification (section 3.4), `query` can name it.

### 2.5 Commands become `set` messages

A command of a Matter controller becomes a publish to the item's `set` topic (section 3.3):

- plain value by default (`true`, `100`, `21.5`), `{ "val": ... }` with `set_json = true`;
- the inverse transform applied: a level of 254 under `scale = [0, 100]` is published as `100`;
- never retained, QoS 0;
- **never echoed as status.** The bridge already serves the target value to controllers; the
  source's own status message, when it comes, is what the adapter reads back.

| Matter command | Published items |
|---|---|
| On, Off, Toggle | `on-off` |
| MoveToLevel and friends | `level`, plus `on-off` for the `WithOnOff` variants |
| MoveToColorTemperature | `color-temperature` |
| MoveToHue, MoveToSaturation, MoveToHueAndSaturation | `hue`, `saturation` |
| MoveToColor | `color-x`, `color-y` |
| UpOrOpen, DownOrClose, StopMotion | `command` (`open`, `close`, `stop`) |
| GoToLiftPercentage, GoToTiltPercentage | `position`, `tilt` |
| A write of `OccupiedHeatingSetpoint` or `OccupiedCoolingSetpoint`, SetpointRaiseLower | `heating-setpoint`, `cooling-setpoint`: every setpoint that changed |
| A write of `SystemMode` | `system-mode` (`off`, `auto`, `cool`, `heat`) |
| A write of `NodeLabel` (a rename) | `name`, only when `items.name` is listed; otherwise logged at debug level. A rename of one part of a `layout = "split"` device is not published either: `name` names the whole source device, so the bridge keeps the part's new name itself (logged at debug level) |
| A write of another writable attribute of the device (`StartUpOnOff`, `OnLevel`, ...) | nothing: the bridge keeps and serves the value itself (logged at debug level) |
| Identify, TriggerEffect | nothing (logged at debug level) |
| Commands and writes on extra clusters | answered `UNSUPPORTED_COMMAND` / `UNSUPPORTED_WRITE` |

While the broker connection is down nothing can be published; a `set` that falls into that
window is dropped with a log line, and the bridge keeps serving the target value.

#### Confirmed commands: `confirm_commands`

By default the bridge answers a controller's command at once with `SUCCESS`, serves the target
value and then publishes the `set`; whether the device took it shows only in the source's next
status message. With `confirm_commands = true` in the adapter table, or in a device's `mapping`
(which wins over the adapter's setting for that device), the controller is answered only once
the device's source reported, on a status topic of the device, that the device took the
command:

| Command | What counts as the echo |
|---|---|
| On, Off, Toggle | `on-off` reports the commanded state |
| MoveToLevel and friends | `level` reports the commanded level, or a level between the one before the command and the commanded one (the lamp is on its way, for example over a transition); for the `WithOnOff` variants `on-off` reports the commanded state as well, and one that switches the light off waits for `on-off` alone |
| MoveToColorTemperature, MoveToHue, MoveToSaturation, MoveToHueAndSaturation, MoveToColor | each commanded attribute (`color-temperature`, `hue`, `saturation`, `color-x` and `color-y`) reports its commanded value or a value on the way to it |
| UpOrOpen, DownOrClose | `position` reports the end position or a position on the way to it, or `moving` reports `opening` or `closing` respectively |
| StopMotion | `moving` reports `stopped` |
| GoToLiftPercentage | `position` reports the target or a position on the way to it, or `moving` reports the direction towards the target (any movement when the position before was not known) |
| GoToTiltPercentage | `tilt` reports the target or a position on the way to it, or `moving` reports any movement |
| A write of a setpoint, SetpointRaiseLower | every setpoint that changed reports its commanded value |
| A write of `SystemMode` | `system-mode` reports the commanded mode |

- The commanded value is compared as the source would echo it: published through the item's
  transform and read back, so a scale that rounds (a level of 200 is `79` %, read back as 201)
  is still an echo.
- A requirement the device meets already when the command arrives counts as met: switching
  on a lamp that its source reports as on, or opening a covering that is open, is answered at
  once.
- The bridge sets the target values (and, for a covering, starts the movement it shows) only
  with the echo. Without an echo within the bridge's response timeout of 3 seconds the
  controller gets `FAILURE` and nothing changes; an echo after that changes the attributes like
  any report, but the command stays failed.
- A device that is unreachable, or a `set` that cannot be published because the broker
  connection is down, is answered `FAILURE` at once, without waiting.
- A command the mapping cannot show, because the item it would be echoed on has no status
  topic (a fixed `value`, a covering without `position` and `moving`, a stop without
  `moving`), is answered at once as without the option, with a line at `debug` naming the
  device's source. A loaded configuration warns about every device in confirm mode with such
  commands. Identify and TriggerEffect publish nothing and are always answered at once; so are
  renames and the writable attributes the bridge keeps itself.

The price is latency: every command takes as long as the device needs to report, and a
controller that sends a burst of commands waits for each. A source that does not report
promptly, or reports only on change and never after a command that changes nothing, is better
left without the option.

### 2.6 Devices that change while the instance runs

When the service reloads its configuration (`SIGHUP`, or the management API) and only the
devices of an instance differ, the instance keeps running and its broker connection stays. It
applies the change itself, between two messages:

- **A device that was added** is added to the node, unreachable and without values, exactly as
  at a start. Its topics are subscribed; the broker answers with their retained messages, and
  from there the [reachability](#24-reachability) rules decide as always. What the instance
  knows already counts at once: a source whose `connected` item says `2`, an availability topic
  another device reads too. The instance publishes the device's `reachable` item and, when the
  mapping names one, the device's [`query`](#asking-for-the-state-query).
- **A device that was removed** leaves the node. Topics no other device reads are unsubscribed,
  and so are the source's `connected` item and the availability topics once their last device is
  gone. A topic another device still reads stays subscribed. The device's retained `reachable`
  item is deleted at the broker (an empty retained message).
- **A device of which only the label (`name`) changed** is renamed where it is: it stays on the
  node, and controllers are told the new `NodeLabel` and nothing else. No topic is subscribed or
  unsubscribed, its values and its reachability stay, and its `query` is not published. In a
  `layout = "split"` device the parts without a `name` of their own are called after the new
  label. A name a controller gave the device stays. Where the device cannot be renamed in place,
  that is logged at `warn` and it is replaced as below.
- **A device that was changed** otherwise (its parts, their labels or names, its layout or its
  mapping, with or without the label) is replaced: it is removed and added again with its new
  definition, and keeps its endpoint numbers. It starts over like
  a device at a start: with the [remembered values](#values-that-are-not-known-yet) when its
  parts are the same as before, without any when they changed, and unreachable until nothing
  it needs is missing. The topics only this device reads are unsubscribed and subscribed anew,
  so the broker sends their retained messages again, also when the topics are the same as
  before, and its `query` is published again. A name a controller gave the device stays, whatever
  the new definition calls it.
- **Every other device is not touched**: no endpoint change, no report to controllers, no new
  subscription, and no message to it is lost or reaches another device because of the change.

A topic that a new device shares with a device that stays (two devices that read one JSON topic,
for example) is not unsubscribed, which could cost the other device a message. The instance
subscribes it again instead; a broker answers that with the retained message, as MQTT 3.1.1
requires (section 3.8.4), and the instance hands that message to the new device only. A broker
that does not answer a repeated subscription leaves the new device without a value, and
unreachable, until the next message on the topic.

A device of a change that cannot be added (the engine has no endpoint left for it, or its
mapping cannot be served) is logged at `warn` and named by the instance's health, `degraded:
devices not added: <keys>`, as at a start; a device that was served until then leaves the node,
because nothing would update it any more. The other devices of the change and of the instance
are served. The device is tried again when its definition changes, and leaves the health when it
leaves the configuration.

A change that arrives while the broker connection is down is applied to the node at once; the
reconnect then subscribes the topics of the devices there are. The `reachable` item of a device
that was removed in that time cannot be deleted and stays retained at the broker.

A change of the instance's own table (the broker URL, the credentials, TLS, the client id, the
instance name, the payload forms) is not applied this way: the instance is stopped and started
again with its new configuration, and its devices are unreachable until it has added them again.

### 2.7 Buttons: actions become switch events

A button has no state to read. Its source publishes an *action value* when the button is used
(`single`, `double`, `hold`), and the bridge reports that to controllers as events of the Matter
Switch cluster. A part of kind `generic-switch` therefore has no `items` but an `events` table:
where the action value is published, and what each value means.

```toml
[devices.button]
kind = "generic-switch"
adapter = "home"

[devices.button.mapping]
source = "zigbee2mqtt/0x00124b0000000001"

[devices.button.mapping.events]
status = "zigbee2mqtt/Bedside button"
path = "/action"
map = { single = "press", double = "multi-press-2", hold = "long-press", release = "long-release" }
```

| Key of `events` | Required | Meaning |
|---|---|---|
| `map` | yes | The table *action value → event*. At least one entry. Action values are matched case-insensitively, surrounding whitespace ignored; numbers and booleans are matched by their text (`"1" = "press"`). |
| `status` | no | The full topic of the action value. No wildcards. Without it the topic is `<adapter>/status/<device>/<item>` of the source. |
| `item` | no | The item name under the convention, `action` by default. For a part of a composed device the item is below the part's index or `prefix` (`<i>/action`). Excludes `status`. |
| `path` | no | A JSON pointer (RFC 6901, `/action`) to the action value inside a payload that is a JSON object or array. With it, a payload that is no JSON document carries no action. Without it the payload is the value: plain, or the `val` of a status object. |

The table is fixed: there is no expression language, and an action value means exactly one
event. The events are:

| Event | Meaning | Switch cluster events reported, in this order |
|---|---|---|
| `press` | one short press | `InitialPress`, `ShortRelease`; with multi-press (below) also `MultiPressComplete` with a count of 1 |
| `multi-press-<n>`, n from 2 to 255 | n short presses in a row (`multi-press-2` is a double press) | `InitialPress`, `ShortRelease`; then `InitialPress`, `MultiPressOngoing` (k), `ShortRelease` for every further press k = 2 … n; `MultiPressComplete` with a count of n |
| `long-press` | the button is held | `InitialPress`, `LongPress` |
| `long-release` | the button is released after it was held | `LongRelease` |

Every button is a momentary switch with two positions: the events carry position `1`,
`CurrentPosition` is `1` while the button is held and `0` otherwise, and `NumberOfPositions` is
`2`. The source says what happened only afterwards, so the events of one action follow each
other at once.

**The features of the Switch cluster follow the table**, part by part, so that a controller
offers only the gestures the button has:

| Feature of the Switch cluster | Stated when the table names | Adds |
|---|---|---|
| `MomentarySwitch` | always | `InitialPress` |
| `MomentarySwitchRelease` | always: `press`, `multi-press-<n>` and `long-release` need it, and the cluster allows a long press only with it | `ShortRelease` |
| `MomentarySwitchLongPress` | a `long-press` | `LongPress`, `LongRelease` |
| `MomentarySwitchMultiPress` | a `multi-press-<n>` | the attribute `MultiPressMax`, `MultiPressOngoing`, `MultiPressComplete` |

A button with only `press` therefore has the feature map `0x06`, one with every event `0x1E`.
With multi-press, a single press ends with `MultiPressComplete` (1), as the cluster prescribes
for a switch that counts presses; without it a press is `InitialPress` and `ShortRelease`.
`MultiPressMax` is the largest `multi-press-<n>` of the table, and at least 2; a part without
multi-press does not serve it.

What is an event and what is not:

- **Every live message with a listed action value is one event.** The adapter does not compare
  it with the message before: two `single` in a row are two presses.
- **A retained message is never an event.** It is a press that happened before the adapter
  subscribed (at its start, after a reconnect, after a change of the devices) and is not
  replayed. A source should not retain its action topic.
- **A message without an action value is no event**: an empty payload, an empty string (some
  sources clear the action that way), `null`, a JSON document without the value at `path`. The
  topic may carry other values of the device as well.
- **An action value the table does not list is ignored.** It is logged once per value at debug
  level; a value that another button of the same device lists (the parts of a remote read one
  topic) is not logged.
- **`long-release` reports only what ends a long press.** A source that sends its release
  after every press reports nothing for it while the button is not held. A press that arrives
  while the button is held (the source lost the release) reports the missing `LongRelease`
  first. Controllers therefore always see a valid sequence of the cluster.

A switch has no value that must arrive, so it is [reachable](#24-reachability) as soon as its
source is. An event is reported whether or not the device is reachable.

The table is checked when the configuration is loaded; `matter-rs validate` reports each problem
at its key: an event name that is not one of the four, `multi-press-1` (that is `press`) or a
count above 255, an empty table, an empty or repeated action value, a `long-release` in a table
without a `long-press`, a `generic-switch` without `events`, and `events` on a part of another
kind.

**A remote is a composed device with one part per button.** Each part has its own table, and
all of them usually read the same topic:

```toml
[devices.remote]
parts = [
    { kind = "generic-switch", label = "1" },
    { kind = "generic-switch", label = "2" },
]
adapter = "home"

[devices.remote.mapping]
source = "zigbee2mqtt/0x00124b0000000002"

[[devices.remote.mapping.parts]]
events = { status = "zigbee2mqtt/Hallway remote", path = "/action", map = { 1_single = "press", 1_double = "multi-press-2" } }

[[devices.remote.mapping.parts]]
events = { status = "zigbee2mqtt/Hallway remote", path = "/action", map = { 2_single = "press", 2_double = "multi-press-2" } }
```

### 2.8 Window coverings

A part of kind `window-covering` is a Matter Window Covering with the lift feature. What else it
has follows from the items its mapping lists, because a controller offers what the features
promise:

| Mapping lists | The covering has | A controller can |
|---|---|---|
| nothing (only the default `command`) | Lift | open, close, stop |
| `position` | Lift, position aware | also go to a lift percentage and see where the covering is |
| `tilt` | also Tilt, position aware | also go to a tilt percentage and see the tilt |
| `moving` | the same features | see the movement as the source reports it |

```toml
[devices.blind]
kind = "window-covering"
adapter = "home"

[devices.blind.mapping]
source = "shades/blind"

[devices.blind.mapping.items]
position = { scale = [0, 100], invert = true }   # the source counts 100 as open
tilt = { scale = [0, 100], invert = true }
```

An item that is listed with an empty table (`position = {}`) takes the convention's topics and
the Matter range.

**Positions.** Matter counts a position in hundredths of a percent **closed**: 0 is fully open,
10000 is fully closed. A source with percentages uses `scale = [0, 100]`; one that counts 100 as
open, as most do, adds `invert = true`. The same transform turns a GoToLiftPercentage back into
the source's value: 25 % closed is published as `75` to such a source. A position that is not
known is an empty payload or `null`; it is never replaced by a default. A position outside the
scale is clamped.

**Commands.** UpOrOpen, DownOrClose and StopMotion are published as `open`, `close` and `stop`
to the `command` item (`<adapter>/set/<device>/command` unless the mapping says otherwise), or
as the source's own words with a `map`. GoToLiftPercentage and GoToTiltPercentage publish the
position to `position` and `tilt`. A percentage above 100 % is answered `CONSTRAINT_ERROR` and
nothing is published; GoToLiftPercentage on a covering without `position` (and
GoToTiltPercentage without `tilt`) is answered `UNSUPPORTED_COMMAND`, as are the commands of
the absolute positioning features, which the bridge does not have. `command` has no status
topic and no fixed `value`: naming one is a configuration error.

**Targets and movement.** The bridge keeps the target a controller asked for
(`TargetPositionLiftPercent100ths`, `TargetPositionTiltPercent100ths`) and says in
`OperationalStatus` whether the covering opens or closes:

- A command sets the target and the direction from the last reported position to it. Open and
  close move every axis the covering has a position for; stop makes the current position the
  target and ends the movement.
- A position reported on the way to the target is the current position and nothing more: the
  target stays as commanded and the covering stays opening or closing. The movement ends, and
  the target follows the position, when a reported position comes within 1 % (100 hundredths)
  of the target, passes it, or is more than 1 % further from the target than the position
  before (the covering was turned round, at its wall switch for example); a position that is
  not known (null) ends the movement and leaves the target. One percent is the step of a
  source that reports whole percents. A covering stopped on the way, which then reports
  nothing more, is ended by the travel timeout below.
- While nothing moves, a reported position becomes the target too: a covering moved at its
  wall switch, without a command, is where it is meant to be, and is not shown as moving.
- With `moving` in the mapping the source owns the status: commands no longer change it, a
  position reported while the source says `opening` or `closing` leaves the target alone, and
  the target follows the position once the source says `stopped`. In a JSON message that
  carries both, the movement is read first. Where a source can say whether the covering moves,
  mapping `moving` is the better choice: the bridge then shows a stop at the wall switch at
  once instead of after the travel timeout.
- A covering without `position` is never shown as moving: nothing would ever end the movement.

**Travel timeout.** A covering whose movement the bridge derives (no `moving` in the mapping)
ends its movement on its own when the source stays silent: `OperationalStatus` goes back to
stopped once `travel_timeout` seconds have passed after the last command or position report.
When the source reported positions during the movement, the covering came to rest at the last
of them, and the target of each moving axis follows its position; when it reported none, the
targets stay as commanded, and a position the source reports later is taken as it is. A
position report that ends the movement cancels the timer; a report that leaves an axis moving,
or a new command, restarts it. `travel_timeout` is an integer from 1 to 3600 in the
covering's mapping (in the entry of the part for a composed device) and is 120 when absent;
anything else is a configuration error at the key, as is naming it for a covering that maps
`moving`: the source owns the status there, and the bridge never ends it. The Zigbee2MQTT
import writes none.

```toml
[devices.blind.mapping]
source = "hm/blind"
travel_timeout = 45
items = { position = { scale = [0, 100], invert = true } }
```

### 2.9 Thermostats

A part of kind `thermostat` is a Matter Thermostat that reports its local temperature and
heats, cools or both. What it does follows from the items its mapping lists, because a
controller offers what the features promise:

| Mapping lists | The thermostat has | A controller can |
|---|---|---|
| `heating-setpoint` with `heating-setpoint-min` and `-max` | Heating | read and write the heating setpoint |
| `cooling-setpoint` with `cooling-setpoint-min` and `-max` | Cooling | read and write the cooling setpoint |
| both, `dead-band`, and `auto` among the words of `system-mode` | also the auto mode | switch to `auto`; the two setpoints keep their distance |
| `running-state` | the same features | see whether the thermostat heats or cools right now |

A thermostat that lists neither setpoint is a configuration error, as is a limit or a dead band
whose setpoint is missing, and a `dead-band` without the mode `auto`.

```toml
[devices.valve]
kind = "thermostat"
adapter = "home"

[devices.valve.mapping]
source = "heating/valve"

[devices.valve.mapping.items]
local-temperature = { factor = 100 }             # the source speaks degrees Celsius
heating-setpoint = { factor = 100 }
heating-setpoint-min = { value = 500 }           # 5 °C
heating-setpoint-max = { value = 3000 }          # 30 °C
system-mode = { map = { off = "off", heat = "heat" } }
```

**Temperatures.** Matter counts temperatures in hundredths of a degree Celsius; a source in
degrees uses `factor = 100`. A local temperature that is not known is an empty payload or
`null`. Nothing is defaulted: the limits and the dead band have no default value, so the mapping
gives each as a topic or as a fixed `value`, and a thermostat that reads one from a topic stays
unreachable until the source has published it.

**Limits.** `heating-setpoint-min` and `-max` (and the cooling pair) are the absolute limits of
the device, `AbsMinHeatSetpointLimit` and `AbsMaxHeatSetpointLimit`. The limits a user could
narrow, `MinHeatSetpointLimit` and `MaxHeatSetpointLimit`, are served with the same values and
cannot be written. `ControlSequenceOfOperation` says heating only, cooling only, or both, as the
setpoints do, and cannot be written either.

**Writing a setpoint.** A write within the limits is published to the setpoint's `set` topic. A
write outside the limits is answered `CONSTRAINT_ERROR` and nothing is published: the value is
never clamped silently. With the auto mode the cooling setpoint stays at least the dead band
above the heating setpoint: a heating setpoint written closer than that moves the cooling
setpoint up with it, a cooling setpoint written closer moves the heating setpoint down, and
both are published. If the setpoint that would have to move cannot, because it is at its limit,
the write is answered `CONSTRAINT_ERROR` and nothing changes.

**SetpointRaiseLower** moves the heating setpoint, the cooling setpoint or both by tenths of a
degree. Unlike a write it stops at a limit instead of failing, as the Matter specification
describes the command, and keeps the dead band the same way. A mode that names a setpoint the
thermostat does not have is answered `INVALID_COMMAND`.

**System mode.** `system-mode` is read and written as one of `off`, `auto`, `cool` and `heat`,
or as the source's own words with a `map`. The modes a controller can write are those the
mapping can carry:

- with a `map`, the modes it lists; `heat` needs `heating-setpoint`, `cool` needs
  `cooling-setpoint`, `auto` needs both and `dead-band`;
- without a `map`, `off` and whichever of `heat` and `cool` the setpoints allow, and `auto`
  when the mapping lists `dead-band`;
- with a fixed `value` (`system-mode = { value = "heat" }`, for a valve that has no mode), none:
  the thermostat is always shown in that mode.

A write of any other mode is answered `CONSTRAINT_ERROR`. A word of the source that the `map`
leaves out is not read; the thermostat shows the last mode that was.

**Running state.** With `running-state` the source says `idle`, `heating` or `cooling` (or its
own words with a `map`), served as the heat and cool bits of `ThermostatRunningState`.

## 3. Connection and recovery

- MQTT 3.1.1 over TCP (`mqtt://host[:port]`, port 1883 by default), clean session, the client
  id `client_id` (default `matter-rs-<adapter id>`), keep-alive `keep_alive` seconds (30), the
  Last Will `<name>/connected` = `0` retained.
- Credentials come from `username` and `password` (a secret: plain, `{ env = ... }` or
  `{ file = ... }`), or from `user:password@` in the URL. The URL is logged without them; the
  password appears in no log line, error message or report.
- When the connection is lost the adapter reports the health `degraded` to the service, keeps the
  bridged devices' last values, marks every device unreachable (see
  [reachability](#24-reachability)) and reconnects with
  exponential backoff from `reconnect.initial` seconds (1) doubling up to `reconnect.max` (60).
  On reconnect it republishes `connected`, `info`, the commissioning items and every `reachable`,
  and subscribes to every mapped topic again; the retained status items of the sources then
  arrive anew, and the devices with a [`query`](#asking-for-the-state-query) are asked for
  their state again.
- In controller mode a reconnect also republishes every item of the
  [nodes](#6-the-devices-of-the-controller), with the `ts` and `lc` they had, and cleans up
  what the broker holds beyond them.
- TLS (`mqtts://`) is described in [TLS](#tls) below.

### TLS

- `url = "mqtts://host[:port]"` (also `ssl://`; port 8883 by default) connects over TLS 1.2 or
  1.3 (rustls with the *ring* crypto provider). The broker's certificate must be valid for the
  URL's host: a DNS name or an IP address, as the certificate's subject alternative names list it.
- `tls_ca = "/absolute/path/ca.pem"` names the CA the broker's certificate is checked against, for
  a broker with a certificate from a private CA. The file holds one or more PEM `CERTIFICATE`
  blocks and nothing else (text outside the blocks is ignored); a private key or any other PEM
  block is refused, naming the file but never its content. With `tls_ca` only these certificates
  are trusted. The path must be absolute.
- Without `tls_ca` the system's root certificates are trusted (on Linux the `ca-certificates`
  store). A system without any usable root certificate is a start error.
- The CA file is read when the adapter starts. A renewed CA takes effect at the adapter's next
  start: a restart of the service, or a restart of the adapter after a failure.
- There is **no switch that turns the certificate check off** and no plain-MQTT fallback: a
  broker whose certificate does not check out is not connected to. **Client certificates (mutual
  TLS) are not supported**; the broker authenticates the bridge with `username` and `password`,
  which travel inside the TLS connection.
- A failed TLS connection (unknown CA, a certificate for another name, an expired certificate) is
  logged at `warn` at every attempt with the rustls error and the broker's host, never with
  credentials. The adapter's health is `degraded` with the message `TLS connection to broker
  <host> failed: ...` and the normal reconnect backoff applies.
- TLS needs a build with the Cargo feature `mqtt-tls`, which the default build has. A build
  without it refuses `mqtts://` and `tls_ca` when it loads the configuration, naming the feature;
  it never connects in the clear instead.

## 4. Logging

Following section 11: the lifecycle (connecting, connected, subscribed, device added, device
reachable or unreachable, stopping) at `info`; a lost connection at `warn` once, with the delay
before the next attempt, and the following attempts at `debug` (a TLS failure at `warn` at every
attempt); raw traffic at `debug` with the
prefixes `mqtt >` (published) and `mqtt <` (received), a received payload shown whole up to
2048 bytes and cut after that with its length named; every value a mapping reads from a
received payload at `debug`, as `<device>: part <n> <item> = <value> from <topic>`, so that the
values stay visible in a long state message; a value the bridge refuses at `warn`; a
payload the mapping cannot read at `debug`, and so a payload on an availability topic that its
payload map does not list, an action value that no events table of its device lists (once per
value and device) and a retained action.

`subscribed to <n> topics` is logged when the broker has answered, and counts what it granted.
Topics its access rules refuse are named in one `warn` line per connection (a few of them, then
how many more); the count line then also says how many were refused. The adapter goes on with what
was granted and asks again at the next connection only. A broker that accepts a subscription and
only withholds the messages cannot be noticed: Mosquitto does so with an `acl_file` (seen with
2.0.23), so check the rules there when a device stays unreachable. The import of Zigbee2MQTT's device list fails when
the broker refuses the list's topic; without the bridge information it goes on, with a warning.

A device the engine refuses at start (no endpoint capacity left, a duplicate key) is logged at
`warn` with its key and the reason, left out, and does not stop the others; the instance reports
`degraded: devices not added: <keys>`. If none of the configured devices can be added, the
instance fails with a configuration error and is not restarted. A device that cannot be added
when the devices [change while the instance runs](#26-devices-that-change-while-the-instance-runs)
is reported the same way; the instance keeps running, also when it then serves no device.

The [state queries](#asking-for-the-state-query) are logged like every publish at `debug`, and
with one line at `info` when the devices that were to be asked have all been asked (`asked <n>
device(s) for their state`). That the instance stops asking, because its connection was lost
right after its queries twice in a row, is logged once at `warn`.

A change of the devices is logged at `info` with the number of added, changed and removed
devices, followed by a line per device and by the number of topics that the broker granted;
unsubscribed topics are logged at `debug`.

A [confirmed command](#confirmed-commands-confirm_commands) that fails (no echo within the
response timeout, an unreachable device, a `set` that could not be published) is logged with one
line at `info` that names the device and nothing of the command.

For the [nodes of the controller](#6-the-devices-of-the-controller): a `set` that is not
carried out, a retained one included, at `warn` with its topic and the reason; a leftover item
that is deleted at `info` with its topic; everything that is published at `debug`. No value of a
node is logged above `debug`. An installation of a [firmware update](#64-firmware-updates)
counts as such a `set`: refused at once or failed at its end, it is one line at `warn`.

## 5. Importing the devices of Zigbee2MQTT

[Zigbee2MQTT](https://www.zigbee2mqtt.io/) does not follow mqtt-smarthome: it publishes one JSON
object per device on `<base>/<friendly name>` and takes commands on `<base>/<friendly name>/set`.
The mapping of section 2 can express that, and

```sh
matter-rs --config config.toml mqtt import-z2m [--base-topic zigbee2mqtt] [--output devices.toml] [--layout split]
```

writes it for every device: it connects to the broker of the configured MQTT adapter (same URL,
credentials and TLS settings; client id `<client_id>-import`, no last will), reads the device
list Zigbee2MQTT retains on `<base>/bridge/devices` (and, to learn whether its
[availability feature](#53-what-to-know-before-bridging-the-imported-devices) is on, the bridge
information on `<base>/bridge/info`), and writes one `[devices.<id>]` table per device into a
[devices file](config.md#the-devices-file), with the topics on which Zigbee2MQTT reports
availability and the message that asks it for the device's state. The command belongs to the Cargo
feature `z2m-import` of the binary, which is on by default; a build without it answers the
command with exit code 2 and the name of the feature. Reading a devices file needs no feature.

| Option | Default | Meaning |
|---|---|---|
| `--base-topic <topic>` | `zigbee2mqtt` | The base topic of Zigbee2MQTT. One topic level. |
| `--output <path>` | the `devices_file` of the configuration, else `devices.toml` next to the configuration file | The file to write, or to append to. |
| `--adapter <id>` | the only MQTT adapter | The adapter whose broker Zigbee2MQTT is on, when the configuration has several. |
| `--timeout <seconds>` | `10` | How long to wait for the device list. |
| `--layout <layout>` | `composed` | How controllers see the devices with several parts (a double switch, a remote with several buttons) that the import adds: `composed` writes no `layout` key, `split` writes `layout = "split"` into their tables, so that every part is a device of its own, named after the device and the part's label. Devices with one part get no `layout`. Tables already in the file keep theirs: the import never changes them. A table with several parts whose layout (no `layout` key means `composed`) differs from `--layout` is named in the report as a note; the exit code stays. |

The report goes to standard output: the devices added, those left as they are, and those not
imported with the reason. When the configuration does not include the written file yet, the
report says which `devices_file` line to add. Exit code 0 means the import ran, also when some
devices could not be mapped; 1 means it failed (invalid configuration, broker not reachable, no
device list on the topic within the timeout, a file that cannot be read or appended to), and
then nothing is written.

### 5.1 What is mapped

A device is mapped from the `exposes` of its definition, and only from what they state. Nothing
is guessed: an expose that lacks a value the mapping needs (a range, the `ON` and `OFF` payloads,
the access bits for state and set) is left out, and the comment above the table says so.

| Expose in Zigbee2MQTT | Device kind | Mapping |
|---|---|---|
| `light` with `state` | `on-off-light` | `on-off` from `/state`, its on and off payloads mapped to `true` and `false` |
| … and `brightness` | `dimmable-light` | `level` from `/brightness`; `scale` only when its range is not 0…254 |
| … and `color_temp` | `color-temperature-light` | `color-temperature` from `/color_temp` (mireds), the range as the fixed minimum and maximum |
| … and `color_xy`, `color_hs`, or both | `extended-color-light` | `color-x`, `color-y` from `/color/x`, `/color/y` (`factor = 65536`); `hue`, `saturation` from `/color/hue`, `/color/saturation` (`scale = [0, 360]`, `[0, 100]`) |
| `switch` with `state` | `on-off-plug-in-unit` | `on-off` as for a light; not for the [relay of a room thermostat](#the-relay-of-a-room-thermostat) |
| binary `contact` | `contact-sensor` | `state` from `/contact` (true is closed) |
| binary `occupancy` or `presence` | `occupancy-sensor` | `occupancy` from the property |
| numeric `temperature` in `°C` | `temperature-sensor` | `factor = 100` |
| numeric `humidity` in `%` | `humidity-sensor` | `factor = 100` |
| numeric `pressure` in `hPa` or `kPa` | `pressure-sensor` | as it is, or `factor = 10` |
| numeric `illuminance_raw` | `light-sensor` | as it is: the value is already the logarithmic one Matter uses |
| enum `action` | one `generic-switch` per button | an `events` table per button that reads `/action`, see [Buttons and remotes](#buttons-and-remotes) |
| `cover` with `state` | `window-covering` | `command` to `/state` with the values `OPEN`, `CLOSE` and `STOP`; see [Covers](#covers) |
| … and `position` | the same, position aware | `position` from `/position`, `scale` from its range, `invert = true` unless `invert_cover` is set |
| … and `tilt` | the same, with tilt | `tilt` from `/tilt`, as `position` |
| … and an enum `motor_state` or `moving` beside it | the same, reporting its movement | `moving` from its property, with a `map` of its words; see [Covers](#covers) |
| `climate` with `local_temperature` and a setpoint | `thermostat` | `local-temperature` and the setpoints with `factor = 100`, the limits as fixed values from the exposed ranges, `system-mode` and `running-state` with a `map` of the values the exposes list; see [Climates](#climates) |

A colour light without a colour temperature becomes a `dimmable-light`, because an
`extended-color-light` requires the colour temperature. A device with several mapped exposes (a
sensor for temperature and humidity, a double switch with `state_l1` and `state_l2`) becomes one
device with `parts`, labelled by the endpoint where the exposes name one (`left`, `l1`).

#### Buttons and remotes

Zigbee2MQTT exposes everything a button or remote can report as the values of one enum,
`action`, and publishes the value in the device's state message when it happens. The import
makes **one `generic-switch` part per button** from the values the expose lists, each with the
[events table](#27-buttons-actions-become-switch-events) of its button:

| Action value | Becomes |
|---|---|
| a gesture, alone or with the button's name before or after it, joined by `_`: `single`, `1_single`, `left_hold`, `button_2_double`, `single_left`, `left_press`, `arrow_left_click`, `press_released_left` | an event of the button it names; all gestures of one button are one part, labelled with the button's name (`1`, `left`, `button_2`), or `button` when the values name none |
| a dimmer value: `<stem>_move_up`, `<stem>_move_down`, `<stem>_stop` (`brightness_move_up`, `color_temperature_stop`) | no part of its own: the long press and the long release of the up or down button it belongs to, see [Dimmer values](#dimmer-values) |
| anything else, as remotes that send commands list it: `on`, `off`, `arrow_left_click` | a part of its own, labelled with the value, that reports a single `press` |

| Gesture | Event |
|---|---|
| `single`, `press`, `click` | `press` |
| `press_release`, `press_released` (a short press reported when the button is released) | `press` |
| `double`, `triple`, `quadruple` | `multi-press-2`, `multi-press-3`, `multi-press-4` |
| `hold`, `long` | `long-press` |
| `release`, `long_release`, `hold_release`, `hold_released`, `longpress_release` | `long-release` |
| `longpress` (as `hold` and `long`) | `long-press` |
| `release` of a button that also has `long_release`, `hold_release`, `hold_released` or `longpress_release` | `press` |

A device that reports a short press only as its release (`button_1_release` next to
`button_1_longpress` and `button_1_longpress_release`) is one part per button: its plain `release`
is the end of a short press and becomes `press`, so a controller sees `InitialPress` and
`ShortRelease`, while `longpress` is the long press and `longpress_release` ends it. Where a
button has a release but no release of its own for the long press, the `release` ends the long
press as before.

Each part states the Switch features of its own gestures (see the table of features in
[Buttons](#27-buttons-actions-become-switch-events)): a command reports a single press only,
and a button without `double` does not count presses.

##### Dimmer values

Remotes with a dimmer report holding a button as `<stem>_move_up` or `<stem>_move_down` and
letting go as `<stem>_stop` (`brightness_`, `color_temperature_` and the like), and one stop for
both directions. These are not buttons of their own: a movement is the **long press**
(`InitialPress`, `LongPress`) of the button it belongs to, a stop its **long release**
(`LongRelease`). The button is found by the stem and by its label, and the first rule that
finds buttons decides, if it finds exactly one:

1. the label starts with `<stem>_up` or `<stem>_down` (`brightness_up_click` for
   `brightness_move_up`);
2. the label is an up word (`up`, `on`, `plus`, `increase`, `brighter`) for `_move_up`, or a
   down word (`down`, `off`, `minus`, `decrease`, `dimmer`) for `_move_down`;
3. the label has such a word among its words, split at `_`, `-` and spaces (`arrow_up_click`).

A button that already has a long press of its own (`up_hold`) is never the target. A stop goes
into the table of every button that got a movement of its stem, so the one stop value is in both
the up and the down table: the button that is held reports `LongRelease` and the other, not
being held, reports nothing. Stems are kept apart: `brightness_stop` does not release a
`color_temperature_` movement.

Left out, and named in the comment as dimmer values that belong to no button: a movement for
which no or several buttons fit, a movement without a direction (`hue_move`), and a stop whose
stem has no movement on a button. Steps (`brightness_step_up`) and a bare `stop` are not dimmer
values here and stay commands. The rules read the labels only; rename the buttons or edit the
table where a remote is known better.

The parts are in the order in which the values name their buttons. The comment above the
table and the report list the grouping, for example
`generic-switch "1" (1_single, 1_double) + generic-switch "2" (2_single, 2_double)`.

Left out, and named in the comment: the value `none` (the source's "no action", never a button), a release of a button that lists no `hold` or `long` (it
could never be reported), and a value with a control character or surrounding whitespace. A
value that is listed twice (values are matched case-insensitively) is taken once. An `action`
expose without values, or with more buttons than the 64 parts a device may have, is not
imported, with the reason in the report. A label longer than 32 bytes is cut; the action value
in the table stays whole.

The grouping follows the names only. A command and a button of the same name stay two parts
(`on` and `on_hold`), and whether `arrow_left_click` and `arrow_left_hold` are one key is not
derived; merge or rename parts in the file where the remote is known better.

#### Covers

A `cover` expose becomes a [`window-covering`](#28-window-coverings). Its `state` feature carries
the commands: the mapping publishes `{"state": "OPEN"}`, `CLOSE` and `STOP` with the values the
expose lists. `state` is not read, because it says open or closed, not where. A cover whose
`state` cannot be set, or does not list `OPEN` and `CLOSE`, is not imported; one without `STOP`
is, with a note that a stop from a controller is not sent on.

`position` and `tilt` are mapped only where the cover exposes them, readable and settable and
with a value range, so a cover without a position becomes a covering that opens, closes and
stops. One that is left out is named in the comment with its reason.

**Direction.** Zigbee2MQTT counts 100 as open and 0 as closed, the reverse of Matter, unless
the device option `invert_cover` is set. The option is not part of the device list; it is in
the retained `<base>/bridge/info`, under `config.devices.<IEEE address>`, with a default for
all devices under `config.device_options`. Zigbee2MQTT writes only options that were set, so a
device that is listed there without the option has the default.

| `invert_cover` of the device | The import writes | The comment above the table says |
|---|---|---|
| not set, or `false` | `invert = true` on `position` and `tilt` | that the option is not set and 100 is open |
| `true` | no `invert` | that the option is set and 0 is open |
| not known: no bridge information, the device is not listed in it, or the option is no boolean | `invert = true`, the default of Zigbee2MQTT | that the option could not be read, the default is assumed, and what to change when the covering runs the wrong way |

The direction is the one thing of this mapping that cannot be seen in the device list, so the
comment always names what was assumed.

**Movement.** Whether a cover moves is not part of the `cover` expose. Devices that report it
expose an enum beside it: `motor_state` (`stopped`, `opening`, `closing`, as the Bosch
BMCT-SLZ in shutter mode) or `moving` (`UP`, `DOWN`, `STOP`). The import maps it as the
covering's `moving` item when it is published and on the cover's endpoint, so that the source
owns the movement ([Window coverings](#28-window-coverings)). Its words are read without
regard to case: `opening` and `up` open, `closing` and `down` close, `stopped`, `stop` and
`idle` stand still. All three movements need a word, or the enum is not mapped and the comment
says why; a further word (`unknown`) is left out of the `map` and named in the comment, and a
report of it is refused.

```toml
[devices.z2m-0x0000000000000b09.mapping.items.moving]
status = "zigbee2mqtt/Study shutter"
path = "/motor_state"
map = { "closing" = "closing", "opening" = "opening", "stopped" = "stopped" }
```

#### Climates

A `climate` expose becomes a `thermostat` ([Thermostats](#29-thermostats)) when it has a
`local_temperature` that is published and at least one setpoint that can be mapped:

| In the `climate` expose | Becomes |
|---|---|
| `occupied_heating_setpoint`, or `current_heating_setpoint` as many radiator valves name it | `heating-setpoint`, and its range as `heating-setpoint-min` and `-max` |
| `occupied_cooling_setpoint` | `cooling-setpoint` with its limits |
| `system_mode` with `off`, `heat`, `cool` | `system-mode` with a `map` of those the setpoints allow |
| `system_mode` with `auto`, both setpoints, and a numeric `min_setpoint_deadband` among the device's exposes | the mode `auto`, and `dead-band` from `/min_setpoint_deadband` (`factor = 10`) |
| `running_state` with `idle`, `heat`, `cool` | `running-state` |

A setpoint is mapped when it is published, can be set, is in `°C` and has a range; the limits
are that range and nothing else. What does not fit is left out and named in the comment above
the table:

- **`auto` on a device with one setpoint** is not Matter's auto mode, which switches between
  heating and cooling; on a radiator valve the word usually means that the valve follows its
  schedule. It is not mapped.
- **`auto` without a `min_setpoint_deadband`** is not mapped either: the distance between the
  setpoints would have to be invented. Add `dead-band` and the word by hand where it is known.
- **Other system modes** (`dry`, `fan_only`, `emergency_heating`, …) and other running states
  are not mapped. While the device is in one of them, the thermostat shows the last mode that
  is mapped.
- **No `system_mode` that can be mapped:** a device with one setpoint is imported with a fixed
  mode (`system-mode = { value = "heat" }`), which a controller cannot switch; a device that
  heats and cools is not imported, because nothing says which of the two it does.
- Everything else of the expose (`pi_heating_demand`, `local_temperature_calibration`, presets,
  schedules) is listed as not mapped.

A `climate` without a `local_temperature` or without a setpoint that can be mapped is not
imported, with that reason in the report.

##### The relay of a room thermostat

A room thermostat exposes its heating relay as a `switch` beside its `climate` (the
[Bosch BTH-RM230Z](https://www.zigbee2mqtt.io/devices/BTH-RM230Z.html), for example, unless its
option `expose_relay` is off). The thermostat drives that relay itself, so a device that becomes
a thermostat and exposes exactly one `switch` without an endpoint gets **no plug-in unit** for
it. The import decides this by what is exposed, not by model: several switches and a `switch` of
an endpoint (`l1`, `left`) are outputs of their own and are mapped as usual, as is the `switch`
beside a `climate` that cannot be mapped.

The relay is named as not mapped in the comment above the table and in the report, each with the
line that adds it by hand: give the table a part of kind `on-off-plug-in-unit` in `parts` (a table
with `kind` gets `parts` instead, and its items go into a `[[devices.<id>.mapping.parts]]`
block) and put the line into a block of its own for that part:

```toml
[[devices.z2m-0x0000000000000d01.mapping.parts]]
items.on-off = { status = "zigbee2mqtt/Room thermostat", set = "zigbee2mqtt/Room thermostat/set", path = "/state", map = { "OFF" = false, "ON" = true } }
```

A table that is in the file already is not changed, as always. One that still has the plug-in
unit is reported as different, and one without it matches.

Every table also gets the [availability topics](#availability-topics) of Zigbee2MQTT:

| Key | Topic | Payloads | Written |
|---|---|---|---|
| `source_availability` | `<base>/bridge/state` | `online` and `offline`, plain or as `{"state": "online"}` | always |
| `availability` | `<base>/<friendly name>/availability` | the same | unless the availability feature of Zigbee2MQTT is known to be off ([5.3](#53-what-to-know-before-bridging-the-imported-devices)) |

Zigbee2MQTT publishes the plain or the JSON form depending on its version and settings, and
the device list does not say which; the written mapping (`path = "/state"` with
`map = { offline = false, online = true }`) reads both.

Not imported, each with its reason in the report:

- exposes without a device kind yet: `lock`, `fan`;
- a `climate` that reports no local temperature or has no setpoint that can be mapped
  ([Climates](#climates));
- `illuminance` in lux: Matter wants the logarithmic value and no transform computes a
  logarithm; `illuminance_raw` is mapped where the device exposes it;
- numeric exposes in a unit the import does not convert (`°F`, for instance);
- configuration and diagnostic exposes (`linkquality`, `battery`, `power_on_behavior`, …), which
  are listed in the table's comment as not mapped;
- the coordinator, disabled devices, devices without a definition (unsupported, or not
  interviewed yet), and devices whose friendly name cannot be a topic (`+`, `#`, an empty
  level).

### 5.2 Ids, names and a later import

The id of a table is `z2m-` followed by the IEEE address (`z2m-0x00124b0012345678`), and
`mapping.source` is `<base>/<IEEE address>`. Both stay the same when the device is renamed in
Zigbee2MQTT, so a rename never makes a second device for the controllers. The topics in the
table do carry the friendly name, because that is where Zigbee2MQTT publishes; `name` is the
friendly name, cut to the 32 bytes Matter allows.

The file is the owner's after the first import. A later import

- appends the tables of devices the file (and the main file) does not have yet;
- never changes, reorders or removes anything that is there: comments, formatting, edited and
  deleted keys stay byte for byte;
- only reports devices that are in the file but gone from Zigbee2MQTT, and tables that differ
  from what Zigbee2MQTT exposes now (another kind, other attributes, other action values of a
  button, another topic after a rename). To take the new mapping, delete the table and import
  again; to follow a rename, edit the topics, the one in `availability` included;
- only reports tables whose mapping has no `query` although the import would write one now
  (tables of an import before the key existed, or edited since), each with the line to add.
  Such a device works as before and learns its state from the device's next report;
- only reports tables whose mapping has no `source_availability` or no `availability` (tables
  of an import before these keys existed, or edited since), with the lines to add. Such a
  device keeps following `<base>/connected`, or is not checked per device. When Zigbee2MQTT's
  availability feature is known to be off, a missing `availability` is not reported. The
  setting of one run never changes a table that is already there.

A file the import cannot append to safely (invalid TOML, `devices` that is not a table of
tables) is refused and left alone.

### 5.3 What to know before bridging the imported devices

- **Reachability.** An imported device is reachable while Zigbee2MQTT says `online` on
  `<base>/bridge/state` and, when its table has `availability`, on
  `<base>/<friendly name>/availability` ([Reachability](#24-reachability)). Zigbee2MQTT
  publishes the per-device topic **only with its availability feature switched on** (off by
  default), so the import reads the retained `<base>/bridge/info` and decides:

  | Zigbee2MQTT says | The import writes | The report and the file header |
  |---|---|---|
  | availability **on** | both `source_availability` and `availability` | says that the feature is on |
  | availability **off** | `source_availability` only | says that the feature is off and why there is no `availability` line |
  | **nothing usable**: no `bridge/info` within the import timeout (`--timeout`, at least 1.5 s after the device list), or no recognisable setting in it | both, as for on | a `warning:` that the devices stay unreachable if the feature is off, and what to do: switch it on or remove the `availability` lines |

  The setting is never guessed, and a missing `bridge/info` does not fail the import. The
  information carries the Zigbee2MQTT configuration (without the network key) as `config`, and
  the setting is read from `config.availability`: an object with `enabled` (current), or a
  plain boolean (older versions); only when that key is absent, from the oldest form
  `config.advanced.availability_timeout` (seconds, `0` is off). Anything else, such as an object
  without `enabled`, is "nothing usable". Zigbee2MQTT can also switch the feature on for single
  devices; the import goes by the global setting only. A device Zigbee2MQTT has not judged yet
  has no retained availability and is unreachable until it has.
  The topics and settings are described in the Zigbee2MQTT documentation on
  [device availability](https://www.zigbee2mqtt.io/guide/configuration/device-availability.html)
  and [MQTT topics](https://www.zigbee2mqtt.io/guide/usage/mqtt_topics_and_messages.html).
- **The state after a start.** Zigbee2MQTT does not retain the state of its devices unless
  `retain` is set for them, so a bridge that has just started hears nothing until a device
  reports again. The import therefore writes a [`query`](#asking-for-the-state-query) for
  every device with a mapped value Zigbee2MQTT can read: a message on
  `<base>/<friendly name>/get` whose payload names the keys of those values, each with an
  empty value, as `{"state":""}` for a plug or `{"brightness":"","color_temp":"","state":""}`
  for a light. Which values can be read is what the exposes say (access bit 4, "get"); the two
  colour coordinates are asked for by their common key `color`. A device none of whose mapped
  values can be read, which is most battery sensors and every button, gets no `query`: a
  sensor is reachable with a null value until it reports, a contact or motion sensor with the
  value the bridge [remembers](#values-that-are-not-known-yet), and one that was never seen
  once it has reported. The broker must let the bridge's user publish on `<base>/+/get`; a
  broker that only allows `<base>/+/set` drops the queries, and the devices are known as
  without them. After a rename in Zigbee2MQTT the topic of the `query` is to be edited like
  the other topics of the table.
- **Buttons.** Zigbee2MQTT publishes an action in the state message of the moment and does not
  keep `action` in the device state it publishes again with later values; some versions and
  settings follow the action with a message that clears it to an empty string. Both fit the
  [rules for events](#27-buttons-actions-become-switch-events): every message with an action
  is one press, the cleared one is none. A device whose messages Zigbee2MQTT retains (`retain`
  in its device options) delivers its last action again with every subscription; the bridge
  ignores it.
- **Covers.** Check the direction once after the import: open the covering from a controller
  and see that it opens. The comment above the table says which direction the import assumed
  and what to change ([Covers](#covers)). Zigbee2MQTT publishes the position when the device
  reports it, which for many motors is only at the end of a movement and for others once a
  second on the way. Without a `motor_state` or `moving` expose the bridge derives the
  movement: it shows the covering as moving until a position arrives at the target, or until
  its travel timeout of 120 s after the last report has passed
  ([Window coverings](#28-window-coverings)).
- **Thermostats.** Zigbee2MQTT takes and publishes temperatures in degrees; the bridge accepts
  a setpoint in hundredths of a degree, so a controller may write a value the device rounds to
  its own step. The device's next state message is what the bridge serves. A thermostat with
  the auto mode is unreachable until Zigbee2MQTT has published its `min_setpoint_deadband`
  ([Climates](#climates)).
- **`set_json` stays off.** Zigbee2MQTT takes `{"state": "ON"}`; with `set_json = true` on the
  adapter the command would be wrapped in `{"val": …}` and ignored. The import warns when the
  adapter has it on.
- **Colour commands.** A command that sets x and y arrives at Zigbee2MQTT as two messages
  (`{"color": {"x": …}}`, then `{"color": {"y": …}}`), one per attribute. Devices that need both
  in one message follow the hue and saturation or the colour temperature commands instead.
- **Base topic.** The import expects the base topic to be one topic level, because the source of
  a mapping is two levels.

## 6. The devices of the controller

In [controller mode](controller.md) the instance also shows every device the controller
commissioned (a "node") below its own name. Nothing is configured per node in the configuration
file: the topic names are fixed, and what is shown is a setting of the node itself
([Showing nodes to the outside](controller.md#showing-nodes-to-the-outside)): its name in the
topics, whether it is mirrored at all, and whether it takes `set` messages. The adapter table has
one switch for all of them, `mirror_nodes` (on by default); in bridge mode it has no effect.

| Topic | Retained | Payload | Meaning |
|---|---|---|---|
| `<name>/status/nodes/<node>/reachable` | yes | status object with a boolean | Whether the device answers the controller |
| `<name>/status/nodes/<node>/<endpoint>/<item>` | yes | status object with the item's value | A value of a part of the device, as the device reported it |
| `<name>/status/nodes/<node>/<endpoint>/<reading>` | yes | status object with an integer or `null` | What the endpoint measures of its electricity: `power`, `voltage`, `current`, `energy_imported`, `energy_exported`; see [Power and energy](#61-power-and-energy) |
| `<name>/status/nodes/<node>/<endpoint>/action` | **no** | status object with a word | What a button did: `press`, `multi-press-<n>`, `long-press`, `long-release` |
| `<name>/status/nodes/<node>/update` | yes | status object with a structure | What firmware the device runs, what was found for it, and what became of the last update; see [Firmware updates](#64-firmware-updates) |
| `<name>/set/nodes/<node>/<endpoint>/<item>` | – | the value, plain or `{ "val": ... }` | Asks the device for that value |
| `<name>/set/nodes/<node>/update` | – | the number of a version, plain or `{ "val": ... }` | Installs that version, if it is the one that was found for the device |

- `<node>` is the node's topic name: one topic level, made from the node's label when it is
  commissioned (`Hall lamp` becomes `hall_lamp`, with the node id appended when another node has that name; `node-<id>` without a label), or given by the
  operator. It stays when the label changes; only the operator changes it.
- `<endpoint>` is the number of the endpoint on the device. The level is always there, also
  for a device with one part.
- `<item>` and its payload are those of [section 2.1](#21-attributes-and-their-default-items)
  for the kind of the part, with their default names, types and units and without transforms:
  a temperature is hundredths of a degree here too. A part has the items its device serves; the
  limits of a colour temperature and of a setpoint and the `name` are not among them.
  `moving`, `running_state` and `occupancy` are published as their words and as a boolean, not
  as the bitmaps of the clusters. A `system_mode` the device reports that is none of the four
  words is published as `null`.
- A part is an endpoint of the device whose device type is one of the [device
  kinds](config.md#devicesid); other endpoints have no items, and `matter-rs nodes expose`
  lists them with the reason. The one exception is an endpoint that measures electricity:
  its readings are published whether it is a part or not
  ([Power and energy](#61-power-and-energy)).

**Values.** An item is published when the device reports it: a null it reports is `null`, and an
attribute it never reported has no topic. `ts` is the moment the instance took the value, `lc`
the moment it last changed; an unchanged report is not published again. After a start of the
service every node is published at once with what was known last and `reachable` `false`, with
the time of the start; the values follow when the device answers. `reachable` turns `false`
when the device stops answering; its last values stay on the broker.

**`set`.** A `set` message carries a value of the item's type, plain or as `{ "val": ... }`. The
sets of one node are carried out in the order they arrive, one at a time; a node that does not
answer delays no other, and when more than 16 wait for a node the next is refused. A `set` is
**never echoed**: the status changes when the device reports the new value, and not at all when
the device refuses. A `set` that is not carried out is logged at `warn` with its topic and the
reason, never with its payload: a payload that is no value of the item (a number outside the
item's range is refused, not clamped), an item the part does not have or that only reports
(`moving`, a sensor's value), an unknown node or endpoint, a node whose `set` is switched off, a
device that does not answer or that refuses. A **retained** `set` is ignored with a warning that
names the topic and not the payload; a `set` message must not be retained (section 3.3). The
`command` of a window covering takes `open`, `close` and `stop` as in
[section 2.8](#28-window-coverings).

**A `level` set and on/off.** A `set` of `level` is sent to the device as Matter's
`MoveToLevelWithOnOff`: a light that is off switches on with that level, and one that is on only
changes its level. The same command has the device switch off at its minimum level (`1` for a
light, or the higher minimum the device itself has): setting `level` to that leaves the light
off, or switches it off. A `set` of `color_temperature`, `hue`, `saturation`, `color_x` or `color_y` does
not switch a light on; a light that is off ignores it unless its own options say otherwise.
This is about `set` messages only: a command that another ecosystem sends to a part that is
bridged on reaches the device as it was sent.

**Clean-up.** The retained items of a node are deleted (an empty retained message) when the node
is removed, when its topic name changes and when it is no longer mirrored. What an earlier run
left is deleted too: at every connect, once the controller has loaded its nodes, the instance
subscribes to `<name>/status/nodes/#` for ten seconds and deletes every retained message whose
topic is none of its nodes'. So a node that was removed while the broker was away or the
service was stopped leaves nothing behind. Nothing outside `<name>/status/nodes/` is touched,
apart from the instance's own discovery messages (below), and nothing is deleted before the
nodes are loaded. With `mirror_nodes = false` no node is shown and what is there is deleted.

`<name>/info` says nothing about the nodes.

### 6.1 Power and energy

A device that measures the electricity flowing through it (a plug with a meter, say) serves
Matter's Electrical Power Measurement cluster, its Electrical Energy Measurement cluster, or
both. What it reports there is published as readings:

| Item | Unit | From | Meaning |
|---|---|---|---|
| `power` | mW | `ActivePower` | The active power of the moment; negative when power flows out |
| `voltage` | mV | `Voltage` | The voltage of the moment |
| `current` | mA | `ActiveCurrent` | The active current of the moment; negative when it flows out |
| `energy_imported` | mWh | `Energy` of `CumulativeEnergyImported` | The energy taken in since the device began to count |
| `energy_exported` | mWh | `Energy` of `CumulativeEnergyExported` | The energy given out since the device began to count |

```
matter/status/nodes/desk_plug/1/power            {"val":61250,"ts":1798365600000,"lc":1798365600000}
matter/status/nodes/desk_plug/1/voltage          {"val":231400,"ts":1798365600000,"lc":1798365600000}
matter/status/nodes/desk_plug/1/current          {"val":265,"ts":1798365600000,"lc":1798365600000}
matter/status/nodes/desk_plug/1/energy_imported  {"val":18250000,"ts":1798365600000,"lc":1798365600000}
```

- **Where they appear.** A reading is published below the endpoint that serves the cluster,
  with that endpoint's number. For a plug that measures on its own endpoint that is the
  endpoint of the plug, beside its `on_off`. A device that keeps its meter on an endpoint of
  its own (the electrical sensor device type) has the readings below that endpoint, which
  then has no other item and is still listed by `matter-rs nodes expose` as no part. Which
  endpoint a meter belongs to is not worked out: the readings are where the device has them.
- **What is published.** Only what the device reports. A reading the device does not serve
  has no topic; one it serves and has not reported yet has none either; a null (the device
  cannot measure right now) is `null`. Nothing stands in for a missing reading: no zero, no
  power worked out from voltage and current. A reading the device reports as something that
  is no number of 64 bits is ignored, as if it had not been reported, and its topic is deleted
  if it had one. The other attributes of the two clusters (reactive and apparent values, RMS
  values, frequency, the periodic energies, accuracy) are not published.
- **Units.** Those of the clusters, thousandths of the usual ones, like every other item
  keeps the unit of its cluster: `61250` is 61.25 W, `18250000` is 18.25 kWh.
- **Large numbers.** A reading is a signed 64-bit integer and is always written as a JSON
  integer with every digit: no fraction, no exponent, never rounded and never a string. A
  reader that keeps JSON numbers as doubles (JavaScript, and most tools built on it) holds
  them exactly up to 2^53 = 9 007 199 254 740 992, which is 9 billion kWh of energy and
  9 billion kW of power; beyond that such a reader rounds to the nearest double, an error
  of at most one part in 2^53. The clusters allow up to 2^62, so a reader that needs
  the last digit there must read the number as an integer. The same holds for `ts` and `lc`,
  which are integers of milliseconds and far below 2^53.
- **How often.** A reading is published when the device reports a value that differs from
  the last one, and not otherwise: the rate is that of the device's own reports, which
  Matter lets a device thin out for these attributes. The instance neither polls nor
  repeats, so a steady load is silent. `ts` and `lc` are as for every item of a node.
- **Retained.** A reading is state like a temperature and is retained (section 3.2): a
  reader that connects later gets the last value, and the node's `reachable` says whether
  the device still answers.
- **Read-only.** A reading has no `set` topic; a `set` on it is refused like one on an item
  the part does not have.
- **Earlier devices.** Nothing has to be commissioned again: the controller has kept these
  attributes of every node since it was commissioned, so the readings appear at the first
  start of a version that publishes them, with the last value known.

### 6.2 Home Assistant discovery

With `ha_discovery = true` in the adapter table the instance announces every mirrored node to
Home Assistant: one retained [device discovery
message](https://www.home-assistant.io/integrations/mqtt/#device-discovery-payload) per node on
`<ha_prefix>/device/matter-rs_<name>_node_<node id>/config` (`ha_prefix` is `homeassistant` by
default; characters of `<name>` other than letters, digits, `-` and `_` become `_`). The id
follows the node, not its topic name: renaming a node updates the message in place.

Because of that replacement two instance names such as `a.b` and `a_b` give the same ids, and
on one broker with one `ha_prefix` the two instances would overwrite and delete each other's
messages. A configuration with two `mqtt` adapters on the same broker (host and port of
`url`) with the same `ha_prefix` and names that give the same id is refused when at least one
of them has `ha_discovery = true`. One side is enough, because an instance with
`ha_discovery = false` still deletes the retained messages below `ha_prefix` that carry its
own ids (see below), and so the other's. The broker is compared as it is written: two different host names or addresses of one
broker are not recognised.

| Kind of the part | Component | What it carries |
|---|---|---|
| the four lights | `light` | on/off; brightness (1 to 254) and colour temperature (mireds) where the part has them |
| `on-off-plug-in-unit` | `switch` | on/off |
| `contact-sensor` | `binary_sensor`, class `opening` | open when the contact is not closed |
| `occupancy-sensor` | `binary_sensor`, class `occupancy` | |
| `temperature-sensor`, `humidity-sensor` | `sensor` | °C and % |
| `pressure-sensor` | `sensor` | hPa |
| `light-sensor` | `sensor` | lux |
| `window-covering` | `cover` | open, close, stop; position and tilt in percent, where 100 is open |
| `thermostat` | `climate` | the modes the part has, setpoints and temperature in °C, what it does right now |
| `generic-switch` | device triggers | one per action the part can report |

An endpoint that measures electricity adds one `sensor` per reading it serves, beside the
entity of the part when it is one:

| Reading | Device class | State class | Unit, converted in the template |
|---|---|---|---|
| `power` | `power` | `measurement` | W |
| `voltage` | `voltage` | `measurement` | V |
| `current` | `current` | `measurement` | A |
| `energy_imported`, `energy_exported` | `energy` | `total_increasing` | kWh |

A device that takes updates over Matter adds one `update` entity named `Firmware` (class
`firmware`, id `<device id>_update`), described in [Firmware updates](#64-firmware-updates).
Home Assistant shows it under "Configuration" on the device's page; one that an earlier version
announced moves there when Home Assistant is started again.

The sensors are named `Power`, `Voltage`, `Current`, `Energy` and `Energy exported`, after
the label of the endpoint where it has one. Their ids are
`<device id>_e<endpoint>_<reading>`. The entities a node had before it was announced with
readings keep their ids: a plug stays the same switch. An energy is announced as
`total_increasing` because the count only grows until the device resets it, which Home
Assistant then takes as a new start.

The topics keep the units of the items; the messages convert them in templates. Every entity
is available when `<name>/connected` is not `0` and the node's `reachable` is `true`; the
firmware entity has a rule of its own. Hue,
saturation and the colour coordinates of a colour light are not announced: Home Assistant
takes a colour as one value on one topic, and the items are separate. A node whose `set` is
switched off is announced like any other; its commands are then refused as described above.

The message of a node is deleted when the node is removed or no longer mirrored. With
`ha_discovery = false` the instance deletes its own messages below `ha_prefix` at the next
connect (the ids that are `matter-rs_<name>_node_` followed by a number, so those of an instance
whose name only begins with `<name>` stay); messages below a prefix that was configured earlier
stay.

### 6.3 Groups

A [group of the controller](controller.md#groups) is several endpoints of its nodes that one
message switches. In a build with the Cargo feature `groups` the instance takes the commands
for a group over MQTT, where the nodes are shown (`mirror_nodes`):

| Topic | Retained | Payload | Meaning |
|---|---|---|---|
| `<name>/set/groups/<group>/on_off` | – | a boolean, plain or `{ "val": ... }` | Switches every member on (`true`) or off (`false`) |
| `<name>/set/groups/<group>/level` | – | a number from 1 to 254, plain or `{ "val": ... }` | Sets the level of every member that has one; a member that is off switches on |
| `<name>/set/groups/<group>/toggle` | – | `true`, plain or `{ "val": true }` | Switches every member to its other state |

- `<group>` is the group's topic name: one topic level, made from the name of the group when it
  is created (`Living room` becomes `living_room`, with the group id appended when another
  group has that name; `group-<id>` when the name gives none), or given by the operator. It
  stays when the group is renamed; only the operator changes it. Groups are created, changed
  and deleted through the command line and the management API, never over MQTT.
- The payloads are read as those of a node's `on_off` and `level` items are: a level is the
  Matter level, a fraction is rounded, and a number outside 1 to 254 is refused, not clamped.
  `toggle` takes `true` only: there is nothing a `false` could ask for.
- `level` is sent as Matter's `MoveToLevelWithOnOff`, as for a single node: a light that is
  off switches on with that level. `on_off` and `toggle` are the commands `On`, `Off` and
  `Toggle` of the On/Off cluster.
- A **retained** `set` is ignored with a warning that names the topic and not the payload.
- A group whose `set` is switched off takes no command over MQTT; the command line and the
  management API still switch it.
- A command that is not carried out is logged at `warn` with its topic and the reason, never
  with its payload: an unknown group, an unknown item, a payload that is no value of the item,
  a group whose `set` is off, a controller that has no network to send on, more than 16
  commands waiting.

**A group has no status topic.** Nobody answers a message for a group: the controller knows
that it sent the message, not what any member did. A group has no state of its own either;
its members may differ, and a member can be switched on its own at any time. What a command
did is seen where it is true, at the members:
`<name>/status/nodes/<node>/<endpoint>/on_off` and `level` change when the devices report.
Whether every member device has the group (and so hears it) is state of the controller, shown
by `matter-rs groups show` and the management API, not on the broker.

### 6.4 Firmware updates

The controller looks for [firmware updates](controller.md#firmware-updates) of its devices. What
it knows about a mirrored node is published on one retained topic, and an update that was found
can be started with one `set`:

| Topic | Retained | Payload |
|---|---|---|
| `<name>/status/nodes/<node>/update` | yes | status object whose `val` is the structure below |
| `<name>/set/nodes/<node>/update` | **no** | the number of the version to install: `6650` or `{ "val": 6650 }`, also as a string of digits |

> **Whoever may write to `<name>/set/nodes/<node>/update` on the broker can start an update that
> was found for the device.** Nobody asks again. To rule it out, switch the node's `set` off
> (`matter-rs nodes expose <node> --set off`), which also stops the other commands over MQTT, or
> allow writing to `<name>/set/nodes/+/update` to nobody in the broker's access rules. What can be
> installed that way is decided by the service alone: only the one version it found itself, from
> the ledger or from the operator's folder.

```
matter/status/nodes/hall_lamp/update  {"val":{
  "installed":{"version":6600,"version_string":"1.8.0"},
  "availability":"available",
  "found":{"version":6650,"version_string":"1.8.5","source":"ledger","size":761856,
           "release_notes":"https://example.org/notes"},
  "newer":null,"error":null,"failure":null,"in_progress":null,"last":null},"ts":1798365600000,"lc":1798365600000}
```

| Member | Meaning |
|---|---|
| `installed` | What the device says it runs: `version`, the number versions are compared by, and `version_string`, the vendor's name for it or `null`. `null` when the device has not said it |
| `availability` | `available` (`found` can be installed), `up-to-date`, `newer-without-file` (`newer` says which version and why it cannot be installed), `no-information` (nobody who was asked knows the product: **not** the same as up to date), `unknown` (the device or a ledger has not answered yet) |
| `found` | The version that can be installed: `version`, `version_string`, `source` (`ledger` or `folder`), `size` in bytes, `release_notes` (an `http` or `https` address, else `null`); or `null` |
| `newer` | `version` and `reason` of a newer version that cannot be installed, or `null` |
| `error` | What went wrong when a ledger was asked last, or `null` |
| `failure` | Why the last update did not succeed, as one line of at most 255 characters to show to people; or `null`. It is there while `last.end` is not `updated`, and gone while another update runs, when `availability` is `up-to-date`, when the device runs that version or a newer one, and when a newer version than the one that failed is found. Addresses, paths and control characters are taken out of it (`[removed]`); `last.message` is the unchanged text |
| `in_progress` | The update that is running: `version`, `source`, `step`, `percent` of the step (`null` when it cannot be told), `started`; or `null` |
| `last` | How the last update of the device ended: `version`, `source`, `from_version`, `started`, `ended`, `end` (`updated`, or a name for why not) and `message`; or `null` |

Times are milliseconds since 1970. A member that has no value is `null`, never left out. A
reader should ignore members it does not know. While an update runs the item changes with every
step and every whole percent. `version_string`, `release_notes`, `reason` and `message` contain
text of the vendor or the ledger: show it as text. Which file of the operator's folder an update
comes from is in the command line and the management API only.

A device that takes no updates over Matter has no such topic, and neither has one whose
structure the controller does not know yet.

**The `set`** goes the same way as `matter-rs nodes update install` and the management API:

- It names the version, and it is refused unless that is the version found for the node at that
  moment. An old message, or an automation that still names the version before, installs nothing.
- It carries nothing else. An address, a path, a file name or a word like `install` is refused
  as a payload that is no version. There is no "install whatever is newest".
- A **retained** message is ignored with a warning like every retained `set`. (A broker marks a
  message as retained only for whoever subscribes later; the instance that is connected when
  it is sent takes it as a live one, and ignores it after the next connect.)
- It follows the node's `set` switch.
- One update runs at a time. A second one is refused, for whatever node; nothing is queued.
- Why an installation was not carried out is logged at `warn` like for every `set` (`the set on
  <topic> was not carried out: <reason>`), a refusal at once and a failure when the update has
  ended. An update that began and failed is in `last` as well.

Looking for updates now and cancelling an update are not possible over MQTT: use the command
line, the management API or the web UI.

**Home Assistant.** With `ha_discovery = true` the message of the node has an [`update`
entity](https://www.home-assistant.io/integrations/update.mqtt/) named `Firmware`, with the
installed and the found version, the progress and the address of the release notes.

- **The button installs what is shown.** Home Assistant sends a fixed text when "Install" is
  pressed (`payload_install`). The instance writes the number of the found version there, and
  publishes the discovery message again whenever another version is found. A dashboard or an
  automation that still has the older message sends the older number, which is refused.
- **There is a button only when there is something to install** and the node takes `set`
  messages. A newer version without a file is shown without one.
- **The entity is unavailable when nobody knows** (`no-information`, `unknown`): Home Assistant
  has only "up to date" and "update available", and the first would be a claim nobody made. It is
  available while the device itself is unreachable, since what was found still holds then.
- Versions are shown as `<version_string> (<version>)`, so that two builds with the same name
  can be told apart.
- "Update all" in Home Assistant starts one update; the others are refused while it runs and
  have to be started afterwards.
- **A failed update is told in the summary of the entity.** [Home Assistant's update
  entity](https://developers.home-assistant.io/docs/core/entity/update/) has no state for it:
  it goes from "installing" back to "update available", and `release_summary` holds `failure`
  of the topic, such as `The update to version 6650 did not succeed: the transfer broke off
  after 4096 of 761856 bytes`. Otherwise the summary is empty. The update can be started
  again from the entity.
- While an update runs Home Assistant refuses a second press itself. When the service is
  restarted meanwhile, the entity is unavailable until it is back and then offers the update
  again (`last` says `interrupted`).

## Deviations from the specification

| Specification | matter-rs | Reason |
|---|---|---|
| Section 7, the maintenance commands (`maintenance/set/loglevel`, `maintenance/set/restart`) | not provided: the instance does not subscribe to them, so it does not log an unknown one either. `info.maintenance` says whether `maintenance/stats` is published | They let anyone on the broker restart the service or change its log level; the service is managed by systemd or a container and its log level by the configuration. |
| Section 7, the fields of `maintenance/stats` | `heapUsed`, `heapTotal` and `eventLoopLag` are absent; `fabrics`, `endpoints`, `nodes`, `adapters` and their companions are added; a value that is not known is left out ([section 1.2](#12-the-statistics-of-the-service)) | The service has no managed heap and no event loop, for which the specification leaves the fields out. The added ones are what is worth watching in a Matter bridge. |
| Section 8, the interface description (Home Assistant MQTT discovery) for the instance's own items | published for `<name>/status/update` only, with `ha_discovery = true`, where the service takes updates of itself; not for the others | An update is something to act on. The bridge's other items (commissioning state, device reachability) are operational state of the bridge, not devices to control; a Home Assistant user controls the bridged devices through Matter itself. |
| Section 3.3, `set` topics on the instance | two, each switched on by itself: `<name>/set/commissioning/window_open` with `commissioning_set = true` in the adapter table, and `<name>/set/update` with `mqtt_start = true` in `[self_update]`; the status items have no `set` otherwise | Opening the commissioning window or starting an update over MQTT is a security surface on a bus that may not be authenticated, so it is the operator's decision. The other items are state of the node that nothing can set. |
| Sections 3.3 and 5.3, a `set` carries a value of the item's type, and a number out of range is clamped | `<name>/set/commissioning/window_open` is a boolean item that also takes a number of seconds (180 to 900) as "open for this long"; a number outside that range (other than `0` and `1`) is refused, not clamped | The duration is a parameter of the request, and a parameter level below the item would make `window_open/duration` look like an item with a status of its own. Clamping would open a window for longer than asked for, or turn a typing mistake into an open window. |
| Section 9, CLI and environment conventions | none | matter-rs is configured by one file by design; the broker URL, credentials, instance name and payload form are keys of the adapter table, not command-line options or environment variables. |
| Section 10, device discovery | none | The broker is named in the configuration; the sources are other adapters. |
| Section 11, journald output format | the service's own | The service logs through its `[log]` section (text, JSON or the journal); the prefixes `mqtt >` and `mqtt <` are followed. |
| Section 3.2, clearing items of a previous run | the `reachable` item of a device that is removed while the instance runs and is connected is deleted; one that is removed while the service is stopped, the instance is restarted or the broker is away stays retained until the broker forgets it | The instance keeps no record of the devices of an earlier run, so it does not know which items of the broker are its own leftovers. |
| Section 5.2, `ts` and `lc` of the sources | ignored | The bridge keeps no timestamps for attribute values. |
| Section 4, a status item says the current state and is retained | the action topic of a `generic-switch` part (`events` in its mapping) is read as a stream of events: every live message is one press, and the retained message is ignored | A press is something that happened, not a state. Replaying the retained message at every subscription would report a press that nobody made, and comparing a message with the one before would lose the second of two equal presses. |
| Section 3.1, `<adapter>/connected` says whether a source is there | a device mapping may name an availability topic with a payload map instead (`source_availability`), and one per device (`availability`); `<adapter>/connected` is then not read for that device | Sources that are not mqtt-smarthome instances publish no `connected` item: Zigbee2MQTT reports `online`/`offline` on `<base>/bridge/state` and on `<base>/<friendly name>/availability`, and without reading them its devices could never be reachable. The default is unchanged: a mapping without these keys follows `connected` as the specification says. |
| Section 3.2, clearing items of a previous run | for the nodes of the controller the instance does clear them: at every connect it reads its own retained items below `<name>/status/nodes/` once and deletes those of nodes it no longer shows | The topic names of the nodes are fixed, so everything below that level is the instance's own; see [section 6](#6-the-devices-of-the-controller). |
| Section 5.2, `ts` is the time of the last message | for the items of a node `ts` is the moment the value was taken and equals `lc`: a report that repeats the value is not published again | The controller keeps values, not the times of reports; a device repeats its values whenever its subscription is renewed, which says nothing about the value. |
| Section 5.3, a number out of range in a `set` is clamped | a `set` for a node is refused when its number is outside the item's range | The value goes to a device as a command; a clamped value would do something nobody asked for. |
| Section 3.3, a `set` is answered by the status | a `set` for a node is never echoed: the status follows only when the device reports the value | The device decides; an echo would show a value the device may have refused. |
| Section 4, a status item is retained | `<name>/status/nodes/<node>/<endpoint>/action` is not retained | A press is something that happened, not a state (as for the buttons read from the broker). |
| Section 8, the interface description (Home Assistant MQTT discovery) | published for the nodes of the controller and the [updates of the service](#13-updates-of-matter-rs-itself) only, and only with `ha_discovery = true`; off by default | A device that is paired with Home Assistant over Matter as well would show there twice. Whoever has Home Assistant on MQTT only switches it on. |
| Section 8, units in the interface description | the items keep the units of the Matter clusters (hundredths of a degree, levels 1 to 254; mW, mV, mA and mWh for the readings of a meter); the discovery messages convert them in templates to the usual ones (W, V, A, kWh) | The same item reads the same whether a device is controlled here or mapped from another source. |
| Section 3.3, a rejected or failed `set` is logged at `warn` with its topic and payload | for a `set` of a node (`<name>/set/nodes/...`) the warning names the topic and the reason, not the payload | The values of devices do not belong in the log an operator keeps. The raw message is in the `debug` log (see [section 4](#4-logging)). |
| Section 3.3, every `set` topic has a status topic that answers it | the `set` topics of a group (`<name>/set/groups/<group>/...`) have no status topic | A message for a group is answered by nobody and a group has no state of its own; the state is that of each member and is published there ([section 6.3](#63-groups)). A status of the group would be a value the instance made up. |
| Section 3.3, a `set` carries a value of the item's type and is answered by its status | `<name>/set/nodes/<node>/update` and `<name>/set/update` take the number of a version, while `<name>/status/nodes/<node>/update` and `<name>/status/update` are structures | The request is "install this version", and naming the version keeps an old or repeated message from installing something else. The status answers it with `in_progress`, `installed` and `last`. |
| Section 8, availability in the interface description | the firmware entity of a device and the update entity of the service are unavailable when it is not known whether there is an update, and the first does not follow the node's `reachable` | Home Assistant would show "up to date" otherwise, which nobody said. |
| Section 8, each device of a bridging adapter is linked to the bridge's device with `via_device` | the devices of the nodes have no `via_device` | The instance has a device of its own in Home Assistant only where the service takes updates of itself ([section 1.3](#13-updates-of-matter-rs-itself)), and a `via_device` that names a device nobody announced would leave the nodes with a broken link everywhere else. |
