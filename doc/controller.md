# The controller

In controller mode the service is the bridge and, on the same Matter node and the same UDP port,
a Matter controller: it holds a fabric of its own, commissions Matter devices into it, keeps
their structure and their last values, and follows them through one subscription per device.
It is operated with `matter-rs nodes` on the machine of the service, with the
[management API](mgmt-api.md#the-controller) and, in a build with the web UI, on its
[controller page](ui.md#the-controller-page).

Its devices are not kept to itself: in a build with the MQTT adapter every one of them is shown
on MQTT, with its values and with `set` topics, and the parts that are switched on are bridged on to the ecosystems the
node is paired with, beside the devices of the adapters: see
[Showing nodes to the outside](#showing-nodes-to-the-outside).

Devices are found on the IP network, and in a build with the feature `ble` also over
Bluetooth, which is how a new Wi-Fi device gets its network: see [Bluetooth](#bluetooth).

What it does not do: Thread devices are not given their network, and devices that sleep (ICD)
are not supported.

It looks for firmware updates of its devices and installs one when it is asked to: see
[Firmware updates](#firmware-updates).

A device can have several controllers at once. The controller joins a device that another
ecosystem already has, lets another ecosystem join a device of its own, and shows and removes
the other administrators of a device: see
[Sharing a device with another ecosystem](#sharing-a-device-with-another-ecosystem).

Until version 1.0 the interfaces of the controller may change between releases.

(For pairing the bridge with ecosystems such as Home Assistant or Alexa, see
[Pairing with controllers](controllers.md).)

## Switching it on

Build with the Cargo feature `role-controller`, and with `mgmt-api` when the HTTP API is wanted:

```sh
cargo build --release --features role-controller
```

A controller without MQTT is a build of its own, described under
[Builds](builds.md#the-minimal-controller).

Then set the mode in the configuration file. `mode` is a top-level key, so it stands before the
first table header:

```toml
mode = "controller"

[node]
# ...

[controller]
max_nodes = 128          # the default
fabric_label = "matter-rs"  # the default: what other ecosystems call this controller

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
| `matter-rs nodes status` | The controller's state, its fabric, how many nodes it holds, the trust roots, what went wrong, and which optional parts (lent radios, Thread, the Thread radio) are not in the build or not configured |
| `matter-rs nodes discover` | The commissionable devices that announce themselves within `--window` seconds (up to 60; without it 15 when Bluetooth is searched and 5 for the network alone, see [Searching](#searching)); `--discriminator`, `--vendor-id` and `--product-id` narrow the search; `--over network\|bluetooth\|both` says where to look ([Bluetooth](#bluetooth)) |
| `matter-rs nodes commission` | Commissions a device with its pairing code; `--label` names the node; `--over` as for `discover`; `--wifi-ssid` and `--wifi-password-file` name the network a device reached over Bluetooth is to join, `--thread-network` the [Thread network](#thread-networks) (feature `thread`); `--topic`, `--no-mirror`, `--read-only` and `--bridge-all` say how it is [shown to the outside](#showing-nodes-to-the-outside) from the start |
| `matter-rs nodes expose <node>` | Prints how the node is shown to the outside, or changes it: `--topic`, `--mirror on\|off`, `--set on\|off`, `--bridge all\|none\|<endpoints>` |
| `matter-rs nodes list` | The nodes: id, label, state, and whether what is known of them is current |
| `matter-rs nodes show <node>` | One node: endpoints, device types, clusters and the last value of every attribute |
| `matter-rs nodes label <node> [text]` | Sets the controller's own name of the node, or clears it without a text |
| `matter-rs nodes remove <node>` | Removes the node; `--wait` says how many seconds to wait for the device (default 30, up to 300, `0` only starts the removal) |
| `matter-rs nodes window open <node>` | Opens a commissioning window on the device and prints its pairing codes, once; `--minutes` says how long it stays open (default 15, 3 to 15) |
| `matter-rs nodes window close <node>` | Closes the commissioning window that is open on the device |
| `matter-rs nodes admins list <node>` | The administrators the device has now, this controller among them |
| `matter-rs nodes admins remove <node> <index>` | Removes another administrator from the device after a confirmation; `--yes` skips the question |
| `matter-rs nodes update list` | What every node runs, the firmware update that was found for it and where, and what the ledger and the folder of update files gave ([Firmware updates](#firmware-updates)) |
| `matter-rs nodes update check [node]` | Asks the ledger and reads the folder now, for one node or for all; installs nothing |
| `matter-rs nodes update status <node>` | The update of one node: what was found, what is in progress, how the last one ended |
| `matter-rs nodes update install <node> --version <number>` | Installs the update that was found, and only that version; follows it to its end unless `--no-wait` is given |
| `matter-rs nodes update cancel <node>` | Cancels the update of the node, as long as the device was not told to apply it |
| `matter-rs nodes radio open` | Lets a machine lend its Bluetooth radio and prints the address to start `matter-ble-proxy` with on it, once; `--minutes` says for how long machines are let in (default 15, 1 to 60) ([A radio on another machine](#a-radio-on-another-machine)) |
| `matter-rs nodes radio close` | Lets no machine in any more and disconnects those that lend their radio |

Every command takes `--config` or `--state-dir` to find the service, and `--json` to print its
answer as one JSON object; a failure is then `{"error": {"code": ..., "message": ...}}`. The
exit code is `0` when the service did it, `1` when no controller runs there or the request
failed, `2` on wrong usage.

Names and other text that a device or another administrator chose (labels, device names, string
values, quoted errors) are printed with every control character and invisible or
text-reordering Unicode character as a visible escape such as `\u{1b}`, so they cannot change
what the terminal shows; with `--json` the same characters are JSON `\uXXXX` escapes.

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

### Searching

`discover` asks the network at once, again after 1.25 seconds and then at doubling intervals
until its window ends. It asks more than once because a device does not repeat an answer within
a second: one that has just answered somebody else says nothing to the first question. A window
shorter than 1.5 seconds has room for one question only (`--window 1`, or `window_s` 1 in the
management API) and can therefore miss a device that is there; so can a lost packet. Five
seconds are enough for three questions.

Without `--window` (`window_s` in the management API) the time depends on what the service
searches. It is **15 seconds when Bluetooth is part of the search**, alone or next to the
network, with an adapter of the machine or a radio that another machine lends: a device that
advertises only about once a second is often missed within a shorter time. It is **5 seconds
for the network alone**: with `--over network`, and where Bluetooth is not built, not switched
on or cannot be used right now. A window that is given is used as it is. `discover` says at the
start for how long it listens, and at the end, also when it found devices, that Bluetooth was
not searched although it was to be, and why.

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
- Two devices may have the same discriminator. When the device that was found refuses the
  passcode, the controller goes on looking for another one, until 10 seconds after it began
  to look. A code whose passcode is wrong is therefore reported after these 10 seconds.
- A wrong passcode costs the device one of the 20 attempts after which it closes its
  commissioning window: a device that refused is not asked again at its other addresses.
- A device that is busy with another controller is asked again every 5 seconds, for up to 60
  seconds, shown as the step `waiting-for-busy-device`. That costs it no attempt. When it stays
  busy, the commissioning fails and says so.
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

## Bluetooth

A new Wi-Fi device is not on the network yet: it announces itself over Bluetooth, and whoever
commissions it tells it which network to join. The controller does that in a build with the
feature `ble` (off by default, Linux only), through the Bluetooth service of the system: BlueZ
(`bluetooth.service`), reached over the system's D-Bus.

```sh
cargo build --release --features role-controller,ble
```

```toml
mode = "controller"

[bluetooth]                 # the section switches Bluetooth on
# adapter = "hci0"          # a certain adapter; without it the first one BlueZ has

[controller.wifi]           # optional: the network devices are told to join by default
ssid = "home"
password = { file = "/etc/matter-rs/wifi-password" }
```

A build without the feature refuses both sections and names the feature. `[bluetooth]` and
`[controller.wifi]` are read at start; a change needs a restart. The password is a secret like
the passcode: give it as `{ env = ... }` or `{ file = ... }` rather than in the file itself,
and leave it out for an open network.

**Searching and commissioning.** With Bluetooth switched on, `nodes discover` and
`nodes commission` look on the network and over Bluetooth at once; `--over network` or
`--over bluetooth` narrows that. `discover` shows how each device answered. A device that is
reached over Bluetooth is told its network, then joins it, and everything after that happens
over the network as for any other device; the commissioning shows the steps
`connecting-bluetooth`, `configuring-network` and `joining-network`.

```sh
matter-rs nodes discover --over bluetooth
matter-rs nodes commission --label "Plug"                    # the default network
matter-rs nodes commission --wifi-ssid guests                # asks for the code, then the password
matter-rs nodes commission --wifi-ssid guests --wifi-password-file /run/secrets/wifi
```

**The Wi-Fi password is never an argument**, like the pairing code. `commission` asks for it
on the terminal without showing it, after the pairing code; `--wifi-password-file <path>`
reads it from a file (`-` is standard input, which then cannot give the pairing code as
well: use `--code-file` for that). An empty password is an open network. The service keeps
the network of a request only for that commissioning. Neither the name nor the password of a
network is logged or part of an answer; the state says only whether a default is configured.

**When it fails.** `device_not_found`: no device with the discriminator of the code answered,
on the network or over Bluetooth; the device is not in pairing mode or out of range.
`network_credentials_missing`: the device needs a network, and neither the request nor the
configuration named one. `network_refused`: the device could not join the network it was
given; the name or the password is wrong, or the device is out of the network's reach (many
devices use 2.4 GHz only). In every case the device stays commissionable.

**Range.** Bluetooth Low Energy reaches about ten metres indoors, less through walls. The
machine with the adapter has to be near the device while it is commissioned, and only then:
afterwards the device is reached over the network.

**A weak signal.** At the edge of the range a connection often lasts only a second or two.
The controller connects again by itself for up to a minute, as long as the passcode session
with the device does not stand yet; `commission` shows `connecting-bluetooth` or
`establishing-pase` for that time. A connection that drops later ends the commissioning. The
log says at the level `debug` how often a connection dropped. When that does not help:

- Bring the two nearer to each other. A USB adapter on an extension cable, away from USB 3
  ports and disks, hears more than one in the back of the machine.
- Have the system bear longer gaps. Linux gives up a connection after 420 ms in which nothing
  was heard, which is little on a weak signal. One command makes that 4 seconds, once and as
  root:

  ```sh
  sudo matter-rs bluetooth setup
  ```

  It shows what it changes, asks, and restarts BlueZ, which disconnects the Bluetooth devices
  connected to the machine. It also makes the setting an iPhone or iPad needs to pair the bridge;
  `sudo matter-rs bluetooth undo` takes both back. All about it:
  [The command](pairing-over-bluetooth.md#the-command). By hand it is this in
  `/etc/bluetooth/main.conf`, in units of 10 ms:

  ```ini
  [LE]
  ConnectionSupervisionTimeout=400
  ```

  and `systemctl restart bluetooth` applies the 4 seconds. This is a setting of the machine
  with the controller, for every Bluetooth LE connection it makes, and only root can change
  it: BlueZ offers a program nothing for it, so the service cannot do it itself. The time has to
  be longer than twice `MaxConnectionInterval` (units of 1.25 ms) times one more than
  `ConnectionLatency`, should the file set these. BlueZ 5.56 or later has the setting under this
  name.

**A device with a desktop.** PipeWire's session manager WirePlumber, which runs on desktops and
on Raspberry Pi OS with a desktop, offers a Bluetooth MIDI service on its machine. The BlueZ
of the controller reads it from every device it connects to, whatever the connection is for.
The MIDI service asks for an encrypted connection, so BlueZ begins a Bluetooth pairing that
nobody accepts, and the connection ends, the next one too: connecting again does not get past
it. It shows as a commissioning that fails while
`connecting-bluetooth` although the signal is good. Matter needs neither the MIDI service nor
a Bluetooth pairing. Switch the MIDI service off on the device
([Pairing over Bluetooth](pairing-over-bluetooth.md#when-pairing-fails)), or, where that is
not possible, keep the BlueZ of the controller from reading it with a drop-in for its unit
(`systemctl edit bluetooth`; the path is Debian's):

```ini
[Service]
ExecStart=
ExecStart=/usr/libexec/bluetooth/bluetoothd -P midi
```

**When Bluetooth cannot be used**, the service starts and works as before: devices on the
network are found and commissioned, and the log says once at start why Bluetooth is not
available. `matter-rs nodes status` and `GET /api/v1/controller` say it at any time:

| `reason` | What it means |
|---|---|
| `not-built` | The build has neither the feature `ble` nor `ble-proxy` |
| `disabled` | There is no `[bluetooth]` section, or it has `enabled = false`; in a build with `ble-proxy` alone also: there is no `[bluetooth.proxy]` |
| `no-remote-radio` | The controller uses radios that other machines lend, and none is connected ([A radio on another machine](#a-radio-on-another-machine)) |
| `no-adapter` | BlueZ runs and has no adapter, or not the one `bluetooth.adapter` names |
| `service-unreachable` | BlueZ or the system's D-Bus does not answer: not installed, not running, or a container |
| `access-denied` | The system does not let the user of the service talk to BlueZ |
| `failed` | Anything else; the log has the details |

The state is asked from the system every time it is shown, and the radio is looked for anew at
every search: an adapter that is plugged in later, or a BlueZ that is started later, is used
without a restart of the service. A request that looks on the network as well goes on there; one that
asks for Bluetooth alone (`--over bluetooth`) is refused with `bluetooth_unavailable` and
the same reason. The service switches the adapter on when it searches, and does not switch it off.
Most systems start BlueZ on demand: there a BlueZ that was only stopped
(`systemctl stop bluetooth`) is started again by the next request of the service, and only a
disabled one stays away and is reported as `service-unreachable`. A search in the first second
after BlueZ started can fail once because the adapter is still being switched on; the next one works.
Later than that, the first search can still miss a device that is there. BlueZ remembers a
device for about 30 seconds after it was last heard, and a search lists it at once; a BlueZ that
has just started remembers none, so the device has to be heard within the window. One that was
just put into pairing mode advertises many times a second and is heard at once. One that has
been waiting for a while may advertise only about once a second, and the radio does not catch
every time: search again or longer then (`--window 30`), or put the device into pairing mode
again.

**The rights of the service.** The service opens no Bluetooth socket and no device itself, so
the hardened unit needs nothing more for it. It needs the right to talk to BlueZ over the
system bus. The package installs a D-Bus policy for that,
`/usr/share/dbus-1/system.d/matter-rs-bluetooth.conf`: the user `matter-rs` may call the
adapter, a device and a GATT characteristic of BlueZ, and nothing else there. (Some systems,
Debian 13 among them, let every user talk to BlueZ; the file changes nothing there.) With the
tarball, copy the file to that directory and run `systemctl reload dbus`. BlueZ itself comes
from the system: `apt install bluez`.

**A container cannot use Bluetooth.** The kernel has Bluetooth sockets in the network
namespace of the host only, so a BlueZ inside a container (LXC, Docker, Podman) finds no
adapter, whatever is passed through to it: the state says `no-adapter`, or
`service-unreachable` where the container has no BlueZ at all. Run the service in a virtual machine that is given
the adapter (USB passthrough), or on the host, or let another machine lend its radio to the
service in the container, which is the next section.

## A radio on another machine

The machine the controller runs on is often not where a new device is: it is a server in the
basement, a container, a virtual machine without a radio. Bluetooth reaches about ten metres.
So the controller can borrow the radio of a machine that stands next to the device, a laptop
or a Raspberry Pi, for the minutes a commissioning takes. That machine runs a small program
that connects to the service and does what it is told: scan, connect to the device, pass
messages on. Everything else stays where it is: the pairing code, the Wi-Fi password, the
fabric and the node registry are the controller's, and after the commissioning the device is
reached over the network and the other machine is no longer needed.

The program is not ours. The service speaks the server side of the
[BLE proxy protocol](https://github.com/matter-js/matterjs-server/blob/main/docs/ble-proxy-protocol.md)
of matterjs-server, version 1, so the client that exists for it works unchanged:
[`matter-ble-proxy`](https://pypi.org/project/matter-ble-proxy/) from PyPI.

**Build and configuration.** The feature is `ble-proxy`, off by default; the
[release packages](builds.md#release-packages) have it. It needs the
management API, where the lending machine connects, and brings it along. It does not need
`ble`: a build without `ble` links no D-Bus code and has lent radios as its only ones. With
both features the controller uses the radio of its own machine and the lent ones together.

```sh
cargo build --release --features role-controller,ble-proxy
```

```toml
mode = "controller"

[management]
enabled = true
listen = "127.0.0.1:8080"          # behind a reverse proxy, see below
token_file = "/etc/matter-rs/token"

[bluetooth]                        # switches Bluetooth on
[bluetooth.proxy]                  # accepts radios that other machines lend
url = "wss://matter.example"       # optional: where those machines reach the management API

[controller.wifi]                  # as with a radio of its own
ssid = "home"
password = { file = "/etc/matter-rs/wifi-password" }
```

`[bluetooth.proxy]` without a served `[management]` is refused when the file is loaded; in a
build without the feature the table is refused by the name of the feature. Like the rest of
`[bluetooth]` it is read at start.

**Lending a radio**, step by step:

1. On the machine of the service, open the way in. It prints the address for the other
   machine, once:

   ```sh
   matter-rs nodes radio open
   ```

   ```text
   machines that lend their Bluetooth radio are let in for 15 minutes
   On a machine next to the device run:
     matter-ble-proxy --server wss://matter.example/api/v1/controller/bluetooth/proxy/<secret>
   ```

   Without `bluetooth.proxy.url` the service does not know under which name it is reached,
   prints the path and leaves the host to you. The management API does the same with
   `POST /api/v1/controller/bluetooth/proxy` for a client with the token.

2. On the machine next to the device (Linux with BlueZ, macOS or Windows; Python 3.12 or
   later), install the client once and start it with that address:

   ```sh
   pipx install matter-ble-proxy
   matter-ble-proxy --server wss://matter.example/api/v1/controller/bluetooth/proxy/<secret>
   ```

3. Back at the service, `matter-rs nodes status` shows `lent radios: 1 of at most 4
   connected`, and searching and commissioning work as with a radio of the machine:

   ```sh
   matter-rs nodes discover --over bluetooth
   matter-rs nodes commission --over bluetooth --label "Plug"
   ```

4. When the device is commissioned, stop the client (Ctrl-C) or close the way in, which
   also disconnects every machine that is in:

   ```sh
   matter-rs nodes radio close
   ```

**Who is let in.** The published client can be given an address and nothing else, no token.
The address therefore carries the admission: it ends in a secret of 32 random bytes that is
made when the way in is opened. Whoever presents it within the time is let in; nobody else
is, and to everybody else the path looks exactly like one the service does not have. The
secret is worth nothing after its time (15 minutes unless `--minutes` says otherwise, 60 at
most), after `radio close`, after the next `radio open`, and after a restart of the service:
it lives in the memory of the service and nowhere else. A machine that was let in stays
connected when the time ends; only letting further ones in ends. The management token is not
used for this route and is never given to the lending machine.

The service never writes the address down: not in its log, not in an error, not in the state
`nodes status` shows. Two other places do, and are yours to mind. The lending machine: the
client logs the address it connects to, and the shell keeps the command in its history. And
a reverse proxy in front of the service, whose access log records request paths unless told
otherwise (the example below switches it off for this path). That is what the short time is
for: an address found later opens nothing.

**Behind a reverse proxy with TLS.** The management API speaks plain HTTP and is meant to
listen on a loopback address with a reverse proxy in front that adds TLS; the lending
machine then connects with `wss://`. The proxy has to pass the WebSocket upgrade on, which
most do only when told. With nginx:

```nginx
server {
    listen 443 ssl;
    server_name matter.example;
    ssl_certificate     /etc/ssl/matter.example.crt;
    ssl_certificate_key /etc/ssl/matter.example.key;

    # The radio of another machine: a WebSocket, admitted by the secret in its path.
    location /api/v1/controller/bluetooth/proxy/ {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_read_timeout 120s;   # the service pings every 15 seconds
        access_log off;            # the path ends in the secret
    }

    # The rest of the management API, as before.
    location / {
        proxy_pass http://127.0.0.1:8080;
    }
}
```

Caddy passes WebSockets on by itself (`reverse_proxy 127.0.0.1:8080`); switch its access log
off for the path or leave it off. The certificate has to be one the lending machine trusts:
with a private certificate authority, give the client its root certificate
(`SSL_CERT_FILE=/path/to/root.pem matter-ble-proxy ...`). Set `bluetooth.proxy.url` to the
outside address (`wss://matter.example`), so that `radio open` prints the whole address.
Without a reverse proxy, in a trusted network, the address is `ws://<host>:<port>/...` of
`management.listen`; then the secret travels in clear text and can be read by anybody on
the way, for as long as it is valid.

**What the lending machine can see and do.** It carries the messages between the controller
and the device and can read what is sent in the clear: that a device with a certain
discriminator is being commissioned, and the first messages of the passcode session. It
cannot derive the passcode from them, and everything after that is encrypted between the
controller and the device, end to end: the Wi-Fi password, a Thread dataset, the
certificates and keys of the fabric pass through it unreadable and unchangeable. What it
can do is disturb: delay or drop messages, refuse to connect, or report a device that is
not there, each of which ends that commissioning with an error and nothing else. It is
never given the pairing code, the management token or anything of the controller's state.
Lend the radio of a machine you would also let commission the device by hand.

**What the service does not trust.** Whatever the client sends is bounded and checked: a
message that is too large or is none of the protocol closes that client's connection and no
other, and never stops the service. At most four machines are connected at a time, a client
that does not answer for 45 seconds is dropped, and a command that is not answered within a
minute fails.

**Several machines.** All connected machines scan. A device belongs to the machine that
reported it first, and the connection to it goes through that one; if that machine goes
away, the device passes to the next one that has seen it. With the feature `ble` as well,
the radio of the service's own machine takes part in the same way. A device that a machine
reported within the last 30 seconds is known to the next search at once: the client reports
a device again only when something about it changed, and a commissioning right after a
search would otherwise wait for news that does not come.

**When the lending machine goes away** in the middle of a commissioning (its program is
stopped, the laptop is closed, the network between them breaks), the commissioning fails at
the step it was in with `commissioning_failed` and says that the Bluetooth radio went away
because the machine that lent it is no longer connected. The device is left commissionable,
nothing of the attempt remains in the controller, and other commissionings and the other
machines are not affected. Connect a machine again and repeat it. One moment is different: once the
device has been told to join its network, the radio is no longer needed, and a device with a
single radio drops Bluetooth then anyway. A machine that goes away from that moment on
changes nothing: the controller looks for the device on the network and completes the
commissioning there, or, if the device never got there, ends it with `network_refused`. What
a device keeps of a commissioning that broke off is the device's own business: most take a
new one at once, some only after their fail-safe timer has run out, a minute or so later.
With no machine connected at all, a search over Bluetooth alone is refused with
`bluetooth_unavailable` and the reason `no-remote-radio`; a search over both goes on over
the network. In a build that also has `ble`, the reason is the one of the machine's own
radio when that cannot be used either.

## Thread networks

A Thread device is not on the IP network either: it announces itself over Bluetooth, and
whoever commissions it hands it the *dataset* of the Thread network it is to join. Once it has
joined, it is reached through a *border router* of that network, a device that sits on both
the Thread network and the local network (many smart speakers, hubs and Wi-Fi routers are
one). The controller does its part in a build with the feature `thread` (off by default):
it keeps the datasets of the Thread networks you have and gives the right one to a device.

**What it is not.** The service runs no Thread stack, and with the feature `thread` alone it
has no Thread radio and forms no network. It uses Thread networks that exist, and it needs
Bluetooth to reach the new device (`ble`, or a lent radio with `ble-proxy`) and a border
router of the network on the same local network as the service. That border router can be
this machine, with a radio stick and the border router agent beside the service: see
[A Thread radio of this machine](#a-thread-radio-of-this-machine).

```sh
cargo build --release --features role-controller,ble,thread
```

```toml
mode = "controller"

[bluetooth]
[thread]                    # the section switches the Thread networks on
```

A build without the feature refuses the section, naming the feature, and knows the command
`matter-rs thread` only to say which feature is missing. In bridge mode the section is
accepted with a warning and does nothing.

### The dataset of a network

The dataset is what a border router gives out for its network: the *active operational
dataset*, as hexadecimal text. Where to get it depends on the border router: OpenThread's own
border router prints it with `ot-ctl dataset active -x`, Home Assistant shows it in its Thread
panel, the apps of other ecosystems under the settings of the Thread network (some do not
give it out at all; a device then has to be commissioned by that ecosystem first and shared
with the controller afterwards, see [Sharing a device](#sharing-a-device-with-another-ecosystem)).

**The dataset holds the key of the network**: whoever has it can join the network. So it is
never an argument of a command, where every user of the machine could read it in the process
list, and the service never gives it out again:

| Command | What it does |
|---|---|
| `matter-rs thread import` | Takes a dataset in. It is asked for on the terminal without being shown; when standard input is no terminal it is read from there; `--file <path>` reads it from a file (`-` is standard input). `--name <name>` gives the network a name of your own (up to 32 bytes), otherwise it is known under the network name in its dataset; `--default` makes it the default. A network cannot be called `.` or `..`: a browser takes such a name for a directory, so the [web UI](ui.md) could not name it. One that got such a name from an older version stays usable and can be forgotten |
| `matter-rs thread list` | The networks that are known: name, whether it is the default, network name, channel, PAN id, extended PAN id, and whether the network key is there |
| `matter-rs thread show <name>` | One network: the same, with the mesh-local prefix, the active timestamp and whether the PSKc is there. **No key is ever printed**, only `present` or `missing` |
| `matter-rs thread default <name>` | Makes a network the default: the one a device is given when its commissioning names none |
| `matter-rs thread forget <name>` | Forgets a network. Devices that joined it stay on it. When the [radio of this machine](#a-thread-radio-of-this-machine) is on it, or cannot say whether it is, the command asks first (`--yes` answers it): once the radio has left, it cannot come back without a copy of the dataset |
| `matter-rs thread routers` | Looks for border routers on the local network, `--window` seconds long (3 by default, up to 30) |

Like `matter-rs nodes`, the commands talk to the running service over its control socket,
take `--state-dir` and `--json`, and exit with 0, 1 or 2 in the same way; the management API
has the same operations under [`/controller/thread`](mgmt-api.md#thread-networks).

- **A network is told from another by its extended PAN id.** Importing a dataset of a network
  that is known replaces its dataset (a network whose channel or key was changed) and keeps
  its name. Two networks cannot have the same name. Up to 16 networks are kept.
- **The first network is the default**, until you choose another one. When the default is
  forgotten, the first one that remains becomes the default.
- **What is accepted.** Anything that reads as a dataset and says its extended PAN id; parts
  the controller does not know are kept as they are and handed on to the device. A *pending*
  dataset (one that says what a network will become) is refused. A dataset without the network
  key is kept and shown with `NETWORK KEY missing`, and is given to no device, because none
  could join with it: a commissioning that names it is refused (`invalid_dataset`), and as
  the default it is not offered.
- **Where it is kept.** In the state directory, in one file that only the user of the service
  can read, like the keys of the fabric. It is part of the [backup](#backup-the-state-directory),
  and that backup is as secret as the network.

### Commissioning a Thread device

```sh
matter-rs nodes commission                           # the default network
matter-rs nodes commission --thread-network garden   # a certain one
```

A device that asks for a Thread network is given the default one, or the one the command
names; a device that asks for Wi-Fi is given the Wi-Fi network as before, and each device says
itself which of the two it wants. A device that asks for a Thread network when none is known
ends with `network_credentials_missing`, before anything of the fabric was given to it.
Naming a Thread network says what the device joins: the default Wi-Fi network of the
configuration (`[controller.wifi]`) is then not offered next to it. `--thread-network` is of
no use together with `--over network` and is refused there.

### Border routers

`matter-rs thread routers` asks the local network for the border routers that announce
themselves (the DNS-SD service `_meshcop._udp`), and prints for each one its name, vendor and
model, the name and the extended PAN id of its Thread network, the name of the known network
with that id (`KNOWN AS`), and the prefix its Thread network is reached through. What a border
router does not say is shown as `-`, never guessed.

The question is sent from a port of its own on every network interface of the host, so the
answers come back to that port alone and the node's own DNS-SD responder is not involved.
**A firewall on the host that drops those answers leaves every border router unseen**: an
empty list says that nobody answered, not that there is no border router. Let UDP answers
from port 5353 in.

### A device that joined and is not reached

After a Thread device has joined its network, the controller looks for it on the local
network and completes the commissioning there. When that fails, the device is usually on the
Thread network and the way from this host to it is missing. The controller then looks into it,
for about three seconds, and where it finds the reason the failure names it (`hint` in JSON)
and says in words what to do:

| Hint | What was found | What to do |
|---|---|---|
| `no-border-router` | No border router of the device's network answered a search on the local network; the failure says how many of other networks did | Put a border router of that network on the local network of the service, or the service on its network; check the firewall of the host (see above); check with `matter-rs thread routers` that the network of the dataset is the one the border router is on |
| `no-route` | A border router of the network answered and names the prefix of its network, and this host has no route to that prefix | A host learns that route from the router advertisements of the border router. Linux takes it only where the interface accepts route information: set `net.ipv6.conf.<interface>.accept_ra_rt_info_max_plen = 64`, and `accept_ra = 2` on a host that forwards IPv6 (a container host, a router) |

**Nothing is said that was not found out.** There is no hint when the search could not be
made, when a border router that answered does not say which network it is on or which prefix
it has, when the routes of the host cannot be read (they are read on Linux only), or when
there is a route: the reason is then another one, and the failure is the plain one. There is
also none when it is not known that the device joined Thread: when a Wi-Fi network was offered
next to the Thread network and the device confirmed joining, nothing tells which of the two
it took. Name the network with `--thread-network` to have the failure looked into.

The device keeps nothing of a commissioning that failed this way for long: its fail-safe
timer runs out and it is commissionable again, as after any failed commissioning.

## A Thread radio of this machine

Without a border router of somebody else, the machine of the service can be one itself: with
a radio stick and OpenThread's border router agent, `otbr-agent`. The agent is a program of
its own, with its own systemd unit, shipped as the optional package
[`matter-rs-otbr`](otbr-package.md). It drives the stick, runs the Thread stack and routes
between the Thread network and the local network. The service only tells it what to do, in a
build with the feature `thread-radio` (off by default, it brings `thread` with it):

```sh
cargo build --release --features role-controller,ble,thread-radio
```

```toml
mode = "controller"

[bluetooth]
[thread]

[thread.radio]
device = "/dev/serial/by-id/usb-…-if00"   # the stick; required
# baudrate = 460800          # the speed its firmware is built for
# flow_control = false       # hardware flow control, where the firmware uses it
# interface = "wpan0"        # the Thread network interface the agent creates
# backbone = "eth0"          # the interface of the local network; the default route's without it
# forwarding = true          # let the agent's unit switch IPv6 forwarding on
```

**One configuration.** The table is all there is to edit. The service reads it to know which
agent to ask, and the unit of the agent starts the agent through `matter-rs thread agent`,
which reads the same table and turns it into the agent's arguments. The
[configuration reference](config.md#thread) describes every key. A build without the
feature refuses the table, naming the feature.

Setting it up, once both packages are installed and the table is written:

```sh
sudo systemctl enable --now matter-rs-otbr    # the agent
sudo systemctl restart matter-rs              # the service reads the table at its start
matter-rs thread radio                        # the state of the radio
matter-rs thread form                         # a new network, after a look around and a question
```

### What the radio does, and only on request

| Command | What it does |
|---|---|
| `matter-rs thread radio` | The state: whether the agent runs and why not, the role of the radio (`disabled`, `detached`, `child`, `router`, `leader`), the network it is on with its channel and under which name the controller knows it, the neighbours with their signal strength, and the versions of the radio's firmware and of the agent |
| `matter-rs thread form` | Forms a new Thread network. It first shows what is around, the IEEE 802.15.4 networks the radio hears (Thread and Zigbee networks both are) and the border routers on the local network, and asks. `--network-name` (up to 16 bytes, `matter-rs` without it), `--name` (the name the controller keeps it under, the network name without it), `--channel` (11 to 26, the radio chooses without it), `--window` (how long to listen for border routers), `--yes` (do not look around, do not ask) |
| `matter-rs thread join [<name>]` | Lets the radio join a network the controller knows, the default network without a name: this machine becomes one more border router of that network |
| `matter-rs thread leave [<name>]` | Takes the radio off its network, after a question (`--yes` answers it). With a name it leaves only the network the controller knows under it; what is confirmed is the network the question showed. A radio that is on another one by then stays on it (`thread_network_changed`). The radio forgets the network; the controller keeps the network it knows, so `join` brings the radio back |

- **Nothing is formed by itself.** Not at the start of the agent, not at the start of the
  service, not when a Thread device is commissioned and no network is known. Without a
  confirmation `form` and `leave` change nothing; a command that cannot ask (no terminal) and
  was not given `--yes` ends with `confirmation_missing`. The management API wants
  `"confirm": true` in the same two requests.
- **Look before you form.** A Thread network that is there already, of a smart speaker or a
  hub, is usually the one to use: import its dataset or let the radio `join` it. A second
  network beside it works, and the devices of the two do not mesh with each other.
- **A radio that is on a network forms and joins no other** (`thread_radio_in_use`); nothing
  is changed then. That also holds for a radio that is switched off and still has the dataset
  of a network. `leave` comes first.
- **The network of the radio is a known network.** The agent makes the key of a network it
  forms. Its dataset goes to the Thread networks of the controller at once, under the name
  given, and becomes the default: the next Thread device that is commissioned is given it,
  and `matter-rs thread show` shows it like an imported one. When it cannot be kept (a full
  disk), the radio leaves the network again, because a network whose key nobody kept is of no
  use.
- **After a restart** of the agent, the service or the machine, the radio is on the same
  network again: the agent keeps it in `/var/lib/matter-rs-otbr`, the controller in its state
  directory. Both belong into the [backup](#backup-the-state-directory); the agent's
  directory holds the network key too.

### When the radio cannot be used

The agent is a separate service, so it can be missing or down while the controller runs. That
stops nothing else: devices on the IP network and on other Thread networks are commissioned
and controlled as before, every request about the radio answers within seconds, and the state
says what is wrong. `matter-rs thread radio`, `matter-rs nodes status`, `GET /controller` and
the log (one line whenever the state changes) name the reason:

| Reason | What it means | What to do |
|---|---|---|
| `agent-not-installed` | The machine has no unit `matter-rs-otbr.service` | Install the package `matter-rs-otbr` |
| `agent-stopped` | The unit is there and not started | `systemctl enable --now matter-rs-otbr` |
| `agent-not-configured` | The unit found no usable `[thread.radio]` table in the configuration file, or a `matter-rs` without the feature | `journalctl -u matter-rs-otbr` says which |
| `radio-missing` | The serial device of the table is not there. The unit tries again every few seconds | Plug the stick in; check `device` (a name below `/dev/serial/by-id/` stays the same across restarts) |
| `radio-silent` | The agent says it got no answer on the serial line | A wrong `baudrate` or `flow_control`, or a stick whose firmware is not a radio co-processor firmware (see below) |
| `radio-incompatible` | The firmware of the stick speaks another version of the protocol than the agent | Flash a firmware that fits the agent's OpenThread state |
| `agent-failed` | The agent ended in another way, or crashed. The unit starts it again. A radio that does not answer while the agent starts shows like this too: the agent then ends with its general error a few seconds after every start | `journalctl -u matter-rs-otbr`; when it ends at every start, what `radio-silent` says |
| `agent-starting` | The unit runs and the agent is not on the bus yet | Wait a moment |
| `access-denied` | The system bus does not let the user of the service talk to the agent | See [the access of the service](#the-access-of-the-service-to-the-agent) |
| `agent-not-answering` | The agent is on the bus and does not answer in time | `journalctl -u matter-rs-otbr` |
| `bus-unreachable` | The system bus cannot be reached | A machine without D-Bus, or a container without the socket of the bus |
| `not-supported` | This is not Linux | |
| `not-known` | The service manager could not be asked why the agent is not there | A machine without systemd; look at the agent yourself |

**Nothing is made up.** While the agent cannot be asked, role, network and neighbours are
`null` in JSON and absent in the text; they are not shown as "disabled" or "none".

### Sticks and their firmware

The agent drives a radio with a **radio co-processor (RCP) firmware**: the stick is only the
IEEE 802.15.4 radio and speaks OpenThread's Spinel protocol over its serial line, the Thread
stack runs in the agent. That is a firmware of its own. A stick as it is sold for Zigbee
(a Zigbee coordinator firmware) or with a network co-processor (NCP) firmware does not work
and usually shows as `agent-failed` at every start, or as `radio-silent`.

Sticks for which an OpenThread RCP firmware exists include those with a Nordic nRF52840 (the
nRF52840 Dongle; OpenThread publishes the firmware sources), with a Silicon Labs EFR32MG21
or MG24 (Home Assistant Connect ZBT-1 and ZBT-2, Sonoff ZBDongle-E) and with a Texas
Instruments CC2652 (Sonoff ZBDongle-P). Take the firmware from the maker of the stick or the
chip, and take `baudrate` and `flow_control` from its documentation: they are properties of
the firmware build, not of the chip, and a wrong value shows as `agent-failed` at every start or as
`radio-silent`. 460800 baud is
common for the Silicon Labs builds, some of them with hardware flow control; a stick whose
chip speaks USB itself ignores the speed. The firmware should be of an OpenThread state near
the agent's ([the package](otbr-package.md) says which); a firmware whose version of the
protocol the agent cannot work with shows as `radio-incompatible`.

**One radio is on one network.** A stick cannot be the Zigbee coordinator of Zigbee2MQTT or
ZHA and the Thread radio of this machine at the same time: the firmware is one or the other,
and two programs cannot share a serial line. Running Zigbee and Thread side by side takes two
sticks. "Multiprotocol" firmware, which puts both on one radio behind a further daemon, is
not supported by the package. Thread and Zigbee share the 2.4 GHz channels 11 to 26; `form`
shows the networks it hears with their channels, so a free one can be chosen with `--channel`.

matter-rs is tested against OpenThread's simulated radio, with the agent and the unit as they
are shipped. Which sticks were tried is not part of this document yet.

### The access of the service to the agent

The agent runs as root, because it creates a network interface and sets routes; its unit
gives it the capabilities for that and no others. The service stays what it is: its own
user, without any capability, and it is not root for the radio either. It talks to the agent
over the system bus, where the package `matter-rs-otbr` lets exactly two users in:

- **root**, without limits;
- **`matter-rs`**, the user of the service, for the agent with the interface name `wpan0`,
  and only to read and write its properties, to scan, to attach to a network and to leave it.
  Everything else the agent offers stays closed to it: resetting the radio to factory state,
  commissioning other border routers, registering prefixes and services.

What that means: the properties of the agent include its active dataset, **with the network
key**. The service has that key in its own store for every network the radio formed or joined
through it, so nothing new is opened there; but it could also read the key of a network the
agent was given in another way, and replace the agent's network. Whoever can act as the user
`matter-rs` can do the same. The bus cannot tell single properties apart, so this cannot be
made narrower with the agent as it is.

With another `interface` than `wpan0` the name of the agent on the bus is another one: copy
`/usr/share/dbus-1/system.d/matter-rs-otbr.conf` to `/etc/dbus-1/system.d/` and put the
interface name in. The service reads the state of the agent's unit from the service manager
as well, which every user may.

No dataset and no key is ever in a command line argument, an environment file, a log line, an
answer of the command line or the API, or an error: a network goes from the agent to the
store of the controller and back over the bus, and from the store to a device over the
encrypted commissioning session.

### Routing between the Thread network and the local network

A border router forwards IPv6 packets between the two networks, which the Linux kernel does
only when told to. `matter-rs thread agent`, the command of the agent's unit, therefore sets
three kernel settings before it starts the agent:

| Setting | Value | Why |
|---|---|---|
| `net.ipv6.conf.all.forwarding` | `1` | Forward between the interfaces |
| `net.ipv6.conf.<backbone>.accept_ra` | `2` | With forwarding on, the kernel ignores router advertisements unless told otherwise: the machine would lose its own IPv6 address and default route on the local network |
| `net.ipv6.conf.<backbone>.accept_ra_rt_info_max_plen` | `64` | Take the routes other border routers announce |

This makes the machine an IPv6 router between its interfaces. Where that is not wanted, or
where the machine sets these itself, write `forwarding = false`: nothing is changed then, and
devices on the Thread network are reached from other machines only when forwarding is on in
some other way. The settings are not taken back when the agent stops.

The other machines of the local network (the phone of an ecosystem, another controller)
reach the Thread devices when they accept the route the border router announces. The machine
of the service itself reaches them over the Thread interface directly.

**Not set up: the packet filter.** OpenThread's border router also filters what is forwarded
into the Thread network; [the package](otbr-package.md#what-the-package-does-not-set-up) says
exactly which sets and rules that takes and why they are left to the administrator.

## Showing nodes to the outside

A node of the controller is shown in two ways, and each node has its own settings for them.
They are kept with the node in the state directory, not in the configuration file, and are
changed with `matter-rs nodes expose`, with the
[management API](mgmt-api.md#the-controller) and on the
[controller page](ui.md#the-controller-page) of the web UI. At the commissioning they are given
with the options of `matter-rs nodes commission` or in the form of that page, which offers all
of them but the topic name.

| Setting | Default | Command | What it does |
|---|---|---|---|
| Topic name | made from the label: `Hall lamp` becomes `hall_lamp`; `node-<id>` without a label | `--topic <name>` | The name of the node in MQTT topics: one topic level of up to 64 bytes without `/`, `+`, `#`, unique among the nodes. A new label does not change it |
| Mirrored | on | `--mirror on\|off` (`--no-mirror` at the commissioning) | Whether the MQTT adapters show the node |
| `set` | on | `--set on\|off` (`--read-only` at the commissioning) | Whether `set` messages for the node are carried out, the one that installs a [firmware update](#firmware-updates) included. Concerns MQTT only |
| Bridged on | nothing | `--bridge all\|none\|<endpoints>` (`--bridge-all` at the commissioning) | Which parts are offered to the ecosystems the node is paired with: all, also parts the device gets later, or the listed endpoints |

```sh
matter-rs nodes commission --label "Hall lamp" --bridge-all
matter-rs nodes expose 2                      # the settings, the parts, and what is no part
matter-rs nodes expose 2 --topic hall --set off
matter-rs nodes expose 2 --bridge 1,3
```

**Parts.** What can be shown of a node are its parts: the endpoints whose device type is one of
the [device kinds](config.md#devicesid) of the bridge, each with the attributes the device
serves there. `matter-rs nodes expose <node>` lists them with endpoint, kind and label, and
lists every other endpoint with the reason it is no part (a device type the bridge has no kind
for, a cluster of the kind that is missing). An endpoint that is no part cannot be bridged on.

**On MQTT.** With an MQTT adapter in the configuration, every mirrored node has topics below
the adapter's instance name: `<name>/status/nodes/<topic>/...` and `<name>/set/nodes/<topic>/...`.
The topics, the payloads, what happens to a `set`, the clean-up and the optional Home Assistant
discovery are described in the [MQTT contract](mqtt.md#6-the-devices-of-the-controller);
`mirror_nodes = false` in the adapter table shows no node on that broker.

**Bridged on.** A part that is bridged on is a bridged device of the node, like a device of an
adapter: one bridged device per part, named after the node (and the part's label, where the
device gives one). It has the values the device reports and is reachable while the device
answers. When the node gets another name (`matter-rs nodes label`), so do its bridged devices:
they stay on the node, and the ecosystems are told the new name. A name an ecosystem gave a
bridged device itself, where it writes the name to the device, stays instead, whatever the node
is called from then on; it ends when bridging is switched off for the part or the node is
removed. A command of a controller of an ecosystem is passed on to the device and answered when
the device has answered: what the device refuses, and what does not reach it, fails at that
controller. The bridged device keeps its endpoint number over restarts of the service, and it is
gone when bridging is switched off for the part or the node is removed. A part appears once the
device has reported the values its kind needs. Every part that is bridged on takes an endpoint
of the node, as a configured device does. Without `node.max_endpoints` the node has room for a
quarter more endpoints than the configured devices need, at least 16, and in `controller` mode
for 32 more on top, for the parts; to bridge on more, set
[`node.max_endpoints`](config.md#node) (it counts everything, the 32 are not added to it). A part
that finds no room is not bridged on, which the log says at `warn`, once, with the value
`node.max_endpoints` needs at least; the others are not concerned. It is tried again when room
appears, whether or not its device reports anything: at once when another part of a controlled device is taken off the node, and once a minute for
endpoints that configured devices have given up. Parts that wait are tried in the order of their
node id and endpoint, and come before a part that is switched on at that moment.

**Power and energy.** A part whose endpoint is also an Electrical Sensor, as a plug that
measures is, is bridged on with the sensor: the bridged device has the Electrical Sensor device
type beside its own and the sensor's clusters (Electrical Power Measurement, Electrical Energy
Measurement, Power Topology) on the same endpoint, so the readings take no endpoint of their
own, and a plug that does not measure looks as it always did. Nothing of it is made up here:

- The features, the revisions, the attributes and the events of the two measuring clusters are
  the ones the device lists, and the values, accuracies and ranges are the ones it reports, as
  64-bit numbers and structures unchanged; a reading the device reports as null is null. The
  ecosystems are told a reading when the device reports a new value, at the device's own rate;
  a value that did not change is not reported again, and no reading is written to the state
  directory.
- The events of the energy measurement (`CumulativeEnergyMeasured`, `PeriodicEnergyMeasured`)
  and of the power measurement are passed on as the device sends them. The times inside them
  are the device's.
- A measuring cluster is served only complete. When the device does not list something the
  specification requires of it, or has not reported a required value (yet), that cluster is
  left out; an optional reading without a value is left out alone. It appears once the device
  has reported it. A value in a shape its attribute does not have (a text where a number
  belongs) is no value: it is not passed on and counts as not reported. With neither measuring cluster left there is no sensor, and the part is
  bridged on as its kind alone.
- The Power Topology says what the sensor measures, in the endpoint numbers of the device,
  which mean nothing on this node. So the bridged device says the one thing that can be said
  here, that the sensor measures its own endpoint (`TreeTopology`), and only where that is what
  the device says:

  | The device says | Bridged on with the sensor |
  |---|---|
  | `TreeTopology`: its endpoint and those below it | when the endpoint has none below it |
  | `NodeTopology`: its whole node | when the part is the device's only part |
  | `SetTopology`: the endpoints it lists in `AvailableEndpoints` | when the list holds the endpoint itself and nothing else, and the endpoint has none below it |
  | `SetTopology` with another list, an empty one or none reported; `DynamicPowerFlow`; anything else | never |

  The list of a `SetTopology` is a value the device reports: the sensor appears when the list
  arrives and goes when the device reports another one, in place like every other change of
  the sensor. Where the sensor is left out, the log says so at `info` with the reason, once
  per reason, and the readings stay available [on MQTT](mqtt.md#61-power-and-energy).
- The clusters are read-only here: a write or a command on them is refused.
- A sensor that comes or goes later (a firmware update of the device, a required value that
  arrives) changes the bridged device in place: it keeps its endpoint number, and the
  ecosystems see its device types and clusters change.

An endpoint that is an Electrical Sensor and nothing else is no part and is not bridged on.

Whether a part that is switched on really is bridged on is said by `matter-rs nodes expose
<node>` in the column `BRIDGED`, by the management API as the part's `outcome` and by the web UI:

| `BRIDGED` | `outcome` | Meaning |
|---|---|---|
| `yes` | `bridged` | The part is a bridged device of the node |
| `no room` | `no-room` | Not bridged on: the node has no endpoint left. Take off another device, or raise `node.max_endpoints` and restart the service; the answer names the value needed (`max_endpoints_needed`) |
| `refused` | `refused` | Not bridged on for another reason, which the log names |
| `not known yet` | `unknown` | The service does not know yet: the setting was changed a moment ago, or the device has not reported the values the kind needs |
| `-` | `null` | The part is not switched on |

`matter-rs nodes expose` with an option prints the state right after the change, when the outcome
is often not known yet; without an option it prints the state as it is then.

After a restart of the service the parts are there again before the node answers the
ecosystems, with the values the service stored last and marked unreachable until their device
answers: an ecosystem that is shown a node without some of its devices may take them for
removed, with their rooms and names. The service stores the values of a device every five
minutes and when it is stopped in order. A part whose values were never stored, because the
service was killed shortly after the device was commissioned, cannot be put back this way: it
appears with the first report of its device, which can be after the ecosystems were answered.
A controller that cannot start delays nothing; the node then answers without the parts.

The device ids of the configuration that begin with `node:` are reserved for these bridged
devices and are refused there.

A node that is the service's own node (the controller can commission the bridge it runs beside)
is listed like any node, but its parts are never bridged on: they would be the bridge's own
devices a second time.

## Groups

A group is several endpoints of the controller's nodes that **one message** switches: the lamps
of a room go on at the same moment instead of one after the other, however many there are. The
controller makes the group on every member device and sends the commands; the devices need
nothing but the Groups cluster. Groups are part of builds with the Cargo feature `groups` (in
the default build); a build without it has neither the command nor the routes nor the topics.

```sh
matter-rs groups create "Living room"        # prints the group with its id and topic name
matter-rs groups add 1 2                     # every endpoint of node 2 that serves groups
matter-rs groups add living_room 3 --endpoint 1
matter-rs groups list
matter-rs groups on living_room
matter-rs groups level 1 128                 # a member that is off switches on
matter-rs groups remove 1 3
matter-rs groups delete 1                    # asks first
```

| Command | What it does |
|---|---|
| `list`, `show <group>` | The groups with their members and where each member stands |
| `create <name> [--topic <name>] [--read-only]` | A new group without members. The name has up to 64 characters |
| `change <group> [--name <text>] [--topic <name>] [--set on\|off]` | The name, the topic name or the `set` switch. No device is concerned |
| `add <group> <node> [--endpoint <n>] [--wait <s>]` | Makes an endpoint of a node a member; without `--endpoint` every endpoint of the node that serves the Groups cluster |
| `remove <group> <node> [--endpoint <n>] [--wait <s>]` | Takes an endpoint, or every member endpoint of the node, out of the group |
| `delete <group> [--wait <s>] [--yes]` | Deletes the group after a confirmation: every member device drops it |
| `on`, `off`, `toggle <group>`, `level <group> <1-254>` | Sends the command to the group |

A group is named by its id or by its topic name. `--json` prints every answer as JSON, and
`--state-dir` names the state directory as for `matter-rs nodes`. The
[management API](mgmt-api.md#groups) offers the same operations, and MQTT the commands
([MQTT contract](mqtt.md#63-groups)).

**How many.** The controller keeps 32 groups with 256 members each. The next group is refused
(`too_many_groups`) until one is deleted; `matter-rs groups list` says how many of them there
are. Every group has a key of its own, so 32 is also the number of group keys the controller
holds. A device has limits of its own, often three keys and a handful of groups for each
fabric: a device that is to be in more groups than it has room for refuses the next one
(`no-room`, see below) and stays in the ones it has.

Earlier versions held five group keys, and so five groups. An update keeps them.
After going back to such a version with more than five, the devices of the controller stay and
the first five groups work; the others are kept and work again after the next update. An
ecosystem that stored more than five group keys on the node does not reach it until then.

### What a member device is given

A device follows a group when it has four things, and the controller gives them in this
order: the **key** of the group (every group has a key of its own), the entry that maps the
group to that key, the **membership** of the endpoint, and an **access entry** that lets the
group operate that endpoint. They are taken away in the reverse order. So a device never acts
on a group it has no key for, and never keeps a right for a group it left.

The access entry is as narrow as it can be: its only subject is the group, its privilege is
"operate", and its targets are exactly the member endpoints of that device. Nothing of another
administrator is touched: the controller reads and writes only the entries of its own fabric,
changes only those of the group at hand, writes everything else back as it was (its own
administrator entry first of all), and never writes a list in which that entry is missing.

### Done, pending, refused

Every member is in one of three states, and every answer and `show` says which, with a reason:

| State | Meaning |
|---|---|
| `done` | The device has the current key of the group and the endpoint is a member |
| `pending` | The device was not given all of it yet: it is off, it did not answer, or an attempt failed in a way that may pass. The controller tries again by itself |
| `refused` | The device said no. `kind` is `no-groups` (the endpoint has no Groups cluster), `no-room` (the device has no room for another group or key) or `refused` (anything else the device answered). It is not asked again until the member is added again |

What is wanted is stored before any device is asked. **A device that is off when a member is
added or removed is given the change when it is back**, also when the service was restarted
meanwhile: the controller asks a device after every change, as soon as its subscription stands
again, and every two minutes while something is owed. `add`, `remove` and `delete` wait up to
`--wait` seconds (15 by default, 120 at most) for the devices and then answer with the state
reached; the rest goes on in the background. Repeating a command is harmless: every step
either finds its result or overwrites it.

A device that refuses changes nothing for the others, and nothing of the group stays on it.
`add` for an endpoint that is known to have no Groups cluster is refused at once
(`no_groups_cluster`) and the group is not changed.

### Removing members: a new key

When a member is removed (or its node is [removed](#removing) from the controller, which takes
it out of every group), **the group gets a new key at once**. The device that left is told to
drop the group; but even one that cannot be told, because it is off or was reset, cannot follow
the group any more, since nobody uses the old key.

The controller sends with the new key from that moment. Every remaining member is `pending`
until its device has the new key; one that is reachable has it within a moment. **A member
that is off at that time does not hear the group until it is back** and was given the key; it
is `pending` with that reason all the while, and the commands for the group name it as not
ready. The group stays usable for every member that has the new key.

Devices that still have to drop a group are listed as `leaving` with the group until they did.
A group id is used again after its group was deleted, always with a new key.

### What a command does

`on`, `off`, `toggle` and `level` are sent once, as one message to all members. **Nobody
answers a message for a group**, so the answer says `sent`, and names the members that are not
ready to hear it (`pending` or `refused`). What the devices did is what they report through
their subscriptions: `matter-rs nodes show <node>`, the status topics of the nodes, the bridged
devices. `level` is Matter's `MoveToLevelWithOnOff`: a light that is off switches on. A member
that has no level ignores it.

A command needs a network interface with IPv6 that multicast can be sent on
(`network_unavailable` otherwise). Devices on a Thread network hear a group only when the
border router forwards the multicast of the group to them.

**Only a device on the Matter port hears a group.** The message goes to the multicast address
of the group and to UDP port 5540, as Matter says and as every controller sends it; the port a
device answers on is no part of a group. Devices listen for their groups on the port they run
on, which is 5540 for a device of its own. A device that runs on another port (one of several
Matter nodes on the same machine, as some software bridges are) takes the group, is `done`,
and never hears a command for it: the controller cannot tell, since nobody answers. Switch
such a device on its own.

### When the fabric was restored, and when the record cannot be read

The keys of the groups are kept in the state directory and given to the Matter engine at every
start. When the engine had to [restore the controller's fabric](#when-the-controller-fails) it
is given them again without anybody asking.

A record of the groups that cannot be read is left as it is and logged; the controller runs,
and every request about groups answers `groups_not_enabled` with the reason until the record is
restored from a backup or removed (the member devices then keep what they were given, until
they are reset or the groups are made again).

## Sharing a device with another ecosystem

A Matter device keeps a list of its administrators: every controller that commissioned it has a
fabric of its own on the device, and all of them control it side by side. The device, not any
controller, is where that list lives, so the controller reads it from the device every time.

### Joining a device another ecosystem already has

Open the device for a further controller in the ecosystem that has it (Google Home, Apple Home,
Alexa and Home Assistant call it sharing the device, pairing mode or "add to another app"). The
ecosystem shows a pairing code for the window it opened. Commission the device with that code
like any other device:

```sh
matter-rs nodes commission --label "Hall light"      # asks for the code the ecosystem showed
```

Nothing is different from a first commissioning: the device's attestation is checked against
the same policy, the node counts towards `controller.max_nodes`, and the ecosystem keeps the
device. Removing the node here later takes only this controller off the device.

### Letting another ecosystem join a device of the controller

```sh
matter-rs nodes window open 2                # prints the manual code and the QR text
matter-rs nodes window open 2 --minutes 5
matter-rs nodes window close 2
```

`window open` opens a commissioning window on the device and prints two forms of one pairing
code: the 11 digits to type and the text of a QR code. Enter one of them in the other
ecosystem.

- **The code is made for this one window.** The controller draws a new passcode every time and
  hands the device only what it needs to check that passcode. The setup code printed on the
  device is not used and need not be known; a window opened with it is not offered.
- **The code is shown once**, to whoever ran the command or sent the request, and nowhere else:
  it is not stored, not logged at any level, not published over MQTT, and no later command
  prints it again. If it is lost, close the window and open a new one.
- **The window closes by itself** after 15 minutes, or after `--minutes` (3 to 15; anything
  else is refused), and as soon as a controller has commissioned the device through it.
  `window close` closes it early.
- **One window at a time.** While a window is open on the device, whoever opened it, another
  `window open` is refused (`window_already_open`) and changes nothing; `window close` closes
  also a window of another administrator. `window close` without a window is `no_window_open`.
- A device that does not answer is `node_unreachable`; one that answers and refuses is
  `device_refused`, with the status it gave. A node the controller does not have is
  `unknown_node`.

### The name of the controller on a device

Other ecosystems list the administrators of a device with the name each one gave its fabric.
The controller names its own fabric `matter-rs`, or what `controller.fabric_label` says (at
most 32 bytes of UTF-8 without control characters):

```toml
[controller]
fabric_label = "Cellar controller"
```

- The name is set whenever the subscription of a node stands and the device reports another
  one: right after a commissioning, for devices that were commissioned earlier and after the
  key was changed (which takes a restart). A device that has the name already is sent nothing.
- A device takes a name once: it refuses one that another of its fabrics has. So give each
  controller of a household a name of its own. A device that refuses stays as it is, is named
  once in a warning with the reason, and is asked again after the next start.
- A device that cannot be reached gets the name with its next subscription.
- `fabric_label = ""` leaves the names on the devices alone, whatever they are.

### The administrators of a device

```sh
matter-rs nodes admins list 2
matter-rs nodes admins remove 2 3            # asks before it removes
```

```text
INDEX  VENDOR  FABRIC            NODE ID           OURS  LABEL
1      65521   5A1C0F3E9B2D4471  0000000000000002  yes   matter-rs
3      24582   00000000000011AA  89ABCDEF01234567  -     Google Home
```

`INDEX` is the device's own number for the entry (its fabric index), `VENDOR` the vendor id of
the administrator, `FABRIC` its fabric id, `NODE ID` the id the device has there and `LABEL`
what the administrator called its fabric, which many leave empty; this controller's is the one
it [set](#the-name-of-the-controller-on-a-device). The
entry marked `OURS` is this controller. What a device does not say, and an empty label, is shown
as `-`; nothing is guessed.

`admins remove` takes another administrator off the device: that ecosystem loses the device,
and only commissioning it there again brings it back. So the removal is confirmed.

- The command reads the list, shows the entry and asks; only `y` or `yes` removes. `--yes`
  skips the question, for scripts; without a terminal and without `--yes` nothing is removed.
- The request carries the vendor id and the fabric id of the entry next to its index. The
  controller reads the list from the device again right before it removes, and removes only an
  entry that still has all three (`admin_changed` otherwise). An index alone is no name: a
  device hands a freed index out again. `--vendor-id` and `--fabric-id` pin the entry in a
  script that already knows which administrator it means.
- A request without the two is refused (`confirmation_missing`), and one for an index the
  device does not have is `unknown_admin`. An entry whose vendor id or fabric id the device
  does not say cannot be confirmed from the list.
- **The controller's own entry is never removed this way** (`own_fabric`): `matter-rs nodes
  remove` takes the controller off a device and forgets the node.

Windows and administrators are operated on the command line, through the management API and on
the [controller page](ui.md#the-controller-page) of the web UI; there is no MQTT topic for
either.

## Firmware updates

The controller can give a device it controls a new firmware over Matter (OTA). It looks for
updates by itself and **never installs one by itself**: an update is installed when you ask for
it, for one device and one version. While a device applies an update it is gone from the
network for a short time, and going back to the old version is usually not possible.

```sh
matter-rs nodes update list                      # what every node runs, and what was found
matter-rs nodes update check                     # ask the ledger and read the folder now
matter-rs nodes update status 2                  # one node: found, in progress, the last result
matter-rs nodes update install 2 --version 6650  # install exactly this version on node 2
matter-rs nodes update cancel 2                  # end the update of node 2
```

`install` prints the steps as they happen and ends with exit code `0` when the device runs the
new version, `1` otherwise; `--no-wait` only starts the update. Interrupting the command does
not cancel the update, `cancel` does. The same functions are in the management API
([`/controller/updates` and `/controller/nodes/{node}/update`](mgmt-api.md#the-controller)) and on
the [controller page](ui.md#the-controller-page) of the web UI.

**Over MQTT** the state of every mirrored node is published, and an update that was found can be
started, also from the `update` entity of Home Assistant
([the MQTT contract](mqtt.md#64-firmware-updates)). Know what that means: **whoever may write to
the broker can start an update that was found**, without being asked again. They cannot choose
what is installed: only the version the service itself found is accepted, and no address or file
is ever taken from MQTT. If that is too much for your broker, switch `set` off for the node
(`matter-rs nodes expose 2 --set off`, which also stops its other commands over MQTT) or forbid
writing to `<name>/set/nodes/+/update` in the broker's access rules. Checking and cancelling are
not possible over MQTT.

### Where updates come from

| Source | What it is | Needs the internet |
|---|---|---|
| The ledger | The Distributed Compliance Ledger of the CSA. A vendor may enter the software versions of a product there, and for each an update file: its address, size and digest | yes |
| The folder | `controller.updates.dir`: a folder of update files (`*.ota`, the Matter OTA image format) that you fill yourself, for example with a file from a vendor's site or of your own development device | no |

```toml
[controller.updates]
# check = true                    # ask the ledger; `false` never asks it and downloads nothing
# refresh = "24h"                 # how often it is asked again
dir = "/var/lib/matter-rs-updates"  # your own update files; optional
# max_image_size = 256            # megabytes; a larger file is not offered
# max_cache_size = 512            # megabytes for the service's own copies while installing
```

The [configuration reference](config.md) has every key. Changing one takes a restart.

- **The folder.** Each file says in its header which vendor, product and version it is for, and
  which versions it can be applied to; the name of the file does not matter beyond the ending
  `.ota`. A file that cannot be read, or is larger than `max_image_size`, is named in
  `update list` with the reason and skipped; the others are used. A file that is added is found
  within a minute and by every `list`, `status`, `check` and `install`, without a restart. The
  service only reads the folder: it never changes or deletes a file of yours, so the user of
  the service needs no more than read access.
- **Both have the same version:** the file of the folder is used, and nothing is downloaded.
  Otherwise the higher version wins. `update list` and `update status` show the source of what
  was found.
- **A file of the folder is judged by its own header.** What the ledger says about the same
  version does not count for it. Vendors may state the lowest version an update can be applied
  to in the ledger only and not in the file (Eve does), and then a file in the folder is
  offered to a device that is older than that. For such a device leave the file out and let the
  ledger find the version, or install the one in between first.
- **Which version is found.** The highest one that is newer than what the device runs, that
  the vendor has not withdrawn, that can be applied to the version the device runs, and that
  has a usable file. The ledger's newest entry is not always that one: where it has no file or
  does not apply yet, an older one that does is found, and after installing it the next one.
- **What the answers mean.** `up to date`: the ledger lists the product and nothing newer.
  `no information`: the ledger has no entry for the product, or it is not asked, and the folder
  has nothing newer. **That does not mean the device is current**, only that nobody here knows.
  `<version> is listed, no file`: the ledger lists a newer version without a file that can be
  used, or without any details about it, and `update status` says what is missing; such a
  device gets its updates through the vendor's app. `takes no updates`: the device does not
  have the Matter update function. `not known`: the device has not said what it runs, or a
  ledger was not heard yet.
- **What cannot be read costs only itself.** A ledger that cannot be asked, or an entry of it
  that cannot be read, is named with the reason (`update status`); everything else is used,
  and what was known before stays. The service asks again after 15 minutes. Until then a
  device is not called up to date because of what could not be read. What the ledger said is
  not kept across a restart: the service asks again when it starts.

### What is contacted on the internet, and when

| Who | When | What is sent |
|---|---|---|
| The ledger, `https://on.dcl.csa-iot.org` (and `https://on.test-net.dcl.csa-iot.org` only with `testnet = true`) | When the service starts, once per `refresh`, within a minute after a device of a new product was commissioned, and with `update check` | Requests that name a vendor id, a product id and a software version. Nothing of the installation, no account, no identifier of a device |
| The address of the update file that the ledger states, a server of the vendor | Only after `update install`, for that one file | A plain download request |

With `check = false` neither happens; the folder works as before. All of it is HTTPS with the
root certificates of the system; a redirect never leaves HTTPS, an answer has a size
limit and a time limit, and a file is given up when it grows past the size the ledger states.
(`ledger_url` names a stand-in ledger for tests, which may be plain HTTP on the loopback
interface only. Whoever answers there decides which files are offered to your devices.)

### What an installation does

1. The request names a node and a version. It is refused unless that version is what was found
   for the node at that moment (`update_not_found`).
2. The file is copied from the folder, or downloaded, into a folder of the service's own in the
   state directory (`update-image.cache/`, readable by the user of the service only). Nothing
   of an address or a file name becomes part of a path there. The copy must have exactly the
   size, and for a file of the ledger the digest, that was stated; its header must name the
   vendor, the product and the version that were asked for, and its content must match the
   digest in the header. Otherwise the update ends there and the device is never told.
3. The device is told that there is an update, asks for it, fetches the file from the service
   and applies it. The controller waits until the device is back and reports the new version.
4. The copy is deleted, however the update ended. What an update left behind when the service
   was killed is deleted at the next start.

**One update at a time.** While one is in progress, a further installation is refused
(`update_in_progress`), for the same node or another; nothing is queued, so nothing is
installed minutes after you confirmed something else. `cancel` ends an update while its file is
downloaded or sent; once the device was told to apply it, it cannot be taken back.

**The result stays readable.** `update status` shows how the last update of a node ended
(`updated`, or a name for why not, with a sentence), until the node is removed; it is kept
across restarts. **When the service stops during an update**, the update is not resumed: after
the start it is shown as `interrupted`, with the version the device runs now, which tells
whether the device had already taken it. It can be asked for again.

### Which devices get updates this way

Entering update files in the ledger is up to each vendor, and many do not. The public ledger
on 30 December 2026, looking at the newest software version of each product (all products of
IKEA and Eve, a sample of the others):

| Vendor | Products looked at | Newest version has an update file |
|---|---|---|
| IKEA | 41 | 27 |
| Eve | 33 | 20 |
| TP-Link (the plugs Tapo P100M and P110M) | 11 | 0 |
| Signify (Philips Hue) | 8 | 0 |
| Aqara | 8 | none of them lists a software version at all |

A device whose vendor enters no files is updated through the vendor's app or hub as before, or
from the folder when the vendor publishes the file elsewhere.

**Thread devices.** An update is a long transfer to the device, through the border router of
its Thread network. Home Assistant
[documents](https://www.home-assistant.io/integrations/matter/) that updates of Thread devices
fail behind Apple border routers (HomePod, Apple TV); expect the same here, since the transfer
is the same. A border router of another make, or the
[Thread radio of this machine](#a-thread-radio-of-this-machine), does not have that limit.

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

### Do not remove the controller's fabric from this node

The controller's own fabric is one of the fabrics of this node, beside those of the ecosystems
the node is paired with. Each of those ecosystems is an administrator of the node, lists all
its fabrics (as "connected services" or similar) and can remove any of them, the controller's
included. It is listed there with the label `controller.fabric_label` gives it, `matter-rs` by
default; with `fabric_label = ""` it has no label and is told by its vendor id only.

**Do not remove it there.** The controller needs that fabric to reach every one of its
devices, so it does not accept the removal:

- It notices the removal at once, says so in the log, and installs the same fabric again from
  its own record in the state directory, as a start of the service does. The devices are
  subscribed again without a restart; nothing is commissioned again.
- Until the fabric is back, no device of the controller is subscribed or reachable: the nodes
  are `unreachable` in `matter-rs nodes` and the management API, their `reachable` item on the
  broker is false, their parts on the bridge are not reachable, and requests are answered
  `controller_unavailable`. The state of the controller stays `running`, and its `reason` says
  that the fabric is missing and why.
- When the fabric table of the node is full at that moment (the removing ecosystem, or another
  one, took the place), the log and the `reason` say so, and the fabric returns once a place
  is free: remove one of the paired ecosystems.
- A fabric that cannot be installed, or that is removed again right away, is tried again with
  a growing delay, from a second up to five minutes. The log has one line per change, not one
  per attempt.
- The other fabrics of the node, their sessions and their subscriptions are not touched by any
  of this.

To give the controller up, set `mode = "bridge"` (see
[Changing the mode on a state directory](#changing-the-mode-on-a-state-directory)); removing
its fabric in another ecosystem's app does not do that.

## What is logged

The log names nodes, states, steps and counts. It never contains a pairing code, a passcode, a
key, the name or password of a Wi-Fi network, the dataset of a Thread network or a value a device reported, at any level of `log.level` (the MQTT adapter logs what it
publishes and receives at `debug`, as the [MQTT contract](mqtt.md#4-logging) says; nothing of
a node's values above that). That holds for the pairing codes
of a commissioning window the controller opened as well: the log says that a window was opened
on a node and for how long, and that an administrator was removed with its fabric index and
vendor id. (`log.engine_level` at `debug`
or `trace` is a different matter: the Matter engine then logs key material, as the
[configuration reference](config.md) warns.)

## Backup: the state directory

Everything the controller knows is in the state directory (`[state] dir`), beside the bridge's
state:

| Path | What it is |
|---|---|
| `engine/controller/fabric` | The fabric: its id, the root and the intermediate certificate |
| `engine/controller/ca/` | **The private keys** of the root and the intermediate certificate, and the identity protection key of the fabric |
| `controller/nodes/` | The nodes: the list, and per node its label, structure, last values and how it is shown to the outside |
| `controller/node-ids/next` | The next node id |
| `controller/groups/state` | The groups: names, members, what every device was given, and **the keys of the groups** (feature `groups`) |
| `controller/thread/networks` | **The datasets of the Thread networks**, with their network keys (feature `thread`) |
| `service/controller-updates` | The firmware update in progress and the last result per node |
| `update-image.cache/` | The copy of the update file that is being installed; empty otherwise, not part of a backup |
| `paa-roots.cache/` | The cached root certificates of the ledger; can be fetched again |
| `control.sock` | The control socket; not part of a backup |

With a [Thread radio of this machine](#a-thread-radio-of-this-machine), the border router
agent keeps the network of the radio in a directory of its own, `/var/lib/matter-rs-otbr`,
readable by root only. It holds the network key as well and belongs into the backup.

The directory and its files are readable by the user of the service only. Back up the whole
directory, with the service stopped or right after a clean stop, and keep the copy as safe as
the directory itself: **whoever has the keys of the fabric can control every device that was
commissioned into it**, and whoever has the dataset of a Thread network can join it. Without the keys the devices cannot be reached again; each one then has
to be reset to factory settings and commissioned anew. Restoring a copy that is older than the
last commissioning loses the nodes commissioned since; those devices still hold the fabric
until they are reset.

## How many devices

`controller.max_nodes` is the most devices the controller holds: 128 by default, 200 at most.
Every device takes a session and a subscription of the node. After a power cut every device
also opens a session of its own while the controller subscribes again; the node has 256
sessions, so beyond about 120 devices such a recovery can take longer.

Devices that are switched off or gone do not keep the others waiting. After a start the
controller looks for up to 16 devices at the same time. One that does not answer within 1.5
seconds, in which it is asked twice, is put aside and tried again behind those that are there, four such devices at a time,
each for the five seconds a lookup lasts. So the devices that are there are held up by about
1.5 seconds for every eight absent ones, once, however many are absent; a device that was found
absent holds nobody up afterwards. An absent device is reported as unreachable later than a
single one would be (128 absent devices take about three minutes for one round), and it is
subscribed as soon as it announces itself on the network again, as a device does when it is
switched on.

Commands, reads and writes for one device are carried out three at a time and the rest wait
for that device in the order they were asked for; other devices are not held up by them. A
burst for one device (a scene, a script) is therefore carried out completely, where a device
would otherwise refuse what goes beyond the exchanges it has in a session: the specification asks
for five, and many devices have no more.

Measured with simulated on/off devices on one x86_64 Linux machine (release build, log level
`info`), every device shown on a Mosquitto broker; a device with more endpoints and attributes
takes more:

| Devices | Memory of the service per device | State on disk per device | Service running after its start | All subscribed again after a restart of the service | The same with two fifths of the devices switched off: the others subscribed again |
|---|---|---|---|---|---|
| 50 | about 79 KB | 4.3 KB | under 0.1 s | within 3 s | within 3 s |
| 128 | about 55 KB | 4.3 KB | under 0.1 s | within 7 s | within 6 s |

With 128 devices the service takes about 23 MB. Showing the devices on a broker costs about
2 KB per device of that, and bridging every one of them on about 8 KB more; neither changes
the times. The service answers with what it last knew of every device as soon as it runs.

The interop suite repeats the measurement with 50 devices on every push
(`tests/interop/scenarios/test_service_controller_scale.py`), and restarts the service once
more with 20 of the 50 devices stopped: the other 30 have to be subscribed again within the
same order of time.
