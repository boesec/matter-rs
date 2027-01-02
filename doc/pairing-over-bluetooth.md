# Pairing over Bluetooth: a machine without a network

A small board that comes out of its box has no network: no cable, and nobody has told it a
Wi-Fi. matter-rs on such a machine can be found over Bluetooth, and the commissioner that pairs
it (the app of an ecosystem, chip-tool) names the Wi-Fi network, as it does for a lamp or a
plug. The service has the network service of the machine join that network, and from then on
the machine is on it.

It is for the bridge and for controller mode alike, on Linux, and off by default. Two keys of
the `[bluetooth]` section switch it on:

```toml
[bluetooth]
advertise = true     # the node advertises while the machine has no network
host_wifi = "auto"   # the commissioner sets up the Wi-Fi of the machine
```

| Key | What it does |
|---|---|
| `advertise` | While the commissioning window is open and the machine has no network, the node advertises over Bluetooth. While the machine has a network the node does not advertise: it is found there. The QR code says where to look, see [The pairing code](#the-pairing-code) |
| `host_wifi` | `"off"` (default) leaves the network of the machine alone. `"auto"` uses the network service that runs the Wi-Fi of the machine: NetworkManager where it manages the Wi-Fi interface, `wpa_supplicant` otherwise, never both. `"network-manager"` and `"wpa-supplicant"` name one of the two |

`advertise` without `host_wifi` is accepted with a warning: the node is found by radio and
offers no network to set up, and a commissioner then looks for it on its own network and
gives up. It is of use only where the machine gets its network in another way before it is
paired.

## The pairing code

The text of the QR code names the ways to find the node, and a commissioner goes by it: a code
that does not name Bluetooth makes a phone search the network for a machine that is on none.
The 11 digits of the manual code have no room to say it.

| Where the code comes from | What its QR code names |
|---|---|
| `matter-rs pairing-info` | Bluetooth beside the network when `advertise` is on, the `[bluetooth]` section is not switched off and the build can advertise (feature `ble`, on Linux), whether the machine has a network at that moment or not. So the code can be printed while the cable is still in |
| The running service: web UI and management API | Bluetooth only while the machine has no network. A code read there while it has one does not name Bluetooth: do not keep it for pairing the machine without a network |

A code that names Bluetooth also pairs over the network, with a commissioner that looks there.
On a terminal `pairing-info` draws the QR code as well, so that the phone can scan it from the
screen; into a pipe or a file it writes the text only. The picture is the pairing code: it
stays in the scrollback of the terminal like the digits do.

**Scan the QR code rather than type the digits.** Typing the 11 digits of a machine without a
network was seen to fail both times it was tried, with a Pixel and Google Home on different
days: the phone searched without end and never connected, less than 2 m away. The digits were
right, they fitted what the node advertised, and a second radio received the advertisement.
The QR code of the same node worked at once each time. Apple Home was tried with the QR code
only, and that works with the setting under [An iPhone or iPad](#an-iphone-or-ipad).

## What it needs

- A build with the Cargo feature `host-wifi` (which brings `ble`). The
  [release packages](builds.md#release-packages) have it.
- A Bluetooth adapter of the machine and BlueZ (`apt install bluez`). A
  [lent radio](controller.md#a-radio-on-another-machine) does not advertise.
- A network service that runs the Wi-Fi interface, one of two:
  - **NetworkManager**, running and in charge of the Wi-Fi interface (`nmcli device` shows it
    as anything but `unmanaged`), with polkit; or
  - **`wpa_supplicant`** in the setup described under
    [A machine with wpa_supplicant](#a-machine-with-wpa_supplicant), with a DHCP client for
    the interface.

  See [What is not supported](#what-is-not-supported) for the others.
- The rights the package brings, see [What the package may do](#what-the-package-may-do).

## A fresh machine, step by step

1. Install the package and BlueZ, with a screen and keyboard or on a cable for the moment:
   `sudo apt install ./matter-rs_VERSION_arm64.deb bluez`.
2. Add the two keys above to `/etc/matter-rs/config.toml` and check the file:
   `sudo matter-rs validate /etc/matter-rs/config.toml`.
3. Print the pairing code, where nobody else reads it:
   `sudo matter-rs pairing-info /etc/matter-rs/config.toml`. Run it on a terminal, which shows
   the QR code; keep the output, or a photo of the picture, for step 7.
4. **Only if an iPhone or iPad is to pair it:** `sudo matter-rs bluetooth setup`, once. It
   changes two settings of BlueZ and restarts it, see
   [An iPhone or iPad](#an-iphone-or-ipad). Without it Apple Home says "unable to connect to
   network" about a second after it has found the bridge.
5. Start the service: `sudo systemctl start matter-rs`. It starts without a network: the unit
   waits only until NetworkManager has looked at its connections, a few seconds after a
   boot. (Where `systemd-networkd` runs as well and has an interface configured that gets no
   link, its `systemd-networkd-wait-online` holds the start for up to two minutes.)
6. Take the machine off the cable. Within a few seconds the node advertises, as long as its
   commissioning window is open (for 15 minutes after the start of a node no ecosystem has
   paired, and after the last ecosystem removed the node; `sudo matter-rs commissioning open`
   opens it again).
7. Pair it in the app of the ecosystem as a new device, by scanning the QR code of step 3 (see
   [The pairing code](#the-pairing-code)). The app asks for the Wi-Fi network, or gives the one
   of the phone.

What happens on a machine with NetworkManager (for `wpa_supplicant` see
[below](#a-machine-with-wpa_supplicant)):

- The commissioner asks for the networks in range, names one with its password, and tells the
  node to connect. The service makes **one** connection in NetworkManager, named
  `matter-rs-wifi`, and joins the network **on trial**: the connection exists in memory only.
- When the commissioning completes, the connection is saved (`/etc/NetworkManager/system-connections`),
  and NetworkManager joins the network by itself from then on, after a reboot too.
- When the commissioning does not complete (wrong password, the app is closed, the time runs
  out), the connection is taken back and the machine is without a network again, as before.
  It advertises again and can be paired once more.
- When the commissioner goes away without a word (the app is closed, the phone is out of
  range) and its Bluetooth connection ends before it told the machine to join the Wi-Fi, its
  attempt is taken back at once: try again right away. The same goes when the machine could
  not join (wrong password, network not found), whether the connection ended before or after
  that. While the machine is joining, and once it has joined, a commissioner may end the
  Bluetooth connection on purpose and go on over the Wi-Fi, so the attempt stays until the
  time it was given has run out, about two minutes: an app that tries again earlier is told
  that the node is busy. Wait until `fabric_count` of the node is back at what it was, or two
  minutes, and try again. It is also like that when the machine may have a network in spite
  of the failure: through a cable, or because the network service stopped answering.
- When the Bluetooth connection ends while the pairing code is still being checked, the node
  is free for the next attempt at once as well. An attempt that ends like this counts as a
  failed one, as with a wrong code: after 20 of them the commissioning window closes.
- The password goes to NetworkManager and is kept nowhere else: not in the state directory
  of the service, not in its configuration, never in a log.
- No other connection of the machine is changed or removed, at any time.

Once the machine has a network, the node is an ordinary node on that network: it does not
advertise, and a further ecosystem is paired over the network. Removing the node from every
ecosystem leaves the Wi-Fi of the machine as it is. To give the machine another Wi-Fi later,
change it in the network service yourself (`nmcli device wifi connect`, or the file of
`wpa_supplicant`).

## An iPhone or iPad

With the defaults of BlueZ (seen with 5.82, the one of Debian 13 and Raspberry Pi OS) Apple Home
cannot pair the bridge over Bluetooth: it finds it, connects, and says **"unable to connect to
network"** about a second later, every time. No Wi-Fi is involved yet.

The reason is not in the pairing. BlueZ reads the services of whoever connects to the machine,
the battery level among them. An iPhone or iPad gives that only to what is paired with it over
Bluetooth, which Matter does not need; it refuses, and Linux ends the connection. A program cannot
keep BlueZ from it, so the service cannot do it for you, and the package changes no file of
BlueZ. The remedy is one setting, which a command makes once and as root:

```sh
sudo matter-rs bluetooth setup
```

It shows what it changes in `/etc/bluetooth/main.conf`, asks, writes the file and restarts BlueZ.
**Bluetooth devices connected to the machine are disconnected by that**, a keyboard too. The
service notices the restart and advertises again after about ten seconds; then pair again. An iPad
with Apple Home and the QR code went through with this setting.

The service writes a warning into its log when it sees the case (`journalctl -u matter-rs`):
"the Bluetooth connection to a commissioner ended after 1.0 s, before the pairing was complete".

### The command

`matter-rs bluetooth setup` makes two settings, whatever the machine is used for:

| Setting | What for |
|---|---|
| `ReverseServiceDiscovery = false` in `[General]` | An iPhone or iPad can pair the bridge |
| `ConnectionSupervisionTimeout = 400` in `[LE]` | The [controller](controller.md#bluetooth) keeps a connection with a weak signal: 4 s without a sign of the other side instead of 420 ms |

| Command | What it does |
|---|---|
| `sudo matter-rs bluetooth setup` | Shows the change, asks, writes, restarts BlueZ. When both settings are in place it writes nothing and restarts nothing |
| `sudo matter-rs bluetooth undo` | Puts back what `setup` changed, the same way |
| `matter-rs bluetooth show` | Says which of the two are in place |

`--yes` does not ask, for a script; without a terminal and without `--yes` nothing is changed.
`--dry-run` only shows what would change. Like `show` it needs no root.

- **Nothing else in the file changes.** Above each line it writes, the command puts a comment that
  says so and holds the line that was there before. `undo` goes by these comments, so it puts back
  these lines only, and leaves a line alone that somebody else changed since.
- **A copy** of the file as it was is kept beside it, `main.conf.before-matter-rs`. It is for you:
  the command never puts it back. `undo` deletes it when the file is again what it was.
- **An upgrade of `bluez`** can bring a new `main.conf` and asks which one to keep. Keep yours, or
  take the new one and run `setup` again.
- **After `undo`** Linux keeps the 4 s for the Bluetooth adapters it knows until the machine is
  restarted or the adapter is plugged in again: BlueZ tells it only what is in the file.
- **It refuses**, and changes nothing, where BlueZ could not read the file anyway because of a
  wrong line in it, and where the file has a `MaxConnectionInterval` or `ConnectionLatency` that
  does not go with 4 s.
- **The package never runs it**, neither when it is installed nor when it is removed. Run `undo`
  before you remove the package.
- On a machine without systemd it writes the file and leaves the restart of BlueZ to you.

### By hand

The same without the command, or only this one setting:

1. In `/etc/bluetooth/main.conf`, in the section `[General]`, set

   ```ini
   ReverseServiceDiscovery = false
   ```

   The file Debian installs has the line, commented out and with `true`; this changes it:

   ```sh
   sudo sed -i 's/^#\?ReverseServiceDiscovery *=.*/ReverseServiceDiscovery = false/' /etc/bluetooth/main.conf
   grep ^ReverseServiceDiscovery /etc/bluetooth/main.conf
   ```

2. Restart BlueZ: `sudo systemctl restart bluetooth`. Bluetooth devices connected to the
   machine are disconnected by that.

The command takes a setting made by hand for what it is: it has nothing to change there, and
`undo` leaves it.

### What the setting costs

With `ReverseServiceDiscovery = false` BlueZ no longer looks at what a device offers that connects
to this machine by itself. Nothing changes for devices this machine connects to at a request, so a
matter-rs [controller](controller.md#bluetooth) on it still commissions over Bluetooth. A
machine that does nothing else with Bluetooth loses nothing. To know otherwise:

- A phone that plays music to this machine may offer less remote control. The narrower setting
  `Client = false` in the section `[GATT]` leaves classic Bluetooth, audio among it, as it is and
  keeps the connection of a phone just as well. It was tried with a simulated phone, not with an
  Apple device, and needs BlueZ 5.75 or later. The `main.conf` of BlueZ 5.75 to 5.84 has the
  commented line in the section `[CSIS]`, where it has no effect: write it below `[GATT]`.
- With a BlueZ before 5.81 (Debian 12, Ubuntu 24.04) either setting also concerns Bluetooth LE
  devices the machine connects to again by itself, a keyboard for example. That is how its source
  reads; it was not tried. BlueZ knows `ReverseServiceDiscovery` for Bluetooth LE since 5.51.
- `main.conf` belongs to the package `bluez`. BlueZ reads this one file and no directory of
  additions, so an upgrade of `bluez` that brings a new `main.conf` asks whether to keep yours: keep
  it.

The setting is needed for pairing over Bluetooth only. It can be taken back once the bridge is
paired (`sudo matter-rs bluetooth undo`), and is needed again for the next iPhone or iPad that
pairs it over Bluetooth.

## A machine with wpa_supplicant

A machine without NetworkManager, or whose NetworkManager leaves the Wi-Fi interface alone,
usually has `wpa_supplicant` join the Wi-Fi and something else ask for an address. The
service sets up such a machine through the D-Bus interface of `wpa_supplicant`, and through
nothing else. That works where all of this holds:

1. **`wpa_supplicant` runs for the Wi-Fi interface with its D-Bus interface** (the option
   `-u`). Debian's unit `wpa_supplicant@wlan0.service` starts it without: it is reached over
   its control socket only. The package has a drop-in that adds the option:

   ```sh
   sudo install -D -m 0644 /usr/share/doc/matter-rs/examples/wpa-supplicant-dbus.conf.example \
       /etc/systemd/system/wpa_supplicant@wlan0.service.d/dbus.conf
   sudo systemctl disable --now wpa_supplicant.service   # the one without an interface
   sudo systemctl daemon-reload
   sudo systemctl enable --now wpa_supplicant@wlan0.service
   ```

   The service does not do this itself: it changes no unit of another program. Nor does it
   ever have one started: the system bus starts the `wpa_supplicant` without an interface
   for whoever calls `wpa_supplicant` by its name while none is on the bus, and the service
   asks first who has the name and talks to that process only.
2. **Its configuration file exists and `wpa_supplicant` may write it**: the file
   (`/etc/wpa_supplicant/wpa_supplicant-wlan0.conf` for that unit) has the line
   `update_config=1`. A minimal file is that line alone.
3. **A DHCP client serves the interface** and leaves `wpa_supplicant` alone:
   `systemd-networkd` with a `.network` file for the interface (`DHCP=yes`), or `dhcpcd`
   for the interface (both were tried). The service assigns no address. It waits
   30 seconds for one after the Wi-Fi is joined and reports `no-address` otherwise, which is
   also what a machine without a DHCP client gets: the service cannot tell the two apart.

What happens there:

- The service adds **one** network to `wpa_supplicant`, marked `id_str="matter-rs-wifi"`, with
  a priority above the networks that are there, and joins it **on trial**: the network
  exists in the memory of `wpa_supplicant` only. Nothing is selected and no other network
  is switched off; `wpa_supplicant` moves to the new network because of its priority.
- When the commissioning completes, the service has `wpa_supplicant` write its
  configuration file. **The password is in that file from then on**, as `wpa_supplicant`
  keeps every password, readable by root only (the mode of the file is not changed), and
  nowhere else.
- When the commissioning does not complete, the network is removed from memory again; the
  file was never touched.
- Only networks with the mark are ever changed or removed.

Three things to know:

- **`wpa_supplicant` writes the whole file, in its own words.** The first time it does,
  comments in a file written by hand are gone, and it may add settings of its own to every
  network (Debian's build adds `mesh_fwding=1`). Names, passwords, priorities and switched-off
  networks stay as they were.
- **It writes what it has in memory.** A change somebody made to `wpa_supplicant` at run time
  without saving it (`wpa_cli` without `save_config`) is written when the service commits
  its network. The service itself never changes a network of somebody else, so it adds
  nothing of the kind.
- **A restart of `wpa_supplicant` or of the machine in the middle of a commissioning loses
  the trial**, since it was in memory only. The node advertises again; pair again.

With `host_wifi = "auto"` the service uses `wpa_supplicant` only where NetworkManager is not
running or does not manage the Wi-Fi interface. On a machine with NetworkManager,
`wpa_supplicant` is its tool and is never spoken to.

## Seeing where it stands

- `GET /api/v1/status` of the [management API](mgmt-api.md) has `bluetooth_pairing`, and in
  controller mode `matter-rs nodes status` says the same in words.
- At its start the service says once when the Wi-Fi cannot be set up, with the reason.

| `advertising` | Meaning |
|---|---|
| `idle` | No commissioning window is open |
| `not-needed` | The machine has a network, where the node is found |
| `advertising` | On the air |
| `connected` | A commissioner is connected over Bluetooth |
| `unavailable` | Nothing to advertise with; `advertising_reason` says why (no adapter, adapter off, BlueZ not running, ...) |

| `host_wifi` | Meaning |
|---|---|
| `off` | Not asked for (`host_wifi = "off"`) |
| `not-needed` | The machine has a network that no commissioner gave it |
| `offered` | The machine has none; a commissioner that pairs the node over Bluetooth can name one |
| `trial` | Joined on trial, until the commissioning completes |
| `joined` | Set up by a commissioner |

| `host_wifi_fault` | What it means, and what to do |
|---|---|
| `not-supported` | The Wi-Fi of the machine is run in a way the service cannot set up: iwd, ConnMan, or a `wpa_supplicant` without its D-Bus interface, without a configuration file or without `update_config=1` (see [A machine with wpa_supplicant](#a-machine-with-wpa_supplicant)). Nothing is changed. Give the machine its network yourself |
| `service-unreachable` | Neither NetworkManager nor `wpa_supplicant` answers on the system bus (of the two, the one `host_wifi` names): not installed or not running. It is asked again while the machine has no network |
| `access-denied` | The system does not let the service set up the Wi-Fi: the polkit rule or the bus policy of the package is missing or was taken away. `missing_rights` names the rights in NetworkManager, or the bus name of `wpa_supplicant` |
| `no-interface` | The machine has no Wi-Fi interface that NetworkManager manages or that the `wpa_supplicant` on the system bus runs (one that `dhcpcd` or `ifupdown` started for the interface is another process, and not on the bus) |
| `radio-off` | The Wi-Fi is switched off: `nmcli radio wifi on`, or `rfkill unblock wifi` |
| `network-not-found` | The network the commissioner named was not in range |
| `auth-failed` | The network refused the password |
| `unsupported-security` | WEP, an enterprise login, or a password for an open network |
| `no-address` | The machine joined the network and was given no address: no DHCP answer, or, with `wpa_supplicant`, no DHCP client that serves the interface |
| `timed-out` | Joining took too long |
| `failed` | Anything else; the log of the service has the details |

The name of a network is in none of these answers, and in no log line at the level `info` or
above. A fault of the network service itself (`radio-off`, `service-unreachable`,
`access-denied`, ...) is looked for every 30 seconds while the machine has no network and no
commissioning is under way: it shows without a restart of the service and goes away by
itself. What the last attempt to join came to (`auth-failed`, ...) stays until the next
attempt.

## When pairing fails

**Apple Home says "unable to connect to network" about a second after it has found the bridge.**
BlueZ ended the connection: `sudo matter-rs bluetooth setup`, once, and pair again. See
[An iPhone or iPad](#an-iphone-or-ipad).

**The phone searches and never connects after the 11 digits were typed.** Scan the QR code, see
[The pairing code](#the-pairing-code).

**The commissioner finds the node late or not at all, or the connection drops.** The signal is
weak: bring the commissioner nearer. While its window is open the node advertises every 20 to
60 ms for the first half minute and about five times a second after that, as the Matter
specification asks. That needs BlueZ 5.56 or later; an older one advertises every 1.28 seconds,
the default of Linux, and is found more slowly. A commissioner that runs on Linux gives up a
connection after a gap of 420 ms; see
[A weak signal](controller.md#bluetooth) for the setting that changes it there; where
matter-rs is installed, `sudo matter-rs bluetooth setup` makes it.

**A Linux commissioner connects and the connection ends at once, although the signal is good.**
On a machine with a desktop (Raspberry Pi OS with a desktop among them) the session manager of
PipeWire, WirePlumber, offers a Bluetooth MIDI service. A commissioner with BlueZ reads it,
which asks for a Bluetooth pairing that nobody accepts, and that ends the connection.
`bluetoothctl show` lists the UUID `03b80e5a-ede8-4b33-a751-6ce34ec4c700` where it is offered.
Switch it off for all users of the machine with the file
`/etc/wireplumber/wireplumber.conf.d/90-no-bluetooth-midi.conf`:

```
wireplumber.profiles = {
  main = {
    monitor.bluez-midi = disabled
  }
}
```

and restart it (`systemctl --user restart wireplumber` as the user of the desktop, or restart
the machine). Bluetooth audio is not concerned.

## What the package may do

The service runs as the user `matter-rs` without any privilege, and in no group. To set up a
Wi-Fi it needs rights at the network service, and the `.deb` installs two files that give
them, **on every machine it is installed on**, whether Bluetooth is used there or not: a
polkit rule for NetworkManager and a bus policy for `wpa_supplicant`. Each is read only where
that service exists, and with `host_wifi = "off"`, the default, the service talks to neither.

### NetworkManager

To set up a Wi-Fi through NetworkManager the service needs
three rights, which polkit gives. The `.deb` installs the rule
`/usr/share/polkit-1/rules.d/49-matter-rs-wifi.rules` for that. The rule says: the user `matter-rs`,
and nobody else, may

| Right | What it allows |
|---|---|
| `org.freedesktop.NetworkManager.wifi.scan` | Ask for a scan for Wi-Fi networks |
| `org.freedesktop.NetworkManager.settings.modify.system` | Make, change and delete connections of the system |
| `org.freedesktop.NetworkManager.network-control` | Switch connections on and off |

polkit cannot narrow these to one connection. What keeps the service to its own connection is
the service: it makes and changes only `matter-rs-wifi`, and with `host_wifi = "off"`, the
default, it does not talk to NetworkManager at all. A machine without NetworkManager or
without polkit is not concerned: the file is read by nobody.

The rule is removed with the package (`apt remove matter-rs`). The tarball carries the file;
copy it to `/etc/polkit-1/rules.d/` in one step (`install`, not an editor: polkit reads a rule
when the file appears).

### wpa_supplicant

The system bus decides who may talk to `wpa_supplicant`: root, and on Debian the group
`netdev`. The `.deb` installs the bus policy
`/usr/share/dbus-1/system.d/matter-rs-wifi.conf`, which lets the user `matter-rs`, and nobody
else, make these calls and no others:

| Call | What the service uses it for |
|---|---|
| `GetInterface` | Find the Wi-Fi interface `wpa_supplicant` runs |
| `Properties.Get`, `Properties.GetAll` | Read its state, the access points in range and the networks it knows |
| `Interface.Scan` | Ask for a scan |
| `Interface.AddNetwork` | Add its own network |
| `Interface.RemoveNetwork` | Remove its own network |
| `Interface.SaveConfig` | Have the configuration file written when a commissioning completed |

and hear the signals of the interface (state changes, the end of a scan). The user may not
create or remove an interface, set a property, select, enable or disable a network, or
disconnect; that is less than the group `netdev` gives, which is why the user is not in it.

The bus cannot look into a call, so the policy allows more than the service does with it:

- **Reading**: the settings of every network `wpa_supplicant` knows, without their
  passwords (it does not hand those out), and the access points in range.
- **`RemoveNetwork`** would remove any network, not only the one of the service. The service
  removes only networks that carry its mark.
- **`AddNetwork`** has no limit on how many.
- **`SaveConfig`** writes the file whenever it is called, with everything in memory.

A machine without `wpa_supplicant` is not concerned: the bus has nobody to deliver to. The
policy is removed with the package. The tarball carries the file; copy it to
`/usr/share/dbus-1/system.d/` and reload the bus configuration (`systemctl reload dbus`).

### Taking the rights away

To keep the package and take the right at `wpa_supplicant` away, copy the example policy that
denies it and reload the bus configuration:

```sh
sudo install -m 0644 /usr/share/doc/matter-rs/examples/matter-rs-wifi-off.conf.example \
    /etc/dbus-1/system.d/matter-rs-wifi-off.conf
sudo systemctl reload dbus
```

For NetworkManager, put a rule in front of the package's that says
no. The package has it as an example:

```sh
sudo install -m 0644 /usr/share/doc/matter-rs/examples/48-matter-rs-wifi-off.rules.example \
    /etc/polkit-1/rules.d/48-matter-rs-wifi-off.rules
```

Both stay over upgrades. With them, a service that is asked to set up the Wi-Fi says
`access-denied` and names what it lacks; everything else works as before. Remove the file
(and reload the bus configuration) to give the rights back.

## What is not supported

- **Machines whose Wi-Fi is run by `iwd` or ConnMan.** The service says `not-supported` and
  changes nothing.
- **A `wpa_supplicant` that is reached over its control socket only**, which is how
  `ifupdown` (`wpa-ssid`, `wpa-conf` in `/etc/network/interfaces`) and the hook of `dhcpcd`
  start it, and Debian's `wpa_supplicant@.service` without the drop-in above; one without a
  configuration file, or without `update_config=1` in it, which includes netplan, whose
  `wpa_supplicant` reads a file netplan generates. The service
  says `not-supported`, or `no-interface` where another `wpa_supplicant` without an interface
  holds the name on the bus, and changes nothing. There is no second way in through the
  control socket.
- Raspberry Pi OS since version 12 and the desktop editions of Debian, Ubuntu and Fedora use
  NetworkManager and need nothing more. Debian without a desktop and Ubuntu Server do not
  have it unless it is installed and given the interface; there the setup of
  [A machine with wpa_supplicant](#a-machine-with-wpa_supplicant) is needed.
- **WEP and enterprise networks** (802.1X, a login with a user name). Open networks, WPA2 and
  WPA3 with a password are supported, and hidden networks too.
- **Containers**: no Bluetooth adapter and no network service are visible in one.
- **Changing the Wi-Fi through Matter once the machine has a network.** With a network the
  node is a node on Ethernet to every commissioner, whatever the network is.
- **Thread** as the network of the machine.

One thing to know: a trial is kept in memory by NetworkManager. If NetworkManager alone is
restarted in the middle of a commissioning, it joins the network again by itself, and the
service decides at its next start: a trial for a commissioning that completed is saved, any
other is taken back. A reboot of the machine in the middle of a commissioning loses the trial;
pair again.
