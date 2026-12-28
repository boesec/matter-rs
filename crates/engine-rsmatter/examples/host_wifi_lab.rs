//! Runs the contract suite of the Wi-Fi backends against the real network service of a lab
//! machine, `NetworkManager` or `wpa_supplicant`, and a few cases only a real network
//! service can answer (WPA3, hidden and open networks, a restart of the service, a service
//! that does not answer, what is written to disk and when).
//!
//! **Only in a virtual machine that is there for tests.** The cases delete every Wi-Fi
//! network the service knows, rewrite its configuration, restart it and switch its Wi-Fi
//! off and on. The program refuses to run unless it is told `--lab` with the lab script and
//! every Wi-Fi radio of the machine is a simulated one (`mac80211_hwsim`), which is what
//! `scripts/vm/host-wifi-lab.sh up` makes.
//!
//! ```text
//! host_wifi_lab --lab /path/to/host-wifi-lab.sh [--service network-manager|wpa-supplicant]
//!               [--rule /path/to/49-matter-rs-wifi.rules | /path/to/matter-rs-wifi.conf]
//!               [--only PART-OF-A-NAME]... [--list]
//! ```
//!
//! `--service` says which network service runs the Wi-Fi interface of the machine;
//! `NetworkManager` without it. With `wpa-supplicant` the machine runs
//! `wpa_supplicant@INTERFACE.service` with its D-Bus interface (`-u`) and the file
//! `/etc/wpa_supplicant/wpa_supplicant-INTERFACE.conf`, which the cases rewrite, and a DHCP
//! client serves the interface.
//!
//! What a reboot of the machine does is asked in two runs with a reboot between them:
//! `--before-reboot` leaves a committed network and a trial of another one, and
//! `--after-reboot`, once the lab is up again, checks that the trial is forgotten and that
//! the host joins the committed network by itself.
//!
//! Run as root, the backend has every right and the case about missing rights is skipped.
//! Run as the user the rule of the package names (`--rule`: the polkit rule for
//! `NetworkManager`, the bus policy for `wpa_supplicant`), with `sudo -n` allowed for what
//! the lab needs, the backend has exactly the rights the package gives, and the case about
//! missing rights takes the rule away and puts it back.

#![forbid(unsafe_code)]

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("host_wifi_lab runs on Linux only");
    std::process::exit(2);
}

#[cfg(target_os = "linux")]
fn main() {
    lab::main();
}

#[cfg(target_os = "linux")]
mod lab {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::thread;
    use std::time::{Duration, Instant};

    use matter_rs_engine::contract::block_on_within;
    use matter_rs_engine::contract::host_wifi::{CASES, HostUnderTest, SimulatedHost};
    use matter_rs_engine::{HostWifi, JoinedWifi, WifiCredentials, WifiFault};
    use matter_rs_engine_rsmatter::{NetworkManagerWifi, WpaSupplicantWifi};

    /// How long a case waits for the backend or the host.
    const WAIT: Duration = Duration::from_secs(150);
    const LOOK: Duration = Duration::from_millis(200);
    /// The access points the lab has.
    const ACCESS_POINTS: usize = 4;
    /// Where the lab script keeps what it runs.
    const LAB_STATE: &str = "/run/mrs-wifi-lab";
    /// Where a polkit rule of the machine's administrator goes.
    const RULES: &str = "/etc/polkit-1/rules.d";
    /// Where a bus policy of the machine's administrator goes.
    const POLICIES: &str = "/etc/dbus-1/system.d";
    /// What `wpa_supplicant` is called on the bus.
    const WPA: &str = "fi.w1.wpa_supplicant1";
    const WPA_PATH: &str = "/fi/w1/wpa_supplicant1";

    /// The network service that runs the Wi-Fi interface of the lab.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Service {
        NetworkManager,
        WpaSupplicant,
    }

    /// A network as `wpa_supplicant` has it in memory.
    struct Remembered {
        ssid: Vec<u8>,
        /// Its `id_str`, without the quotes; empty when it has none.
        mark: String,
        disabled: bool,
    }

    const SSID: &[u8] = b"lab-network";
    const PASSWORD: &[u8] = b"lab-network-password";

    struct Ap {
        ssid: Vec<u8>,
        no_address: bool,
    }

    /// The lab: the script that runs the access points, and what is on the air.
    struct Lab {
        script: String,
        service: Service,
        rule: Option<PathBuf>,
        station: String,
        root: bool,
        aps: Mutex<Vec<Ap>>,
    }

    fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs a program and gives whether it succeeded and what it printed. What it is given
    /// is not echoed: passwords of the lab's networks are among it.
    fn run(program: &str, args: &[&str]) -> (bool, String) {
        let output = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|error| panic!("{program} did not start: {error}"));
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        (output.status.success(), text)
    }

    impl Lab {
        /// Runs a program as root.
        fn as_root(&self, program: &str, args: &[&str]) -> (bool, String) {
            if self.root {
                run(program, args)
            } else {
                let mut all = vec!["-n", program];
                all.extend_from_slice(args);
                run("sudo", &all)
            }
        }

        #[track_caller]
        fn must(&self, program: &str, args: &[&str]) -> String {
            let (ok, text) = self.as_root(program, args);
            assert!(
                ok,
                "{program} {} failed: {text}",
                args.first().unwrap_or(&"")
            );
            text
        }

        fn script(&self, args: &[&str]) -> (bool, String) {
            self.as_root(&self.script, args)
        }

        /// Puts a network on the air and gives the number of its access point.
        #[track_caller]
        fn air(&self, ssid: &[u8], security: &str, password: &[u8], hidden: bool, rssi: i8) {
            let name = String::from_utf8(ssid.to_vec()).expect("a lab network has a text name");
            let password = String::from_utf8(password.to_vec()).expect("a text password");
            let number = {
                let mut aps = locked(&self.aps);
                assert!(
                    aps.len() < ACCESS_POINTS,
                    "the lab has no access point left"
                );
                aps.push(Ap {
                    ssid: ssid.to_vec(),
                    no_address: false,
                });
                aps.len().to_string()
            };
            // The host hears a simulated radio 50 dB below its transmit power, which goes
            // from 0 to 20 dBm: the strengths of the suite are spread over that.
            let power = (10 + (i32::from(rssi) + 40) / 4).clamp(0, 10);
            let power = format!("power={power}");
            let mut args = vec!["ap", &number, &name, security];
            if !password.is_empty() {
                args.push(&password);
            }
            if hidden {
                args.push("hidden");
            }
            args.push(&power);
            let (ok, text) = self.script(&args);
            assert!(ok, "the access point did not start: {text}");
            if !hidden {
                // A scan that began before the access point was there cannot have heard it:
                // the case goes on once the network service has.
                wait_until("the network service hears the access point", || {
                    self.heard().contains(&name)
                });
            }
        }

        fn number_of(&self, ssid: &[u8]) -> Option<String> {
            locked(&self.aps)
                .iter()
                .position(|ap| ap.ssid == ssid)
                .map(|at| (at + 1).to_string())
        }

        /// The names of the networks the service hears, after a scan.
        fn heard(&self) -> Vec<String> {
            match self.service {
                Service::NetworkManager => {
                    let (_, list) = self.as_root(
                        "nmcli",
                        &["-t", "-f", "SSID", "dev", "wifi", "list", "--rescan", "yes"],
                    );
                    list.lines()
                        .filter(|line| !line.is_empty())
                        .map(str::to_owned)
                        .collect()
                }
                Service::WpaSupplicant => {
                    self.cli(&["scan"]);
                    thread::sleep(Duration::from_secs(1));
                    let (_, list) = self.cli(&["scan_results"]);
                    list.lines()
                        .skip(1)
                        .filter_map(|line| line.split('\t').nth(4))
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                        .collect()
                }
            }
        }

        /// `wpa_cli` for the Wi-Fi interface, as root.
        fn cli(&self, args: &[&str]) -> (bool, String) {
            let mut all = vec!["-i", self.station.as_str()];
            all.extend_from_slice(args);
            let (ok, text) = self.as_root("wpa_cli", &all);
            (ok && !text.lines().any(|line| line == "FAIL"), text)
        }

        #[track_caller]
        fn must_cli(&self, args: &[&str]) -> String {
            let (ok, text) = self.cli(args);
            assert!(ok, "wpa_cli {} failed: {text}", args.first().unwrap_or(&""));
            text.trim().to_owned()
        }

        /// The unit that runs `wpa_supplicant` for the Wi-Fi interface.
        fn wpa_unit(&self) -> String {
            format!("wpa_supplicant@{}.service", self.station)
        }

        /// The configuration file of that `wpa_supplicant`.
        fn wpa_file(&self) -> String {
            format!("/etc/wpa_supplicant/wpa_supplicant-{}.conf", self.station)
        }

        /// Writes the configuration file of `wpa_supplicant`, readable by root only.
        fn write_wpa_file(&self, content: &str) {
            let file = self.wpa_file();
            let script = format!("umask 077; printf '%s' \"$1\" > '{file}'");
            self.must("sh", &["-c", &script, "sh", content]);
        }

        /// The configuration file as it is, and its mode and owner.
        fn read_wpa_file(&self) -> (String, String) {
            let file = self.wpa_file();
            let (_, content) = self.as_root("cat", &[&file]);
            let (_, mode) = self.as_root("stat", &["-c", "%a %U", &file]);
            (content, mode.trim().to_owned())
        }

        /// The networks `wpa_supplicant` has in memory.
        fn remembered(&self) -> Vec<Remembered> {
            let (_, list) = self.cli(&["list_networks"]);
            list.lines()
                .skip(1)
                .filter_map(|line| line.split('\t').next())
                .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
                .map(|id| {
                    let setting = |name: &str| {
                        let (ok, value) = self.cli(&["get_network", id, name]);
                        if ok {
                            value.trim().to_owned()
                        } else {
                            String::new()
                        }
                    };
                    Remembered {
                        ssid: setting("ssid").trim_matches('"').as_bytes().to_vec(),
                        mark: setting("id_str").trim_matches('"').to_owned(),
                        disabled: setting("disabled") == "1",
                    }
                })
                .collect()
        }

        fn installed_rule(&self) -> Option<String> {
            let rule = self.rule.as_ref()?;
            let name = rule.file_name()?.to_str()?;
            Some(match self.service {
                Service::NetworkManager => format!("{RULES}/{name}"),
                Service::WpaSupplicant => format!("{POLICIES}/{name}"),
            })
        }

        fn install_rule(&self, installed: bool) {
            let (Some(rule), Some(at)) = (self.rule.as_ref(), self.installed_rule()) else {
                return;
            };
            if installed {
                let rule = rule.to_str().expect("a text path");
                // polkit reads its rules again when one is written, and grants nothing
                // meanwhile: a rule that is in place is left alone.
                if !self.as_root("cmp", &["-s", rule, &at]).0 {
                    // In one step, as a package manager does it: polkit reads a rule when
                    // it appears, cannot read one that is still without its mode, and
                    // does not look again when the mode changes.
                    let staged = format!("{at}.new");
                    self.must("install", &["-m", "644", rule, &staged]);
                    self.must("mv", &[&staged, &at]);
                    self.reload_the_bus();
                }
            } else if self.as_root("test", &["-e", &at]).0 {
                self.must("rm", &["-f", &at]);
                self.reload_the_bus();
            }
        }

        /// The bus reads its policies when it is told to; polkit sees its rules by itself.
        fn reload_the_bus(&self) {
            if self.service == Service::WpaSupplicant {
                self.must("systemctl", &["reload", "dbus"]);
            }
        }

        /// Whether this user may make a connection for the whole system.
        fn granted(&self) -> bool {
            if self.service == Service::WpaSupplicant {
                return run(
                    "busctl",
                    &[
                        "--system",
                        // The bus must not start a `wpa_supplicant` to answer.
                        "--auto-start=no",
                        "call",
                        WPA,
                        WPA_PATH,
                        WPA,
                        "GetInterface",
                        "s",
                        &self.station,
                    ],
                )
                .0;
            }
            let (_, text) = run(
                "nmcli",
                &["-t", "-f", "PERMISSION,VALUE", "general", "permissions"],
            );
            text.lines()
                .any(|line| line == format!("{}:yes", NetworkManagerWifi::RIGHTS[0]))
        }

        fn wifi_profiles(&self) -> Vec<Profile> {
            let (ok, text) = run(
                "nmcli",
                &["-t", "-f", "NAME,UUID,TYPE,FILENAME", "con", "show"],
            );
            assert!(ok, "nmcli does not list the connections: {text}");
            text.lines()
                .filter_map(|line| {
                    let mut parts = line.splitn(4, ':');
                    let profile = Profile {
                        name: parts.next()?.to_owned(),
                        uuid: parts.next()?.to_owned(),
                        kind: parts.next()?.to_owned(),
                        file: parts.next()?.to_owned(),
                    };
                    (profile.kind == "802-11-wireless").then_some(profile)
                })
                .collect()
        }

        fn device_state(&self) -> u32 {
            let (_, text) = run(
                "nmcli",
                &["-t", "-f", "GENERAL.STATE", "dev", "show", &self.station],
            );
            text.lines()
                .find_map(|line| line.strip_prefix("GENERAL.STATE:"))
                .and_then(|state| state.split_whitespace().next())
                .and_then(|number| number.parse().ok())
                .unwrap_or(0)
        }

        /// Waits until the network service runs and has the Wi-Fi interface ready.
        #[track_caller]
        fn wait_for_the_service(&self) {
            wait_until(
                "the network service has the Wi-Fi interface ready",
                || match self.service {
                    Service::NetworkManager => self.device_state() >= 30,
                    Service::WpaSupplicant => {
                        self.cli(&["status"]).1.contains("wpa_state=")
                            && self
                                .as_root(
                                    "busctl",
                                    &[
                                        "--system",
                                        // The bus must not start one to answer.
                                        "--auto-start=no",
                                        "call",
                                        WPA,
                                        WPA_PATH,
                                        WPA,
                                        "GetInterface",
                                        "s",
                                        &self.station,
                                    ],
                                )
                                .0
                    }
                },
            );
        }

        /// The host as a case finds it, with `wpa_supplicant`: no network in its file or
        /// its memory, nothing on the air, the policy of the package in place.
        fn fresh_wpa(&self) {
            // Neither of the two has anything to do on a host that is as it should be.
            self.as_root("pkill", &["-CONT", "-x", "wpa_supplicant"]);
            self.as_root("rfkill", &["unblock", "wifi"]);
            self.must("systemctl", &["stop", &self.wpa_unit()]);
            for number in 1..=ACCESS_POINTS {
                self.script(&["ap-off", &number.to_string()]);
            }
            locked(&self.aps).clear();
            self.write_wpa_file("ctrl_interface=/run/wpa_supplicant\nupdate_config=1\n");
            self.install_rule(true);
            self.must("systemctl", &["start", &self.wpa_unit()]);
            self.wait_for_the_service();
            // The file in the words of `wpa_supplicant`, so that what a case finds in it
            // later differs only by what the case did.
            self.must_cli(&["save_config"]);
            if !self.root && self.rule.is_some() {
                wait_until("the bus grants what the policy says", || self.granted());
            }
            wait_until("the access points of the case before are forgotten", || {
                self.heard().is_empty()
            });
        }

        /// The host as a case finds it: no Wi-Fi connection, nothing on the air, nothing the
        /// network service remembers of an earlier case, the rule of the package in place.
        fn fresh(&self) {
            if self.service == Service::WpaSupplicant {
                return self.fresh_wpa();
            }
            self.must("pkill", &["-CONT", "-x", "NetworkManager"]);
            for profile in self.wifi_profiles() {
                self.must("nmcli", &["con", "delete", "uuid", &profile.uuid]);
            }
            self.must("systemctl", &["stop", "NetworkManager", "wpa_supplicant"]);
            for number in 1..=ACCESS_POINTS {
                self.script(&["ap-off", &number.to_string()]);
            }
            locked(&self.aps).clear();
            self.install_rule(true);
            self.must("systemctl", &["start", "wpa_supplicant", "NetworkManager"]);
            self.must("nmcli", &["radio", "wifi", "on"]);
            self.wait_for_the_service();
            if !self.root && self.rule.is_some() {
                wait_until("polkit grants what the rule says", || self.granted());
            }
            // The kernel remembers what a radio heard for half a minute, whoever asks:
            // a case begins when nothing of the case before it is heard any more.
            wait_until("the access points of the case before are forgotten", || {
                let (ok, list) = self.as_root(
                    "nmcli",
                    &[
                        "-t", "-f", "BSSID", "dev", "wifi", "list", "--rescan", "yes",
                    ],
                );
                ok && list.trim().is_empty()
            });
        }

        fn backend(&self) -> Arc<dyn HostWifi> {
            match self.service {
                Service::NetworkManager => {
                    Arc::new(NetworkManagerWifi::new().with_interface(self.station.clone()))
                }
                Service::WpaSupplicant => {
                    Arc::new(WpaSupplicantWifi::new().with_interface(self.station.clone()))
                }
            }
        }

        fn joined(&self) -> Option<Vec<u8>> {
            let on = match self.service {
                Service::NetworkManager => self.device_state() == 100,
                // On the network and with an address, as `NetworkManager` counts it.
                Service::WpaSupplicant => {
                    let status = self.cli(&["status"]).1;
                    status.lines().any(|line| line == "wpa_state=COMPLETED")
                        && status.lines().any(|line| line.starts_with("ip_address="))
                }
            };
            if !on {
                return None;
            }
            let (_, text) = run("iw", &["dev", &self.station, "link"]);
            text.lines()
                .find_map(|line| line.trim().strip_prefix("SSID: "))
                .map(|ssid| ssid.as_bytes().to_vec())
        }

        /// The networks in the file of `wpa_supplicant`: each with whether it carries the
        /// mark of the backend, its name and its text.
        fn saved(&self) -> Vec<(bool, Vec<u8>, String)> {
            let (content, _) = self.read_wpa_file();
            let mark = format!("id_str=\"{}\"", WpaSupplicantWifi::NETWORK_MARK);
            content
                .split("network={")
                .skip(1)
                .map(|block| {
                    let block = block.split('}').next().unwrap_or_default();
                    let lines: Vec<&str> = block.lines().map(str::trim).collect();
                    let ssid = lines
                        .iter()
                        .find_map(|line| line.strip_prefix("ssid="))
                        .map(|ssid| ssid.trim_matches('"').as_bytes().to_vec())
                        .unwrap_or_default();
                    (lines.contains(&mark.as_str()), ssid, lines.join("\n"))
                })
                .collect()
        }

        fn own(&self) -> Vec<(Vec<u8>, bool)> {
            if self.service == Service::WpaSupplicant {
                let saved = self.saved();
                return self
                    .remembered()
                    .into_iter()
                    .filter(|network| network.mark == WpaSupplicantWifi::NETWORK_MARK)
                    .map(|network| {
                        let kept = saved
                            .iter()
                            .any(|(own, ssid, _)| *own && *ssid == network.ssid);
                        (network.ssid, kept)
                    })
                    .collect();
            }
            self.wifi_profiles()
                .into_iter()
                .filter(|profile| profile.name == NetworkManagerWifi::PROFILE_NAME)
                .map(|profile| {
                    let (_, ssid) = run(
                        "nmcli",
                        &["-g", "802-11-wireless.ssid", "con", "show", &profile.uuid],
                    );
                    (
                        ssid.trim().as_bytes().to_vec(),
                        profile.file.starts_with("/etc/"),
                    )
                })
                .collect()
        }

        /// Restarts the network service without restarting the host: what it keeps in
        /// memory only is still there afterwards.
        fn restart_the_service(&self) {
            match self.service {
                Service::NetworkManager => self.must("systemctl", &["restart", "NetworkManager"]),
                Service::WpaSupplicant => self.must("systemctl", &["restart", &self.wpa_unit()]),
            };
            self.wait_for_the_service();
        }

        /// The process of the network service.
        fn process(&self) -> &'static str {
            match self.service {
                Service::NetworkManager => "NetworkManager",
                Service::WpaSupplicant => "wpa_supplicant",
            }
        }

        /// Switches the Wi-Fi radio of the host.
        fn radio(&self, on: bool) {
            match (self.service, on) {
                (Service::NetworkManager, true) => self.must("nmcli", &["radio", "wifi", "on"]),
                (Service::NetworkManager, false) => self.must("nmcli", &["radio", "wifi", "off"]),
                (Service::WpaSupplicant, true) => self.must("rfkill", &["unblock", "wifi"]),
                (Service::WpaSupplicant, false) => self.must("rfkill", &["block", "wifi"]),
            };
        }

        /// What a restart of the host does to the network service: it starts again, and
        /// what it kept in memory only (under `/run`) is gone.
        fn restart(&self) {
            if self.service == Service::WpaSupplicant {
                // All `wpa_supplicant` has beside its file is its memory.
                return self.restart_the_service();
            }
            self.must("systemctl", &["stop", "NetworkManager"]);
            self.must(
                "sh",
                &["-c", "rm -f /run/NetworkManager/system-connections/*"],
            );
            self.must("systemctl", &["start", "NetworkManager"]);
            self.wait_for_the_service();
        }
    }

    struct Profile {
        name: String,
        uuid: String,
        kind: String,
        file: String,
    }

    #[track_caller]
    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let end = Instant::now() + WAIT;
        while !done() {
            assert!(Instant::now() < end, "never: {what}");
            thread::sleep(LOOK);
        }
    }

    fn wait<T>(future: impl Future<Output = T>) -> T {
        block_on_within(future, WAIT)
    }

    struct OnTheLab(Arc<Lab>);

    impl HostUnderTest for OnTheLab {
        fn host(&self) -> Box<dyn SimulatedHost> {
            self.0.fresh();
            Box::new(Host(Arc::clone(&self.0)))
        }

        fn timeout(&self) -> Duration {
            WAIT
        }
    }

    struct Host(Arc<Lab>);

    impl SimulatedHost for Host {
        fn backend(&self) -> Arc<dyn HostWifi> {
            self.0.backend()
        }

        fn put_on_air(&self, ssid: &[u8], password: Option<&[u8]>, rssi: i8) {
            match password {
                Some(password) => self.0.air(ssid, "wpa2", password, false, rssi),
                None => self.0.air(ssid, "open", b"", false, rssi),
            }
        }

        fn take_off_air(&self, ssid: &[u8]) {
            if let Some(number) = self.0.number_of(ssid) {
                self.0.script(&["ap-off", &number]);
            }
        }

        fn give_no_address(&self, ssid: &[u8]) {
            let number = self.0.number_of(ssid).expect("the network is on the air");
            if let Some(ap) = locked(&self.0.aps).iter_mut().find(|ap| ap.ssid == ssid) {
                ap.no_address = true;
            }
            self.0.script(&["dhcp-off", &number]);
        }

        fn add_foreign(&self, ssid: &[u8], password: Option<&[u8]>, join: bool) {
            let lab = &self.0;
            let name = String::from_utf8(ssid.to_vec()).expect("a text name");
            if lab.service == Service::WpaSupplicant {
                // As somebody does it by hand: added, enabled or not, and saved. Never
                // selected, which would switch the other networks off.
                let id = lab.must_cli(&["add_network"]);
                lab.must_cli(&["set_network", &id, "ssid", &format!("\"{name}\"")]);
                match password {
                    Some(password) => {
                        let password = String::from_utf8(password.to_vec()).expect("text");
                        lab.must_cli(&["set_network", &id, "psk", &format!("\"{password}\"")]);
                    }
                    None => {
                        lab.must_cli(&["set_network", &id, "key_mgmt", "NONE"]);
                    }
                }
                if join {
                    lab.must_cli(&["enable_network", &id]);
                }
                lab.must_cli(&["save_config"]);
                if join {
                    let end = Instant::now() + WAIT;
                    while lab.joined().as_deref() != Some(ssid) {
                        assert!(Instant::now() < end, "the host never joined {name}");
                        lab.cli(&["scan"]);
                        thread::sleep(Duration::from_secs(1));
                    }
                }
                return;
            }
            let profile = format!("lab-foreign-{name}");
            let mut args = vec![
                "con",
                "add",
                "type",
                "wifi",
                "ifname",
                &lab.station,
                "con-name",
                &profile,
                "ssid",
                &name,
                "connection.autoconnect",
                if join { "yes" } else { "no" },
            ];
            let password =
                password.map(|password| String::from_utf8(password.to_vec()).expect("text"));
            if let Some(password) = &password {
                args.extend_from_slice(&["wifi-sec.key-mgmt", "wpa-psk", "wifi-sec.psk", password]);
            }
            lab.must("nmcli", &args);
            if join {
                let end = Instant::now() + WAIT;
                loop {
                    lab.as_root(
                        "nmcli",
                        &[
                            "dev",
                            "wifi",
                            "rescan",
                            "ifname",
                            &lab.station,
                            "ssid",
                            &name,
                        ],
                    );
                    if lab.as_root("nmcli", &["con", "up", &profile]).0 {
                        break;
                    }
                    assert!(Instant::now() < end, "the host never joined {profile}");
                    thread::sleep(Duration::from_secs(1));
                }
            }
        }

        fn foreign(&self) -> String {
            if self.0.service == Service::WpaSupplicant {
                // What the file holds beside the networks of the backend, its mode, and
                // what is in memory beside them and their marker.
                let (content, mode) = self.0.read_wpa_file();
                let head = content.split("network={").next().unwrap_or_default().trim();
                let mut all = format!("{mode}\n{head}\n");
                for (own, _, block) in self.0.saved() {
                    if !own {
                        all.push_str(&format!("in the file:\n{block}\n"));
                    }
                }
                let marker = format!("{}-trial", WpaSupplicantWifi::NETWORK_MARK);
                for network in self.0.remembered() {
                    if network.mark != WpaSupplicantWifi::NETWORK_MARK
                        && !network.mark.starts_with(&marker)
                    {
                        all.push_str(&format!(
                            "in memory: {} {:?} disabled={}\n",
                            String::from_utf8_lossy(&network.ssid),
                            network.mark,
                            network.disabled
                        ));
                    }
                }
                return all;
            }
            let mut all: Vec<String> = self
                .0
                .wifi_profiles()
                .into_iter()
                .filter(|profile| profile.name != NetworkManagerWifi::PROFILE_NAME)
                .map(|profile| {
                    let (_, content) = self.0.as_root("cat", &[&profile.file]);
                    format!(
                        "{} {} {}\n{content}",
                        profile.uuid, profile.name, profile.file
                    )
                })
                .collect();
            all.sort();
            all.concat()
        }

        fn joined(&self) -> Option<Vec<u8>> {
            self.0.joined()
        }

        fn own(&self) -> Vec<(Vec<u8>, bool)> {
            self.0.own()
        }

        fn restart(&self) {
            self.0.restart();
        }

        fn deny(&self, denied: bool) {
            let lab = &self.0;
            assert!(
                !lab.root && lab.rule.is_some(),
                "needs --rule and a user that is not root"
            );
            lab.install_rule(!denied);
            wait_until("the change of the rule is in force", || {
                lab.granted() != denied
            });
        }

        fn hold_joins(&self, held: bool) {
            let aps: Vec<(String, bool)> = locked(&self.0.aps)
                .iter()
                .enumerate()
                .map(|(at, ap)| ((at + 1).to_string(), ap.no_address))
                .collect();
            for (number, no_address) in aps {
                if held {
                    self.0.script(&["dhcp-off", &number]);
                } else if !no_address {
                    self.0.script(&["dhcp-on", &number]);
                }
            }
        }
    }

    type LabCase = fn(&Lab);

    /// The cases only a real network service answers.
    const LAB_CASES: &[(&str, LabCase)] = &[
        (
            "lab_what_a_trial_and_a_commit_are_to_the_service",
            a_trial_and_a_commit_as_the_service_shows_them,
        ),
        ("lab_a_wpa3_network_is_joined_and_kept", a_wpa3_network),
        (
            "lab_a_network_with_wpa2_and_wpa3_is_joined",
            a_mixed_network,
        ),
        (
            "lab_an_open_network_is_joined_without_a_password",
            an_open_network,
        ),
        ("lab_a_hidden_network_is_joined_and_kept", a_hidden_network),
        ("lab_a_wep_network_is_refused", a_wep_network),
        (
            "lab_a_committed_network_comes_back_by_itself",
            a_committed_network_comes_back,
        ),
        (
            "lab_a_trial_and_a_restart_of_the_service_only",
            a_trial_and_a_restart_of_the_service,
        ),
        ("lab_a_radio_that_is_off_is_named", a_radio_that_is_off),
        (
            "lab_a_service_that_does_not_answer",
            a_service_that_does_not_answer,
        ),
        (
            "lab_wpa_a_key_of_64_digits_is_taken_as_the_key",
            a_key_of_64_digits,
        ),
        (
            "lab_wpa_a_host_that_cannot_be_set_up_is_left_alone",
            a_host_that_cannot_be_set_up,
        ),
        (
            "lab_wpa_what_the_first_save_does_to_a_file_written_by_hand",
            a_file_written_by_hand,
        ),
    ];

    /// The cases that are about `wpa_supplicant` only.
    const ONLY_WPA: &str = "lab_wpa_";

    fn credentials() -> WifiCredentials {
        WifiCredentials::new(SSID, PASSWORD)
    }

    fn committed() -> JoinedWifi {
        JoinedWifi {
            ssid: SSID.to_vec(),
            trial: false,
        }
    }

    /// Joins, commits, restarts the host and waits for the host to be back on the network.
    fn join_commit_restart(lab: &Lab, backend: &dyn HostWifi, credentials: WifiCredentials) {
        assert_eq!(wait(backend.connect(credentials)), Ok(()));
        assert_eq!(lab.joined().as_deref(), Some(SSID));
        assert_eq!(lab.own(), [(SSID.to_vec(), false)]);
        assert_eq!(wait(backend.commit()), Ok(()));
        assert_eq!(lab.own(), [(SSID.to_vec(), true)]);
        lab.restart();
        wait_until("the host is back on its Wi-Fi after a restart", || {
            lab.joined().as_deref() == Some(SSID)
        });
        assert_eq!(wait(lab.backend().joined()), Ok(Some(committed())));
    }

    /// What the network service says about the one profile of the backend: whether it is
    /// unsaved, its flags, the file it is kept in with its mode and owner, and whether
    /// that file holds a password and a ban on connecting by itself.
    fn own_profile(lab: &Lab) -> (bool, u32, String, String, bool, bool) {
        let (_, list) = run("nmcli", &["-t", "-f", "NAME,DBUS-PATH", "con", "show"]);
        let path = list
            .lines()
            .find_map(|line| {
                line.strip_prefix(NetworkManagerWifi::PROFILE_NAME)
                    .and_then(|rest| rest.strip_prefix(':'))
            })
            .expect("a profile of the backend")
            .to_owned();
        let property = |name: &str| {
            let (_, value) = run(
                "busctl",
                &[
                    "get-property",
                    "org.freedesktop.NetworkManager",
                    &path,
                    "org.freedesktop.NetworkManager.Settings.Connection",
                    name,
                ],
            );
            value.trim().to_owned()
        };
        let unsaved = property("Unsaved") == "b true";
        let flags = property("Flags")
            .strip_prefix("u ")
            .and_then(|flags| flags.parse().ok())
            .unwrap_or(u32::MAX);
        let file = property("Filename")
            .trim_start_matches("s ")
            .trim_matches('"')
            .to_owned();
        let (_, mode) = lab.as_root("stat", &["-c", "%a %U", &file]);
        let (_, content) = lab.as_root("cat", &[&file]);
        let has_password = content.lines().any(|line| line.starts_with("psk="));
        let banned = content.lines().any(|line| line == "autoconnect=false");
        (
            unsaved,
            flags,
            file,
            mode.trim().to_owned(),
            has_password,
            banned,
        )
    }

    /// A trial is a profile the service keeps in memory and shows as unsaved; the commit
    /// writes the same profile to disk as it is, with its password, readable by root only.
    fn a_trial_and_a_commit_as_the_service_shows_them(lab: &Lab) {
        if lab.service == Service::WpaSupplicant {
            return a_trial_and_a_commit_as_wpa_supplicant_shows_them(lab);
        }
        lab.fresh();
        lab.air(SSID, "wpa2", PASSWORD, false, -40);
        let backend = lab.backend();
        assert_eq!(wait(backend.connect(credentials())), Ok(()));
        let (unsaved, flags, file, mode, has_password, banned) = own_profile(lab);
        println!(
            "    on trial: Unsaved = {unsaved}, Flags = {flags:#x}, in {}, mode and owner \
             {mode}, password in the file: {has_password}, autoconnect=false in the file: \
             {banned}",
            file.rsplit_once('/').map_or("", |(directory, _)| directory)
        );
        assert!(unsaved, "a trial is not shown as unsaved");
        assert!(file.starts_with("/run/"), "a trial is kept outside /run");

        assert_eq!(wait(backend.commit()), Ok(()));
        let (unsaved, flags, file, mode, has_password, banned) = own_profile(lab);
        println!(
            "    committed: Unsaved = {unsaved}, Flags = {flags:#x}, in {}, mode and owner \
             {mode}, password in the file: {has_password}, autoconnect=false in the file: \
             {banned}",
            file.rsplit_once('/').map_or("", |(directory, _)| directory)
        );
        assert!(!unsaved, "a committed profile is shown as unsaved");
        assert!(
            file.starts_with("/etc/"),
            "a committed profile is not on disk"
        );
        assert_eq!(mode, "600 root");
        assert!(has_password, "the commit did not keep the password");
        assert!(!banned, "a committed profile may not connect by itself");
        assert_eq!(
            lab.joined().as_deref(),
            Some(SSID),
            "the commit took the host off"
        );
    }

    /// With `wpa_supplicant` a trial is in its memory only: the file holds nothing of it,
    /// not its marker either. The commit writes the network with its password, the file
    /// stays readable by root only, and what the file held of other networks is what it
    /// holds afterwards, the one that was switched off still switched off.
    fn a_trial_and_a_commit_as_wpa_supplicant_shows_them(lab: &Lab) {
        lab.fresh();
        lab.air(SSID, "wpa2", PASSWORD, false, -40);
        let host = Host(Arc::new(Lab {
            script: lab.script.clone(),
            service: lab.service,
            rule: lab.rule.clone(),
            station: lab.station.clone(),
            root: lab.root,
            aps: Mutex::new(Vec::new()),
        }));
        host.add_foreign(b"lab-of-somebody", Some(b"lab-of-somebody-password"), false);
        host.add_foreign(b"lab-switched-off", None, false);
        // The first is switched on, and out of range: a fresh host numbers from nought.
        lab.must_cli(&["enable_network", "0"]);
        lab.must_cli(&["save_config"]);
        let foreign = host.foreign();
        let (before, mode) = lab.read_wpa_file();
        assert_eq!(mode, "600 root");
        let mark = WpaSupplicantWifi::NETWORK_MARK;

        let backend = lab.backend();
        assert_eq!(wait(backend.connect(credentials())), Ok(()));
        let (on_trial, mode) = lab.read_wpa_file();
        println!(
            "    on trial: the file is unchanged: {}, mode and owner {mode}, networks in \
             memory: {}",
            on_trial == before,
            lab.remembered().len()
        );
        assert_eq!(on_trial, before, "a trial reached the file");
        assert_eq!(mode, "600 root");
        assert_eq!(host.foreign(), foreign);
        // Somebody else saves while the trial is there: the marker stays out of the
        // file, and the trial is still known as one.
        lab.must_cli(&["save_config"]);
        let (saved_by_another, _) = lab.read_wpa_file();
        assert!(
            !saved_by_another.contains(&format!("{mark}-trial")),
            "the marker of a trial is in the file"
        );
        assert_eq!(
            wait(lab.backend().joined()),
            Ok(Some(JoinedWifi {
                ssid: SSID.to_vec(),
                trial: true,
            }))
        );

        assert_eq!(wait(backend.commit()), Ok(()));
        let (committed, mode) = lab.read_wpa_file();
        let own: Vec<_> = lab.saved().into_iter().filter(|(own, ..)| *own).collect();
        println!(
            "    committed: {} network of the backend in the file, password in it: {}, mode \
             and owner {mode}",
            own.len(),
            own.iter().any(|(_, _, block)| block.contains("psk="))
        );
        assert_eq!(own.len(), 1, "the commit did not write the network");
        assert_eq!(own[0].1, SSID);
        assert!(
            own[0].2.contains("psk="),
            "the commit did not keep the password"
        );
        assert!(
            !own[0].2.contains("disabled=1"),
            "the network is switched off"
        );
        assert!(
            !committed.contains(&format!("{mark}-trial")),
            "a marker is in the file"
        );
        assert_eq!(mode, "600 root", "the commit widened the file");
        assert_eq!(
            host.foreign(),
            foreign,
            "the commit changed another network"
        );
        assert_eq!(
            lab.joined().as_deref(),
            Some(SSID),
            "the commit took the host off"
        );

        assert_eq!(wait(backend.forget()), Ok(()));
        let (forgotten, mode) = lab.read_wpa_file();
        assert_eq!(forgotten, before, "forgetting left something in the file");
        assert_eq!(mode, "600 root");
        assert_eq!(host.foreign(), foreign);
    }

    /// A password of 64 hexadecimal digits is the key itself, and is handed over as that.
    fn a_key_of_64_digits(lab: &Lab) {
        lab.fresh();
        lab.air(SSID, "wpa2", PASSWORD, false, -40);
        let (ok, derived) = run("wpa_passphrase", &["lab-network", "lab-network-password"]);
        let key = derived
            .lines()
            .filter_map(|line| line.trim().strip_prefix("psk="))
            .find(|key| key.len() == 64)
            .map(str::to_owned);
        let Some(key) = key.filter(|_| ok) else {
            panic!("wpa_passphrase gave no key");
        };
        let backend = lab.backend();
        let wrong = "0".repeat(64);
        assert_eq!(
            wait(backend.connect(WifiCredentials::new(SSID, wrong.as_bytes()))),
            Err(WifiFault::AuthFailed)
        );
        assert_eq!(lab.own(), Vec::new());
        join_commit_restart(lab, &*backend, WifiCredentials::new(SSID, key.as_bytes()));
    }

    /// The setups the backend does not set up are named, and nothing is changed there:
    /// a `wpa_supplicant` that may not write its file, one without its D-Bus interface,
    /// and an interface it does not have.
    fn a_host_that_cannot_be_set_up(lab: &Lab) {
        lab.fresh();
        lab.air(SSID, "wpa2", PASSWORD, false, -40);
        let unit = lab.wpa_unit();

        // An interface `wpa_supplicant` does not have.
        let other = Arc::new(WpaSupplicantWifi::new().with_interface("wlan-nowhere"));
        assert_eq!(wait(other.probe()), Err(WifiFault::NoInterface));
        assert_eq!(
            wait(other.connect(credentials())),
            Err(WifiFault::NoInterface)
        );

        // No `update_config=1`.
        lab.must("systemctl", &["stop", &unit]);
        lab.write_wpa_file("ctrl_interface=/run/wpa_supplicant\n");
        let (before, _) = lab.read_wpa_file();
        lab.must("systemctl", &["start", &unit]);
        lab.wait_for_the_service();
        let backend = lab.backend();
        assert_eq!(wait(backend.probe()), Err(WifiFault::NotSupported));
        assert_eq!(
            wait(backend.connect(credentials())),
            Err(WifiFault::NotSupported)
        );
        assert_eq!(lab.remembered().len(), 0, "a network was added");
        assert_eq!(lab.read_wpa_file().0, before);
        drop(backend);

        // No D-Bus interface: the control socket only.
        lab.must("systemctl", &["stop", &unit]);
        lab.write_wpa_file("ctrl_interface=/run/wpa_supplicant\nupdate_config=1\n");
        let (before, _) = lab.read_wpa_file();
        let pid = format!("{LAB_STATE}/wpa-without-bus.pid");
        lab.must(
            "wpa_supplicant",
            &["-B", "-P", &pid, "-i", &lab.station, "-c", &lab.wpa_file()],
        );
        wait_until("wpa_supplicant runs without the bus", || {
            lab.cli(&["status"]).1.contains("wpa_state=")
        });
        let backend = lab.backend();
        let probe = wait(backend.probe());
        let join = wait(backend.connect(credentials()));
        let networks = lab.remembered().len();
        let after = lab.read_wpa_file().0;
        // Asking must not have had the bus start a second `wpa_supplicant`.
        let running = lab.as_root("pgrep", &["-c", "-x", "wpa_supplicant"]).1;
        let started = lab
            .as_root("systemctl", &["is-active", "wpa_supplicant.service"])
            .1;
        lab.must("sh", &["-c", &format!("kill \"$(cat '{pid}')\"")]);
        thread::sleep(Duration::from_secs(1));
        lab.must("systemctl", &["start", &unit]);
        assert_eq!(probe, Err(WifiFault::NotSupported));
        assert_eq!(join, Err(WifiFault::NotSupported));
        assert_eq!(running.trim(), "1", "a wpa_supplicant was started");
        assert_ne!(started.trim(), "active", "a wpa_supplicant was started");
        assert_eq!(networks, 0, "a network was added");
        assert_eq!(after, before);
        // With the bus again, the same backend works.
        lab.wait_for_the_service();
        wait_until("the backend works again", || wait(backend.probe()).is_ok());
    }

    /// The first time `wpa_supplicant` writes a file somebody wrote by hand, it writes it
    /// in its own words: comments are gone, and what it adds to every network is added.
    /// Every network is still there with its name, its password, its priority and
    /// whether it is switched off. The mode of the file stays.
    fn a_file_written_by_hand(lab: &Lab) {
        lab.fresh();
        lab.air(SSID, "wpa2", PASSWORD, false, -40);
        lab.must("systemctl", &["stop", &lab.wpa_unit()]);
        lab.write_wpa_file(
            "# written by hand\nctrl_interface=/run/wpa_supplicant\nupdate_config=1\n\n\
             network={\n\t# the first\n\tssid=\"lab-by-hand\"\n\tpsk=\"lab-by-hand-password\"\n\
             \tpriority=7\n}\n\nnetwork={\n\tssid=\"lab-by-hand-off\"\n\tkey_mgmt=NONE\n\
             \tdisabled=1\n}\n",
        );
        lab.must("systemctl", &["start", &lab.wpa_unit()]);
        lab.wait_for_the_service();
        let (before, _) = lab.read_wpa_file();
        let backend = lab.backend();
        assert_eq!(wait(backend.connect(credentials())), Ok(()));
        assert_eq!(lab.read_wpa_file().0, before, "a trial reached the file");
        assert_eq!(wait(backend.commit()), Ok(()));
        let (after, mode) = lab.read_wpa_file();
        assert_eq!(mode, "600 root");
        let saved = lab.saved();
        let foreign: Vec<_> = saved.iter().filter(|(own, ..)| !own).collect();
        let added: Vec<&str> = after
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !before.lines().any(|old| old.trim() == *line))
            .filter(|line| {
                !saved
                    .iter()
                    .any(|(own, _, block)| *own && block.contains(line))
            })
            .collect();
        println!(
            "    comments kept: {}; lines the first save added to the networks of others: \
             {added:?}",
            after.contains('#')
        );
        assert_eq!(foreign.len(), 2, "{} networks of others", foreign.len());
        for wanted in [
            "ssid=\"lab-by-hand\"",
            "psk=\"lab-by-hand-password\"",
            "priority=7",
        ] {
            assert!(foreign[0].2.contains(wanted), "lost: {wanted}");
        }
        for wanted in ["ssid=\"lab-by-hand-off\"", "key_mgmt=NONE", "disabled=1"] {
            assert!(foreign[1].2.contains(wanted), "lost: {wanted}");
        }
        assert!(
            !foreign[0].2.contains("disabled=1"),
            "a network was switched off"
        );
        assert_eq!(wait(backend.forget()), Ok(()));
    }

    const KEPT: &[u8] = b"lab-kept";
    const TRIED: &[u8] = b"lab-tried";

    /// Before a reboot of the machine: a committed network and a trial of another one
    /// are left on it.
    fn before_reboot(lab: &Lab) {
        lab.fresh();
        lab.air(KEPT, "wpa2", PASSWORD, false, -40);
        lab.air(TRIED, "wpa2", PASSWORD, false, -50);
        let backend = lab.backend();
        assert_eq!(
            wait(backend.connect(WifiCredentials::new(KEPT, PASSWORD))),
            Ok(())
        );
        assert_eq!(wait(backend.commit()), Ok(()));
        assert_eq!(
            wait(backend.connect(WifiCredentials::new(TRIED, PASSWORD))),
            Ok(())
        );
        let mut own = lab.own();
        own.sort();
        assert_eq!(own, [(KEPT.to_vec(), true), (TRIED.to_vec(), false)]);
        assert_eq!(lab.joined().as_deref(), Some(TRIED));
        println!("left for the reboot: a committed network and a trial of another one");
    }

    /// After the reboot, with the lab up again: the trial is forgotten, and the host
    /// joins the committed network by itself.
    fn after_reboot(lab: &Lab) {
        lab.wait_for_the_service();
        assert_eq!(lab.own(), [(KEPT.to_vec(), true)], "what the reboot left");
        lab.air(KEPT, "wpa2", PASSWORD, false, -40);
        lab.air(TRIED, "wpa2", PASSWORD, false, -50);
        wait_until("the host joins the committed network by itself", || {
            lab.joined().as_deref() == Some(KEPT)
        });
        let backend = lab.backend();
        assert_eq!(
            wait(backend.joined()),
            Ok(Some(JoinedWifi {
                ssid: KEPT.to_vec(),
                trial: false,
            }))
        );
        assert_eq!(wait(backend.revert()), Ok(()));
        assert_eq!(lab.joined().as_deref(), Some(KEPT));
        println!("after the reboot: the trial is gone, the host is on the committed network");
    }

    fn a_wpa3_network(lab: &Lab) {
        lab.fresh();
        lab.air(SSID, "wpa3", PASSWORD, false, -40);
        let backend = lab.backend();
        let found = wait(backend.scan(None)).expect("a scan");
        let network = found.iter().find(|network| network.ssid == SSID);
        let security = network.expect("the network is in range").security;
        assert!(
            security.wpa3 && !security.wpa2 && !security.open,
            "{security:?}"
        );
        let wrong = WifiCredentials::new(SSID, &b"not-the-password"[..]);
        assert_eq!(wait(backend.connect(wrong)), Err(WifiFault::AuthFailed));
        assert_eq!(lab.own(), Vec::new());
        join_commit_restart(lab, &*backend, credentials());
    }

    fn a_mixed_network(lab: &Lab) {
        lab.fresh();
        lab.air(SSID, "mixed", PASSWORD, false, -40);
        let backend = lab.backend();
        let found = wait(backend.scan(Some(SSID.to_vec()))).expect("a scan");
        let security = found.first().expect("the network is in range").security;
        assert!(security.wpa3 && security.wpa2, "{security:?}");
        join_commit_restart(lab, &*backend, credentials());
    }

    fn an_open_network(lab: &Lab) {
        lab.fresh();
        lab.air(SSID, "open", b"", false, -40);
        let backend = lab.backend();
        assert_eq!(
            wait(backend.connect(credentials())),
            Err(WifiFault::UnsupportedSecurity),
            "a password for a network that takes none"
        );
        assert_eq!(lab.own(), Vec::new());
        join_commit_restart(lab, &*backend, WifiCredentials::new(SSID, &b""[..]));
    }

    fn a_hidden_network(lab: &Lab) {
        lab.fresh();
        lab.air(SSID, "wpa2", PASSWORD, true, -40);
        let backend = lab.backend();
        let found = wait(backend.scan(None)).expect("a scan");
        assert!(
            found.iter().all(|network| network.ssid != SSID),
            "a hidden network is listed by a scan for all"
        );
        let found = wait(backend.scan(Some(SSID.to_vec()))).expect("a scan for one network");
        assert!(
            found.iter().any(|network| network.ssid == SSID),
            "a hidden network is not found by a scan for it"
        );
        join_commit_restart(lab, &*backend, credentials());
    }

    fn a_wep_network(lab: &Lab) {
        lab.fresh();
        let number = {
            locked(&lab.aps).push(Ap {
                ssid: SSID.to_vec(),
                no_address: false,
            });
            "1"
        };
        let (ok, text) = lab.script(&["ap", number, "lab-network", "wep", "labwp"]);
        if !ok {
            println!(
                "    the access point of this machine does no WEP: {}",
                text.trim()
            );
            return;
        }
        let backend = lab.backend();
        let wep = WifiCredentials::new(SSID, &b"labwp"[..]);
        assert_eq!(
            wait(backend.connect(wep)),
            Err(WifiFault::UnsupportedSecurity)
        );
        assert_eq!(lab.own(), Vec::new());
    }

    /// The block against connecting by itself, which a trial has, is gone once the trial is
    /// committed: the host comes back to the network after the service restarted, and
    /// after the network was out of reach.
    fn a_committed_network_comes_back(lab: &Lab) {
        lab.fresh();
        lab.air(SSID, "wpa2", PASSWORD, false, -40);
        let backend = lab.backend();
        assert_eq!(wait(backend.connect(credentials())), Ok(()));
        assert_eq!(wait(backend.commit()), Ok(()));
        drop(backend);

        lab.restart_the_service();
        wait_until("the host is back after a restart of the service", || {
            lab.joined().as_deref() == Some(SSID)
        });

        lab.script(&["ap-off", "1"]);
        wait_until("the host lost the network", || lab.joined().is_none());
        locked(&lab.aps).clear();
        lab.air(SSID, "wpa2", PASSWORD, false, -40);
        wait_until("the host is back once the network is", || {
            lab.joined().as_deref() == Some(SSID)
        });
        assert_eq!(wait(lab.backend().joined()), Ok(Some(committed())));
    }

    /// A trial is kept in memory by the network service. When only the service restarts,
    /// not the host, the trial is still known: it is found as a trial and taken back.
    fn a_trial_and_a_restart_of_the_service(lab: &Lab) {
        lab.fresh();
        lab.air(SSID, "wpa2", PASSWORD, false, -40);
        let backend = lab.backend();
        assert_eq!(wait(backend.connect(credentials())), Ok(()));
        drop(backend);

        lab.restart_the_service();
        if lab.service == Service::WpaSupplicant {
            // The memory of `wpa_supplicant` is where the trial was: it is gone with it.
            assert_eq!(lab.own(), Vec::new(), "a trial outlived its service");
            let later = lab.backend();
            assert_eq!(wait(later.joined()), Ok(None));
            assert_eq!(wait(later.revert()), Ok(()));
            thread::sleep(Duration::from_secs(10));
            assert_eq!(lab.joined(), None, "the host is on the trial again");
            return;
        }
        assert_eq!(
            lab.own(),
            [(SSID.to_vec(), false)],
            "the trial is not known any more"
        );
        // The block against connecting by itself is not kept over a restart of the
        // service: the host may be back on the trial.
        thread::sleep(Duration::from_secs(15));
        println!(
            "    after the restart of the service the host is {} the trial by itself",
            if lab.joined().is_some() {
                "on"
            } else {
                "not on"
            }
        );
        let later = lab.backend();
        assert_eq!(
            wait(later.joined()),
            Ok(Some(JoinedWifi {
                ssid: SSID.to_vec(),
                trial: true,
            }))
        );
        assert_eq!(wait(later.revert()), Ok(()));
        assert_eq!(lab.own(), Vec::new(), "a trial is left");
        wait_until("the host is off the trial", || lab.joined().is_none());
    }

    fn a_radio_that_is_off(lab: &Lab) {
        lab.fresh();
        lab.air(SSID, "wpa2", PASSWORD, false, -40);
        let backend = lab.backend();
        lab.radio(false);
        thread::sleep(Duration::from_secs(2));
        let probe = wait(backend.probe());
        let join = wait(backend.connect(credentials()));
        lab.radio(true);
        assert_eq!(probe, Err(WifiFault::RadioOff));
        assert_eq!(join, Err(WifiFault::RadioOff));
        assert_eq!(lab.own(), Vec::new());
        lab.wait_for_the_service();
        assert_eq!(wait(backend.probe()), Ok(()));
        // No join after that: with simulated radios the supplicant of the service
        // refuses to scan once the radio was off ("scan trigger rejected, one is already
        // pending") until it is restarted, and the service itself finds no network then.
    }

    /// A network service that is there but does not answer: every call ends with a fault
    /// in bounded time, a join leaves nothing behind once the service answers again, and
    /// the backend works afterwards.
    fn a_service_that_does_not_answer(lab: &Lab) {
        lab.fresh();
        lab.air(SSID, "wpa2", PASSWORD, false, -40);
        let backend = lab.backend();
        assert_eq!(wait(backend.probe()), Ok(()));

        lab.must("pkill", &["-STOP", "-x", lab.process()]);
        let begun = Instant::now();
        let probe = wait(backend.probe());
        let probe_took = begun.elapsed();
        let begun = Instant::now();
        let join = wait(backend.connect(credentials()));
        let join_took = begun.elapsed();
        lab.must("pkill", &["-CONT", "-x", lab.process()]);
        println!(
            "    probe: {} after {} s; join: {} after {} s",
            probe.map_or_else(WifiFault::name, |()| "ok"),
            probe_took.as_secs(),
            join.map_or_else(WifiFault::name, |()| "ok"),
            join_took.as_secs()
        );
        assert!(probe.is_err() && join.is_err());
        if lab.service == Service::WpaSupplicant {
            // It is there and silent: not one that runs without its D-Bus interface.
            assert_eq!(probe, Err(WifiFault::ServiceUnreachable));
            assert_eq!(join, Err(WifiFault::ServiceUnreachable));
        }

        wait_until("the backend works again", || wait(backend.probe()).is_ok());
        assert_eq!(wait(backend.revert()), Ok(()));
        wait_until("nothing of the join is left", || lab.own().is_empty());
        assert_eq!(wait(backend.connect(credentials())), Ok(()));
        assert_eq!(wait(backend.revert()), Ok(()));
        assert_eq!(lab.own(), Vec::new());
    }

    /// Whether every Wi-Fi radio of this machine is a simulated one, and there is one.
    fn only_simulated_radios() -> bool {
        let Ok(radios) = std::fs::read_dir("/sys/class/ieee80211") else {
            return false;
        };
        let mut any = false;
        for radio in radios.flatten() {
            let driver = std::fs::read_link(radio.path().join("device/driver"));
            let simulated = driver
                .ok()
                .and_then(|driver| driver.file_name().map(|name| name == "mac80211_hwsim"))
                .unwrap_or(false);
            if !simulated {
                return false;
            }
            any = true;
        }
        any
    }

    fn is_root() -> bool {
        std::fs::read_to_string("/proc/self/status").is_ok_and(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("Uid:"))
                .and_then(|ids| ids.split_whitespace().next().map(|uid| uid == "0"))
                .unwrap_or(false)
        })
    }

    fn refuse(why: &str) -> ! {
        eprintln!("host_wifi_lab: {why}");
        std::process::exit(2);
    }

    pub fn main() {
        let mut script = None;
        let mut service = Service::NetworkManager;
        let mut rule = None;
        let mut only: Vec<String> = Vec::new();
        let mut list = false;
        let mut reboot = None;
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--lab" => script = args.next(),
                "--service" => {
                    service = match args.next().as_deref() {
                        Some("network-manager") => Service::NetworkManager,
                        Some("wpa-supplicant") => Service::WpaSupplicant,
                        _ => refuse("--service takes network-manager or wpa-supplicant"),
                    };
                }
                "--rule" => rule = args.next().map(PathBuf::from),
                "--only" => only.extend(args.next()),
                "--list" => list = true,
                "--before-reboot" => reboot = Some(false),
                "--after-reboot" => reboot = Some(true),
                _ => refuse("unknown argument; see the head of examples/host_wifi_lab.rs"),
            }
        }
        if list {
            for (name, _) in CASES {
                println!("{name}");
            }
            for (name, _) in LAB_CASES {
                println!("{name}");
            }
            return;
        }
        let Some(script) = script else {
            refuse(
                "--lab with the path of host-wifi-lab.sh is needed: this program changes the Wi-Fi connections of the machine",
            );
        };
        if !only_simulated_radios() || !Path::new(LAB_STATE).is_dir() {
            refuse(
                "this machine is no Wi-Fi lab (run 'host-wifi-lab.sh up' in a virtual machine for tests)",
            );
        }
        let _ = env_logger::builder().is_test(false).try_init();
        let root = is_root();
        let station = {
            let (ok, text) = if root {
                run(&script, &["station"])
            } else {
                run("sudo", &["-n", &script, "station"])
            };
            if !ok {
                refuse("the lab script does not run (as root, or with sudo -n)");
            }
            text.trim().to_owned()
        };
        let lab = Arc::new(Lab {
            script,
            service,
            rule,
            station,
            root,
            aps: Mutex::new(Vec::new()),
        });
        println!(
            "host_wifi_lab: {}, interface {}, as {}",
            lab.backend().name(),
            lab.station,
            if root { "root" } else { "an unprivileged user" }
        );

        match reboot {
            Some(false) => return before_reboot(&lab),
            Some(true) => {
                after_reboot(&lab);
                lab.fresh();
                lab.install_rule(false);
                return;
            }
            None => {}
        }

        let wanted = |name: &str| only.is_empty() || only.iter().any(|part| name.contains(part));
        let mut failed = Vec::new();
        let mut ran = 0;
        let mut report = |name: &str, begun: Instant, result: Result<(), String>| {
            ran += 1;
            match result {
                Ok(()) => println!("PASS {name} ({} s)", begun.elapsed().as_secs()),
                Err(why) => {
                    println!("FAIL {name} ({} s): {why}", begun.elapsed().as_secs());
                    failed.push(name.to_owned());
                }
            }
        };
        for (name, case) in CASES {
            if !wanted(name) {
                continue;
            }
            if *name == "without_rights_nothing_is_changed" && (root || lab.rule.is_none()) {
                println!("SKIP {name}: needs --rule and a user that is not root");
                continue;
            }
            let begun = Instant::now();
            let under_test = OnTheLab(Arc::clone(&lab));
            let result = catch_unwind(AssertUnwindSafe(|| case(&under_test)));
            report(name, begun, result.map_err(|panic| message(&*panic)));
        }
        for (name, case) in LAB_CASES {
            if !wanted(name)
                || (name.starts_with(ONLY_WPA) && lab.service != Service::WpaSupplicant)
            {
                continue;
            }
            let begun = Instant::now();
            let result = catch_unwind(AssertUnwindSafe(|| case(&lab)));
            report(name, begun, result.map_err(|panic| message(&*panic)));
        }

        // The machine is left without what the cases made.
        let _ = catch_unwind(AssertUnwindSafe(|| {
            lab.fresh();
            lab.install_rule(false);
        }));
        println!("{ran} cases, {} failed", failed.len());
        if !failed.is_empty() {
            std::process::exit(1);
        }
    }

    fn message(panic: &(dyn std::any::Any + Send)) -> String {
        panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
            .unwrap_or_else(|| String::from("panicked"))
    }
}
