# Management API

A local HTTP API of the running service: the node's status, the bridged devices, the pairing
data, and reading, checking, writing and reloading the configuration file. It is what a web UI or a script
on the same machine talks to. It is optional twice: a build needs the Cargo feature `mgmt-api`
(off by default), and the configuration has to enable it. Everything it does can also be done
with the configuration file and the command line.

A build with the Cargo feature `ui` serves the [web UI](ui.md) on the same address, under `/`;
it uses this API and nothing else.

The machine-readable contract is [`mgmt-api.openapi.yaml`](mgmt-api.openapi.yaml) (OpenAPI 3.1);
a test keeps its paths and methods equal to the routes the service serves.

## Switching it on

Build with the feature (the [release packages](builds.md#release-packages) have it), then add
the section to the configuration file:

```sh
cargo build --release --features mgmt-api
```

```toml
[management]
enabled = true
listen = "127.0.0.1:8080"                       # the default
token = { file = "/etc/matter-rs/mgmt-token" }  # optional on loopback, see below
```

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `false` | Whether the API is served. |
| `listen` | `127.0.0.1:8080` | IP address and port. Port `0` takes a free port; the service logs the address it listens on. |
| `token` | none | The bearer token: a string, `{ env = "NAME" }` or `{ file = "path" }`. A secret, like the setup passcode. |
| `token_file` | none | A file holding the token; the same as `token = { file = ... }`. Only one of the two may be set. |

A build without the feature refuses a file with a `[management]` section ("this build has no
management API") instead of ignoring it, and contains no HTTP stack. An address that cannot be
bound is a start-up error: the service does not start half configured.

The API is served on the service's own runtime, starts after the adapters and stops before them.
If it fails while running, the node keeps running.

## Who may do what

There is no TLS and no CORS: the API is meant for the local machine or a trusted network segment
behind a reverse proxy that adds TLS. The token travels in clear text.

| | No token configured | Token configured |
|---|---|---|
| Where it may listen | loopback addresses only; another address is refused when the file is loaded | any address |
| `GET /status`, `/devices`, `/pairing`, `/config`, `/config/schema`, `/config/devices-file`, `POST /config/validate`, `/config/devices-file/validate` | open to clients on the same machine | token |
| `GET /pairing/code` | `403 token_required` | token |
| `POST /pairing/window`, `DELETE /pairing/window` | `403 token_required` | token |
| `GET /pairing/fabrics`, `DELETE /pairing/fabrics/{index}` | `403 token_required` | token |
| `PUT /config`, `PUT /config/devices-file` | `403 token_required` | token |
| `POST /config/reload` | `403 token_required` | token |
| `GET /controller`, `/controller/nodes` | open to clients on the same machine | token |
| Everything else under `/controller` | `403 token_required` | token |
| `GET /controller/bluetooth/proxy/{secret}` (a WebSocket) | the secret in the path, from any machine | the secret in the path; no token |

- The token is sent as `Authorization: Bearer <token>` and compared in constant time. A wrong or
  missing token is answered with `401` and logged with the client's address, never with the value
  it presented.
- Without a token the API additionally checks that the connection comes from a loopback address
  (`403 not_local`) and that the `Host` header names `localhost` or a loopback address
  (`403 host_not_allowed`). The second check keeps a web page in a browser on the same machine
  from reaching the API under a foreign host name.
- The pairing codes let anyone on the network commission the node, so they are never handed out
  without a token, not even locally; every time they are read the service logs who read them,
  without the codes. `matter-rs pairing-info` prints them on the machine itself.
- With the web UI (Cargo feature `ui`), the files of the page itself are the one thing served
  without the token when one is configured: a browser cannot present a token while it loads a
  page, and the files are the same for everyone and hold no secret. Everything the page asks
  for afterwards is a request to this API and follows the table above. Without a token the
  page is served under the rule for reading: local clients that address the service as
  `localhost` or by a loopback address.
- The WebSocket of a [lent Bluetooth radio](#a-lent-bluetooth-radio) is the one route that
  does not follow these rules: the program that connects to it can only be given an address.
  Its path ends in a secret that is given out for a limited time, to a client with the token.
  Without that secret the path answers exactly as one that does not exist.
- Use a long random token (the loader warns below 16 characters), for example
  `openssl rand -hex 32`, and keep it in a file only the service user can read.

## Endpoints

All paths start with `/api/v1`. Answers are JSON, carry `Cache-Control: no-store`, and a request
body may be at most 256 KiB (`413 body_too_large`).

| Method and path | Answer |
|---|---|
| `GET /status` | `version`, the `node` state (`running`, `commissioned`, `window_open`, `fabric_count`; the last three are `null` while the node is not running), the health of every adapter, and `reload`: the last reload of the configuration since the start, `null` when there was none |
| `GET /devices` | The configured devices: key, name, parts with kind and label, `layout` (`composed` or `split`), adapter, and `reachable` (`null` until the adapter has added the device). The parts of a split device (several parts and `layout = "split"`) also have `name`, what controllers show for each of them (the configured name, not a later rename by a controller); they share the device's `reachable` |
| `GET /pairing` | `discriminator`, `vendor_id`, `product_id`, `commissioned`, `fabric_count` and `max_fabrics` (how many fabrics the node is part of and has places for), and the commissioning window: `window_open`, `window_kind`, `window_seconds_left` ([below](#the-commissioning-window)). `code_known` is `false` for a node that has only the verifier of its passcode. Never the passcode or a pairing code |
| `GET /pairing/code` | `qr_payload` and `manual_code`. Always needs the token. `404 pairing_code_unknown` when the node has only the verifier of its passcode (`[node.passcode_verifier]`): the codes are then where the passcode was made |
| `POST /pairing/window` | Body (optional): `{"minutes": 15}` (3 to 15). Opens the commissioning window of the node; `minutes` and `replaced`, never a code. Always needs the token |
| `DELETE /pairing/window` | Closes it; `closed` says whether one was open. Always needs the token |
| `GET /pairing/fabrics` | `fabrics`: the ecosystems the bridge is paired with ([below](#the-ecosystems-of-the-bridge)). Always needs the token |
| `DELETE /pairing/fabrics/{index}?vendor_id=&fabric_id=` | Takes the bridge out of one; `removed` is the entry that is gone. Always needs the token |
| `GET /config` | The configuration file as `toml` text and as `config` JSON, with every secret replaced by `"<redacted>"`, and its entity tag (`etag`, also the `ETag` header) |
| `POST /config/validate` | Body: the TOML text. `valid` and the `diagnostics` (file, severity, line, column, message) the loader reports; nothing is written |
| `PUT /config` | Body: the TOML text; header `If-Match` with the entity tag. Validates, then replaces the file |
| `POST /config/reload` | No body. Reads the file again and applies what a running service can apply; answers with the reload report. Always needs the token |
| `GET /config/schema` | `config`: the JSON schema of the configuration file as this build reads it; `mappings`: the JSON schema of a device's `mapping` table by adapter kind |
| `GET /config/devices-file` | The devices file the configuration names with `devices_file`: `toml` text, `devices` JSON, `exists` and its entity tag |
| `POST /config/devices-file/validate` | Body: the TOML text of a devices file. Checks the configuration with it; `valid` and the `diagnostics` of both files |
| `PUT /config/devices-file` | Body: the TOML text; header `If-Match` with the entity tag. Validates, then replaces or creates the file. Always needs the token |

Where the configuration makes the node advertise over Bluetooth (`bluetooth.advertise`),
`GET /status` also has `bluetooth_pairing`: `advertising` (`idle`, `not-needed` while the machine
has a network, `advertising`, `connected`, or `unavailable` with `advertising_reason`) and
`host_wifi`, where the node stands with the Wi-Fi of its machine (`off`, `not-needed`, `offered`,
`trial`, `joined`). When the Wi-Fi cannot be set up, or the last attempt to join failed,
`host_wifi_fault` names the reason, `host_wifi_message` says what to do, and `missing_rights`
lists the polkit rights the service lacks. The name of a network is never part of it. Every
other service answers without the key. In controller mode `GET /controller` has the same
object, and `matter-rs nodes status` says it in words.

In a build with the Cargo feature `role-controller`, `GET /status` also has `mode` (`bridge` or
`controller`) and `controller`: `null` in bridge mode, else its `state` and, when it is not
running, the `reason`. The routes of the controller are described [below](#the-controller).

Status and devices describe the configuration the service runs with: the one it was started
with, changed by every reload since. A written configuration takes effect with a reload, as far
as a running service can apply it, and at the next start as a whole.

### Errors

Every error has the same shape; `error` is a stable code, `message` is for people:

```json
{ "error": "invalid_config", "message": "the configuration is not valid and was not written",
  "diagnostics": [ { "file": "/etc/matter-rs/config.toml", "severity": "error", "line": 3,
                     "column": 9, "message": "..." } ] }
```

| Status | Codes |
|---|---|
| `400` | `bad_request` (the body is not UTF-8 text or cannot be read), `invalid_request` (an id in the path, the body or a member of it is unusable), `confirmation_missing` (the removal of an administrator or of a fabric of the node without its vendor id and fabric id, the deletion of a group, the forming or leaving of a Thread network, or forgetting the one the Thread radio is on, without `confirm`) |
| `401` | `unauthorized` |
| `403` | `token_required`, `not_local`, `host_not_allowed` |
| `404`, `405` | `not_found`, `no_devices_file` (the configuration names none), `method_not_allowed`, `pairing_code_unknown`, `unknown_node`, `unknown_commissioning`, `unknown_admin`, `unknown_fabric`, `unknown_group`, `unknown_member` |
| `409` | `radio_not_enabled` (no lent Bluetooth radios are accepted), `no_free_fabric` (no place for a further fabric), `reload_refused` (the reloaded file needs more endpoints than the node runs with), `not_controller_mode`, `commissioning_in_progress`, `too_many_nodes`, `window_already_open`, `no_window_open`, `own_fabric`, `admin_changed`, `fabric_changed`, `topic_taken` (another node, or another group, has the topic name), `too_many_groups`, `group_full`, `groups_not_enabled` (the record of the groups cannot be read), `thread_network_changed` (the Thread radio is on another network than the one that is to be left), `update_not_found` (the version is not the firmware update found for the node), `update_in_progress` (there is one firmware update at a time), `no_update` (no update of the node is in progress), `update_not_cancellable` (the device was told to apply its update already) |
| `412` | `config_changed`, `devices_file_changed`, `exposure_changed` (the answer carries the current `ETag`) |
| `413` | `body_too_large` |
| `422` | `invalid_config`, `invalid_devices_file` (with `diagnostics`), `invalid_pairing_code`, `network_credentials_missing` (a device needs a network and none was given), `no_groups_cluster` (the endpoint serves no groups) |
| `428` | `if_match_required` |
| `500` | `config_unreadable`, `config_not_shown`, `config_not_written`, `devices_file_unreadable`, `devices_file_not_shown`, `devices_file_not_written`, `internal`, `storage` (the controller could not write its state) |
| `502` | `device_refused` (a device of the controller answered and refused), `network_refused` (a device could not join the network it was given) |
| `503` | `pairing_code_unavailable`, `window_unavailable`, `fabrics_unavailable`, `reload_unavailable`, `controller_unavailable`, `stopping`, `busy`, `bluetooth_unavailable` (with `reason`: Bluetooth was asked for alone and cannot be used), `too_many_radios` (as many machines as may lend their Bluetooth radio are connected), `network_unavailable` (no interface to send a group message on) |
| `504` | `timeout` (the controller did not answer in time), `node_unreachable` (a device of the controller did not answer), `device_not_found` (no device with the pairing code's discriminator answered) |

Error messages and diagnostics never contain a secret.

## The commissioning window

A commissioned node accepts its pairing code only while a commissioning window is open. The
window of the node itself is opened and closed here with the rules of
`matter-rs commissioning open` and `close`:

```sh
curl -s -H "$auth" -X POST -d '{"minutes": 5}' $api/pairing/window   # {"minutes":5,"replaced":false}
curl -s -H "$auth" $api/pairing                                      # the state of the window
curl -s -H "$auth" -X DELETE $api/pairing/window                     # {"closed":true}
```

- **3 to 15 minutes**, the range Matter allows; 15 without a body. Anything else is
  `400 invalid_request`.
- **The node's own code.** The window is a basic one: no new code comes into being, and neither
  the answers nor the log hold one. `GET /pairing/code` has it.
- **An open window is replaced**, whoever opened it, so that the time counts from the request.
- **No free place.** When the node is part of as many fabrics as it has places for
  (`fabric_count` and `max_fabrics` of `GET /pairing`), opening is refused with
  `409 no_free_fabric`: nobody could join. Take the node out of an ecosystem first
  ([below](#the-ecosystems-of-the-bridge)).
- **The state is the node's.** `GET /pairing` says what is open now, whoever opened or closed
  it: this API, the command line, MQTT, a controller, a commissioning that succeeded, or the
  time that is up.

| Member of `GET /pairing` | Meaning |
|---|---|
| `window_open` | Whether a window is open; `null` while the node is not running |
| `window_kind` | `basic`: the node's own code is accepted. `enhanced`: a controller opened the window with a code of its own, and the node's code is not accepted. `null` without a window |
| `window_seconds_left` | How long the window stays open. Known for the windows the service opened (API, command line, signal, MQTT); `null` without a window, for the window a node opens by itself when it starts without a fabric or lost its last one, and for one a controller opened |

`$api` and `$auth` are those of the next section.

## The ecosystems of the bridge

Every ecosystem the bridge is paired with put it into a fabric. `GET /pairing/fabrics` lists
them, and `DELETE /pairing/fabrics/{index}` takes the bridge out of one, in bridge and in
controller mode. `matter-rs fabrics list` and `matter-rs fabrics remove` do the same on the
machine itself.

```sh
curl -s -H "$auth" $api/pairing/fabrics
# {"fabrics":[{"fabric_index":1,"vendor_id":24582,"vendor_name":"Google",
#              "fabric_id":"00000000000011AA","label":"","ours":false}]}
curl -s -H "$auth" -X DELETE "$api/pairing/fabrics/1?vendor_id=24582&fabric_id=00000000000011AA"
# {"removed":{"fabric_index":1, ...}}
```

| Member | Meaning |
|---|---|
| `fabric_index` | The index on the node. `null` for the fabric of the service's own controller |
| `vendor_id` | The vendor id of the ecosystem |
| `vendor_name` | Its name, for the vendor ids that are known for certain: `Amazon` (4631), `Google` (24582), `Apple Home` (4937), `Home Assistant` (4939), `Apple Keychain` (4996). `null` for any other |
| `fabric_id` | The fabric id, 16 hexadecimal digits |
| `label` | The label the ecosystem gave the fabric: any text, often empty |
| `ours` | Whether it is the fabric of the service's own controller, which is listed last while the controller runs. `null` when the service cannot tell |

- **Apple makes two entries for one home:** Apple Home and Apple Keychain. To leave Apple, remove
  both.
- **The removal is confirmed.** The query repeats the vendor id and the fabric id of the entry.
  Without them the answer is `400 confirmation_missing`; when the index stands for another fabric
  by then it is `409 fabric_changed`, and for an index that is not there `404 unknown_fabric`. An
  index alone would not do, since the node hands a freed one out again.
- **The ecosystem is not told.** It may go on showing the devices as unreachable until the bridge
  is removed in its app as well. The other ecosystems keep their connections.
- **After the last ecosystem** the node is not commissioned any more and opens its commissioning
  window by itself. It does the same when the app of the last ecosystem removes it.
- **The fabric of the service's own controller** is refused with `409 own_fabric`: without it the
  controller would lose its devices. The service recognises it by the fabric id it keeps in its
  state directory. While that id cannot be read, nothing is removed at all
  (`503 fabrics_unavailable`).
- Neither the list nor the log holds a key or a code. The log names the index and the vendor id
  of what was removed.

## Reading and writing the configuration

```sh
api=http://127.0.0.1:8080/api/v1
auth="Authorization: Bearer $(cat /etc/matter-rs/mgmt-token)"

curl -s -H "$auth" $api/status
curl -s -H "$auth" $api/config | jq -r .toml > edited.toml      # secrets read "<redacted>"
etag=$(curl -s -H "$auth" -o /dev/null -D - $api/config | tr -d '\r' | awk 'tolower($1)=="etag:" {print $2}')

$EDITOR edited.toml
curl -s -H "$auth" --data-binary @edited.toml $api/config/validate
curl -s -H "$auth" -H "If-Match: $etag" -X PUT --data-binary @edited.toml $api/config
```

- **Secrets stay where they are.** `GET /config` shows `"<redacted>"` in place of the setup
  passcode, the management token, broker passwords and a broker URL that carries credentials. A
  text sent back with the placeholder in such a place keeps the secret the current file has
  there; any other value replaces it. The placeholder is not accepted where the current file has
  no secret to keep, and the loader refuses it as a token or password, so it can never end up as
  the real value.
- **No lost updates.** `PUT /config` needs `If-Match` with the entity tag of the version that was
  edited (`428` without it). If the file changed in between, by another client or by hand, the
  answer is `412` and nothing is written. `If-Match: *` is not accepted. The tag is opaque and
  valid until the service restarts; read the configuration again after a restart.
- **Validated first.** The text is loaded exactly as the service would load it at its next start.
  An invalid configuration is answered with `422` and the loader's diagnostics, and the file is
  left alone. Warnings of a valid configuration are returned in `diagnostics`.
- **Written atomically.** The new text goes to a temporary file in the same directory, is synced
  and renamed over the configuration file; the previous version is kept beside it as
  `<name>.bak`. The service therefore needs write access to the directory of the configuration
  file, not only to the file; without it the answer is `500 config_not_written` and the file is
  unchanged.
- **Owner and permissions of what is written.** The new file and the `.bak` are both new files:
  they belong to the user and group the service runs as, whoever owned the file before. On Unix
  they get the permission bits of the replaced file, whatever the umask of the service is; see
  [saving under systemd](#saving-under-systemd) for what that means there.
- **Not applied by the write.** The answer says `"restart_required": true`: writing the file
  changes nothing in the running node. A reload (below) applies what a running service can
  apply; a restart applies everything.

### Saving under systemd

The [shipped unit](../packaging/systemd/matter-rs.service) runs the service as the user
`matter-rs` with `ProtectSystem=strict`, and only the state directory is writable. The
configuration directory `/etc/matter-rs` is read-only for the service: reading, validating and
reloading work, and saving is answered with `500 config_not_written`
(`500 devices_file_not_written` for the devices file), with every file left as it was. That is
the default, and nothing has to be done to keep it.

To let the web UI and the API save, two things are needed, as root:

1. The directory has to be writable by the service's group. The package and the steps in the
   unit create it as `root:matter-rs` with mode `0750`, and an upgrade of the package leaves an
   existing directory as it is:

   ```sh
   chmod 0770 /etc/matter-rs
   ```

2. The unit has to open the directory, with the drop-in
   [`config-write.conf.example`](../packaging/systemd/config-write.conf.example). The Debian
   package ships it as `/usr/share/doc/matter-rs/examples/config-write.conf.example` (a system
   set up to drop documentation, such as a minimal container image, leaves it out), the tarball
   next to the unit. Neither installs it; its whole effect is these two lines:

   ```ini
   # /etc/systemd/system/matter-rs.service.d/config-write.conf
   [Service]
   ReadWritePaths=/etc/matter-rs
   ```

   ```sh
   systemctl daemon-reload && systemctl restart matter-rs
   ```

A `devices_file` in another directory needs the same two steps for that directory.

What a save leaves behind under this unit:

| File | Owner and group | Mode |
|---|---|---|
| The saved file | `matter-rs:matter-rs` | that of the replaced file |
| Its backup `<name>.bak` | `matter-rs:matter-rs` | that of the replaced file |
| A devices file that the first save creates | `matter-rs:matter-rs` | `0600` |

The permission bits are kept, although the unit sets `UMask=0077`; owner and group are not, as
the service cannot give a new file away. A configuration that was `root:matter-rs` `0640` is
`matter-rs:matter-rs` `0640` after the first save: `root` is no longer its owner, the service
reads it as its owner and now has the owner's write permission on it, and the other members of
the group `matter-rs` can still read it.

**Security.** With saving on, the service can rewrite its own configuration, including the file
that holds the broker password, and whoever can make it do so (with the management token, or
through a flaw in the service) can change that password, the adapters and the token. Write access
to the directory also lets the service replace or delete every file in it, also one it cannot
read or one that belongs to root, such as a password or token file kept there. Switch it on only
if saving from the UI is wanted.

## The devices file and the schemas

A configuration may keep its devices in a second file (`devices_file`, see the
[configuration reference](config.md)). The API reads, checks and writes that file with the same
rules as the configuration file: the placeholder for secrets, `If-Match` with the entity tag,
validation before the write, an atomic write with a `<name>.bak` beside it, the token for the
write, and no effect on the running node before a reload.

```sh
curl -s -H "$auth" $api/config/devices-file | jq -r .toml > devices.toml
etag=$(curl -s -H "$auth" $api/config/devices-file | jq -r .etag)

$EDITOR devices.toml
curl -s -H "$auth" --data-binary @devices.toml $api/config/devices-file/validate
curl -s -H "$auth" -H "If-Match: $etag" -X PUT --data-binary @devices.toml $api/config/devices-file
curl -s -H "$auth" -X POST $api/config/reload
```

- **Checked as a part of the configuration.** The configuration file is loaded as it is on disk
  with the sent text as its devices file. The diagnostics are those of both files; `file` says
  which one a diagnostic is about. A devices file is therefore not valid while the
  configuration file is not.
- **A file that does not exist yet.** When the configuration names a devices file that is not
  there, `GET` shows an empty one with `"exists": false`, and the first `PUT` creates it,
  readable by its owner only; that answer has no `backup`.
- **No devices file.** When the configuration names none, the three routes answer
  `404 no_devices_file`. The devices are then in the configuration file itself.

`GET /config/schema` returns what describes the two files, for clients that build forms:
`config` is the JSON schema of the configuration file, the same as `matter-rs schema` prints,
and `mappings` holds the JSON schema of a device's `mapping` table for every adapter kind of the
build (`mqtt`). The file's schema leaves `mapping` open, because its keys depend on the kind of
the adapter the device names.

## Reloading the configuration

```sh
curl -s -H "$auth" -X POST $api/config/reload
```

The service reads its configuration file again, with the devices file it names, when it gets
`SIGHUP` (Unix: `kill -HUP <pid>`, or `systemctl reload matter-rs` under systemd) and on
`POST /config/reload`. It never watches the file. On Windows the API is the only trigger. Both
do the same, one reload at a time:

1. **Checked as a whole first.** The file is loaded exactly as at a start. An invalid file
   changes nothing: the node keeps running with what it has, the error is logged, and the
   answer is `422 invalid_config` with the loader's diagnostics.
2. **It has to fit.** The node is sized for its endpoint limit when it starts (`[node]
   max_endpoints`, or what the devices needed then plus the headroom, in `controller` mode plus
   32 endpoints for the parts that are bridged on). A file whose devices need more than that
   limit is refused as a whole with `409 reload_refused`; the message names what is needed and
   the limit.
3. **Adapters and devices are applied.** An adapter that was added is started, one that was
   removed is stopped and its devices leave the node, one whose table changed is restarted.
   Devices are added, removed and replaced. An adapter whose table and devices are the same is
   not touched, and its devices see nothing of the reload: no endpoint change, no report, no new
   subscription.
4. **Everything else waits for a restart.** `[node]`, `[network]`, `[state]`, `[log]`, the role
   and `[management]` are fixed at start. Where the file differs there, the report lists the
   keys in `restart_required` and the running values stay; the adapters and devices of the same
   file are applied all the same. The keys are listed in the
   [configuration reference](config.md).
5. **One failure does not stop the rest.** An adapter that cannot be built from its new table,
   or whose devices cannot be resolved, is listed in `failed` and keeps what it ran with (a new
   one is not started); every other adapter and device is applied, and the result is `partial`.
   What fails later, while an adapter runs, shows in the adapter's health as always.

When only the devices of an adapter differ, an adapter kind that takes such a change while it
runs keeps its other devices untouched and is not listed under `adapters.restarted`. The MQTT
adapter does that: it adds, removes and replaces the named devices and keeps its broker
connection, and renames a device of which only the name changed without taking it off the node
(see the [MQTT contract](mqtt.md#26-devices-that-change-while-the-instance-runs)). An
adapter kind that does not is restarted with its new device list, is listed under
`adapters.restarted`, and all devices of that instance are unreachable until it has added them
again. The devices of other adapter instances are not touched either way.

The report, which is also the answer to a successful `POST /config/reload`:

```json
{ "time": 1765800000, "trigger": "api", "result": "applied",
  "message": "the configuration was reloaded; restart required for network.port",
  "restart_required": ["network.port"],
  "adapters": { "added": [], "removed": [], "restarted": [] },
  "devices": { "added": ["porch"], "removed": [], "replaced": [] },
  "failed": [],
  "diagnostics": [] }
```

| Member | Meaning |
|---|---|
| `time` | When the reload ended, in seconds since the Unix epoch |
| `trigger` | `signal` or `api` |
| `result` | `applied`, `partial` (see `failed`), or one of the results that changed nothing: `invalid`, `refused`, `failed` |
| `message` | The outcome in one sentence |
| `restart_required` | The keys that differ from the running configuration and wait for a restart |
| `adapters`, `devices` | The ids that were `added`, `removed` and `restarted` or `replaced`. `devices.replaced` names every device whose definition changed, also one the adapter only had to rename |
| `failed` | What could not be applied, each with `subject` and `message` |
| `diagnostics` | The loader's errors for an invalid file, its warnings for a valid one |

`GET /status` shows the last reload under `reload`, whatever its result and whoever asked for
it, so a reload by signal can be checked there (or in the log). The report never contains a
secret: it names ids and keys, not values.

## The controller

A build with the Cargo feature `role-controller` serves the controller under `/controller`: the
same operations as `matter-rs nodes` on the command line, carried out by the same code. The
[controller guide](controller.md) says what the controller is and how it is configured. A
service that runs in bridge mode answers every one of these routes `409 not_controller_mode`; a
build without the feature has no such routes (`404`).

| Method and path | Answer |
|---|---|
| `GET /controller` | The controller's `state` (`running`, `failed` with a `reason`, `stopping`, `stopped`), its `fabric`, `max_nodes`, the `nodes` by state, the `commissioning` that runs or ended last, `bluetooth` (whether devices can be reached over Bluetooth right now, and the `reason` when not), `setup` (which of the optional parts are there, see below), the `attestation` policy and trust roots, what went wrong with its `storage`, and the `removals` that ended |
| `GET /controller/nodes` | The nodes: `node` (the id), `label`, `state`, `freshness` (`current` or `last-known`), and how many `endpoints` and `attributes` the controller knows. Nothing a device reported |
| `GET /controller/nodes/{node}` | One node with its endpoints, device types, clusters and the last value of every attribute, and its `exposure` (as the route below answers it). Always needs the token |
| `PUT /controller/nodes/{node}/label` | Body: `{"label": <text or null>}`. Sets or clears the controller's own name for the node. Always needs the token |
| `GET /controller/nodes/{node}/exposure` | How the node is shown to the outside: `topic` (its name in MQTT topics), `mirrored`, `set`, `bridged` (`"all"`, `"none"` or endpoint numbers), its `parts` (`endpoint`, `kind`, `features`, `label`, `bridged` as the setting says, and the `outcome`), the endpoints that are `not_exposed` with their `device_types` and the `reason`, `max_endpoints_needed` when a part of the node found no room (see below), and the entity tag of the settings (`etag`, also the `ETag` header). Always needs the token |
| `PATCH /controller/nodes/{node}/exposure` | Body: any of `{"topic": <name>, "mirrored": <bool>, "set": <bool>, "bridged": "all" \| "none" \| [<endpoints>]}`; what is absent stays. Header `If-Match` (optional) with the entity tag of the settings the change is made for. Answers the exposure after the change. See [Controlled devices on MQTT and on the bridge](controller.md#showing-nodes-to-the-outside). Always needs the token |
| `DELETE /controller/nodes/{node}` | Removes the node; the query `wait_s` (default 30, 0 to 300) says how many seconds the answer may wait; `0` only starts the removal. `200` when it is gone, `202` while the device is still being told. Always needs the token |
| `POST /controller/nodes/{node}/window` | Body (optional): `{"minutes": 15}` (3 to 15). Opens a commissioning window on the device and answers its pairing codes, `manual_code` and `qr_text`, this once. Always needs the token |
| `DELETE /controller/nodes/{node}/window` | Closes the window that is open on the device. Always needs the token |
| `GET /controller/updates` | The firmware updates of every node: `nodes` (each as the route below answers it), `in_progress` (the node whose update is in progress), `ledger` (`check`, `ledgers`, `refresh_s`, `last_check` with `time` and `error`), `folder` (`path`, `images`, `problems` with `file` and `problem`, `error`; `null` when none is configured) and `limits`. Always needs the token |
| `POST /controller/updates/check` | Body (optional): `{"node": <id>}`. Asks the ledger and reads the folder of update files now, for that node or for every node; nothing is downloaded or installed. Answers that node, or everything. Always needs the token |
| `GET /controller/nodes/{node}/update` | The firmware of one node: `installed` (`version`, `version_string`), `updatable`, `availability`, `found` (`version`, `version_string`, `source`, `ledger`, `file`, `size`, `release_notes`), `newer`, `checked`, `known_since`, `update` (the one in progress: `version`, `source`, `step`, `started`, `cancellable`, `download`, `transfer`, `waiting`) and `last` (how the last one ended: `version`, `source`, `from_version`, `started`, `ended`, `end`, `message`, `fault`, `runs`). Always needs the token |
| `POST /controller/nodes/{node}/update` | Body: `{"version": <number>}`. Installs the update that was found for the node; the version is the confirmation. `202` when the update has begun, with the node. Always needs the token |
| `DELETE /controller/nodes/{node}/update` | Cancels the update of the node and answers the node afterwards. Always needs the token |
| `GET /controller/nodes/{node}/admins` | The administrators the device has now: `fabric_index`, `vendor_id`, `fabric_id`, `node_id`, `label`, `root_public_key`, and `ours` for the controller's own entry. Always needs the token |
| `DELETE /controller/nodes/{node}/admins/{fabric_index}?vendor_id=..&fabric_id=..` | Removes another administrator from the device; the query repeats the entry's vendor id and fabric id as the confirmation. Always needs the token |
| `POST /controller/discover` | Body (optional): `{"window_s": 5, "over": "network" \| "bluetooth" \| "both", "discriminator": ..., "vendor_id": ..., "product_id": ...}`. The commissionable devices that announced themselves within the window, each with its `medium` (`network` or `bluetooth`). `window_s` is 1 to 60; without it the service listens for 15 seconds when it searches over Bluetooth, alone or next to the network, and for 5 when it searches the network only (`"over": "network"`, or Bluetooth not built, not switched on or not usable right now). The answer's `window_s` says how long it listened, so a client should allow for that before it gives up. `over` says where it really looked and `not_searched` what it left out (see below). A window under 1.5 s asks the network only once and can miss a device that is there (see [Searching](controller.md#searching)). Always needs the token |
| `POST /controller/commissioning` | Body: `{"code": <pairing code>, "label": <text, optional>, "exposure": <the body of the `PATCH` above, optional>, "over": <as for `discover`, optional>, "wifi": {"ssid": ..., "password": ...} (optional)}`. Starts a commissioning: `202` with the commissioning and a `Location` header. Always needs the token |
| `GET /controller/commissioning/{id}` | The commissioning: `state` (`running`, `succeeded`, `failed`, `cancelled`), the `steps` so far, the attestation `findings`, and at the end the `error` or the device's ids. Always needs the token |
| `DELETE /controller/commissioning/{id}` | Cancels it: `202` while it runs, `200` with its end when it had ended. Always needs the token |

- **Who may read what.** The state and the list of nodes follow the rule of `/devices`: they
  name nodes, states and counts. Everything a device reported (`GET /controller/nodes/{node}`)
  may be private and needs the token, as does everything that looks for devices or changes
  something.
- **What became of a part.** `bridged` of a part is the setting. Its `outcome` says what came of
  it: `bridged`; `no-room` when the node has no endpoint left for it
  ([`node.max_endpoints`](config.md#node)); `refused` when the bridge did not take it for another
  reason, which the log names; `unknown` while the service does not know, which includes the
  moment after a change and a device that has not reported its values; `null` for a part that is
  not switched on. Later versions may add values: do not take one you do not know for `bridged`.
- **Room for bridged-on parts.** When a part of the node has the outcome `no-room`, the exposure
  carries `max_endpoints_needed`: the least
  [`node.max_endpoints`](config.md#node) that has room, which is the limit the service runs
  with plus the parts of all nodes that are without room. It is a minimum: a part whose device
  has not reported its values yet is not counted. The field is absent when no part of the node
  is without room. A new limit takes effect with a restart of the service. Without
  `node.max_endpoints` the limit follows the configured devices, and in `controller` mode has
  32 endpoints more for the parts that are bridged on.
- **No lost changes of the exposure.** `PATCH .../exposure` replaces the list in `bridged` as a
  whole, so a client that adds one part to a list it read may undo what somebody else did
  meanwhile. Send the `etag` you read in `If-Match`: if a setting was changed since, by another
  client or on the command line, the answer is `412 exposure_changed` with the current `ETag`,
  and nothing is changed. The tag stands for `topic`, `mirrored`, `set` and `bridged` only, not
  for what the device has or what became of its parts. It is opaque and valid until the service
  restarts, and `If-Match: *` is not accepted. Without the header the change is made whatever
  the settings are.
- **Commissioning** takes time and is a resource of its own: the `POST` answers at once, and the
  commissioning goes on when the client goes away. Poll its address until `state` is no longer
  `running`. The service keeps the commissioning that runs and the last one that ended. There is
  one at a time (`409 commissioning_in_progress`, with the id of the one that runs), and a
  device beyond `controller.max_nodes` is refused before anything is sent to it
  (`409 too_many_nodes`). A commissioning that takes longer than three minutes is cancelled.
- **How a commissioning fails.** Its `error` has a `code`: `invalid_pairing_code`;
  `commissioning_failed` with the `step` it failed at (a wrong code shows as a device that is not
  found or refuses the session); `attestation_rejected` with `findings`, the names of those the
  policy does not accept, while the commissioning's own `findings` list every finding with its
  detail and whether it is accepted; `cancelled` with a `reason`; `timeout`. In every case the
  device is left commissionable.
- **The pairing code** is a secret like the bridge's own: it is taken from the request body,
  handed to the engine, never logged and never part of an answer.
- **Where a search looked.** `over` in the answer of `discover` is where the controller really
  looked: a search over both places goes on over the network alone when Bluetooth cannot be
  used, and then says `network`. `not_searched` is what was asked for and left out:
  `{"over": "bluetooth", "reason": "no-adapter", "message": ...}`, with the reasons that
  `bluetooth` has below, or `null` when nothing was. A request without `over` asks for Bluetooth only
  while Bluetooth is switched on, so it has nothing to report otherwise. An older service does
  not have `not_searched`.
- **Which parts are there.** `setup` in `GET /controller` has `lent_radios` ([lent Bluetooth
  radios](#a-lent-bluetooth-radio)), `thread` ([Thread networks](#thread-networks)) and
  `thread_radio` ([Thread radio](#thread-radio)). Each is `not-built` (the build lacks the
  Cargo feature), `not-configured` (the configuration has no section for it) or `present`.
  `present` does not say that the part works right now: that is in `bluetooth` and `thread`.
  An older service does not have `setup`.
- **Bluetooth.** In a build with the feature `ble` and a `[bluetooth]` section the controller
  looks for devices over Bluetooth as well as on the network; `over` narrows that to one of
  the two. A device that is reached over Bluetooth has to be told its network: `wifi` in the
  request, or else the default of the configuration (`[controller.wifi]`). Name and password
  of the network are secrets like the pairing code: never logged, never part of an answer; the
  state only says whether a default is configured (`default_wifi`). When Bluetooth cannot be
  used, `bluetooth` in `GET /controller` says why: `reason` is `not-built`, `disabled`,
  `no-adapter`, `service-unreachable`, `access-denied`, `not-supported` or `failed`, and
  `message` says what to do. The state is asked from the system for every answer, so an
  adapter that is plugged in later is used without a restart. A request that leaves `over`
  out, or says `both`, goes on over the network alone; `over: bluetooth` is refused with
  `503 bluetooth_unavailable` and the same `reason`. A commissioning over Bluetooth can also
  end with `device_not_found`, `network_credentials_missing` or `network_refused` (the last
  two with the `kind` of network). See [Bluetooth](controller.md#bluetooth).
  With radios that other machines lend, `reason` can also be `no-remote-radio`, and
  `bluetooth.lent` says how many are connected and whether the way in is open; see
  [below](#a-lent-bluetooth-radio).
- **Removing** always removes the node from the controller. `fabric` says what happened on the
  device: `removed`, or `may-remain` with the `reason` when the device could not be told. In the
  second case the device still holds the controller's fabric until it is reset.
- **A window for another ecosystem.** `POST .../window` opens an enhanced commissioning window
  on a device of the controller, with a passcode drawn for that window alone; the device's own
  setup code is not used. The answer is the only place its pairing codes ever appear: they are
  not kept, not logged, not published over MQTT and not answered a second time. Whoever holds
  them can commission the device until the window closes: after `minutes`, after a commissioning
  through it, or with the `DELETE`. A device has one window at a time
  (`409 window_already_open`, also for a window another administrator opened); closing where
  none is open is `409 no_window_open`. A device that does not answer is
  `504 node_unreachable`, one that refuses `502 device_refused`.
- **Firmware updates.** The [controller guide](controller.md#firmware-updates) says where
  updates come from and what the service contacts for them. `availability` is `available`
  (`found` can be installed), `up-to-date`, `newer-without-file` (the ledger lists a newer
  version that cannot be installed; `newer` says which and why), `no-information` (no entry in
  the ledger, or the ledger is not asked: this does not mean the device is current), `unknown`
  or `not-supported` (the device takes no updates over Matter). What is not known is `null`.
  An installation names one node and the version that `found` shows for it now
  (`409 update_not_found` for anything else); there is one update at a time, and a further
  request is refused, not queued (`409 update_in_progress`, with `node` and `version` of the
  one in progress). The `POST` answers when the update has begun: follow it with the `GET`,
  whose `update.step` goes from `downloading` or `copying` over `starting` to the device's
  steps (`checking`, `announcing`, `waiting-for-query`, `offered`, `transferring`,
  `transferred`, `applying`), and whose `last.end` is `updated` or says why not. There is no
  event stream. The `DELETE` cancels until the device was told to apply the image
  (`409 update_not_cancellable` afterwards, `409 no_update` when none is in progress). An
  update the service was stopped in ends as `interrupted`, and `installed` shows what the
  device runs then; the last result of a node stays until the node is removed.
- **Other administrators.** The list is read from the device for every request. `fabric_id` and
  `node_id` are 16 hexadecimal digits, because they are 64-bit numbers; what a device does not
  say is `null`. A removal names the entry by its `fabric_index` and must repeat its `vendor_id`
  and `fabric_id` in the query (`400 confirmation_missing` otherwise). The controller reads the
  list again and removes the entry only when it is still that one (`409 admin_changed`
  otherwise, `404 unknown_admin` when the index is gone); an index alone is no name, since a
  device hands a freed index out again. The controller's own entry is refused
  (`409 own_fabric`): `DELETE /controller/nodes/{node}` takes the controller off a device.
- **A controller that did not start** (`state` is `failed`) still answers what does not need
  its fabric or its nodes:
  - `GET /controller`, with the `reason`;
  - every route of the [Thread networks](#thread-networks) and of the
    [Thread radio](#thread-radio), so that a network can be imported, formed or left;
  - `POST` and `DELETE /controller/bluetooth/proxy` and its WebSocket: a radio can be lent,
    and nothing uses it before the controller runs;
  - `GET /controller/commissioning/{id}`: `404 unknown_commissioning`, since there was none.

  Every other route is `503 controller_unavailable` with the reason, once the request itself is
  understood (`400` otherwise). The bridge and the rest of the API are not affected.

### Groups

A build with the Cargo feature `groups` (in the default build) also serves the
[groups of the controller](controller.md#groups) under `/controller/groups`: the same
operations as `matter-rs groups`, carried out by the same code. **Every one of these routes
needs the token.** A build without the feature has no such routes (`404`).

| Method and path | Answer |
|---|---|
| `GET /controller/groups` | `groups` (each as below), `max_groups` (32, how many the controller keeps at most) and `max_members` (256, how many members a group has at most) |
| `POST /controller/groups` | Body: `{"name": <text, up to 64 characters>, "topic": <name, optional>, "set": <bool, optional>}`. Creates a group without members and answers it |
| `GET /controller/groups/{group}` | One group: `group` (the id), `name`, `topic`, `set`, its `members` (`node`, `endpoint`, `state`, `reason`, and `kind` for a refused one), how many are `done`, `pending` and `refused`, and the devices that still have to drop it (`leaving`: `node`, `endpoints`) |
| `PATCH /controller/groups/{group}` | Body: any of `{"name": <text>, "topic": <name>, "set": <bool>}`; what is absent stays. No device is concerned. Answers the group |
| `DELETE /controller/groups/{group}?confirm=true` | Deletes the group: every member device drops it. Without `confirm=true` nothing happens (`400 confirmation_missing`). `wait_s` as below. Answers `group`, `deleted` and `leaving` |
| `POST /controller/groups/{group}/members` | Body: `{"node": <id>, "endpoint": <number, optional>, "wait_s": <seconds, optional>}`. Makes the endpoint a member; without `endpoint` every endpoint of the node that serves the Groups cluster. Answers the group |
| `DELETE /controller/groups/{group}/members/{node}` | Query `endpoint` (optional) and `wait_s`. Takes the endpoint, or every member endpoint of the node, out of the group; the group gets a new key. Answers the group |
| `POST /controller/groups/{group}/send` | Body: `{"command": "on" \| "off" \| "toggle"}` or `{"command": "level", "level": <1 to 254>}`. Sends the command to the group: `group`, `command`, `result` (always `"sent"`) and `not_ready`, the members that do not have the group now |

- `{group}` is the id of the group or its topic name.
- **`wait_s`** (default 15, 0 to 120) is how many seconds the answer may wait for the devices to
  be asked. The answer carries the state reached by then; a member whose device is off, or
  slower than that, is `pending` with the `reason`, and the controller goes on by itself. See
  [Done, pending, refused](controller.md#done-pending-refused).
- **A member's `state`** is `done`, `pending` or `refused`; a refused one has a `kind`:
  `no-groups`, `no-room` or `refused`. An endpoint that is known to have no Groups cluster is
  refused at the request (`422 no_groups_cluster`) and the group is not changed.
- **`sent` is all a command can say**: nobody answers a message for a group. What the devices
  did is in their nodes (`GET /controller/nodes/{node}`) once they report it.
- **The keys of the groups** are in no answer, no error and no log line.
- Errors of these routes: `404 unknown_group`, `404 unknown_member` (a removal of what is no
  member), `404 unknown_node`, `409 too_many_groups`, `409 group_full`, `409 topic_taken`
  (another group has the topic name), `409 groups_not_enabled` (the record of the groups cannot
  be read; `message` says why), `422 no_groups_cluster`, `503 network_unavailable` (the
  controller has no interface to send a group message on), `503 busy` (more than 16 commands
  for groups wait).

### A lent Bluetooth radio

A build with the Cargo feature `ble-proxy` and a configuration with `[bluetooth.proxy]` lets
another machine lend its Bluetooth radio to the controller; the
[controller guide](controller.md#a-radio-on-another-machine) says what that is for and how it
is set up behind a reverse proxy. A build without the feature has none of these routes (`404`).

| Method and path | Answer |
|---|---|
| `POST /controller/bluetooth/proxy` | Body (optional): `{"minutes": 15}` (1 to 60). Lets lending machines in for that time and answers `path` (the path of the WebSocket, ending in the secret), `url` (the whole address when `bluetooth.proxy.url` is configured, else `null`), `minutes` and `valid_s`, this once. Always needs the token |
| `DELETE /controller/bluetooth/proxy` | Lets nobody in any more and disconnects the machines that are in; `was_open` and `disconnected`. Always needs the token |
| `GET /controller/bluetooth/proxy/{secret}` | The WebSocket of the BLE proxy protocol of matterjs-server, version 1. No token; the secret is the admission |

- **The secret** is 32 random bytes, written as 43 characters. It exists in the answer to the
  `POST` and in the memory of the service, nowhere else: it is not logged, not stored, not
  shown by `GET /controller`, and compared in constant time. It ends with its time, with the
  `DELETE`, with the next `POST` and with the service; a secret of before a restart is unknown
  to the service that runs now.
- **Without the secret of the moment the route is not there.** A wrong, old or cut-off
  secret, another method, or a request that is no WebSocket request gets what a request for
  an unknown path gets from this server: `401` with a token configured and none presented,
  `403` from another machine when no token is configured, `404` otherwise. Nothing tells the
  route apart from a path that never existed, so it cannot be searched for.
- **The log never names the path.** A refused request is logged with the client's address
  and `/api/v1/controller/bluetooth/proxy/<not shown>`; a machine that is let in is logged
  with its address only. Mind the other places an address is written down: an access log of
  a reverse proxy in front of the service, and the lending machine itself, where
  `matter-ble-proxy` logs the address it connects to and the shell keeps the command. The
  secret is short-lived for that reason; close the way in when the radio is no longer needed.
- **What a client sends is bounded.** A text message of more than 32 KiB, a binary one of
  more than 1024 bytes, a message that is no JSON or none of the protocol, a first message
  that is no `hello`: each ends that connection (close codes 1002, 1009) and nothing else.
  At most four machines are connected (`503 too_many_radios` for a fifth), each with at most
  16 commands in flight; a client that does not answer a ping for 45 seconds is dropped.
- **`409 radio_not_enabled`** from the `POST` and the `DELETE`: the configuration has no
  `[bluetooth.proxy]`, or Bluetooth is switched off.

### Thread networks

A build with the Cargo feature `thread` and a configuration with a `[thread]` section keeps
the datasets of Thread networks and gives them to devices that join one; the
[controller guide](controller.md#thread-networks) says what that is for. A build without the
feature has none of these routes (`404`). All of them always need the token.

| Method and path | Answer |
|---|---|
| `GET /controller/thread/networks` | `networks` (each as below) and `default`, the name of the default network or `null` |
| `POST /controller/thread/networks` | Body: `{"dataset": "<hexadecimal text>", "name": "garden", "default": false}`; `name` and `default` are optional. Takes the dataset in and answers the network as it is known now, with `replaced` |
| `GET /controller/thread/networks/{name}` | One network: `name`, `default`, `network_name`, `channel`, `channel_page`, `pan_id`, `extended_pan_id`, `mesh_local_prefix`, `active_timestamp`, `has_network_key`, `has_pskc` |
| `DELETE /controller/thread/networks/{name}` | Forgets the network; `default` is the default afterwards. The network the Thread radio of this machine is on needs the query `confirm=true` (see below) |
| `PUT /controller/thread/default` | Body: `{"name": "garden"}`. Makes the network the default |
| `POST /controller/thread/border-routers` | Body (optional): `{"window_s": 3}` (1 to 30). Looks for border routers on the local network and answers `border_routers`, each with `instance`, `host`, `addresses`, `vendor`, `model`, `network_name`, `extended_pan_id`, `thread_version`, `thread_active`, `omr_prefix` and `known_as`, the name of the known network it is on |

- **The dataset is a secret**: it holds the key of its network. It arrives in the body of
  the `POST` and goes to the store in the state directory. No answer carries a dataset, a key
  or a part of one, a refusal does not repeat what was sent, and the log has that an import
  was asked for and by whom, never the body. What is shown of a network is what every border
  router of it announces anyway, and of its keys whether they are there (`has_network_key`,
  `has_pskc`).
- **A name is no directory.** `.` and `..` are refused as the name of a network, at an import
  and when a network is formed (`400 invalid_request`): a browser takes them for directories in
  an address, so a page could never name the network again. That also holds for the name a
  network would get from its dataset; give it another one with `name`. A network that got such a
  name from an older service stays known and usable, and `matter-rs thread forget` removes it.
- **Forgetting the network of the radio.** The Thread radio of this machine stays on a network
  that is forgotten, but once it has left it, it cannot come back without a copy of the dataset.
  So the network the radio is on is forgotten only with `?confirm=true`; without it the answer
  is `400 confirmation_missing` with `kind` (`thread-network`), `thread_network` (its name) and
  `in_use`: `true`, or `null` when a configured radio cannot be asked or is just changing its
  network. Nothing was forgotten then. Every other network needs no confirmation.
- **What a member is when the dataset or the border router does not say it** is `null`,
  never a default.
- **`POST /controller/commissioning`** takes `thread`, the name of the network a device that
  joins Thread is given; without it the default network is used.
- **`404 unknown_thread_network`**, **`409 thread_name_taken`**, **`422 invalid_dataset`**
  (no dataset, a pending one, one without an extended PAN id; in a commissioning: one
  without a network key), **`409 thread_not_enabled`** (no `[thread]` section).
- **`GET /controller`** has a `thread` member in a build with the feature: `enabled`,
  `networks` (how many), `default` and `error` (why they are not available, when their record
  in the state directory cannot be read; the controller runs all the same).

### Thread radio

A build with the Cargo feature `thread-radio` and a `[thread.radio]` table in the
configuration drives a radio stick of this machine through the border router agent, a
service of its own; the [controller guide](controller.md#a-thread-radio-of-this-machine)
says how that is set up. A build without the feature has none of these routes (`404`). All
of them always need the token.

| Method and path | Answer |
|---|---|
| `GET /controller/thread/radio` | The radio: `configured`, `settings` (`device`, `interface`), `state` (`running` or `down`), `reason`, `message` and `exit_status` when it is down, `role`, `network` (`network_name`, `channel`, `pan_id`, `extended_pan_id`, `known_as`), `neighbours`, `radio_version`, `agent_version` |
| `POST /controller/thread/radio/survey` | Body (optional): `{"window_s": 3}`. Looks around and changes nothing: `radio`, `heard` (the IEEE 802.15.4 networks the radio hears, Thread or Zigbee, each with `channel`, `pan_id`, `rssi`, `lqi`, `extended_address`), `border_routers` as the search above (`null` when the local network could not be searched) |
| `POST /controller/thread/radio/form` | Body: `{"confirm": true, "name": "house", "network_name": "matter-rs", "channel": 15}`; only `confirm` is required. Forms a new network, keeps it and makes it the default; answers the network as `GET /controller/thread/networks/{name}` does, with `formed` and `radio` |
| `POST /controller/thread/radio/join` | Body (optional): `{"name": "garden"}`; the default network without it. Answers `name`, `joined` (false when the radio was on it already) and `radio` |
| `POST /controller/thread/radio/leave` | Body: `{"confirm": true, "extended_pan_id": "1122334455667788", "name": "garden"}`; only `confirm` is required. The radio leaves and forgets its network; the controller keeps the network it knows. Answers `left` and `name` |

- **Nothing is formed or left without `"confirm": true`** (`400 confirmation_missing`), and
  nothing is formed or joined by a radio that is on a network (`409 thread_radio_in_use`).
  In both cases nothing changed. Look at the survey first: the command line does the same
  before it asks.
- **Leaving the network that was confirmed.** `extended_pan_id` and `name` say which network the
  confirmation was for, as `extended_pan_id` and `known_as` of the radio have it; with both,
  both have to fit. When the radio is on another network by then, it stays on it and the answer
  is `409 thread_network_changed` with `thread_network` and `extended_pan_id` of the network it
  is on now. Without the two the radio leaves whichever network it is on.
- **A radio that cannot be asked** is an answer of the `GET` (`state` is `down`, `reason`
  names why: `agent-not-installed`, `agent-stopped`, `radio-missing`, `radio-silent`,
  `agent-failed` and others) and a `503 thread_radio_unavailable` with the same `reason` for
  the requests that need it. The rest of the controller is not concerned.
- **No dataset and no key** is in a body or an answer here: the radio is given a network by
  its name, and the dataset of a network it formed goes to the store without passing a
  request.
- **`409 thread_radio_not_enabled`** (no `[thread.radio]` table), **`409 thread_radio_idle`**
  (nothing to leave).
- **`GET /controller`** has `thread.radio` in a build with the feature: the radio as above,
  or `{"configured": false}`.

## Updates of the service itself

A build with the Cargo feature `self-update` serves what `matter-rs self-update` does on the
command line under `/self-update`, carried out by the same code. The
[configuration reference](config.md) describes the `[self_update]` section. A build without the
feature has no such routes (`404`). **Every one of them needs the token**, the state included.

| Method and path | Answer |
|---|---|
| `GET /self-update` | `enabled`; when it is `false`, the `reason` (`not-configured`, `helper-not-installed`, `helper-status-unreadable`, `helper-not-enabled`, `helper-not-ready`, `other-state-directory`, `no-packages`, `no-requestor`) and a `message`. Else `confirm`, `check`, the `installed` version, the `state` (`idle`, `querying`, `delayed-on-query`, `waiting-for-consent`, `downloading`, `checking`, `delayed-on-apply`, `applying`, `rolling-back`), the `target` of an update under way, the `download` (`done` of `size` bytes, or `null`), the `providers` the ecosystems named, the `offer` that waits for a confirmation, `allowed_until`, how the `last` attempt ended, and what the update `helper` says about itself |
| `POST /self-update/check` | No body. Asks the providers now; `asking` is how many |
| `POST /self-update/allow` | Body (optional): `{"minutes": 15}` (1 to 1440). Opens the window in which an offered update is installed without a further confirmation; `allowed_until` and `minutes` |
| `POST /self-update/install` | Body: `{"version": "1.2.3"}`, the `version_string` or the `version` number of the offer as the state showed it. Confirms that offer; `installing` repeats it |
| `POST /self-update/cancel` | No body. Ends what is under way, drops the offer that waits, closes the window; `cancelled` is the state that was ended or `null`, and `window_closed` |

`allow` and `install` are for `self_update.confirm = "local"`; with `"administrator"` an update
is confirmed in the ecosystem that offers it and both answer `409 confirmation_not_local`. An
`install` asks the provider again before anything is fetched: when it offers another version
by then, nothing is installed, the new offer is the one the state shows, and `last` says
`offer changed`.

Refusals: `400 invalid_request` (a body that is none of the above, or one where none is taken),
`404 unknown_offer`, `409 self_update_off` (the node takes no updates; the state says why),
`409 update_in_progress`, `409 no_provider` (no ecosystem has named one), `409 too_late` (the
update helper has taken the image: it cannot be taken back), `503 self_update_unavailable`
(the service is stopping).

No answer holds the token a provider gave with its offer, the address of an image, or the
nonce of the update helper.

## Changes

What a request that was valid before now gets another answer for. New members of requests and
answers are optional and are described where they belong.

- `DELETE /controller/thread/networks/{name}` for the network the Thread radio of this machine
  is on, or while the radio cannot say which one that is, needs `?confirm=true`
  (`400 confirmation_missing` without it). It was forgotten without a word before.
- `POST /controller/thread/networks` and `POST /controller/thread/radio/form` refuse `.` and
  `..` as the name of a network (`400 invalid_request`).
- `POST /controller/thread/radio/leave` reads `extended_pan_id` and `name`, which were ignored
  before: a value that is not usable is `400 invalid_request`, and another network than the one
  the radio is on is `409 thread_network_changed`.
- `over` in the answer of `POST /controller/discover` is `network` when a search over both
  places had to go on without Bluetooth. It repeated the request before.
