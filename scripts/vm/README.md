# Tests that need a virtual machine

What is here changes the network setup of the machine it runs on. Run it in a virtual
machine that exists for tests and whose own network connection does not depend on what is
tested, never on a workstation or a machine in use.

## The Wi-Fi of the host against a real network service

`host-wifi-lab.sh` builds a Wi-Fi lab out of simulated radios (`mac80211_hwsim`): one radio
is the Wi-Fi interface of the machine, the others are access points in a network namespace
of their own, each with a DHCP server. The example `host_wifi_lab` of the crate
`matter-rs-engine-rsmatter` runs the contract suite of the Wi-Fi backends against the
network service of the machine, NetworkManager or `wpa_supplicant` by itself, and a few
cases only a real network service answers. It refuses to run unless every Wi-Fi radio of
the machine is a simulated one. The steps below are for NetworkManager; what differs for
`wpa_supplicant` follows them.

Tried on Debian 13 (NetworkManager 1.52, wpa_supplicant 2.10, hostapd 2.10).

1. **Before NetworkManager is installed**, tell it to leave the interface alone the machine
   is reached over (here `eth0`), and its name resolution:

   ```ini
   # /etc/NetworkManager/conf.d/00-lab.conf
   [main]
   dns=none
   rc-manager=unmanaged
   no-auto-default=*
   plugins=keyfile

   [keyfile]
   unmanaged-devices=interface-name:eth0;type:ethernet;interface-name:lo

   [device]
   wifi.scan-rand-mac-address=no
   ```

2. Install what the lab needs, without what the packages recommend:

   ```sh
   apt-get install --no-install-recommends network-manager wpasupplicant hostapd dnsmasq-base iw
   nmcli device   # eth0 must be listed as unmanaged
   ```

3. A user for the service, who may run the lab through `sudo`. The polkit rule of the
   package (`packaging/polkit/49-matter-rs-wifi.rules`) names this user, and the suite
   installs and removes the rule itself:

   ```sh
   useradd --system --no-create-home --shell /usr/sbin/nologin matter-rs
   echo 'matter-rs ALL=(root) NOPASSWD: ALL' > /etc/sudoers.d/matter-rs-lab
   chmod 440 /etc/sudoers.d/matter-rs-lab
   ```

4. Build the example for the machine (a static binary runs anywhere), copy it together
   with the script and the rule into a directory the user can read, and run it:

   ```sh
   cargo build --release --target x86_64-unknown-linux-musl \
       -p matter-rs-engine-rsmatter --features host-wifi-nm,host-wifi-wpa --example host_wifi_lab

   ./host-wifi-lab.sh up
   setpriv --reuid matter-rs --regid matter-rs --clear-groups \
       ./host_wifi_lab --lab "$PWD/host-wifi-lab.sh" --rule "$PWD/49-matter-rs-wifi.rules"
   ./host-wifi-lab.sh down
   ```

   `--only PART-OF-A-NAME` runs some of the cases, `--list` names them all. Run as root
   and without `--rule`, the case about missing rights is skipped. The whole suite takes
   about twenty minutes: every case waits until the kernel has forgotten the access points
   of the case before it.

The cases delete every Wi-Fi connection NetworkManager knows, restart NetworkManager and
wpa_supplicant, and switch the Wi-Fi off and on. Network names and passwords are invented
by the suite.

### With wpa_supplicant and no NetworkManager

The machine runs `wpa_supplicant` for the Wi-Fi interface of the lab by itself, with its
D-Bus interface, and a DHCP client serves the interface. NetworkManager is not installed, or
leaves the interface alone.

1. `apt-get install --no-install-recommends wpasupplicant hostapd dnsmasq-base iw rfkill sudo`,
   and `systemctl disable --now wpa_supplicant.service`: the unit without an interface would
   hold the name on the bus.
2. The unit for the interface with the D-Bus interface, and a file it may write. The lab
   calls its first radio `wlan0`:

   ```sh
   install -D -m 0644 packaging/systemd/wpa-supplicant-dbus.conf.example \
       /etc/systemd/system/wpa_supplicant@wlan0.service.d/dbus.conf
   systemctl daemon-reload
   (umask 077; printf 'ctrl_interface=/run/wpa_supplicant\nupdate_config=1\n' \
       > /etc/wpa_supplicant/wpa_supplicant-wlan0.conf)
   ```

3. A DHCP client for that interface and no other. With systemd-networkd, which must not
   take a route or a name server from the lab:

   ```ini
   # /etc/systemd/network/50-lab-wlan.network
   [Match]
   Name=wlan0

   [Network]
   DHCP=yes

   [DHCPv4]
   UseDNS=no
   UseRoutes=no
   UseGateway=no
   ```

   `dhcpcd` in place of it was tried with a part of the cases (`dhcpcd-base`, run for the
   interface alone and without its hooks:
   `dhcpcd -B -4 --nogateway -C 20-resolv.conf -C 30-hostname -C 50-timesyncd.conf wlan0`);
   it takes a few seconds longer to have an address.

4. The user as in step 3 above, and the run with the bus policy of the package in place of
   the polkit rule:

   ```sh
   ./host-wifi-lab.sh up
   setpriv --reuid matter-rs --regid matter-rs --clear-groups \
       ./host_wifi_lab --lab "$PWD/host-wifi-lab.sh" --service wpa-supplicant \
       --rule "$PWD/matter-rs-wifi.conf"
   ./host-wifi-lab.sh down
   ```

The cases rewrite `/etc/wpa_supplicant/wpa_supplicant-wlan0.conf`, restart and stop the
unit, block the radio with `rfkill`, and put the policy into `/etc/dbus-1/system.d` and take
it out again.

## Pairing the packaged service over Bluetooth, with chip-tool

`ble-wifi-pairing.sh` pairs the service of the installed package (`matter-rs.service`, its
unit, its user, its polkit rule or bus policy) the way an app does on a fresh machine:
chip-tool finds the node over Bluetooth, gives it a Wi-Fi network and its password, and the
service sets up the Wi-Fi of the machine through NetworkManager, or through
`wpa_supplicant` when the script is run with `SERVICE=wpa-supplicant` on a machine set up
as above for it. It checks a wrong password first
(nothing is left behind, the node advertises again), then the right one (the connection is
saved, the node answers over the Wi-Fi, also after a restart of the service), and at the
end that the log of the service names neither a password nor, above the debug level, the
network.

The Wi-Fi is the lab of `host-wifi-lab.sh`. The Bluetooth is a mock: the script stops
`bluetooth.service` and runs [bluezoo](https://github.com/arkq/bluezoo) under the name of
BlueZ on the system bus, with one adapter for the service and one for each run of
chip-tool, and starts the Bluetooth service again when it ends. A real adapter of the
machine is not used. chip-tool looks the node up through Avahi; the script runs an Avahi
of its own inside the network namespace of the access point.

On top of the setup above:

1. Install the package under test (`apt-get install ./matter-rs_VERSION_amd64.deb`), built
   with the features of the release packages, and leave its service stopped. The script
   refuses to run when the service is active, when its state directory is not empty, or
   when the network service already has a network of the service.
2. `apt-get install --no-install-recommends avahi-daemon python3-venv curl`, then
   `systemctl disable --now avahi-daemon.service avahi-daemon.socket`, and bluezoo in an
   environment of its own: `python3 -m venv /opt/zoo && /opt/zoo/bin/pip install bluezoo==1.0.2`.
3. A chip-tool. Everything after `--lab` is the command that runs it. The published image
   `connectedhomeip/chip-cert-bins` has one for arm64 only; on an x86_64 machine, copy
   `/root/chip-tool` and the libraries it loads out of the image into a directory, install
   `qemu-user`, and run it as `qemu-aarch64 -L DIRECTORY DIRECTORY/root/chip-tool`.

```sh
BLUEZOO=/opt/zoo/bin/bluezoo ./ble-wifi-pairing.sh --lab \
    qemu-aarch64 -L /opt/chip /opt/chip/root/chip-tool
```

`--lab` says that the machine is one for tests; `host-wifi-lab.sh` must lie beside the script.

What a reboot in the middle of a commissioning leaves is asked in two runs: with
`--before-reboot` after `--lab` the script stops once the machine is on the Wi-Fi on trial
and puts nothing back; reboot the machine at once (`systemctl reboot --force`), and run
the script with `--after-reboot`. It checks that nothing of the trial is left, that the
node believes in no network and advertises again, and that a pairing completes, and puts
the machine back.

The run takes about six minutes, two of them waiting until the node has taken the failed
pairing back. The script writes a configuration of its own for the run and puts the
configuration of the package, the state directory, the connections of NetworkManager (or the
file of `wpa_supplicant`) and the Bluetooth service back as they were, also when it fails. `KEEP=1` keeps the logs of the
run in `/run/mrs-pairing`.

Tried on Debian 13 with bluezoo 1.0.2 and the chip-tool of the SDK's certification image,
with NetworkManager and with `wpa_supplicant` and systemd-networkd.
