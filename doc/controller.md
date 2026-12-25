# The controller

In controller mode the service is the bridge and, on the same Matter node and the same UDP port,
a Matter controller: it holds a fabric of its own, commissions Matter devices into it, keeps
their structure and their last values, and follows them through one subscription per device.
It is operated with `matter-rs nodes` on the machine of the service, with the
[management API](mgmt-api.md#the-controller) and, in a build with the web UI, on its
[controller page](ui.md#the-controller-page).

What it does not do yet: it sends no commands and writes no attributes to its devices, it does
not offer them to the ecosystems the bridge is paired with, and it does not publish them over
MQTT. It also cannot join a device that another controller already commissioned. Devices are
found on the IP network only (no Bluetooth), and devices that sleep (ICD) are not supported.

The controller is experimental: its interfaces may change.

(For pairing the bridge with ecosystems such as Home Assistant or Alexa, see
[Pairing with controllers](controllers.md).)

## Switching it on

Build with the Cargo feature `role-controller`, and with `mgmt-api` when the HTTP API is wanted:

```sh
cargo build --release --features role-controller
```

Then set the mode in the configuration file. `mode` is a top-level key, so it stands before the
first table header:

```toml
mode = "controller"

[node]
# ...

[controller]
max_nodes = 128          # the default

[controller.attestation]
trust_dir = "paa"        # optional: more trusted root certificates
```

- `mode = "bridge"` (the default) is the bridge alone, as before. A `[controller]` section then
  has no effect, and the validation warns about it.
- `mode = "controller"` in a build without `role-controller` is a validation error that names
  the feature. Such a build contains nothing of the controller and is not larger for it.
- The mode is read at the start; changing it takes a restart, not a reload.
- Every key of `[controller]` is described in the [configuration reference](config.md#controller).

At the first start in controller mode the controller creates its fabric: a random fabric id, its
own certificate authority (a root and an intermediate certificate) and the controller as node
`1`. The fabric is one more fabric of the node; the bridge does not count it as "commissioned",
so the bridge stays commissionable until an ecosystem joins it.

### Changing the mode on a state directory

A service that goes back to `mode = "bridge"` keeps the fabric and the nodes in its state
directory and does not use them: no controller runs, the bridge does not count the fabric, and
a bridge that no ecosystem has joined is not commissioned and has its window open. Back in
controller mode the controller is the one that left, on the same fabric with the same nodes.
This holds for a build with `role-controller`.

**A build without `role-controller` on such a state directory** does not know the controller's
fabric from the fabric of an ecosystem. It counts it: the bridge takes itself for commissioned
(`commissioned` is true and `fabric_count` is one too high, in the management API and on the
broker), keeps its commissioning window closed after a start and does not log that it waits to
be commissioned. Nothing is lost by it, and the ecosystems that were paired go on working. To
pair an ecosystem with such a bridge, open the window by hand with
`matter-rs commissioning open`; the count stays one too high. Running a build with
`role-controller` on the state directory again, in either mode, puts it right. So keep a state
directory that has seen controller mode with builds that have the role, or start a bridge-only
build on a state directory of its own.

## Operating it: `matter-rs nodes`

The commands talk to the running service. Run them as the user of the service or as root.

| Command | What it does |
|---|---|
| `matter-rs nodes status` | The controller's state, its fabric, how many nodes it holds, the trust roots, and what went wrong |
| `matter-rs nodes discover` | The commissionable devices that announce themselves on the network within `--window` seconds (default 5, up to 60); `--discriminator`, `--vendor-id` and `--product-id` narrow the search |
| `matter-rs nodes commission` | Commissions a device with its pairing code; `--label` names the node |
| `matter-rs nodes list` | The nodes: id, label, state, and whether what is known of them is current |
| `matter-rs nodes show <node>` | One node: endpoints, device types, clusters and the last value of every attribute |
| `matter-rs nodes label <node> [text]` | Sets the controller's own name of the node, or clears it without a text |
| `matter-rs nodes remove <node>` | Removes the node; `--wait` says how many seconds to wait for the device (default 30, up to 300, `0` only starts the removal) |

Every command takes `--config` or `--state-dir` to find the service, and `--json` to print its
answer as one JSON object; a failure is then `{"error": {"code": ..., "message": ...}}`. The
exit code is `0` when the service did it, `1` when no controller runs there or the request
failed, `2` on wrong usage.

**The pairing code is never an argument**, where every user of the machine could read it in the
process list. `commission` asks for it on the terminal without showing it. When standard input
is not a terminal it reads the code from there, and `--code-file <path>` reads it from a file
(`-` is standard input). It takes the 11 or 21 digits of the manual code or the text of the QR
code.

```sh
matter-rs nodes discover
matter-rs nodes commission --label "Hall light"      # asks for the code
matter-rs nodes list
matter-rs nodes show 2
matter-rs nodes remove 2
```

### Commissioning

- The steps are printed as they happen. Ctrl-C cancels the commissioning; so does a command
  whose terminal goes away. A commissioning that was cancelled or that failed leaves the device
  commissionable.
- The controller commissions **one device at a time**. A second request while one runs is
  refused (`commissioning_in_progress`).
- A device beyond `controller.max_nodes` is refused (`too_many_nodes`) before anything is sent
  to it.
- A device whose attestation is not accepted is not commissioned, and the answer names the
  findings (see [below](#device-attestation)).
- A commissioning is given up after 180 seconds.

### Nodes, states and freshness

A node is `subscribing` until its subscription stands (after it was added, after a start of
the service, and after its subscription was lost), `subscribed` while reports arrive,
`unreachable` when the device does not answer (the controller goes on trying) and `removing`
while it is being removed. What is known of a node is `current` while it is subscribed and
`last-known` otherwise: after a restart of the service every node is served at once with its
stored structure and values as `last-known`, and turns `current` when the device
has answered. A device that restarts, or that was silent for a while, is subscribed again
without anything to do.

The structure of a node is stored as soon as it is known; the last values are stored at most
every five minutes and when the service stops.

### Removing

`remove` asks the device to drop the controller's fabric and deletes the node in any case. The
answer says what happened on the device: the fabric was removed, or the device could not be
told. In the second case the device still holds the controller's fabric until it is reset to
factory settings; the controller has forgotten the node all the same. A service that is stopped
during a removal ends the removal first and keeps no entry of the node.

## Device attestation

Before a device is commissioned it proves its origin with a certificate chain up to the root
certificate of a Product Attestation Authority and with a Certification Declaration.
Everything that does not hold is a finding, and a device with a finding is refused.

- **Trusted roots** come from the Distributed Compliance Ledger of the Connectivity Standards
  Alliance, fetched over HTTPS at the start and then once a day, and from the files in
  `controller.attestation.trust_dir`. Nothing is built into the program. The fetched roots are
  cached in `paa-roots.cache` in the state directory, so the controller also starts without a
  network. The fetch runs beside the node: it delays neither the bridge nor the start of the
  controller, and a ledger that cannot be reached is shown in `nodes status` while the cached
  roots stay in use.
- **Development devices** (test certificates, as the example applications of the Matter SDK and
  of matter.js have them) are refused by default. `controller.attestation.accept` lists the
  kinds of findings that are accepted for them, for instance `["unknown-root",
  "test-declaration-signer"]`; each accepted finding is logged as a warning. A finding that says
  the proof itself is broken can never be accepted.
- Revoked certificates are not checked.

## The control socket

`matter-rs run` in controller mode listens on the Unix socket `control.sock` in its state
directory. The socket has mode `0600`, and the service also checks who connects: only the user
the service runs as and root are served, everybody else is refused. No token is needed. A
socket file that a killed service left behind is replaced at the next start; a second service
on the same state directory is not.

The socket is an internal interface between the service and the `matter-rs` command of the same
build (one JSON object per line, with a version that both sides check); scripts use
`matter-rs nodes --json` or the management API. It exists on Unix only: on Windows the
controller is operated through the management API. In bridge mode there is no socket.

## When the controller fails

The controller never takes the bridge down. When it cannot start, because its fabric or its
list of nodes in the state directory cannot be read, the service logs the reason and runs as a
bridge; `matter-rs nodes status` and `GET /api/v1/status` show the controller as `failed` with
the reason, and every other request is answered `controller_unavailable`. A state directory
that stops taking writes and a ledger that cannot be reached are shown in the same place while
the controller goes on with what it has.

## What is logged

The log names nodes, states, steps and counts. It never contains a pairing code, a passcode, a
key or a value a device reported, at any level of `log.level`. (`log.engine_level` at `debug`
or `trace` is a different matter: the Matter engine then logs key material, as the
[configuration reference](config.md) warns.)

## Backup: the state directory

Everything the controller knows is in the state directory (`[state] dir`), beside the bridge's
state:

| Path | What it is |
|---|---|
| `engine/controller/fabric` | The fabric: its id, the root and the intermediate certificate |
| `engine/controller/ca/` | **The private keys** of the root and the intermediate certificate, and the identity protection key of the fabric |
| `controller/nodes/` | The nodes: the list, and per node its label, structure and last values |
| `controller/node-ids/next` | The next node id |
| `paa-roots.cache/` | The cached root certificates of the ledger; can be fetched again |
| `control.sock` | The control socket; not part of a backup |

The directory and its files are readable by the user of the service only. Back up the whole
directory, with the service stopped or right after a clean stop, and keep the copy as safe as
the directory itself: **whoever has the keys of the fabric can control every device that was
commissioned into it.** Without the keys the devices cannot be reached again; each one then has
to be reset to factory settings and commissioned anew. Restoring a copy that is older than the
last commissioning loses the nodes commissioned since; those devices still hold the fabric
until they are reset.

## How many devices

`controller.max_nodes` is the most devices the controller holds: 128 by default, 200 at most.
Every device takes a session and a subscription of the node. After a power cut every device
also opens a session of its own while the controller subscribes again; the node has 256
sessions, so beyond about 120 devices such a recovery can take longer.

Measured with simulated on/off devices on one x86_64 Linux machine (release build, log level
`info`); a device with more endpoints and attributes takes more:

| Devices | Memory of the service per device | State on disk per device | All subscribed again after a restart of the service |
|---|---|---|---|
| 50 | about 71 KB | 4.2 KB | within 5 s |
| 128 | about 54 KB | 4.2 KB | within 11 s |

The interop suite repeats the measurement with 50 devices on every push
(`tests/interop/scenarios/test_service_controller_scale.py`).
