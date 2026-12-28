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
| `advertise` | While the commissioning window is open and the machine has no network, the node advertises over Bluetooth, and the QR code names Bluetooth. While the machine has a network the node does not advertise: it is found there |
| `host_wifi` | `"off"` (default) leaves the network of the machine alone. `"network-manager"` sets up the Wi-Fi through NetworkManager. `"auto"` uses the network service that is found on the machine, which is NetworkManager for now |

`advertise` without `host_wifi` is accepted with a warning: the node is found by radio and
offers no network to set up, and a commissioner then looks for it on its own network and
gives up. It is of use only where the machine gets its network in another way before it is
paired.

## What it needs

- A build with the Cargo feature `host-wifi` (which brings `ble`). The
  [release packages](builds.md#release-packages) have it.
- A Bluetooth adapter of the machine and BlueZ (`apt install bluez`). A
  [lent radio](controller.md#a-radio-on-another-machine) does not advertise.
- **NetworkManager**, running and in charge of the Wi-Fi interface (`nmcli device` shows it as
  anything but `unmanaged`). See [What is not supported](#what-is-not-supported) for the
  others.
- polkit and the rule of the package, see [What the package may do](#what-the-package-may-do).

## A fresh machine, step by step

1. Install the package and BlueZ, with a screen and keyboard or on a cable for the moment:
   `sudo apt install ./matter-rs_VERSION_arm64.deb bluez`.
2. Add the two keys above to `/etc/matter-rs/config.toml` and check the file:
   `sudo matter-rs validate /etc/matter-rs/config.toml`.
3. Print the pairing code, where nobody else reads it:
   `sudo matter-rs pairing-info /etc/matter-rs/config.toml`.
4. Start the service: `sudo systemctl start matter-rs`. It starts without a network: the unit
   waits only until NetworkManager has looked at its connections, a few seconds after a
   boot. (Where `systemd-networkd` runs as well and has an interface configured that gets no
   link, its `systemd-networkd-wait-online` holds the start for up to two minutes.)
5. Take the machine off the cable. Within a few seconds the node advertises, as long as its
   commissioning window is open (15 minutes after the start of a node no ecosystem has paired;
   `matter-rs commissioning open` opens it again).
6. Pair it in the app of the ecosystem with the code of step 3, as a new device. The app asks
   for the Wi-Fi network, or gives the one of the phone.

What happens on the machine:

- The commissioner asks for the networks in range, names one with its password, and tells the
  node to connect. The service makes **one** connection in NetworkManager, named
  `matter-rs-wifi`, and joins the network **on trial**: the connection exists in memory only.
- When the commissioning completes, the connection is saved (`/etc/NetworkManager/system-connections`),
  and NetworkManager joins the network by itself from then on, after a reboot too.
- When the commissioning does not complete (wrong password, the app is closed, the time runs
  out), the connection is taken back and the machine is without a network again, as before.
  It advertises again and can be paired once more. A commissioner that went away without
  a word leaves its attempt on the node until the time the attempt was given has run out,
  about two minutes: an app that tries again earlier is told that the node is busy. Wait
  until `fabric_count` of the node is back at what it was, or two minutes, and try again.
- The password goes to NetworkManager and is kept nowhere else: not in the state directory
  of the service, not in its configuration, never in a log.
- No other connection of the machine is changed or removed, at any time.

Once the machine has a network, the node is an ordinary node on that network: it does not
advertise, and a further ecosystem is paired over the network. Removing the node from every
ecosystem leaves the Wi-Fi of the machine as it is. To give the machine another Wi-Fi later,
change it in NetworkManager yourself (`nmcli device wifi connect`).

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
| `not-supported` | The Wi-Fi of the machine is not run by NetworkManager (`wpa_supplicant` alone, for example). Give the machine its network yourself |
| `service-unreachable` | NetworkManager is not installed or not running. It is asked again while the machine has no network |
| `access-denied` | The system does not let the service change connections: the polkit rule is missing or was taken away. `missing_rights` names the rights |
| `no-interface` | The machine has no Wi-Fi interface that NetworkManager manages |
| `radio-off` | The Wi-Fi is switched off: `nmcli radio wifi on` |
| `network-not-found` | The network the commissioner named was not in range |
| `auth-failed` | The network refused the password |
| `unsupported-security` | WEP, an enterprise login, or a password for an open network |
| `no-address` | The machine joined the network and was given no address (no DHCP answer) |
| `timed-out` | Joining took too long |
| `failed` | Anything else; the log of the service has the details |

The name of a network is in none of these answers, and in no log line at the level `info` or
above.

## What the package may do

The service runs as the user `matter-rs` without any privilege. To set up a Wi-Fi it needs
three rights in NetworkManager, which polkit gives. The `.deb` installs the rule
`/usr/share/polkit-1/rules.d/49-matter-rs-wifi.rules` for that, **on every machine it is
installed on**, whether Bluetooth is used there or not. The rule says: the user `matter-rs`,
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

### Taking the rights away

To keep the package and take the rights away, put a rule in front of the package's that says
no. The package has it as an example:

```sh
sudo install -m 0644 /usr/share/doc/matter-rs/examples/48-matter-rs-wifi-off.rules.example \
    /etc/polkit-1/rules.d/48-matter-rs-wifi-off.rules
```

It stays over upgrades. With it, a service that is asked to set up the Wi-Fi says
`access-denied` and names the rights it lacks; everything else works as before. Remove the
file to give the rights back.

## What is not supported

- **Machines whose Wi-Fi is not run by NetworkManager**: `wpa_supplicant` alone (with
  `ifupdown`, `dhcpcd` or `systemd-networkd`), `iwd`, ConnMan. The service says
  `not-supported` and changes nothing. Raspberry Pi OS since version 12 and the desktop
  editions of Debian, Ubuntu and Fedora use NetworkManager; Debian without a desktop and
  Ubuntu Server (netplan with `systemd-networkd`) do not unless it is installed and given the
  interface.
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
