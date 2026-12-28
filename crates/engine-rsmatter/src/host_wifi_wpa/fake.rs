//! A `wpa_supplicant` for tests, on a bus of its own.
//!
//! The bus is a thread of the test on a socket in a temporary directory: it lets everybody
//! in and answers the calls the backend makes, in the place of the bus and of
//! `wpa_supplicant`. It keeps what a host keeps: the networks in range, the networks
//! `wpa_supplicant` knows in memory and in its file, and which one the interface is on. It
//! picks the network to join as `wpa_supplicant` does, by priority among the enabled ones
//! in range, after a scan and when the network it was on is removed; joining takes a few
//! steps on a thread of its own and is told by the signals `wpa_supplicant` sends.
//!
//! Nothing here can reach the network service of the machine the tests run on: the only
//! bus there is the socket this module makes.

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use rs_matter::utils::zbus::message::{Message, PrimaryHeader, Type};
use rs_matter::utils::zbus::{OwnedObjectPath, OwnedVariant, Variant};

use super::{
    Addressed, BSS, BUS, CONNMAN, INTERFACE, IWD, MARK, NETWORK, PROPERTIES, TRIAL, WPA, WPA_PATH,
    WpaSupplicantWifi,
};
use crate::host_wifi_dbus::{Times, lock};

const INTERFACE_PATH: &str = "/fi/w1/wpa_supplicant1/Interfaces/0";
const NETWORKS: &str = "/fi/w1/wpa_supplicant1/Interfaces/0/Networks/";
const BSSS: &str = "/fi/w1/wpa_supplicant1/Interfaces/0/BSSs/";
/// The file the fake says it was started with.
const FILE: &str = "/etc/wpa_supplicant/wpa_supplicant-wlan0.conf";
/// The name the fake has on its bus.
const OWNER: &str = ":1.1";
/// How long a step of a join takes.
const STEP: Duration = Duration::from_millis(2);
/// How long a scan of the host's own takes.
const SCAN: Duration = Duration::from_millis(60);

static DIRECTORIES: AtomicU32 = AtomicU32::new(0);

/// How a network in range is secured.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Secured {
    Open,
    Wep,
    Wpa2,
    Wpa3,
    Wpa2AndWpa3,
    Enterprise,
}

struct Air {
    number: u32,
    ssid: Vec<u8>,
    password: Option<Vec<u8>>,
    secured: Secured,
    rssi: i8,
    no_address: bool,
    hidden: bool,
    /// Whether the interface has heard it, and whether the last scan did.
    heard: bool,
    fresh: bool,
}

/// What an access point that is out of range leaves with `wpa_supplicant` for a while.
struct Echo {
    number: u32,
    ssid: Vec<u8>,
    /// The scans that did not hear it.
    missed: u8,
}

/// A network `wpa_supplicant` knows, as far as the fake looks at it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Network {
    pub(crate) id: u32,
    pub(crate) ssid: Option<Vec<u8>>,
    pub(crate) id_str: Option<String>,
    pub(crate) priority: i32,
    pub(crate) disabled: bool,
    pub(crate) scan_ssid: bool,
    pub(crate) key_management: Option<String>,
    pub(crate) protected_frames: Option<i32>,
    /// The passphrase, or the key as bytes.
    pub(crate) password: Option<Vec<u8>>,
    /// Whether the password is a key of 32 bytes.
    pub(crate) raw_key: bool,
    /// The network refused it; `wpa_supplicant` leaves it alone for a while.
    refused: bool,
}

impl Network {
    fn own(&self) -> bool {
        self.id_str.as_deref() == Some(MARK)
    }

    fn marker(&self) -> bool {
        self.id_str
            .as_deref()
            .is_some_and(|id_str| id_str.starts_with(TRIAL))
    }

    /// Whether `wpa_supplicant` writes it to its file: it names a network, and has a
    /// password unless it needs none.
    fn kept(&self) -> bool {
        self.ssid.is_some()
            && (self.password.is_some() || self.key_management.as_deref() == Some("NONE"))
    }

    fn uses_sae(&self) -> bool {
        self.key_management
            .as_deref()
            .is_some_and(|management| management.contains("SAE"))
    }

    fn uses_psk(&self) -> bool {
        self.key_management
            .as_deref()
            .is_none_or(|management| management.contains("WPA-PSK"))
    }
}

struct State {
    clients: Vec<Arc<Mutex<UnixStream>>>,
    ended: bool,
    air: Vec<Air>,
    echoes: Vec<Echo>,
    numbers: u32,
    networks: Vec<Network>,
    /// What is in the file.
    saved: Vec<Network>,
    /// The network the interface is on or is joining.
    current: Option<u32>,
    state: &'static str,
    disconnect_reason: i32,
    auth_status: i32,
    /// Counts the joins: one that is not the latest any more stops.
    generation: u64,
    interface: Option<String>,
    on_bus: bool,
    iwd: bool,
    connman: bool,
    config_file: bool,
    update_config: bool,
    old: bool,
    radio: bool,
    denied: bool,
    held: bool,
    silent: bool,
    fail_saves: bool,
    saves: usize,
    /// A scan of the host's own is under way.
    scanning: bool,
    /// The method whose calls wait, and whether one does.
    hold: Option<String>,
    /// The call that waits, counted from the first one the fake got.
    hold_at: Option<usize>,
    waiting: bool,
    calls: Vec<String>,
    /// What was done that the backend must never do.
    violations: Vec<String>,
}

impl State {
    fn number(&mut self) -> u32 {
        self.numbers += 1;
        self.numbers
    }

    fn send(&self, signal: &Message) {
        if self.silent {
            return;
        }
        for client in &self.clients {
            // A client that is gone hears nothing.
            let _ = lock(client).write_all(signal.data());
        }
    }

    /// The interface says what changed.
    fn emit<const N: usize>(&self, changed: [(&str, Variant<'static>); N]) {
        let signal = Message::signal(INTERFACE_PATH, INTERFACE, "PropertiesChanged")
            .sender(OWNER)
            .build(&(properties(changed),))
            .expect("a signal");
        self.send(&signal);
    }

    fn set_state(&mut self, state: &'static str) {
        self.state = state;
        let current = path_of(
            self.current
                .map_or_else(|| String::from("/"), |id| format!("{NETWORKS}{id}")),
        );
        self.emit([
            ("State", Variant::from(state)),
            ("CurrentNetwork", Variant::from(current)),
        ]);
    }

    fn in_range(&self, network: &Network) -> Option<&Air> {
        let ssid = network.ssid.as_ref()?;
        self.air
            .iter()
            .find(|air| &air.ssid == ssid && (!air.hidden || network.scan_ssid))
    }

    /// The network `wpa_supplicant` would be on: of the enabled ones in range, the one
    /// with the highest priority.
    fn pick(&self) -> Option<u32> {
        self.networks
            .iter()
            .filter(|network| !network.disabled && !network.refused)
            .filter(|network| self.in_range(network).is_some())
            .max_by_key(|network| (network.priority, core::cmp::Reverse(network.id)))
            .map(|network| network.id)
    }

    /// A scan: what is in range is heard, the names in `asked` also when hidden.
    fn scan(&mut self, asked: &[Vec<u8>]) {
        let probed: Vec<Vec<u8>> = self
            .networks
            .iter()
            .filter(|network| network.scan_ssid && !network.disabled)
            .filter_map(|network| network.ssid.clone())
            .chain(asked.iter().cloned())
            .collect();
        for air in &mut self.air {
            air.fresh = !air.hidden || probed.contains(&air.ssid);
            air.heard |= air.fresh;
        }
        for echo in &mut self.echoes {
            echo.missed += 1;
        }
        self.echoes.retain(|echo| echo.missed < 2);
        let done = Message::signal(INTERFACE_PATH, INTERFACE, "ScanDone")
            .sender(OWNER)
            .build(&(true,))
            .expect("a signal");
        self.send(&done);
    }
}

type Shared = Arc<Mutex<State>>;

/// `wpa_supplicant` looks at the networks it knows and goes for the best one, when that is
/// not the one it is on.
fn reselect(shared: &Shared, state: &mut State) {
    if state.interface.is_none() || !state.radio {
        return;
    }
    let pick = state.pick();
    if pick == state.current {
        return;
    }
    state.generation += 1;
    match pick {
        Some(network) => {
            if state.current.is_some() {
                state.current = None;
                state.set_state("disconnected");
            }
            let generation = state.generation;
            let shared = Arc::clone(shared);
            std::thread::spawn(move || join(&shared, generation, network));
        }
        None => {
            state.current = None;
            state.set_state("scanning");
        }
    }
}

/// One step of a join: `false` when the join is over.
fn step(shared: &Shared, generation: u64, act: impl FnOnce(&mut State) -> bool) -> bool {
    std::thread::sleep(STEP);
    let mut state = lock(shared);
    if state.ended || state.generation != generation {
        return false;
    }
    act(&mut state)
}

/// The network refused the interface: `wpa_supplicant` leaves it alone and looks at the
/// others.
fn refuse(shared: &Shared, state: &mut State, network: u32) {
    if let Some(known) = state.networks.iter_mut().find(|n| n.id == network) {
        known.refused = true;
    }
    state.current = None;
    state.set_state("scanning");
    reselect(shared, state);
}

/// The steps of a join.
fn join(shared: &Shared, generation: u64, network: u32) {
    let begun = step(shared, generation, |state| {
        state.current = Some(network);
        state.set_state("authenticating");
        true
    });
    let admitted = begun
        && step(shared, generation, |state| {
            let Some(known) = state.networks.iter().find(|n| n.id == network).cloned() else {
                // Removed before the join got anywhere: on to what is left.
                state.current = None;
                state.set_state("disconnected");
                reselect(shared, state);
                return false;
            };
            let Some((password, secured)) = state
                .in_range(&known)
                .map(|air| (air.password.clone(), air.secured))
            else {
                refuse(shared, state, network);
                return false;
            };
            // A key is the password of the network as 64 hexadecimal digits.
            let right = if known.raw_key {
                let digits = known.password.as_ref().map(|key| {
                    key.iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>()
                        .into_bytes()
                });
                password.is_some() && password == digits
            } else {
                password == known.password
            };
            match secured {
                Secured::Open if known.key_management.as_deref() == Some("NONE") => true,
                Secured::Wpa3 | Secured::Wpa2AndWpa3 if known.uses_sae() => {
                    if !right {
                        // WPA3 proves the password while it authenticates.
                        state.auth_status = 1;
                        state.emit([("AuthStatusCode", Variant::from(1_i32))]);
                        state.set_state("disconnected");
                        refuse(shared, state, network);
                        return false;
                    }
                    state.set_state("associating");
                    state.set_state("associated");
                    true
                }
                Secured::Wpa2 | Secured::Wpa2AndWpa3 if known.uses_psk() => {
                    state.set_state("associating");
                    state.set_state("associated");
                    state.set_state("4way_handshake");
                    if !right {
                        state.disconnect_reason = 15;
                        state.emit([("DisconnectReason", Variant::from(15_i32))]);
                        state.current = None;
                        state.set_state("disconnected");
                        refuse(shared, state, network);
                        return false;
                    }
                    state.set_state("group_handshake");
                    true
                }
                // What the network offers and what is asked of it do not meet.
                _ => {
                    refuse(shared, state, network);
                    false
                }
            }
        });
    if !admitted {
        return;
    }
    // The point where the host is about to be on the network.
    loop {
        let mut held = false;
        if !step(shared, generation, |state| {
            held = state.held;
            true
        }) {
            return;
        }
        if !held {
            break;
        }
    }
    step(shared, generation, |state| {
        state.auth_status = 0;
        state.emit([("AuthStatusCode", Variant::from(0_i32))]);
        state.set_state("completed");
        true
    });
}

/// A `wpa_supplicant` with one Wi-Fi interface, on a bus of its own.
pub(crate) struct FakeWpa {
    shared: Shared,
    directory: PathBuf,
    listener: Option<JoinHandle<()>>,
}

impl FakeWpa {
    pub(crate) fn start() -> Self {
        let number = DIRECTORIES.fetch_add(1, Ordering::SeqCst);
        // Short: the path of a Unix socket has little room.
        let directory =
            std::env::temp_dir().join(format!("mrs-wpa-{}-{number}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a temporary directory");
        let listener = UnixListener::bind(directory.join("bus")).expect("the socket of the bus");
        let shared: Shared = Arc::new(Mutex::new(State {
            clients: Vec::new(),
            ended: false,
            air: Vec::new(),
            echoes: Vec::new(),
            numbers: 0,
            networks: Vec::new(),
            saved: Vec::new(),
            current: None,
            state: "inactive",
            disconnect_reason: 0,
            auth_status: 0,
            generation: 0,
            interface: Some(String::from("wlan0")),
            on_bus: true,
            iwd: false,
            connman: false,
            config_file: true,
            update_config: true,
            old: false,
            radio: true,
            denied: false,
            held: false,
            silent: false,
            fail_saves: false,
            saves: 0,
            scanning: false,
            hold: None,
            hold_at: None,
            waiting: false,
            calls: Vec::new(),
            violations: Vec::new(),
        }));
        let thread = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || {
                for client in listener.incoming() {
                    if lock(&shared).ended {
                        break;
                    }
                    let Ok(client) = client else { break };
                    let writer = Arc::new(Mutex::new(client.try_clone().expect("a handle")));
                    lock(&shared).clients.push(Arc::clone(&writer));
                    let shared = Arc::clone(&shared);
                    // The end of the connection is the end of the thread.
                    std::thread::spawn(move || drop(serve(&shared, client, &writer)));
                }
            }
        });
        Self {
            shared,
            directory,
            listener: Some(thread),
        }
    }

    /// The address of the bus.
    pub(crate) fn address(&self) -> String {
        format!("unix:path={}", self.directory.join("bus").display())
    }

    /// Says whether the interface has an address: it is on a network that hands one out.
    fn addressed(&self) -> Addressed {
        let shared = Arc::clone(&self.shared);
        Arc::new(move |_interface| {
            let state = lock(&shared);
            state.state == "completed"
                && state
                    .current
                    .and_then(|id| state.networks.iter().find(|network| network.id == id))
                    .and_then(|network| state.in_range(network))
                    .is_some_and(|air| !air.no_address)
        })
    }

    /// Where the control sockets of this host would be: nowhere, unless
    /// [`without_dbus`](Self::without_dbus) made the place.
    pub(crate) fn control_sockets(&self) -> PathBuf {
        self.directory.join("control")
    }

    /// A backend on this host that does not wait as long as one on a real host.
    pub(crate) fn backend(&self) -> WpaSupplicantWifi {
        self.backend_with(
            Times {
                call: Duration::from_secs(10),
                join: Duration::from_secs(20),
                scan: Duration::from_secs(2),
                look: Duration::from_millis(20),
            },
            Duration::from_millis(200),
        )
    }

    pub(crate) fn backend_with(&self, times: Times, address: Duration) -> WpaSupplicantWifi {
        WpaSupplicantWifi::new()
            .on_bus(self.address())
            .on_a_host_of_a_test(times, address, self.addressed(), self.control_sockets())
    }

    pub(crate) fn put_on_air(&self, ssid: &[u8], password: Option<&[u8]>, rssi: i8) {
        let mut state = lock(&self.shared);
        state.air.retain(|air| air.ssid != ssid);
        let number = state.number();
        state.air.push(Air {
            number,
            ssid: ssid.to_vec(),
            password: password.map(<[u8]>::to_vec),
            secured: password.map_or(Secured::Open, |_| Secured::Wpa2),
            rssi,
            no_address: false,
            hidden: false,
            heard: false,
            fresh: false,
        });
    }

    /// Takes a network out of range. `wpa_supplicant` remembers it for a while.
    pub(crate) fn take_off_air(&self, ssid: &[u8]) {
        let mut state = lock(&self.shared);
        let gone: Vec<Echo> = state
            .air
            .iter()
            .filter(|air| air.ssid == ssid && air.heard)
            .map(|air| Echo {
                number: air.number,
                ssid: air.ssid.clone(),
                missed: 0,
            })
            .collect();
        state.echoes.extend(gone);
        state.air.retain(|air| air.ssid != ssid);
        let lost = state
            .current
            .and_then(|id| state.networks.iter().find(|network| network.id == id))
            .is_some_and(|network| network.ssid.as_deref() == Some(ssid));
        if lost {
            state.current = None;
            state.set_state("disconnected");
            reselect(&self.shared, &mut state);
        }
    }

    fn change(&self, ssid: &[u8], change: impl FnOnce(&mut Air)) {
        let mut state = lock(&self.shared);
        change(
            state
                .air
                .iter_mut()
                .find(|air| air.ssid == ssid)
                .expect("the network is in range"),
        );
    }

    pub(crate) fn give_no_address(&self, ssid: &[u8]) {
        self.change(ssid, |air| air.no_address = true);
    }

    /// Makes a network in range hide its name: only a scan for it hears it.
    pub(crate) fn hide(&self, ssid: &[u8]) {
        self.change(ssid, |air| {
            air.hidden = true;
            air.heard = false;
            air.fresh = false;
        });
    }

    pub(crate) fn secure(&self, ssid: &[u8], secured: Secured) {
        self.change(ssid, |air| air.secured = secured);
    }

    /// Lets a scan of the host's own be under way: the next one that is asked for is
    /// refused, and the one under way ends a little later.
    pub(crate) fn scan_by_itself(&self) {
        lock(&self.shared).scanning = true;
        let shared = Arc::clone(&self.shared);
        std::thread::spawn(move || {
            std::thread::sleep(SCAN);
            let mut state = lock(&shared);
            if state.ended {
                return;
            }
            state.scanning = false;
            state.scan(&[]);
            reselect(&shared, &mut state);
        });
    }

    /// Adds a network somebody else made, to memory and to the file, and has
    /// `wpa_supplicant` look at its networks when `join` is set.
    pub(crate) fn add_foreign(&self, ssid: &[u8], password: Option<&[u8]>, join: bool) {
        let mut state = lock(&self.shared);
        let id = free_id(&state.networks);
        let network = Network {
            id,
            ssid: Some(ssid.to_vec()),
            id_str: None,
            priority: 3,
            disabled: !join,
            scan_ssid: false,
            key_management: password.is_none().then(|| String::from("NONE")),
            protected_frames: None,
            password: password.map(<[u8]>::to_vec),
            raw_key: false,
            refused: false,
        };
        state.networks.push(network.clone());
        state.saved.push(network);
        if join {
            state.scan(&[]);
            reselect(&self.shared, &mut state);
        }
    }

    /// The networks somebody else made, in memory and in the file.
    pub(crate) fn foreign(&self) -> String {
        let state = lock(&self.shared);
        let list = |networks: &[Network]| -> Vec<String> {
            let mut list: Vec<String> = networks
                .iter()
                .filter(|network| !network.own() && !network.marker())
                .map(|network| {
                    format!(
                        "{:?} {:?} {} {} {:?} {:?}",
                        network.ssid,
                        network.id_str,
                        network.priority,
                        network.disabled,
                        network.key_management,
                        network.password
                    )
                })
                .collect();
            list.sort();
            list
        };
        format!(
            "memory:\n{}\nfile:\n{}",
            list(&state.networks).join("\n"),
            list(&state.saved).join("\n")
        )
    }

    /// Somebody else has `wpa_supplicant` write its file.
    pub(crate) fn save_as_somebody_else(&self) {
        let mut state = lock(&self.shared);
        state.saved = state
            .networks
            .iter()
            .filter(|network| network.kept())
            .cloned()
            .collect();
    }

    /// Leaves an entry with the `id_str` in memory, as a join that was interrupted does.
    pub(crate) fn leave_entry(&self, id_str: &str) {
        let mut state = lock(&self.shared);
        let id = free_id(&state.networks);
        state.networks.push(Network {
            id,
            ssid: None,
            id_str: Some(id_str.to_owned()),
            priority: 0,
            disabled: true,
            scan_ssid: false,
            key_management: None,
            protected_frames: None,
            password: None,
            raw_key: false,
            refused: false,
        });
    }

    pub(crate) fn networks(&self) -> Vec<Network> {
        lock(&self.shared).networks.clone()
    }

    /// What is in the file.
    pub(crate) fn saved(&self) -> Vec<Network> {
        lock(&self.shared).saved.clone()
    }

    /// How often the file was written.
    pub(crate) fn saves(&self) -> usize {
        lock(&self.shared).saves
    }

    fn on(state: &State) -> Option<Vec<u8>> {
        state
            .current
            .and_then(|id| state.networks.iter().find(|network| network.id == id))
            .and_then(|network| network.ssid.clone())
    }

    pub(crate) fn joined(&self) -> Option<Vec<u8>> {
        let state = lock(&self.shared);
        if state.state == "completed" {
            Self::on(&state)
        } else {
            None
        }
    }

    /// The networks of the backend: the name, and whether the network is in the file.
    pub(crate) fn own(&self) -> Vec<(Vec<u8>, bool)> {
        let state = lock(&self.shared);
        let mut own: Vec<(Vec<u8>, bool)> = state
            .networks
            .iter()
            .filter(|network| network.own())
            .filter_map(|network| {
                let ssid = network.ssid.clone()?;
                let saved = state
                    .saved
                    .iter()
                    .any(|saved| saved.own() && saved.ssid.as_ref() == Some(&ssid));
                Some((ssid, saved))
            })
            .collect();
        // What is in the file and not in memory comes back with the next restart.
        for saved in state.saved.iter().filter(|network| network.own()) {
            if let Some(ssid) = &saved.ssid
                && !own.iter().any(|(known, _)| known == ssid)
            {
                own.push((ssid.clone(), true));
            }
        }
        own
    }

    /// `wpa_supplicant` starts again: it knows what is in its file.
    pub(crate) fn restart(&self) {
        let mut state = lock(&self.shared);
        state.networks = state.saved.clone();
        for (id, network) in state.networks.iter_mut().enumerate() {
            network.id = u32::try_from(id).expect("few networks");
            network.refused = false;
        }
        state.current = None;
        state.generation += 1;
        state.state = "disconnected";
        state.echoes.clear();
        state.scan(&[]);
        reselect(&self.shared, &mut state);
    }

    pub(crate) fn deny(&self, denied: bool) {
        lock(&self.shared).denied = denied;
    }

    pub(crate) fn hold_joins(&self, held: bool) {
        lock(&self.shared).held = held;
    }

    /// Lets the interface say nothing about its state any more.
    pub(crate) fn be_silent(&self) {
        lock(&self.shared).silent = true;
    }

    pub(crate) fn switch_radio(&self, on: bool) {
        let mut state = lock(&self.shared);
        state.radio = on;
        state.generation += 1;
        state.current = None;
        state.state = if on {
            "disconnected"
        } else {
            "interface_disabled"
        };
    }

    /// Names the Wi-Fi interface, or takes it away.
    pub(crate) fn set_interface(&self, interface: Option<&str>) {
        lock(&self.shared).interface = interface.map(str::to_owned);
    }

    /// Takes `wpa_supplicant` off the bus, or puts it back.
    pub(crate) fn on_bus(&self, on_bus: bool) {
        lock(&self.shared).on_bus = on_bus;
    }

    /// `wpa_supplicant` runs with its control socket and without its D-Bus interface.
    pub(crate) fn without_dbus(&self) {
        self.on_bus(false);
        std::fs::create_dir_all(self.control_sockets()).expect("the place of the sockets");
    }

    /// Puts `iwd` and `ConnMan` on the bus, or takes them off.
    pub(crate) fn run_by(&self, iwd: bool, connman: bool) {
        let mut state = lock(&self.shared);
        state.iwd = iwd;
        state.connman = connman;
    }

    /// Whether the interface has a configuration file, and whether that may be written.
    pub(crate) fn configure(&self, file: bool, update_config: bool) {
        let mut state = lock(&self.shared);
        state.config_file = file;
        state.update_config = update_config;
    }

    /// Makes this a `wpa_supplicant` that does not say whether it may write its file.
    pub(crate) fn be_old(&self) {
        lock(&self.shared).old = true;
    }

    /// Lets writing the file fail, or work again.
    pub(crate) fn fail_saves(&self, fail: bool) {
        lock(&self.shared).fail_saves = fail;
    }

    /// Makes the calls of `method` wait before they are done, until
    /// [`release`](Self::release).
    pub(crate) fn hold_call(&self, method: &str) {
        lock(&self.shared).hold = Some(method.to_owned());
    }

    /// Whether a call waits.
    pub(crate) fn waiting(&self) -> bool {
        lock(&self.shared).waiting
    }

    /// Makes the call that comes after `calls` others wait before it is done.
    pub(crate) fn hold_at(&self, calls: usize) {
        lock(&self.shared).hold_at = Some(calls);
    }

    pub(crate) fn release(&self) {
        let mut state = lock(&self.shared);
        state.hold = None;
        state.hold_at = None;
    }

    /// The methods that were called, in their order.
    pub(crate) fn calls(&self) -> Vec<String> {
        lock(&self.shared).calls.clone()
    }

    /// What was done that the backend must never do.
    pub(crate) fn violations(&self) -> Vec<String> {
        lock(&self.shared).violations.clone()
    }
}

impl Drop for FakeWpa {
    /// The bus goes: it closes its connections and its socket.
    fn drop(&mut self) {
        let clients = {
            let mut state = lock(&self.shared);
            state.ended = true;
            state.hold = None;
            state.hold_at = None;
            core::mem::take(&mut state.clients)
        };
        // Wakes the listener, which then sees that it is over.
        let _ = UnixStream::connect(self.directory.join("bus"));
        for client in clients {
            let _ = lock(&client).shutdown(Shutdown::Both);
        }
        if let Some(listener) = self.listener.take() {
            let _ = listener.join();
        }
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// The lowest number no network has: `wpa_supplicant` gives a number again once its
/// network is gone.
fn free_id(networks: &[Network]) -> u32 {
    (0..)
        .find(|id| networks.iter().all(|network| network.id != *id))
        .expect("a free number")
}

/// Lets a client in and answers its calls until the connection ends, which is the error.
fn serve(
    shared: &Shared,
    mut client: UnixStream,
    writer: &Mutex<UnixStream>,
) -> std::io::Result<()> {
    let mut line = Vec::new();
    loop {
        let mut byte = [0];
        client.read_exact(&mut byte)?;
        line.push(byte[0]);
        if !line.ends_with(b"\r\n") {
            continue;
        }
        // The first line begins with the zero byte every client sends.
        let command = String::from_utf8_lossy(&line)
            .trim_matches(['\0', '\r', '\n'])
            .to_owned();
        line.clear();
        if command.starts_with("AUTH") {
            client.write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")?;
        } else if command == "NEGOTIATE_UNIX_FD" {
            client.write_all(b"AGREE_UNIX_FD\r\n")?;
        } else if command == "BEGIN" {
            break;
        }
    }
    loop {
        let mut message = vec![0; 16];
        client.read_exact(&mut message)?;
        let (_, length) = PrimaryHeader::parse_with_len(&message).expect("the head of a message");
        message.resize(length, 0);
        client.read_exact(&mut message[16..])?;
        let call = Message::from_parts(message, &mut Vec::new()).expect("a message");
        if call.message_type() != Type::MethodCall {
            continue;
        }
        let method = call
            .header()
            .member()
            .map(|member| member.as_str().to_owned())
            .unwrap_or_default();
        // What a client does when it stops listening comes whenever its runtime gets to it:
        // it is no step of what the backend does, and is neither counted nor held.
        if method == "RemoveMatch" {
            let answer = answer(shared, &call);
            lock(writer).write_all(answer.data())?;
            continue;
        }
        // A call that is held waits here, before anything of it is done.
        loop {
            let mut state = lock(shared);
            if state.ended {
                return Ok(());
            }
            let held = state.hold.as_deref() == Some(method.as_str())
                || state.hold_at == Some(state.calls.len());
            if !held {
                state.waiting = false;
                state.calls.push(method.clone());
                break;
            }
            state.waiting = true;
            drop(state);
            std::thread::sleep(STEP);
        }
        let answer = answer(shared, &call);
        lock(writer).write_all(answer.data())?;
    }
}

fn path_of(text: String) -> OwnedObjectPath {
    OwnedObjectPath::try_from(text).expect("a path")
}

fn properties<const N: usize>(
    entries: [(&str, Variant<'static>); N],
) -> HashMap<String, OwnedVariant> {
    entries
        .into_iter()
        .map(|(name, value)| {
            let value = OwnedVariant::try_from(value).expect("an owned value");
            (name.to_owned(), value)
        })
        .collect()
}

type Section = HashMap<String, OwnedVariant>;

/// The number at the end of a path below `prefix`.
fn numbered(path: &str, prefix: &str) -> Option<u32> {
    path.strip_prefix(prefix)?.parse().ok()
}

/// A setting as `wpa_supplicant` takes it from a call: text, a number, or bytes.
enum Setting {
    Text(String),
    Number(i32),
    Bytes(Vec<u8>),
}

fn setting(section: &Section, name: &str) -> Option<Setting> {
    let value = section.get(name)?.try_clone().ok()?;
    if let Ok(text) = String::try_from(value.try_clone().ok()?) {
        return Some(Setting::Text(text));
    }
    if let Ok(number) = i32::try_from(value.try_clone().ok()?) {
        return Some(Setting::Number(number));
    }
    Vec::<u8>::try_from(value).ok().map(Setting::Bytes)
}

/// The name of a network as `wpa_supplicant` shows it.
fn shown(ssid: &[u8]) -> String {
    match core::str::from_utf8(ssid) {
        Ok(text) if text.chars().all(|c| c.is_ascii_graphic() || c == ' ') => {
            format!("\"{text}\"")
        }
        _ => ssid.iter().map(|byte| format!("{byte:02x}")).collect(),
    }
}

/// What a network offers, as the key managements `wpa_supplicant` lists.
fn offered(secured: Secured) -> Vec<&'static str> {
    match secured {
        Secured::Open | Secured::Wep => vec![],
        Secured::Wpa2 => vec!["wpa-psk"],
        Secured::Wpa3 => vec!["sae"],
        Secured::Wpa2AndWpa3 => vec!["wpa-psk", "sae"],
        Secured::Enterprise => vec!["wpa-eap"],
    }
}

#[allow(clippy::too_many_lines)]
fn answer(shared: &Shared, call: &Message) -> Message {
    let header = call.header();
    let path = header.path().map(|path| path.as_str().to_owned());
    let interface = header.interface().map(|name| name.as_str().to_owned());
    let member = header.member().map(|name| name.as_str().to_owned());
    let destination = header.destination().map(|name| name.as_str().to_owned());
    let (path, interface, member) = (
        path.as_deref().unwrap_or_default(),
        interface.as_deref().unwrap_or_default(),
        member.as_deref().unwrap_or_default(),
    );
    let done = Message::method_return(&header);
    let refused = |name: &str| {
        Message::error(&header, name)
            .build(&("the fake refuses, and quotes a setting: psk=\"quoted-password\"",))
            .expect("an error")
    };
    let unknown = || refused("org.freedesktop.DBus.Error.UnknownObject");
    let invalid = || refused("fi.w1.wpa_supplicant1.InvalidArgs");
    let body = call.body();
    let mut state = lock(shared);

    // Whoever calls the name while nobody has it would have the bus start a
    // `wpa_supplicant`: the backend must call the connection that has it.
    if destination.as_deref() == Some(WPA) {
        state
            .violations
            .push(format!("{member} was sent to the name of wpa_supplicant"));
    }
    if destination.as_deref() == Some(OWNER) {
        if !state.on_bus {
            return refused("org.freedesktop.DBus.Error.ServiceUnknown");
        }
        // What the bus says to somebody its policy does not let through.
        if state.denied {
            return refused("org.freedesktop.DBus.Error.AccessDenied");
        }
    }

    let answer = match (interface, member) {
        (BUS, "Hello") => done.build(&format!(":1.{}", 100 + state.clients.len())),
        (BUS, "GetNameOwner") => {
            if !state.on_bus {
                return refused("org.freedesktop.DBus.Error.NameHasNoOwner");
            }
            done.build(&OWNER)
        }
        (BUS, "NameHasOwner") => {
            let has = match body.deserialize::<(String,)>() {
                Ok((name,)) if name == WPA => state.on_bus,
                Ok((name,)) if name == IWD => state.iwd,
                Ok((name,)) if name == CONNMAN => state.connman,
                _ => false,
            };
            done.build(&has)
        }
        (BUS, _) => done.build(&()),
        (WPA, "GetInterface") => {
            let Ok((name,)) = body.deserialize::<(String,)>() else {
                return invalid();
            };
            if state.interface.as_deref() != Some(name.as_str()) {
                return refused("fi.w1.wpa_supplicant1.InterfaceUnknown");
            }
            done.build(&path_of(String::from(INTERFACE_PATH)))
        }
        (PROPERTIES, "Get") => {
            let Ok((of, name)) = body.deserialize::<(String, String)>() else {
                return invalid();
            };
            let value = match (of.as_str(), name.as_str()) {
                (WPA, "Interfaces") if path == WPA_PATH => {
                    let interfaces: Vec<OwnedObjectPath> = state
                        .interface
                        .iter()
                        .map(|_| path_of(String::from(INTERFACE_PATH)))
                        .collect();
                    Variant::from(interfaces)
                }
                (INTERFACE, _) if path != INTERFACE_PATH || state.interface.is_none() => {
                    return unknown();
                }
                (INTERFACE, "Ifname") => Variant::from(state.interface.clone().unwrap_or_default()),
                (INTERFACE, "State") => Variant::from(state.state),
                (INTERFACE, "CurrentNetwork") => Variant::from(path_of(
                    state
                        .current
                        .map_or_else(|| String::from("/"), |id| format!("{NETWORKS}{id}")),
                )),
                (INTERFACE, "ConfigFile") => {
                    Variant::from(if state.config_file { FILE } else { "" })
                }
                (INTERFACE, "UpdateConfig") if !state.old => {
                    Variant::from(if state.update_config { "1" } else { "0" })
                }
                (INTERFACE, "DisconnectReason") => Variant::from(state.disconnect_reason),
                (INTERFACE, "AuthStatusCode") => Variant::from(state.auth_status),
                (INTERFACE, "Networks") => {
                    let networks: Vec<OwnedObjectPath> = state
                        .networks
                        .iter()
                        .map(|network| path_of(format!("{NETWORKS}{}", network.id)))
                        .collect();
                    Variant::from(networks)
                }
                (INTERFACE, "BSSs") => {
                    let heard = state
                        .air
                        .iter()
                        .filter(|air| air.heard)
                        .map(|air| air.number);
                    let echoes = state.echoes.iter().map(|echo| echo.number);
                    let points: Vec<OwnedObjectPath> = heard
                        .chain(echoes)
                        .map(|number| path_of(format!("{BSSS}{number}")))
                        .collect();
                    Variant::from(points)
                }
                (NETWORK, "Properties") => {
                    let Some(network) = numbered(path, NETWORKS)
                        .and_then(|id| state.networks.iter().find(|n| n.id == id))
                    else {
                        return unknown();
                    };
                    // Everything as text, and the password left out, as `wpa_supplicant`
                    // shows a network.
                    let mut shown_as: HashMap<String, OwnedVariant> = properties([
                        ("priority", Variant::from(network.priority.to_string())),
                        (
                            "disabled",
                            Variant::from(String::from(if network.disabled { "1" } else { "0" })),
                        ),
                        ("mem_only_psk", Variant::from("0")),
                    ]);
                    let mut put = |name: &str, value: String| {
                        let value = OwnedVariant::try_from(Variant::from(value)).expect("a value");
                        shown_as.insert(name.to_owned(), value);
                    };
                    if let Some(ssid) = &network.ssid {
                        put("ssid", shown(ssid));
                    }
                    if let Some(id_str) = &network.id_str {
                        put("id_str", format!("\"{id_str}\""));
                    }
                    Variant::from(shown_as)
                }
                _ => return refused("fi.w1.wpa_supplicant1.InvalidArgs"),
            };
            done.build(&value)
        }
        (PROPERTIES, "GetAll") => {
            let asked = body.deserialize::<(String,)>().ok();
            let Some(number) =
                numbered(path, BSSS).filter(|_| asked.is_some_and(|(of,)| of == BSS))
            else {
                return unknown();
            };
            let suite = |names: Vec<&'static str>| {
                let names: Vec<String> = names.into_iter().map(String::from).collect();
                Variant::from(properties([("KeyMgmt", Variant::from(names))]))
            };
            if let Some(air) = state
                .air
                .iter()
                .find(|air| air.number == number && air.heard)
            {
                done.build(&properties([
                    ("SSID", Variant::from(air.ssid.clone())),
                    (
                        "BSSID",
                        Variant::from(vec![
                            2_u8,
                            0,
                            0,
                            0,
                            0,
                            u8::try_from(air.number % 256).unwrap_or(0),
                        ]),
                    ),
                    ("Privacy", Variant::from(air.secured != Secured::Open)),
                    ("Signal", Variant::from(i16::from(air.rssi))),
                    ("Frequency", Variant::from(2437_u16)),
                    ("WPA", suite(vec![])),
                    ("RSN", suite(offered(air.secured))),
                    ("Age", Variant::from(if air.fresh { 0_u32 } else { 100 })),
                ]))
            } else if let Some(echo) = state.echoes.iter().find(|echo| echo.number == number) {
                done.build(&properties([
                    ("SSID", Variant::from(echo.ssid.clone())),
                    ("BSSID", Variant::from(vec![2_u8, 0, 0, 0, 0, 0])),
                    ("Privacy", Variant::from(true)),
                    ("Signal", Variant::from(-60_i16)),
                    ("Frequency", Variant::from(2437_u16)),
                    ("WPA", suite(vec![])),
                    ("RSN", suite(vec!["wpa-psk"])),
                    ("Age", Variant::from(100_u32)),
                ]))
            } else {
                return unknown();
            }
        }
        (PROPERTIES, "Set") => {
            state
                .violations
                .push(String::from("a property was set (Properties.Set)"));
            return refused("org.freedesktop.DBus.Error.AccessDenied");
        }
        (INTERFACE, _) if path != INTERFACE_PATH || state.interface.is_none() => {
            return unknown();
        }
        (INTERFACE, "Scan") => {
            if state.scanning || !state.radio {
                return refused("fi.w1.wpa_supplicant1.Interface.ScanError");
            }
            let asked = body
                .deserialize::<(Section,)>()
                .ok()
                .and_then(|(options,)| {
                    options
                        .get("SSIDs")
                        .and_then(|ssids| ssids.try_clone().ok())
                })
                .and_then(|ssids| Vec::<Vec<u8>>::try_from(ssids).ok())
                .unwrap_or_default();
            state.scan(&asked);
            reselect(shared, &mut state);
            done.build(&())
        }
        (INTERFACE, "AddNetwork") => {
            let Ok((settings,)) = body.deserialize::<(Section,)>() else {
                return invalid();
            };
            let text = |name: &str| match setting(&settings, name) {
                Some(Setting::Text(text)) => Some(text),
                _ => None,
            };
            let number = |name: &str| match setting(&settings, name) {
                Some(Setting::Number(number)) => Some(number),
                _ => None,
            };
            let (password, raw_key) = match setting(&settings, "psk") {
                // A passphrase has 8 to 63 characters, a key 32 bytes.
                Some(Setting::Text(phrase)) if (8..=63).contains(&phrase.len()) => {
                    (Some(phrase.into_bytes()), false)
                }
                Some(Setting::Bytes(key)) if key.len() == 32 => (Some(key), true),
                Some(_) => return invalid(),
                None => (None, false),
            };
            let ssid = match setting(&settings, "ssid") {
                Some(Setting::Bytes(ssid)) => Some(ssid),
                Some(Setting::Text(ssid)) => Some(ssid.into_bytes()),
                Some(Setting::Number(_)) => return invalid(),
                None => None,
            };
            let id = free_id(&state.networks);
            state.networks.push(Network {
                id,
                ssid,
                id_str: text("id_str"),
                priority: number("priority").unwrap_or(0),
                // Disabled unless the call says otherwise.
                disabled: number("disabled") != Some(0),
                scan_ssid: number("scan_ssid") == Some(1),
                key_management: text("key_mgmt"),
                protected_frames: number("ieee80211w"),
                password,
                raw_key,
                refused: false,
            });
            done.build(&path_of(format!("{NETWORKS}{id}")))
        }
        (INTERFACE, "RemoveNetwork") => {
            let Ok((network,)) = body.deserialize::<(OwnedObjectPath,)>() else {
                return invalid();
            };
            let Some(index) = numbered(network.as_str(), NETWORKS)
                .and_then(|id| state.networks.iter().position(|n| n.id == id))
            else {
                return refused("fi.w1.wpa_supplicant1.NetworkUnknown");
            };
            let removed = state.networks.remove(index);
            if !removed.own() && !removed.marker() {
                state
                    .violations
                    .push(String::from("somebody else's network was removed"));
            }
            if state.current == Some(removed.id) {
                state.generation += 1;
                state.current = None;
                state.set_state("disconnected");
                reselect(shared, &mut state);
            }
            done.build(&())
        }
        (INTERFACE, "SaveConfig") => {
            if !state.config_file || !state.update_config || state.fail_saves {
                return refused("fi.w1.wpa_supplicant1.UnknownError");
            }
            state.saved = state
                .networks
                .iter()
                .filter(|network| network.kept())
                .cloned()
                .collect();
            state.saves += 1;
            done.build(&())
        }
        (INTERFACE, other) => {
            // `SelectNetwork` disables every other network, `Disconnect` and the like are
            // not the backend's to call.
            state.violations.push(format!("{other} was called"));
            return refused("org.freedesktop.DBus.Error.AccessDenied");
        }
        _ => return refused("org.freedesktop.DBus.Error.UnknownMethod"),
    };
    answer.expect("an answer")
}
