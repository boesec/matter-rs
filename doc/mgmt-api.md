# Management API

A local HTTP API of the running service: the node's status, the bridged devices, the pairing
data, and reading, checking and writing the configuration file. It is what a web UI or a script
on the same machine talks to. It is optional twice: a build needs the Cargo feature `mgmt-api`
(off by default), and the configuration has to enable it. Everything it does can also be done
with the configuration file and the command line.

The machine-readable contract is [`mgmt-api.openapi.yaml`](mgmt-api.openapi.yaml) (OpenAPI 3.1);
a test keeps its paths and methods equal to the routes the service serves.

## Switching it on

Build with the feature, then add the section to the configuration file:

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
| `GET /status`, `/devices`, `/pairing`, `/config`, `POST /config/validate` | open to clients on the same machine | token |
| `GET /pairing/code` | `403 token_required` | token |
| `PUT /config` | `403 token_required` | token |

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
- Use a long random token (the loader warns below 16 characters), for example
  `openssl rand -hex 32`, and keep it in a file only the service user can read.

## Endpoints

All paths start with `/api/v1`. Answers are JSON, carry `Cache-Control: no-store`, and a request
body may be at most 256 KiB (`413 body_too_large`).

| Method and path | Answer |
|---|---|
| `GET /status` | `version`, the `node` state (`running`, `commissioned`, `window_open`, `fabric_count`; the last three are `null` while the node is not running) and the health of every adapter |
| `GET /devices` | The configured devices: key, name, parts with kind and label, adapter, and `reachable` (`null` until the adapter has added the device) |
| `GET /pairing` | `discriminator`, `vendor_id`, `product_id`, `commissioned`, `window_open`. Never the passcode or a pairing code |
| `GET /pairing/code` | `qr_payload` and `manual_code`. Always needs the token |
| `GET /config` | The configuration file as `toml` text and as `config` JSON, with every secret replaced by `"<redacted>"`, and its entity tag (`etag`, also the `ETag` header) |
| `POST /config/validate` | Body: the TOML text. `valid` and the `diagnostics` (severity, line, column, message) the loader reports; nothing is written |
| `PUT /config` | Body: the TOML text; header `If-Match` with the entity tag. Validates, then replaces the file |

Status and devices describe the configuration the service was started with; a written
configuration takes effect at the next start.

### Errors

Every error has the same shape; `error` is a stable code, `message` is for people:

```json
{ "error": "invalid_config", "message": "the configuration is not valid and was not written",
  "diagnostics": [ { "severity": "error", "line": 3, "column": 9, "message": "..." } ] }
```

| Status | Codes |
|---|---|
| `400` | `bad_request` (the body is not UTF-8 text or cannot be read) |
| `401` | `unauthorized` |
| `403` | `token_required`, `not_local`, `host_not_allowed` |
| `404`, `405` | `not_found`, `method_not_allowed` |
| `412` | `config_changed` (the answer carries the current `ETag`) |
| `413` | `body_too_large` |
| `422` | `invalid_config` (with `diagnostics`) |
| `428` | `if_match_required` |
| `500` | `config_unreadable`, `config_not_shown`, `config_not_written`, `internal` |
| `503` | `pairing_code_unavailable` |

Error messages and diagnostics never contain a secret.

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
  `<name>.bak` with the same permissions. The service therefore needs write access to the
  directory of the configuration file; without it the answer is `500 config_not_written` and the
  file is unchanged.
- **Restart required.** The answer says `"restart_required": true`: the running node keeps the
  configuration it started with until the service is restarted.
