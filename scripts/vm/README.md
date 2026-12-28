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
