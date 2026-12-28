//! A bus for tests: a thread on a socket in a temporary directory that lets everybody in and
//! answers in the place of the bus, of the border router agent and of the service manager.
//!
//! What the three say is in a [`World`] the test changes while the bus runs: an agent that is
//! there or gone, the state of its unit, a bus that refuses, an agent that never answers. The
//! agent keeps what it was told the way `OpenThread`'s does, as far as the client can see it:
//! it forms a network with keys of its own, takes a dataset, forgets it when it leaves. Every
//! call that would change the radio is counted.

use std::io::{Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use zbus::message::{Message, PrimaryHeader, Type};
use zbus::{ObjectPath, OwnedVariant as OwnedValue, Variant as Value};

use crate::dbus::{
    AGENT, AGENT_ERROR, BUS, MANAGER, MANAGER_INTERFACE, PROPERTIES, SERVICE_INTERFACE,
    UNIT_INTERFACE,
};
use crate::state::{Beacon, Neighbour};

static DIRECTORIES: AtomicU32 = AtomicU32::new(0);

/// The unit of the agent as the service manager shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeUnit {
    /// `LoadState`.
    pub load_state: String,
    /// `ActiveState`.
    pub active_state: String,
    /// `SubState`.
    pub sub_state: String,
    /// `ExecMainCode`.
    pub exec_main_code: i32,
    /// `ExecMainStatus`.
    pub exec_main_status: i32,
}

impl FakeUnit {
    /// A unit that runs.
    #[must_use]
    pub fn running() -> Self {
        Self::of("loaded", "active", "running", 0, 0)
    }

    /// A unit that is installed and was never started.
    #[must_use]
    pub fn stopped() -> Self {
        Self::of("loaded", "inactive", "dead", 0, 0)
    }

    /// No unit: the package is not installed.
    #[must_use]
    pub fn not_found() -> Self {
        Self::of("not-found", "inactive", "dead", 0, 0)
    }

    /// A unit between two runs, the last of which ended with the exit status `status`.
    #[must_use]
    pub fn restarting_after_exit(status: i32) -> Self {
        Self::of("loaded", "activating", "auto-restart", 1, status)
    }

    /// A unit between two runs, the last of which was ended by the signal `signal`.
    #[must_use]
    pub fn restarting_after_signal(signal: i32) -> Self {
        Self::of("loaded", "activating", "auto-restart", 2, signal)
    }

    fn of(load: &str, active: &str, sub: &str, code: i32, status: i32) -> Self {
        Self {
            load_state: String::from(load),
            active_state: String::from(active),
            sub_state: String::from(sub),
            exec_main_code: code,
            exec_main_status: status,
        }
    }
}

/// The agent on the bus.
#[derive(Debug, Clone, Default)]
pub struct FakeAgent {
    /// The role it answers.
    pub role: String,
    /// The dataset it has; empty when it has none.
    pub dataset: Vec<u8>,
    /// Its neighbours.
    pub neighbours: Vec<Neighbour>,
    /// What a scan hears.
    pub beacons: Vec<Beacon>,
    /// A member it answers with this error of `OpenThread`, such as `("Attach", "Busy")`.
    pub refuses: Option<(String, String)>,
    /// A member it never answers.
    pub silent_on: Option<String>,
    /// A member on which it goes away without an answer, like an agent that crashes.
    pub vanishes_on: Option<String>,
}

impl FakeAgent {
    /// An agent that just started and is on no network.
    #[must_use]
    pub fn idle() -> Self {
        Self {
            role: String::from("disabled"),
            ..Self::default()
        }
    }
}

/// What the bus, the agent and the service manager say.
#[derive(Debug, Clone)]
pub struct World {
    /// The name of the agent on the bus.
    pub agent_name: String,
    /// The agent; `None` when nobody has its name.
    pub agent: Option<FakeAgent>,
    /// Whether the bus refuses every call to the agent.
    pub denied: bool,
    /// Whether a service manager is on the bus.
    pub manager: bool,
    /// The unit of the agent.
    pub unit: FakeUnit,
    /// The calls that change the radio, in their order: `Attach`, `Join`, `LeaveNetwork`,
    /// `Set:<property>`.
    pub changes: Vec<String>,
    /// How many networks the agent has formed.
    pub formed: u8,
}

/// The network key of the `number`th network the fake agent forms. Of no network anywhere.
#[must_use]
pub fn formed_key(number: u8) -> [u8; 16] {
    core::array::from_fn(|index| {
        0xa0_u8
            .wrapping_add(number.wrapping_mul(0x11))
            .wrapping_add(u8::try_from(index).unwrap_or_default().wrapping_mul(7))
    })
}

/// The dataset of a network: channel, PAN id, extended PAN id, network name, `PSKc`, network
/// key, mesh-local prefix and active timestamp.
#[must_use]
pub fn dataset(number: u8, network_name: &str, channel: u8) -> Vec<u8> {
    let mut tlvs = Vec::new();
    let mut put = |kind: u8, value: &[u8]| {
        tlvs.push(kind);
        tlvs.push(u8::try_from(value.len()).unwrap_or(u8::MAX));
        tlvs.extend_from_slice(value);
    };
    put(14, &[0, 0, 0, 0, 0, 1, 0, 0]);
    put(0, &[0, 0, channel]);
    put(2, &[0xfa, 0x4e, 0, 0, 0, 0, 0, number]);
    put(3, network_name.as_bytes());
    put(4, &formed_key(number.wrapping_add(100)));
    put(5, &formed_key(number));
    put(7, &[0xfd, 0, 0, 0, 0, 0, 0, number]);
    put(1, &[0x12, number]);
    tlvs
}

/// The value of the first TLV of `kind`.
fn tlv(tlvs: &[u8], kind: u8) -> Option<&[u8]> {
    let mut rest = tlvs;
    while let [found, length, after @ ..] = rest {
        let (value, after) = after.split_at_checked(usize::from(*length))?;
        if *found == kind {
            return Some(value);
        }
        rest = after;
    }
    None
}

/// A bus with an agent and a service manager on it.
pub struct FakeBus {
    directory: PathBuf,
    world: Arc<Mutex<World>>,
    clients: Arc<Mutex<Vec<UnixStream>>>,
    ended: Arc<AtomicBool>,
    listener: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for FakeBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeBus").finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl FakeBus {
    /// Starts a bus with an idle agent for the Thread interface `interface`, a service
    /// manager and a unit that runs.
    ///
    /// # Panics
    ///
    /// When the socket cannot be made.
    #[must_use]
    pub fn start(interface: &str) -> Self {
        let number = DIRECTORIES.fetch_add(1, Ordering::SeqCst);
        // Short: the path of a Unix socket has little room.
        let directory =
            std::env::temp_dir().join(format!("mrs-otbr-{}-{number}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a temporary directory");
        let listener = UnixListener::bind(directory.join("bus")).expect("the socket of the bus");
        let world = Arc::new(Mutex::new(World {
            agent_name: format!("{AGENT}.{interface}"),
            agent: Some(FakeAgent::idle()),
            denied: false,
            manager: true,
            unit: FakeUnit::running(),
            changes: Vec::new(),
            formed: 0,
        }));
        let clients = Arc::new(Mutex::new(Vec::new()));
        let ended = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let (world, clients, ended) =
                (Arc::clone(&world), Arc::clone(&clients), Arc::clone(&ended));
            move || {
                let mut serving = Vec::new();
                for client in listener.incoming() {
                    if ended.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(client) = client else { break };
                    if let Ok(handle) = client.try_clone() {
                        lock(&clients).push(handle);
                    }
                    let world = Arc::clone(&world);
                    // The end of the connection is the end of the thread.
                    serving.push(std::thread::spawn(move || drop(serve(client, &world))));
                }
                for client in serving {
                    let _ = client.join();
                }
            }
        });
        Self {
            directory,
            world,
            clients,
            ended,
            listener: Some(thread),
        }
    }

    /// The address of the bus.
    #[must_use]
    pub fn address(&self) -> String {
        format!("unix:path={}", self.directory.join("bus").display())
    }

    /// What the bus says, to read and to change.
    pub fn world(&self) -> MutexGuard<'_, World> {
        lock(&self.world)
    }

    /// Ends the connections of all clients, like a bus that is restarted.
    pub fn disconnect_clients(&self) {
        for client in lock(&self.clients).drain(..) {
            let _ = client.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for FakeBus {
    fn drop(&mut self) {
        self.ended.store(true, Ordering::SeqCst);
        // Wakes the listener, which then sees that it is over.
        let _ = UnixStream::connect(self.directory.join("bus"));
        self.disconnect_clients();
        if let Some(listener) = self.listener.take() {
            let _ = listener.join();
        }
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// Lets a client in and answers its calls until the connection ends, which is the error.
fn serve(mut client: UnixStream, world: &Mutex<World>) -> std::io::Result<()> {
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
    let broken = || std::io::Error::other("no D-Bus message");
    loop {
        let mut message = vec![0; 16];
        client.read_exact(&mut message)?;
        let (_, length) = PrimaryHeader::parse_with_len(&message).map_err(|_| broken())?;
        message.resize(length, 0);
        client.read_exact(&mut message[16..])?;
        let call = Message::from_parts(message, &mut Vec::new()).map_err(|_| broken())?;
        if call.message_type() != Type::MethodCall {
            continue;
        }
        if let Some(answer) = answer(&call, &mut lock(world)) {
            client.write_all(answer.data())?;
        }
    }
}

/// An error in the place of an answer.
fn error(call: &Message, name: &str) -> Option<Message> {
    Message::error(&call.header(), name)
        .build(&("said by the test bus",))
        .ok()
}

fn value<T>(call: &Message, value: T) -> Option<Message>
where
    T: Into<Value<'static>>,
{
    Message::method_return(&call.header())
        .build(&value.into())
        .ok()
}

fn done(call: &Message) -> Option<Message> {
    Message::method_return(&call.header()).build(&()).ok()
}

/// The answer to a call; `None` when the call gets none.
fn answer(call: &Message, world: &mut World) -> Option<Message> {
    let header = call.header();
    let destination = header.destination().map(ToString::to_string)?;
    let interface = header
        .interface()
        .map(ToString::to_string)
        .unwrap_or_default();
    let member = header.member().map(ToString::to_string)?;
    if destination == BUS {
        return match member.as_str() {
            "Hello" => Message::method_return(&header).build(&":1.42").ok(),
            "NameHasOwner" => {
                let (name,): (String,) = call.body().deserialize().ok()?;
                let owned = (name == world.agent_name && world.agent.is_some())
                    || (name == MANAGER && world.manager);
                Message::method_return(&header).build(&owned).ok()
            }
            _ => done(call),
        };
    }
    if destination == MANAGER {
        if !world.manager {
            return error(call, "org.freedesktop.DBus.Error.ServiceUnknown");
        }
        return manager(call, &interface, &member, &world.unit);
    }
    if destination != world.agent_name {
        return error(call, "org.freedesktop.DBus.Error.ServiceUnknown");
    }
    if world.denied {
        return error(call, "org.freedesktop.DBus.Error.AccessDenied");
    }
    // What the member is known as: a property by its name.
    let named = if interface == PROPERTIES {
        let (_, property): (String, String) = match member.as_str() {
            "Set" => {
                let (interface, property, _): (String, String, OwnedValue) =
                    call.body().deserialize().ok()?;
                (interface, property)
            }
            _ => call.body().deserialize().ok()?,
        };
        format!("{member}:{property}")
    } else {
        member.clone()
    };
    let Some(agent) = world.agent.as_mut() else {
        return error(call, "org.freedesktop.DBus.Error.ServiceUnknown");
    };
    if agent.silent_on.as_deref() == Some(named.as_str()) {
        return None;
    }
    if agent.vanishes_on.as_deref() == Some(named.as_str()) {
        world.agent = None;
        return error(call, "org.freedesktop.DBus.Error.NoReply");
    }
    if let Some((refused, name)) = &agent.refuses
        && *refused == named
    {
        return error(call, &format!("{AGENT_ERROR}{name}"));
    }
    if let Some(property) = named.strip_prefix("Get:") {
        return property_of(call, agent, property);
    }
    match named.as_str() {
        "Set:ActiveDatasetTlvs" => {
            let (_, _, tlvs): (String, String, OwnedValue) = call.body().deserialize().ok()?;
            agent.dataset = Vec::<u8>::try_from(tlvs).ok()?;
            world.changes.push(named);
            done(call)
        }
        "Scan" => {
            let results: Vec<_> = agent
                .beacons
                .iter()
                .map(|beacon| {
                    (
                        beacon.extended_address,
                        String::new(),
                        0_u64,
                        Vec::<u8>::new(),
                        beacon.pan_id,
                        0_u16,
                        beacon.channel,
                        beacon.rssi,
                        beacon.lqi,
                        0_u8,
                        false,
                        false,
                    )
                })
                .collect();
            Message::method_return(&header).build(&(results,)).ok()
        }
        "Attach" => {
            type Form = (Vec<u8>, u16, String, u64, Vec<u8>, u32);
            if let Ok((_, _, name, _, _, mask)) = call.body().deserialize::<Form>() {
                world.formed += 1;
                // The lowest channel of the mask, as good as any.
                let channel = u8::try_from(mask.trailing_zeros()).unwrap_or(11);
                agent.dataset = dataset(world.formed, &name, channel);
                agent.role = String::from("leader");
                world.changes.push(String::from("Attach"));
            } else if agent.dataset.is_empty() {
                return error(call, &format!("{AGENT_ERROR}InvalidState"));
            } else {
                agent.role = String::from("router");
                world.changes.push(String::from("Join"));
            }
            done(call)
        }
        "LeaveNetwork" => {
            // The real agent answers and ends itself; its unit starts it again without a
            // network.
            *agent = FakeAgent {
                beacons: agent.beacons.clone(),
                ..FakeAgent::idle()
            };
            world.changes.push(named);
            done(call)
        }
        _ => error(call, "org.freedesktop.DBus.Error.UnknownMethod"),
    }
}

fn property_of(call: &Message, agent: &FakeAgent, property: &str) -> Option<Message> {
    let tlvs = &agent.dataset;
    match property {
        "DeviceRole" => value(call, agent.role.clone()),
        // With no network the agent answers OpenThread's defaults, as the real one does.
        "NetworkName" => value(
            call,
            tlv(tlvs, 3).map_or_else(
                || String::from("OpenThread"),
                |name| String::from_utf8_lossy(name).into_owned(),
            ),
        ),
        "Channel" => value(
            call,
            tlv(tlvs, 0).map_or(11_u16, |channel| u16::from(channel[2])),
        ),
        "PanId" => value(
            call,
            tlv(tlvs, 1).map_or(0xffff_u16, |id| u16::from_be_bytes([id[0], id[1]])),
        ),
        "ExtPanId" => value(
            call,
            tlv(tlvs, 2)
                .and_then(|id| <[u8; 8]>::try_from(id).ok())
                .map_or(0xdead_00be_ef00_cafe_u64, u64::from_be_bytes),
        ),
        "OtRcpVersion" => value(call, "OPENTHREAD/test; SIMULATION"),
        "OtbrVersion" => value(call, "test-1"),
        "ActiveDatasetTlvs" => value(call, tlvs.clone()),
        "NeighborTable" => {
            let table: Vec<_> = agent
                .neighbours
                .iter()
                .map(|neighbour| {
                    (
                        neighbour.extended_address,
                        neighbour.age_s,
                        neighbour.rloc16,
                        0_u32,
                        0_u32,
                        neighbour.link_quality_in,
                        neighbour.average_rssi.to_ne_bytes()[0],
                        neighbour.last_rssi.to_ne_bytes()[0],
                        0_u16,
                        0_u16,
                        4_u16,
                        neighbour.rx_on_when_idle,
                        neighbour.full_thread_device,
                        true,
                        neighbour.child,
                    )
                })
                .collect();
            Message::method_return(&call.header())
                .build(&zbus::as_variant::Serialize(&table))
                .ok()
        }
        _ => error(call, "org.freedesktop.DBus.Error.UnknownProperty"),
    }
}

/// The service manager: the unit of the agent and its properties.
fn manager(call: &Message, interface: &str, member: &str, unit: &FakeUnit) -> Option<Message> {
    if interface == MANAGER_INTERFACE && member == "LoadUnit" {
        let path = ObjectPath::try_from("/org/freedesktop/systemd1/unit/agent").ok()?;
        return Message::method_return(&call.header()).build(&path).ok();
    }
    if interface != PROPERTIES || member != "Get" {
        return error(call, "org.freedesktop.DBus.Error.UnknownMethod");
    }
    let (interface, property): (String, String) = call.body().deserialize().ok()?;
    match (interface.as_str(), property.as_str()) {
        (UNIT_INTERFACE, "LoadState") => value(call, unit.load_state.clone()),
        (UNIT_INTERFACE, "ActiveState") => value(call, unit.active_state.clone()),
        (UNIT_INTERFACE, "SubState") => value(call, unit.sub_state.clone()),
        (SERVICE_INTERFACE, "ExecMainCode") => value(call, unit.exec_main_code),
        (SERVICE_INTERFACE, "ExecMainStatus") => value(call, unit.exec_main_status),
        _ => error(call, "org.freedesktop.DBus.Error.UnknownProperty"),
    }
}
