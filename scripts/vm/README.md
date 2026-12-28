# Tests that need a virtual machine

What is here changes the network setup of the machine it runs on. Run it in a virtual
machine that exists for tests and whose own network connection does not depend on what is
tested, never on a workstation or a machine in use.

## The Wi-Fi of the host against a real NetworkManager

`host-wifi-lab.sh` builds a Wi-Fi lab out of simulated radios (`mac80211_hwsim`): one radio
is the Wi-Fi interface of the machine, the others are access points in a network namespace
of their own, each with a DHCP server. The example `host_wifi_lab` of the crate
`matter-rs-engine-rsmatter` runs the contract suite of the Wi-Fi backends against the
NetworkManager of the machine and a few cases only a real network service answers. It
refuses to run unless every Wi-Fi radio of the machine is a simulated one.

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
       -p matter-rs-engine-rsmatter --features host-wifi-nm --example host_wifi_lab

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

## Pairing the packaged service over Bluetooth, with chip-tool

`ble-wifi-pairing.sh` pairs the service of the installed package (`matter-rs.service`, its
unit, its user, its polkit rule) the way an app does on a fresh machine: chip-tool finds
the node over Bluetooth, gives it a Wi-Fi network and its password, and the service sets
up the Wi-Fi of the machine through NetworkManager. It checks a wrong password first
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
   when NetworkManager already has a connection `matter-rs-wifi`.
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

The run takes about six minutes, two of them waiting until the node has taken the failed
pairing back. The script writes a configuration of its own for the run and puts the
configuration of the package, the state directory, the connections of NetworkManager and
the Bluetooth service back as they were, also when it fails. `KEEP=1` keeps the logs of the
run in `/run/mrs-pairing`.

Tried on Debian 13 with bluezoo 1.0.2 and the chip-tool of the SDK's certification image.
