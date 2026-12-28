//! A `NetworkManager` for tests, on a bus of its own.
//!
//! The bus is a thread of the test on a socket in a temporary directory: it lets everybody
//! in and answers the calls the backend makes, in the place of the bus and of
//! `NetworkManager`. It keeps what a host keeps: the networks in range, the connection
//! profiles, and which one the Wi-Fi device is on. Joining takes a few steps on a thread
//! of its own and is told by the signals `NetworkManager` sends, with its reasons.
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
use std::time::{Duration, Instant};

use rs_matter::utils::zbus::message::{Message, PrimaryHeader, Type};
use rs_matter::utils::zbus::{OwnedObjectPath, OwnedVariant, Variant};

use super::{
    ACCESS_POINT, ACTIVE, BUS, DEVICE, NM, NM_PATH, NetworkManagerWifi, PROFILE, PROPERTIES,
    RIGHTS, SETTINGS, SLOTS, SUPPLICANT, Times, WIRELESS, lock,
};

const DEVICE_PATH: &str = "/org/freedesktop/NetworkManager/Devices/1";
const POINTS: &str = "/org/freedesktop/NetworkManager/AccessPoint/";
const PROFILES: &str = "/org/freedesktop/NetworkManager/Settings/";
const ACTIVES: &str = "/org/freedesktop/NetworkManager/ActiveConnection/";
/// The name the fake has on its bus.
const OWNER: &str = ":1.1";
/// How long a step of a join takes.
const STEP: Duration = Duration::from_millis(2);
/// How long a scan takes that waited for one under way.
const SCAN: Duration = Duration::from_millis(60);

static DIRECTORIES: AtomicU32 = AtomicU32::new(0);

struct Air {
    number: u32,
    ssid: Vec<u8>,
    password: Option<Vec<u8>>,
    rssi: i8,
    no_address: bool,
    hidden: bool,
    /// `Flags`, `WpaFlags` and `RsnFlags` of the access point.
    flags: (u32, u32, u32),
}

/// A connection profile, as far as the fake looks at it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Profile {
    pub(crate) number: u32,
    pub(crate) uuid: String,
    pub(crate) name: String,
    pub(crate) interface: Option<String>,
    pub(crate) ssid: Vec<u8>,
    pub(crate) hidden: bool,
    pub(crate) key_management: Option<String>,
    pub(crate) password: Option<String>,
    pub(crate) saved: bool,
    /// When the device was last on it; 0 for never.
    stamp: u64,
    /// Whether the host does not join it by itself.
    pub(crate) blocked: bool,
}

struct Active {
    number: u32,
    profile: u32,
    activated: bool,
}

struct State {
    clients: Vec<Arc<Mutex<UnixStream>>>,
    ended: bool,
    air: Vec<Air>,
    profiles: Vec<Profile>,
    numbers: u32,
    active: Option<Active>,
    device_state: u32,
    /// Counts the joins: one that is not the latest any more stops.
    generation: u64,
    device: Option<String>,
    radio: bool,
    denied: bool,
    held: bool,
    silent: bool,
    clock: u64,
    last_scan: i64,
    /// The hidden networks a scan asked for by name.
    revealed: Vec<Vec<u8>>,
    /// A scan of the host's own is under way: the next one that is asked for runs after
    /// it, as the real service does it.
    scanning: bool,
    /// The host has no `NetworkManager`, and `wpa_supplicant` runs its Wi-Fi.
    supplicant_alone: bool,
    /// `NetworkManager` leaves the Wi-Fi interface to somebody else.
    unmanaged: bool,
    /// The names a scan that waits for the one under way looks for, and when it ends.
    queued: Option<(Vec<Vec<u8>>, Instant)>,
    /// The method whose calls wait, and whether one does.
    hold: Option<String>,
    /// The call that waits, counted from the first one the fake got.
    hold_at: Option<usize>,
    waiting: bool,
    calls: Vec<String>,
    /// What was done to a profile the backend did not make.
    violations: Vec<String>,
}

impl State {
    fn number(&mut self) -> u32 {
        self.numbers += 1;
        self.numbers
    }

    fn own(profile: &Profile) -> bool {
        SLOTS.contains(&profile.uuid.as_str())
    }

    /// The device says that its state changed.
    fn emit(&mut self, new: u32, reason: u32) {
        let old = core::mem::replace(&mut self.device_state, new);
        if self.silent {
            return;
        }
        let signal = Message::signal(DEVICE_PATH, DEVICE, "StateChanged")
            .sender(OWNER)
            .build(&(new, old, reason))
            .expect("a signal");
        for client in &self.clients {
            // A client that is gone hears nothing.
            let _ = lock(client).write_all(signal.data());
        }
    }

    fn visible(&self) -> impl Iterator<Item = &Air> {
        self.air
            .iter()
            .filter(|air| !air.hidden || self.revealed.contains(&air.ssid))
    }
}

type Shared = Arc<Mutex<State>>;

/// Has the device join with `profile`; the answer is the number of the activation.
fn start_join(shared: &Shared, state: &mut State, profile: u32) -> u32 {
    if state.active.is_some() {
        // New activation.
        state.emit(110, 60);
        state.emit(30, 60);
    }
    state.generation += 1;
    let generation = state.generation;
    let number = state.number();
    state.active = Some(Active {
        number,
        profile,
        activated: false,
    });
    let shared = Arc::clone(shared);
    std::thread::spawn(move || join(&shared, generation, profile));
    number
}

/// The join fails: the device says why and is on nothing, and the host looks for a
/// connection it knows.
fn fail(shared: &Shared, state: &mut State, profile: u32, reason: u32) {
    state.emit(120, reason);
    state.active = None;
    state.generation += 1;
    if let Some(profile) = state.profiles.iter_mut().find(|p| p.number == profile) {
        profile.blocked = true;
    }
    state.emit(30, 0);
    autoconnect(shared, state);
}

/// The host joins the connection it was last on, of those it may join by itself.
fn autoconnect(shared: &Shared, state: &mut State) {
    if state.device.is_none() || state.active.is_some() {
        return;
    }
    let candidate = state
        .profiles
        .iter()
        .filter(|profile| !profile.blocked)
        .filter(|profile| state.air.iter().any(|air| air.ssid == profile.ssid))
        .max_by_key(|profile| profile.stamp)
        .map(|profile| profile.number);
    if let Some(profile) = candidate {
        start_join(shared, state, profile);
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

/// The steps of a join.
fn join(shared: &Shared, generation: u64, profile: u32) {
    let begun = step(shared, generation, |state| {
        state.emit(40, 0);
        state.emit(50, 0);
        true
    });
    let admitted = begun
        && step(shared, generation, |state| {
            let Some(known) = state.profiles.iter().find(|p| p.number == profile).cloned() else {
                fail(shared, state, profile, 38);
                return false;
            };
            let Some((password, no_address)) = state
                .air
                .iter()
                .find(|air| air.ssid == known.ssid)
                .map(|air| (air.password.clone(), air.no_address))
            else {
                fail(shared, state, profile, 53);
                return false;
            };
            let admitted = match (&password, &known.password) {
                (None, None) => true,
                (Some(password), Some(given)) => password == given.as_bytes(),
                _ => false,
            };
            if !admitted && known.key_management.as_deref() == Some("sae") {
                // What the real service does with a password WPA3 refuses: it tries for
                // a while and then says that the network was not found.
                fail(shared, state, profile, 53);
                return false;
            }
            if !admitted {
                state.emit(60, 0);
                fail(shared, state, profile, 7);
                return false;
            }
            state.emit(70, 0);
            if no_address {
                fail(shared, state, profile, 5);
                return false;
            }
            true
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
        state.clock += 1;
        let stamp = state.clock;
        if let Some(known) = state.profiles.iter_mut().find(|p| p.number == profile) {
            known.stamp = stamp;
        }
        if let Some(active) = &mut state.active {
            active.activated = true;
        }
        state.emit(100, 0);
        true
    });
}

/// A `NetworkManager` with one Wi-Fi device, on a bus of its own.
pub(crate) struct FakeNm {
    shared: Shared,
    directory: PathBuf,
    listener: Option<JoinHandle<()>>,
}

impl FakeNm {
    pub(crate) fn start() -> Self {
        let number = DIRECTORIES.fetch_add(1, Ordering::SeqCst);
        // Short: the path of a Unix socket has little room.
        let directory =
            std::env::temp_dir().join(format!("mrs-nm-{}-{number}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a temporary directory");
        let listener = UnixListener::bind(directory.join("bus")).expect("the socket of the bus");
        let shared: Shared = Arc::new(Mutex::new(State {
            clients: Vec::new(),
            ended: false,
            air: Vec::new(),
            profiles: Vec::new(),
            numbers: 0,
            active: None,
            device_state: 30,
            generation: 0,
            device: Some(String::from("wlan0")),
            radio: true,
            denied: false,
            held: false,
            silent: false,
            clock: 0,
            last_scan: 1000,
            revealed: Vec::new(),
            scanning: false,
            supplicant_alone: false,
            unmanaged: false,
            queued: None,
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

    /// A backend on this host that does not wait as long as one on a real host.
    pub(crate) fn backend(&self) -> NetworkManagerWifi {
        self.backend_with(Times {
            call: Duration::from_secs(10),
            join: Duration::from_secs(20),
            scan: Duration::from_secs(2),
            look: Duration::from_millis(20),
        })
    }

    pub(crate) fn backend_with(&self, times: Times) -> NetworkManagerWifi {
        NetworkManagerWifi::new()
            .on_bus(self.address())
            .with_times(times)
    }

    pub(crate) fn put_on_air(&self, ssid: &[u8], password: Option<&[u8]>, rssi: i8) {
        let mut state = lock(&self.shared);
        state.air.retain(|air| air.ssid != ssid);
        let number = state.number();
        state.air.push(Air {
            number,
            ssid: ssid.to_vec(),
            password: password.map(<[u8]>::to_vec),
            rssi,
            no_address: false,
            hidden: false,
            // Privacy, and a password with CCMP in the RSN flags.
            flags: password.map_or((0, 0, 0), |_| (0x1, 0, 0x100 | 0x8)),
        });
    }

    pub(crate) fn take_off_air(&self, ssid: &[u8]) {
        lock(&self.shared).air.retain(|air| air.ssid != ssid);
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

    /// Makes a network in range hide its name: only a scan for it lists it.
    pub(crate) fn hide(&self, ssid: &[u8]) {
        self.change(ssid, |air| air.hidden = true);
    }

    /// Takes `NetworkManager` off the host and leaves `wpa_supplicant` on the bus, or
    /// puts things back.
    pub(crate) fn supplicant_alone(&self, alone: bool) {
        lock(&self.shared).supplicant_alone = alone;
    }

    /// Has `NetworkManager` leave the Wi-Fi interface to somebody else, or take it back.
    #[cfg_attr(not(feature = "host-wifi-wpa"), allow(dead_code))]
    pub(crate) fn leave_unmanaged(&self, unmanaged: bool) {
        lock(&self.shared).unmanaged = unmanaged;
    }

    /// Lets a scan of the host's own be under way when the backend next asks for one.
    pub(crate) fn scan_by_itself(&self) {
        lock(&self.shared).scanning = true;
    }

    /// Sets what the access point says about its security.
    pub(crate) fn secure(&self, ssid: &[u8], flags: u32, wpa: u32, rsn: u32) {
        self.change(ssid, |air| air.flags = (flags, wpa, rsn));
    }

    /// Adds a profile as it is, whoever it belongs to.
    pub(crate) fn add_profile(&self, uuid: &str, ssid: &[u8], password: Option<&[u8]>) -> u32 {
        let mut state = lock(&self.shared);
        let number = state.number();
        state.profiles.push(Profile {
            number,
            uuid: uuid.to_owned(),
            name: String::from("a profile of the test"),
            interface: None,
            ssid: ssid.to_vec(),
            hidden: false,
            key_management: password.map(|_| String::from("wpa-psk")),
            password: password.map(|password| String::from_utf8_lossy(password).into_owned()),
            saved: true,
            stamp: 0,
            blocked: false,
        });
        number
    }

    pub(crate) fn add_foreign(&self, ssid: &[u8], password: Option<&[u8]>, join: bool) {
        let uuid = {
            let state = lock(&self.shared);
            format!("f0000000-0000-4000-8000-{:012}", state.numbers + 1)
        };
        let number = self.add_profile(&uuid, ssid, password);
        if join {
            start_join(&self.shared, &mut lock(&self.shared), number);
        }
    }

    pub(crate) fn profiles(&self) -> Vec<Profile> {
        lock(&self.shared).profiles.clone()
    }

    pub(crate) fn foreign(&self) -> String {
        let state = lock(&self.shared);
        let mut foreign: Vec<String> = state
            .profiles
            .iter()
            .filter(|profile| !State::own(profile))
            .map(|profile| {
                format!(
                    "{} {} {:?} {:?} {:?} {:?} {}",
                    profile.uuid,
                    profile.name,
                    profile.ssid,
                    profile.key_management,
                    profile.password,
                    profile.interface,
                    profile.saved
                )
            })
            .collect();
        foreign.sort();
        foreign.join("\n")
    }

    pub(crate) fn joined(&self) -> Option<Vec<u8>> {
        let state = lock(&self.shared);
        let active = state.active.as_ref().filter(|active| active.activated)?;
        state
            .profiles
            .iter()
            .find(|profile| profile.number == active.profile)
            .map(|profile| profile.ssid.clone())
    }

    /// The name of the network the device is joining and is not on yet.
    pub(crate) fn joining(&self) -> Option<Vec<u8>> {
        let state = lock(&self.shared);
        let active = state.active.as_ref().filter(|active| !active.activated)?;
        // Only once the device said so.
        if !(40..100).contains(&state.device_state) {
            return None;
        }
        state
            .profiles
            .iter()
            .find(|profile| profile.number == active.profile)
            .map(|profile| profile.ssid.clone())
    }

    pub(crate) fn own(&self) -> Vec<(Vec<u8>, bool)> {
        lock(&self.shared)
            .profiles
            .iter()
            .filter(|profile| State::own(profile))
            .map(|profile| (profile.ssid.clone(), profile.saved))
            .collect()
    }

    pub(crate) fn restart(&self) {
        let mut state = lock(&self.shared);
        state.profiles.retain(|profile| profile.saved);
        for profile in &mut state.profiles {
            profile.blocked = false;
        }
        state.active = None;
        state.generation += 1;
        state.device_state = 30;
        state.revealed.clear();
        autoconnect(&self.shared, &mut state);
    }

    pub(crate) fn deny(&self, denied: bool) {
        lock(&self.shared).denied = denied;
    }

    pub(crate) fn hold_joins(&self, held: bool) {
        lock(&self.shared).held = held;
    }

    /// Lets the device say nothing about its state any more.
    pub(crate) fn be_silent(&self) {
        lock(&self.shared).silent = true;
    }

    pub(crate) fn switch_radio(&self, on: bool) {
        lock(&self.shared).radio = on;
    }

    /// Names the Wi-Fi interface, or takes it away.
    pub(crate) fn set_device(&self, interface: Option<&str>) {
        lock(&self.shared).device = interface.map(str::to_owned);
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

    /// What was done to profiles the backend did not make.
    pub(crate) fn violations(&self) -> Vec<String> {
        lock(&self.shared).violations.clone()
    }
}

impl Drop for FakeNm {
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

fn text_of(section: Option<&Section>, name: &str) -> Option<String> {
    let value = section?.get(name)?.try_clone().ok()?;
    String::try_from(value).ok()
}

#[allow(clippy::too_many_lines)]
fn answer(shared: &Shared, call: &Message) -> Message {
    let header = call.header();
    let path = header.path().map(|path| path.as_str().to_owned());
    let interface = header.interface().map(|name| name.as_str().to_owned());
    let member = header.member().map(|name| name.as_str().to_owned());
    let (path, interface, member) = (
        path.as_deref().unwrap_or_default(),
        interface.as_deref().unwrap_or_default(),
        member.as_deref().unwrap_or_default(),
    );
    let done = Message::method_return(&header);
    let refused = |name: &str| {
        Message::error(&header, name)
            .build(&("the fake refuses",))
            .expect("an error")
    };
    let denied = || refused("org.freedesktop.NetworkManager.PermissionDenied");
    let unknown = || refused("org.freedesktop.DBus.Error.UnknownObject");
    let invalid = || refused("org.freedesktop.DBus.Error.InvalidArgs");
    let body = call.body();
    let mut state = lock(shared);

    let answer = match (interface, member) {
        (BUS, "Hello") => done.build(&format!(":1.{}", 100 + state.clients.len())),
        (BUS, "GetNameOwner") => done.build(&OWNER),
        // `wpa_supplicant` is on the bus beside a `NetworkManager` too: it is its tool.
        (BUS, "NameHasOwner") => {
            let has = match body.deserialize::<(String,)>() {
                Ok((name,)) if name == NM => !state.supplicant_alone,
                Ok((name,)) => name == SUPPLICANT,
                Err(_) => false,
            };
            done.build(&has)
        }
        (NM | SETTINGS | PROPERTIES | DEVICE | WIRELESS, _) if state.supplicant_alone => {
            // The bus would start a `NetworkManager` that is installed and stopped.
            state
                .violations
                .push(format!("{member} was called and nobody has the name"));
            return refused("org.freedesktop.DBus.Error.ServiceUnknown");
        }
        (BUS, _) => done.build(&()),
        (NM, "GetPermissions") => {
            let granted = if state.denied { "no" } else { "yes" };
            let mut permissions: HashMap<String, String> = RIGHTS
                .iter()
                .map(|right| (String::from(*right), String::from(granted)))
                .collect();
            // A right the backend does not need, which the process does not have.
            permissions.insert(
                String::from("org.freedesktop.NetworkManager.sleep-wake"),
                String::from("no"),
            );
            done.build(&permissions)
        }
        (NM, "GetDevices") => {
            let devices: Vec<OwnedObjectPath> = state
                .device
                .iter()
                .map(|_| path_of(String::from(DEVICE_PATH)))
                .collect();
            done.build(&devices)
        }
        (NM, "ActivateConnection") => {
            if state.denied {
                return denied();
            }
            let Ok((profile, _device, _specific)) =
                body.deserialize::<(OwnedObjectPath, OwnedObjectPath, OwnedObjectPath)>()
            else {
                return invalid();
            };
            let known = numbered(profile.as_str(), PROFILES)
                .filter(|number| state.profiles.iter().any(|p| p.number == *number));
            let Some(number) = known else {
                return refused("org.freedesktop.NetworkManager.UnknownConnection");
            };
            let active = start_join(shared, &mut state, number);
            done.build(&path_of(format!("{ACTIVES}{active}")))
        }
        (PROPERTIES, "Get") => {
            let Ok((of, name)) = body.deserialize::<(String, String)>() else {
                return invalid();
            };
            let value = match (of.as_str(), name.as_str()) {
                (NM, "WirelessEnabled") if path == NM_PATH => Variant::from(state.radio),
                (DEVICE, "DeviceType") if path == DEVICE_PATH => Variant::from(2_u32),
                (DEVICE, "Interface") if path == DEVICE_PATH => {
                    Variant::from(state.device.clone().unwrap_or_default())
                }
                (DEVICE, "Managed") if path == DEVICE_PATH => Variant::from(!state.unmanaged),
                (DEVICE, "State") if path == DEVICE_PATH => Variant::from(state.device_state),
                (DEVICE, "ActiveConnection") if path == DEVICE_PATH => {
                    Variant::from(path_of(state.active.as_ref().map_or_else(
                        || String::from("/"),
                        |active| format!("{ACTIVES}{}", active.number),
                    )))
                }
                (WIRELESS, "WirelessCapabilities") if path == DEVICE_PATH => {
                    Variant::from(0x200_u32 | 0x400 | 0x800)
                }
                (WIRELESS, "LastScan") if path == DEVICE_PATH => {
                    if let Some((ssids, due)) = state.queued.take() {
                        if Instant::now() >= due {
                            state.revealed.extend(ssids);
                            state.last_scan += 1;
                        } else {
                            state.queued = Some((ssids, due));
                        }
                    }
                    Variant::from(state.last_scan)
                }
                (PROFILE, "Unsaved") => {
                    let Some(profile) = numbered(path, PROFILES)
                        .and_then(|number| state.profiles.iter().find(|p| p.number == number))
                    else {
                        return unknown();
                    };
                    Variant::from(!profile.saved)
                }
                (ACTIVE, _) => {
                    let Some(active) = state
                        .active
                        .as_ref()
                        .filter(|active| numbered(path, ACTIVES) == Some(active.number))
                    else {
                        return unknown();
                    };
                    match name.as_str() {
                        "Connection" => {
                            Variant::from(path_of(format!("{PROFILES}{}", active.profile)))
                        }
                        _ => Variant::from(if active.activated { 2_u32 } else { 1 }),
                    }
                }
                _ => return unknown(),
            };
            done.build(&value)
        }
        (PROPERTIES, "GetAll") => {
            let asked = body.deserialize::<(String,)>().ok();
            let Some(air) = numbered(path, POINTS)
                .filter(|_| asked.is_some_and(|(of,)| of == ACCESS_POINT))
                .and_then(|number| state.visible().find(|air| air.number == number))
            else {
                return unknown();
            };
            // What `NetworkManager` makes of the strength: -100 dBm is 0 %, -40 dBm and
            // better 100 %.
            let strength = (i16::from(air.rssi) + 100).clamp(0, 60) * 5 / 3;
            done.build(&properties([
                ("Ssid", Variant::from(air.ssid.clone())),
                (
                    "HwAddress",
                    Variant::from(format!("02:00:00:00:00:{:02X}", air.number % 256)),
                ),
                ("Flags", Variant::from(air.flags.0)),
                ("WpaFlags", Variant::from(air.flags.1)),
                ("RsnFlags", Variant::from(air.flags.2)),
                ("Frequency", Variant::from(2437_u32)),
                (
                    "Strength",
                    Variant::from(u8::try_from(strength).unwrap_or(0)),
                ),
            ]))
        }
        (WIRELESS, "RequestScan") => {
            let ssids = body
                .deserialize::<(Section,)>()
                .ok()
                .and_then(|(options,)| {
                    options
                        .get("ssids")
                        .and_then(|ssids| ssids.try_clone().ok())
                })
                .and_then(|ssids| Vec::<Vec<u8>>::try_from(ssids).ok())
                .unwrap_or_default();
            if core::mem::take(&mut state.scanning) {
                // The scan under way ends first, and has not looked for these names.
                state.queued = Some((ssids, Instant::now() + SCAN));
            } else {
                state.revealed.extend(ssids);
            }
            state.last_scan += 1;
            done.build(&())
        }
        (WIRELESS, "GetAllAccessPoints") => {
            let points: Vec<OwnedObjectPath> = state
                .visible()
                .map(|air| path_of(format!("{POINTS}{}", air.number)))
                .collect();
            done.build(&points)
        }
        (SETTINGS, "GetConnectionByUuid") => {
            let Ok((uuid,)) = body.deserialize::<(String,)>() else {
                return invalid();
            };
            match state.profiles.iter().find(|profile| profile.uuid == uuid) {
                Some(profile) => done.build(&path_of(format!("{PROFILES}{}", profile.number))),
                None => {
                    return refused("org.freedesktop.NetworkManager.Settings.InvalidConnection");
                }
            }
        }
        (SETTINGS, "AddConnection2") => {
            if state.denied {
                return denied();
            }
            let Ok((settings, flags, _arguments)) =
                body.deserialize::<(HashMap<String, Section>, u32, Section)>()
            else {
                return invalid();
            };
            let connection = settings.get("connection");
            let wireless = settings.get("802-11-wireless");
            let security = settings.get("802-11-wireless-security");
            let ssid = wireless
                .and_then(|wireless| wireless.get("ssid"))
                .and_then(|ssid| ssid.try_clone().ok())
                .and_then(|ssid| Vec::<u8>::try_from(ssid).ok());
            let (Some(uuid), Some(ssid)) = (text_of(connection, "uuid"), ssid) else {
                return refused("org.freedesktop.NetworkManager.Settings.InvalidProperty");
            };
            if state.profiles.iter().any(|profile| profile.uuid == uuid) {
                return refused("org.freedesktop.NetworkManager.Settings.UuidExists");
            }
            let hidden = wireless
                .and_then(|wireless| wireless.get("hidden"))
                .and_then(|hidden| hidden.try_clone().ok())
                .and_then(|hidden| bool::try_from(hidden).ok())
                .unwrap_or(false);
            let number = state.number();
            state.profiles.push(Profile {
                number,
                uuid,
                name: text_of(connection, "id").unwrap_or_default(),
                interface: text_of(connection, "interface-name"),
                ssid,
                hidden,
                key_management: text_of(security, "key-mgmt"),
                password: text_of(security, "psk"),
                // In memory only, or to disk.
                saved: flags & 0x2 == 0,
                stamp: 0,
                blocked: flags & 0x20 != 0,
            });
            done.build(&(path_of(format!("{PROFILES}{number}")), Section::new()))
        }
        (PROFILE, _) => {
            let Some(index) = numbered(path, PROFILES)
                .and_then(|number| state.profiles.iter().position(|p| p.number == number))
            else {
                return unknown();
            };
            let profile = state.profiles[index].clone();
            if member != "GetSettings" && !State::own(&profile) {
                state
                    .violations
                    .push(format!("{member} of somebody else's profile"));
            }
            match member {
                // The settings without the password, as `NetworkManager` gives them.
                "GetSettings" => {
                    let settings: HashMap<String, Section> = HashMap::from([
                        (
                            String::from("connection"),
                            properties([
                                ("id", Variant::from(profile.name)),
                                ("uuid", Variant::from(profile.uuid)),
                                ("type", Variant::from("802-11-wireless")),
                            ]),
                        ),
                        (
                            String::from("802-11-wireless"),
                            properties([("ssid", Variant::from(profile.ssid))]),
                        ),
                    ]);
                    done.build(&settings)
                }
                "Update2" => {
                    if state.denied {
                        return denied();
                    }
                    let Ok((settings, flags, _arguments)) =
                        body.deserialize::<(HashMap<String, Section>, u32, Section)>()
                    else {
                        return invalid();
                    };
                    if !settings.is_empty() {
                        // The fake keeps what it was given when the profile was added.
                        return refused("org.freedesktop.NetworkManager.Settings.Failed");
                    }
                    if flags & 0x1 != 0 {
                        state.profiles[index].saved = true;
                    }
                    done.build(&Section::new())
                }
                "Delete" => {
                    if state.denied {
                        return denied();
                    }
                    state.profiles.remove(index);
                    if state
                        .active
                        .as_ref()
                        .is_some_and(|active| active.profile == profile.number)
                    {
                        state.active = None;
                        state.generation += 1;
                        // The connection was removed.
                        state.emit(30, 38);
                        autoconnect(shared, &mut state);
                    }
                    done.build(&())
                }
                _ => return refused("org.freedesktop.DBus.Error.UnknownMethod"),
            }
        }
        _ => return refused("org.freedesktop.DBus.Error.UnknownMethod"),
    };
    answer.expect("an answer")
}
