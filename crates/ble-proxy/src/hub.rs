//! The hub: the clients that are connected, who may connect, and the one radio they make.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use matter_rs_engine::Secret;
use serde_json::{Map, Value};
use subtle::ConstantTimeEq;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::{Instant, MissedTickBehavior};

use crate::error::Error;
use crate::protocol::{self, ClientFrame, ClientMessage, Discovery, Outcome, Uuid};

/// How long a client has for its `hello`.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a client is pinged.
pub const PING_INTERVAL: Duration = Duration::from_secs(15);

/// How long a client may be silent before it counts as gone. It is looked at with every
/// ping, so a dead client is dropped between this time and one [`PING_INTERVAL`] more.
pub const SILENCE_LIMIT: Duration = Duration::from_secs(45);

/// How long a client has to answer a command.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a client tries to connect to a device before it gives up, in milliseconds. Well
/// below [`COMMAND_TIMEOUT`], so that its answer comes while it is waited for.
pub const CONNECT_TIMEOUT_MS: u64 = 30_000;

/// How long a device that no client reports stays known, counted from its last report or
/// the end of the last scan, whichever is later.
pub const OWNERSHIP_TIME: Duration = Duration::from_secs(15 * 60);

/// For how long after its last report a device is handed to a new scan at once. The program
/// on the other machine reports a device again only when something about it changed, and
/// the Bluetooth service below it may know a device from the scan before and say nothing
/// new: a search that is followed by a commissioning would not see the device a second time.
/// It is the time such a service keeps a device it no longer hears.
pub const REMEMBERED_TIME: Duration = Duration::from_secs(30);

/// How often a connection looks for commands that were not answered in time.
const TICK: Duration = Duration::from_secs(1);

/// How many frames of a client wait to be read. A client that sends faster waits.
const INCOMING_QUEUE: usize = 8;

/// The limits of a hub. Everything that grows with what clients send is bounded by one of
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The most clients connected at the same time.
    pub max_clients: usize,
    /// The most devices the hub knows an owner for.
    pub max_devices: usize,
    /// The most connections to devices at the same time, over all clients.
    pub max_links: usize,
    /// The largest text frame taken from a client, in bytes.
    pub max_text_bytes: usize,
    /// The largest binary frame taken from a client, in bytes.
    pub max_binary_bytes: usize,
    /// The most commands a client is waited for at the same time.
    pub max_pending: usize,
    /// The most frames that wait to be sent to a client. A client that does not take them
    /// is dropped.
    pub outgoing_queue: usize,
    /// The most indications of a device that wait to be taken.
    pub indication_queue: usize,
    /// The most devices of a scan that wait to be taken.
    pub sighting_queue: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_clients: 4,
            max_devices: 256,
            max_links: 2,
            max_text_bytes: 32 * 1024,
            max_binary_bytes: 1024,
            max_pending: 16,
            outgoing_queue: 64,
            indication_queue: 64,
            sighting_queue: 64,
        }
    }
}

/// Why a connection is closed, as the code of the WebSocket close frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Close {
    /// Nothing went wrong: the route was closed or the service stops.
    GoingAway,
    /// The client broke the protocol.
    Protocol,
    /// The client speaks a version this server does not.
    Unsupported,
    /// A frame was larger than a client's frames may be.
    TooBig,
    /// The client did not take what it was sent, or did not answer.
    Unresponsive,
}

impl Close {
    /// The status code of the close frame.
    #[must_use]
    pub const fn code(self) -> u16 {
        match self {
            Self::GoingAway => 1001,
            Self::Protocol | Self::Unsupported => 1002,
            Self::TooBig => 1009,
            Self::Unresponsive => 1008,
        }
    }
}

/// A frame of a client's connection, in either direction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// A text frame: a JSON message.
    Text(String),
    /// A binary frame: data of a characteristic.
    Binary(Vec<u8>),
    /// A ping. The hub sends them; one a client sent only counts as a sign of life.
    Ping,
    /// A pong: a sign of life.
    Pong,
    /// The connection is closed.
    Close(Close),
}

/// The hub's end of a client's connection.
#[derive(Debug)]
pub struct Wire {
    incoming: mpsc::Receiver<Frame>,
    outgoing: mpsc::Sender<Frame>,
}

/// The other end of a [`Wire`]: what carries the frames to and from the client.
///
/// Dropping it is how the hub learns that the connection is gone. The hub ends a connection
/// by sending [`Frame::Close`] and closing `from_hub`.
#[derive(Debug)]
pub struct Remote {
    /// The frames of the client, for the hub. Sending waits while the hub is busy.
    pub to_hub: mpsc::Sender<Frame>,
    /// The frames of the hub, for the client.
    pub from_hub: mpsc::Receiver<Frame>,
}

impl Wire {
    /// The two ends of a connection, with the queue for the frames to the client as long as
    /// `limits` say.
    #[must_use]
    pub fn pair(limits: &Limits) -> (Self, Remote) {
        let (to_hub, incoming) = mpsc::channel(INCOMING_QUEUE);
        let (outgoing, from_hub) = mpsc::channel(limits.outgoing_queue.max(1));
        (Self { incoming, outgoing }, Remote { to_hub, from_hub })
    }
}

/// Why a client is not let in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The route is not open, its time is over, or this is not its secret. All three look
    /// the same from outside.
    Unknown,
    /// The secret is right and as many clients as may be are connected.
    Full,
}

/// What the hub says about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    /// For how long clients are still let in; `None` when the route is closed.
    pub open_for: Option<Duration>,
    /// How many clients are connected and through their handshake.
    pub clients: usize,
    /// How many devices are connected to through clients.
    pub links: usize,
}

/// A device a scan saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sighting {
    /// The address the clients know the device by.
    pub address: String,
    /// The service data it advertises for the Matter service.
    pub service_data: Vec<u8>,
}

type Reply = Result<Map<String, Value>, Error>;

/// What a command is, as far as its answer needs it.
enum Kind {
    /// `start_scan` for the scan with this number.
    StartScan(u64),
    StopScan,
    /// `connect`; the answer makes a link of these.
    Connect {
        sink: mpsc::Sender<Vec<u8>>,
        shared: Arc<LinkShared>,
    },
    Disconnect,
    /// Any other command, by its name.
    Other(&'static str),
}

impl Kind {
    const fn name(&self) -> &'static str {
        match self {
            Self::StartScan(_) => "start_scan",
            Self::StopScan => "stop_scan",
            Self::Connect { .. } => "connect",
            Self::Disconnect => "disconnect",
            Self::Other(name) => name,
        }
    }
}

struct Pending {
    kind: Kind,
    /// The connection the command is about, if it is about one.
    link: Option<u16>,
    deadline: Instant,
    reply: oneshot::Sender<Reply>,
}

/// What a link's two sides share: why it ended.
#[derive(Default)]
struct LinkShared {
    ended: Mutex<Option<Error>>,
}

impl LinkShared {
    fn end(&self, why: Error) {
        lock(&self.ended).get_or_insert(why);
    }

    fn ended(&self) -> Option<Error> {
        lock(&self.ended).clone()
    }
}

struct LinkEntry {
    sink: mpsc::Sender<Vec<u8>>,
    shared: Arc<LinkShared>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanPhase {
    Idle,
    /// `start_scan` for the scan with this number is not answered yet.
    Starting(u64),
    Scanning(u64),
}

struct Client {
    out: mpsc::Sender<Frame>,
    /// Raised when the client is dropped from outside its own connection.
    kick: Arc<Notify>,
    /// Whether the handshake is through.
    ready: bool,
    scan: ScanPhase,
    pending: BTreeMap<u64, Pending>,
    links: BTreeMap<u16, LinkEntry>,
}

struct Peripheral {
    /// The clients that reported the device, in the order of their first report. The first
    /// one owns it.
    seen_by: Vec<u64>,
    last_report: Instant,
    /// What it advertised for the Matter service in that report.
    service_data: Vec<u8>,
}

struct ActiveScan {
    id: u64,
    sightings: VecDeque<Sighting>,
    /// The addresses in `sightings`.
    queued: BTreeSet<String>,
    /// Why a client did not start scanning, for when none does.
    refusal: Option<Error>,
    /// Why the scan is over although nobody stopped it.
    ended: Option<Error>,
}

struct Window {
    secret: Secret<String>,
    until: Instant,
}

#[derive(Default)]
struct State {
    window: Option<Window>,
    stopped: bool,
    /// Clients that were let in and are not connected yet.
    reserved: usize,
    /// Counts how often every connection was ended: a client that was let in before the
    /// last time is not connected afterwards.
    epoch: u64,
    next_client: u64,
    next_command: u64,
    next_scan: u64,
    clients: BTreeMap<u64, Client>,
    peripherals: BTreeMap<String, Peripheral>,
    scan: Option<ActiveScan>,
    scan_ended: Option<Instant>,
}

impl State {
    fn links(&self) -> usize {
        self.clients.values().map(|client| client.links.len()).sum()
    }

    fn ready_clients(&self) -> usize {
        self.clients.values().filter(|client| client.ready).count()
    }

    /// Ends the scan when no client is left that scans for it or is about to.
    fn check_scan(&mut self, why: &Error) {
        let Some(scan) = self.scan.as_mut() else {
            return;
        };
        let id = scan.id;
        let alive = self.clients.values().any(|client| {
            client.scan == ScanPhase::Starting(id) || client.scan == ScanPhase::Scanning(id)
        });
        if !alive && scan.ended.is_none() {
            scan.ended = Some(scan.refusal.take().unwrap_or_else(|| why.clone()));
        }
    }
}

struct Inner {
    limits: Limits,
    state: Mutex<State>,
    /// Counts the changes a scan waits for.
    generation: watch::Sender<u64>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The clients of the BLE proxy protocol and the radio they are together.
///
/// A hub is cheap to clone; every clone is the same hub. It starts no task: a client's
/// connection is served by the future of [`Hub::serve`], which its caller runs.
///
/// # Admission
///
/// Nobody connects until the route is opened ([`Hub::open`]), which gives a new secret and a
/// time. A client presents the secret ([`Hub::admit`]); it is compared in constant time and
/// kept in a [`Secret`], so no `Debug` output and no error shows it. When the time is over,
/// when the route is closed and when the process ends, the secret is worth nothing: it
/// is kept in memory only. A client that was let in stays connected after the time is over;
/// [`Hub::close`] ends the admission and every connection.
///
/// # Several clients
///
/// A scan runs on every client, also on one that connects while it runs. The first client
/// to report a device owns it: a connection to the device is made through that client. When
/// the owner goes away, the device belongs to the next client that reported it, and is
/// forgotten when there is none.
///
/// # A client that goes away
///
/// Whatever waited for the client fails at once with [`Error::ClientLost`]: its commands,
/// its links, and a scan no other client carries on. Nothing of it stays behind. The other
/// clients and what runs over them are not touched.
#[derive(Clone)]
pub struct Hub {
    inner: Arc<Inner>,
}

impl fmt::Debug for Hub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = lock(&self.inner.state);
        f.debug_struct("Hub")
            .field("open", &state.window.is_some())
            .field("clients", &state.clients.len())
            .field("devices", &state.peripherals.len())
            .finish_non_exhaustive()
    }
}

/// The permission to connect one client, from [`Hub::admit`]. It holds a place among the
/// clients until it is used or dropped.
#[derive(Debug)]
pub struct Ticket {
    hub: Hub,
    epoch: u64,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut state = lock(&self.hub.inner.state);
        state.reserved = state.reserved.saturating_sub(1);
    }
}

/// How a client's connection ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// The client closed it, or it broke.
    Gone,
    /// The hub dropped the client: the route was closed, or the client did not take what
    /// it was sent.
    Kicked,
    NoHello,
    Unsupported,
    Malformed(&'static str),
    TooBig,
    Silent,
}

impl End {
    const fn close(self) -> Close {
        match self {
            Self::Gone | Self::Kicked => Close::GoingAway,
            Self::NoHello | Self::Malformed(_) => Close::Protocol,
            Self::Unsupported => Close::Unsupported,
            Self::TooBig => Close::TooBig,
            Self::Silent => Close::Unresponsive,
        }
    }

    const fn text(self) -> &'static str {
        match self {
            Self::Gone => "it closed the connection",
            Self::Kicked => "it was dropped",
            Self::NoHello => "it did not begin with a hello in time",
            Self::Unsupported => "it speaks another version of the protocol",
            Self::Malformed(what) => what,
            Self::TooBig => "it sent a larger frame than a client may",
            Self::Silent => "it was silent for too long",
        }
    }
}

impl Hub {
    /// A hub with these limits. Nobody can connect until it is opened.
    #[must_use]
    pub fn new(limits: Limits) -> Self {
        let (generation, _) = watch::channel(0);
        Self {
            inner: Arc::new(Inner {
                limits,
                state: Mutex::new(State::default()),
                generation,
            }),
        }
    }

    /// The limits of the hub.
    #[must_use]
    pub fn limits(&self) -> &Limits {
        &self.inner.limits
    }

    fn bump(&self) {
        self.inner.generation.send_modify(|generation| {
            *generation = generation.wrapping_add(1);
        });
    }

    /// Lets clients in for `valid_for` and returns the secret they must present. A secret
    /// given out before is worth nothing from now on; clients that are connected stay.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`] after [`Hub::shut_down`], [`Error::Random`] when the system has no
    /// random numbers.
    pub fn open(&self, valid_for: Duration) -> Result<Secret<String>, Error> {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| Error::Random)?;
        let secret = Secret::new(URL_SAFE_NO_PAD.encode(bytes));
        let mut state = lock(&self.inner.state);
        if state.stopped {
            return Err(Error::Stopped);
        }
        state.window = Some(Window {
            secret: secret.clone(),
            until: Instant::now() + valid_for,
        });
        Ok(secret)
    }

    /// Lets nobody in any more and ends every connection. Whether the route was open.
    pub fn close(&self) -> bool {
        let mut state = lock(&self.inner.state);
        let was_open = Self::window_of(&mut state).is_some();
        state.window = None;
        state.epoch += 1;
        let clients: Vec<u64> = state.clients.keys().copied().collect();
        for client in clients {
            self.drop_client(&mut state, client, &Error::ClientLost);
        }
        was_open
    }

    /// Closes the hub for good, when the service stops.
    pub fn shut_down(&self) {
        lock(&self.inner.state).stopped = true;
        self.close();
    }

    /// The window, if its time is not over.
    fn window_of(state: &mut State) -> Option<&Window> {
        if state
            .window
            .as_ref()
            .is_some_and(|window| Instant::now() >= window.until)
        {
            state.window = None;
        }
        state.window.as_ref()
    }

    /// What the hub says about itself.
    #[must_use]
    pub fn status(&self) -> Status {
        let mut state = lock(&self.inner.state);
        let open_for = Self::window_of(&mut state)
            .map(|window| window.until.saturating_duration_since(Instant::now()));
        Status {
            open_for,
            clients: state.ready_clients(),
            links: state.links(),
        }
    }

    /// Decides whether whoever presents `presented` may connect.
    ///
    /// # Errors
    ///
    /// [`Refusal::Unknown`] when the route is not open or this is not its secret,
    /// [`Refusal::Full`] when it is and no place is free.
    pub fn admit(&self, presented: &str) -> Result<Ticket, Refusal> {
        let mut state = lock(&self.inner.state);
        if state.stopped {
            return Err(Refusal::Unknown);
        }
        let Some(window) = Self::window_of(&mut state) else {
            return Err(Refusal::Unknown);
        };
        let same: bool = presented
            .as_bytes()
            .ct_eq(window.secret.expose().as_bytes())
            .into();
        if !same {
            return Err(Refusal::Unknown);
        }
        if state.clients.len() + state.reserved >= self.inner.limits.max_clients {
            return Err(Refusal::Full);
        }
        state.reserved += 1;
        Ok(Ticket {
            hub: self.clone(),
            epoch: state.epoch,
        })
    }

    /// Whether there is a radio right now: a client that is through its handshake.
    ///
    /// # Errors
    ///
    /// [`Error::NoClient`] when there is none.
    pub fn ready(&self) -> Result<(), Error> {
        if lock(&self.inner.state).ready_clients() == 0 {
            Err(Error::NoClient)
        } else {
            Ok(())
        }
    }

    /// Serves the connection of one client until it ends. Everything that ran over the
    /// client has failed and is cleared away when this returns.
    pub async fn serve(&self, ticket: Ticket, wire: Wire) {
        let Wire {
            mut incoming,
            outgoing,
        } = wire;
        let kick = Arc::new(Notify::new());
        let id = {
            let mut state = lock(&self.inner.state);
            if state.stopped || state.epoch != ticket.epoch {
                // The route was closed between the admission and now.
                let _ = outgoing.try_send(Frame::Close(Close::GoingAway));
                return;
            }
            let id = state.next_client;
            state.next_client += 1;
            state.clients.insert(
                id,
                Client {
                    out: outgoing.clone(),
                    kick: Arc::clone(&kick),
                    ready: false,
                    scan: ScanPhase::Idle,
                    pending: BTreeMap::new(),
                    links: BTreeMap::new(),
                },
            );
            id
        };
        // The place the ticket held is the client's now.
        drop(ticket);
        let end = self.session(id, &mut incoming, &kick).await;
        let left = {
            let mut state = lock(&self.inner.state);
            self.drop_client(&mut state, id, &Error::ClientLost);
            state.ready_clients()
        };
        // The close frame is a courtesy: a client that is gone does not take it.
        let _ = outgoing.try_send(Frame::Close(end.close()));
        match end {
            End::Gone | End::Kicked => {
                log::info!(
                    "Bluetooth proxy: client {id} is gone: {}; {left} connected",
                    end.text()
                );
            }
            _ => log::warn!(
                "Bluetooth proxy: client {id} was dropped: {}; {left} connected",
                end.text()
            ),
        }
    }

    async fn session(&self, id: u64, incoming: &mut mpsc::Receiver<Frame>, kick: &Notify) -> End {
        let limits = self.inner.limits;
        let hello = async {
            loop {
                match incoming.recv().await {
                    Some(Frame::Ping | Frame::Pong) => {}
                    Some(Frame::Text(text)) => break Ok(text),
                    Some(Frame::Binary(_)) => {
                        break Err(End::Malformed("its first message was no hello"));
                    }
                    Some(Frame::Close(_)) | None => break Err(End::Gone),
                }
            }
        };
        let hello = tokio::select! {
            () = kick.notified() => return End::Kicked,
            hello = tokio::time::timeout(HANDSHAKE_TIMEOUT, hello) => hello,
        };
        let version = match hello {
            Err(_) => return End::NoHello,
            Ok(Err(end)) => return end,
            Ok(Ok(text)) if text.len() > limits.max_text_bytes => return End::TooBig,
            Ok(Ok(text)) => match protocol::parse_text(&text) {
                Ok(ClientMessage::Hello { version }) => version,
                Ok(_) => return End::Malformed("its first message was no hello"),
                Err(malformed) => return End::Malformed(malformed.0),
            },
        };
        {
            let mut state = lock(&self.inner.state);
            let supported = version == protocol::VERSION;
            let answer = protocol::hello_response((!supported).then_some(version));
            if !self.send(&mut state, id, Frame::Text(answer)) {
                return End::Kicked;
            }
            if !supported {
                return End::Unsupported;
            }
            let Some(client) = state.clients.get_mut(&id) else {
                return End::Kicked;
            };
            client.ready = true;
            let connected = state.ready_clients();
            log::info!("Bluetooth proxy: client {id} connected; {connected} connected");
            // A scan that runs is joined at once.
            if let Some(scan) = state.scan.as_ref().filter(|scan| scan.ended.is_none()) {
                let scan = scan.id;
                self.start_scan_on(&mut state, id, scan);
            }
        }
        self.bump();

        let mut last_seen = Instant::now();
        let mut next_ping = last_seen + PING_INTERVAL;
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = kick.notified() => return End::Kicked,
                frame = incoming.recv() => {
                    let Some(frame) = frame else {
                        return End::Gone;
                    };
                    last_seen = Instant::now();
                    let taken = match frame {
                        Frame::Text(text) if text.len() > limits.max_text_bytes => {
                            Err(End::TooBig)
                        }
                        Frame::Binary(data) if data.len() > limits.max_binary_bytes => {
                            Err(End::TooBig)
                        }
                        Frame::Text(text) => match protocol::parse_text(&text) {
                            Ok(message) => self.on_message(id, message),
                            Err(malformed) => Err(End::Malformed(malformed.0)),
                        },
                        Frame::Binary(data) => match protocol::parse_binary(&data) {
                            Ok(ClientFrame::Notification { handle, payload }) => {
                                let mut state = lock(&self.inner.state);
                                self.on_notification(&mut state, id, handle, payload);
                                Ok(())
                            }
                            Ok(ClientFrame::ReadResponse { .. }) => Ok(()),
                            Err(malformed) => Err(End::Malformed(malformed.0)),
                        },
                        Frame::Ping | Frame::Pong => Ok(()),
                        Frame::Close(_) => Err(End::Gone),
                    };
                    if let Err(end) = taken {
                        return end;
                    }
                }
                _ = tick.tick() => {
                    let now = Instant::now();
                    let mut state = lock(&self.inner.state);
                    self.expire(&mut state, id, now);
                    if now >= next_ping {
                        if now.saturating_duration_since(last_seen) > SILENCE_LIMIT {
                            return End::Silent;
                        }
                        next_ping = now + PING_INTERVAL;
                        if !self.send(&mut state, id, Frame::Ping) {
                            return End::Kicked;
                        }
                    }
                }
            }
        }
    }

    /// Sends a frame to a client. A client that does not take it is dropped; `false` then.
    fn send(&self, state: &mut State, id: u64, frame: Frame) -> bool {
        let Some(client) = state.clients.get(&id) else {
            return false;
        };
        if client.out.try_send(frame).is_ok() {
            return true;
        }
        self.drop_client(state, id, &Error::ClientLost);
        false
    }

    /// Removes a client and fails everything that waited for it. Does nothing for a client
    /// that is removed already.
    fn drop_client(&self, state: &mut State, id: u64, why: &Error) {
        let Some(client) = state.clients.remove(&id) else {
            return;
        };
        client.kick.notify_one();
        for pending in client.pending.into_values() {
            let _ = pending.reply.send(Err(why.clone()));
        }
        for link in client.links.into_values() {
            link.shared.end(why.clone());
        }
        // Its devices go to the next client that reported them, or are forgotten.
        state.peripherals.retain(|_, peripheral| {
            peripheral.seen_by.retain(|client| *client != id);
            !peripheral.seen_by.is_empty()
        });
        state.check_scan(why);
        self.bump();
    }

    /// Sends a command to a client and returns where its answer arrives.
    fn command(
        &self,
        state: &mut State,
        client: u64,
        kind: Kind,
        link: Option<u16>,
        build: impl FnOnce(u64) -> String,
    ) -> Result<oneshot::Receiver<Reply>, Error> {
        let id = state.next_command;
        let Some(entry) = state.clients.get_mut(&client).filter(|entry| entry.ready) else {
            return Err(Error::ClientLost);
        };
        if entry.pending.len() >= self.inner.limits.max_pending {
            return Err(Error::Busy("too many commands wait for an answer"));
        }
        if entry.out.try_send(Frame::Text(build(id))).is_err() {
            self.drop_client(state, client, &Error::ClientLost);
            return Err(Error::ClientLost);
        }
        let (reply, answer) = oneshot::channel();
        entry.pending.insert(
            id,
            Pending {
                kind,
                link,
                deadline: Instant::now() + COMMAND_TIMEOUT,
                reply,
            },
        );
        state.next_command += 1;
        Ok(answer)
    }

    /// Tells a client to disconnect a device, without waiting for its answer.
    fn disconnect_on(&self, state: &mut State, client: u64, handle: u16) {
        let _ = self.command(state, client, Kind::Disconnect, None, |id| {
            protocol::disconnect(id, handle)
        });
    }

    /// Tells a client to scan for the scan `scan`.
    fn start_scan_on(&self, state: &mut State, client: u64, scan: u64) {
        if let Some(entry) = state.clients.get_mut(&client) {
            entry.scan = ScanPhase::Starting(scan);
        }
        // The answer is taken where every answer is; nobody waits for this one.
        let _ = self.command(
            state,
            client,
            Kind::StartScan(scan),
            None,
            protocol::start_scan,
        );
    }

    /// Fails the commands of a client that were not answered in time.
    fn expire(&self, state: &mut State, id: u64, now: Instant) {
        let Some(client) = state.clients.get_mut(&id) else {
            return;
        };
        let late: Vec<u64> = client
            .pending
            .iter()
            .filter(|(_, pending)| pending.deadline <= now)
            .map(|(command, _)| *command)
            .collect();
        let mut scan_failed = false;
        for command in late {
            let Some(pending) = client.pending.remove(&command) else {
                continue;
            };
            let command = pending.kind.name();
            if let Kind::StartScan(scan) = pending.kind
                && client.scan == ScanPhase::Starting(scan)
            {
                client.scan = ScanPhase::Idle;
                scan_failed = true;
            }
            let _ = pending.reply.send(Err(Error::Timeout { command }));
        }
        if scan_failed {
            // It may scan all the same, and only its answer was lost: it is told to stop.
            let _ = self.command(state, id, Kind::StopScan, None, protocol::stop_scan);
            state.check_scan(&Error::Timeout {
                command: "start_scan",
            });
            self.bump();
        }
    }

    fn on_message(&self, id: u64, message: ClientMessage) -> Result<(), End> {
        let mut state = lock(&self.inner.state);
        match message {
            ClientMessage::Hello { .. } => return Err(End::Malformed("it sent a second hello")),
            ClientMessage::Response {
                id: command,
                outcome,
            } => self.on_response(&mut state, id, command, outcome),
            ClientMessage::Discovered(discovery) => self.on_discovered(&mut state, id, discovery),
            ClientMessage::Disconnected { handle } => {
                self.end_link(&mut state, id, handle, &Error::Disconnected);
            }
            ClientMessage::ScanStopped => {
                if let Some(client) = state.clients.get_mut(&id) {
                    client.scan = ScanPhase::Idle;
                }
                state.check_scan(&Error::ScanStopped);
                self.bump();
            }
            ClientMessage::Notification {
                handle,
                characteristic,
                value,
            } => {
                if characteristic == Uuid::C2 {
                    self.on_notification(&mut state, id, handle, &value);
                }
            }
            ClientMessage::Other => {}
        }
        Ok(())
    }

    fn on_response(&self, state: &mut State, id: u64, command: u64, outcome: Outcome) {
        let Some(client) = state.clients.get_mut(&id) else {
            return;
        };
        let Some(pending) = client.pending.remove(&command) else {
            // An answer nobody waits for any more. A connection it announces is one this
            // side knows nothing of: it is given back.
            if let Outcome::Success(result) = &outcome
                && let Some((handle, _)) = protocol::connected(result)
                && !client.links.contains_key(&handle)
            {
                self.disconnect_on(state, id, handle);
            }
            return;
        };
        let name = pending.kind.name();
        let reply = match outcome {
            Outcome::Success(result) => Ok(result),
            Outcome::Failure(code) => Err(Error::Refused {
                command: name,
                code,
            }),
        };
        match pending.kind {
            Kind::StartScan(scan) => {
                if client.scan == ScanPhase::Starting(scan) {
                    // A client that says it scans already goes on with the scan it has.
                    let scans = match &reply {
                        Ok(_) => true,
                        Err(Error::Refused { code, .. }) => code == "already_scanning",
                        Err(_) => false,
                    };
                    client.scan = if scans {
                        ScanPhase::Scanning(scan)
                    } else {
                        ScanPhase::Idle
                    };
                    if let (false, Err(refused), Some(active)) =
                        (scans, &reply, state.scan.as_mut())
                        && active.id == scan
                    {
                        active.refusal.get_or_insert_with(|| refused.clone());
                    }
                    state.check_scan(&Error::ScanStopped);
                    self.bump();
                }
                let _ = pending.reply.send(reply);
            }
            Kind::Connect { sink, shared } => {
                let mut registered = None;
                let reply = reply.and_then(|result| {
                    let Some((handle, _)) = protocol::connected(&result) else {
                        return Err(Error::Protocol { command: name });
                    };
                    if client.links.contains_key(&handle) {
                        // The handle names a connection that exists: nothing is done to it.
                        return Err(Error::Protocol { command: name });
                    }
                    client.links.insert(handle, LinkEntry { sink, shared });
                    registered = Some(handle);
                    Ok(result)
                });
                let over = state.links() > self.inner.limits.max_links;
                let reply = if over {
                    Err(Error::Busy("too many devices are connected"))
                } else {
                    reply
                };
                let taken = pending.reply.send(reply).is_ok();
                // A connection nobody takes, or one too many, is given back.
                if let Some(handle) = registered
                    && (over || !taken)
                {
                    if let Some(client) = state.clients.get_mut(&id) {
                        client.links.remove(&handle);
                    }
                    self.disconnect_on(state, id, handle);
                }
            }
            Kind::StopScan | Kind::Disconnect | Kind::Other(_) => {
                let _ = pending.reply.send(reply);
            }
        }
    }

    fn on_discovered(&self, state: &mut State, id: u64, discovery: Discovery) {
        let limits = &self.inner.limits;
        let Some(scan) = state.scan.as_mut() else {
            return;
        };
        // Only a client that was asked to scan for this scan is listened to.
        let asked = state.clients.get(&id).is_some_and(|client| {
            client.scan == ScanPhase::Starting(scan.id)
                || client.scan == ScanPhase::Scanning(scan.id)
        });
        let (true, true, Some(service_data)) =
            (asked, discovery.connectable, discovery.matter_data)
        else {
            return;
        };
        let now = Instant::now();
        let room = state.peripherals.len() < limits.max_devices;
        if let Some(peripheral) = state.peripherals.get_mut(&discovery.address) {
            if !peripheral.seen_by.contains(&id) {
                peripheral.seen_by.push(id);
            }
            peripheral.last_report = now;
            peripheral.service_data.clone_from(&service_data);
        } else if room {
            state.peripherals.insert(
                discovery.address.clone(),
                Peripheral {
                    seen_by: vec![id],
                    last_report: now,
                    service_data: service_data.clone(),
                },
            );
        } else {
            // No room: the device is not known, so it is not reported either.
            return;
        }
        if scan.sightings.len() < limits.sighting_queue
            && scan.queued.insert(discovery.address.clone())
        {
            scan.sightings.push_back(Sighting {
                address: discovery.address,
                service_data,
            });
            self.bump();
        }
    }

    fn on_notification(&self, state: &mut State, id: u64, handle: u16, payload: &[u8]) {
        let Some(link) = state
            .clients
            .get(&id)
            .and_then(|client| client.links.get(&handle))
        else {
            // A connection that is closed here already.
            return;
        };
        // A link nobody listens to any more is being closed: what arrives for it is dropped.
        if let Err(mpsc::error::TrySendError::Full(_)) = link.sink.try_send(payload.to_vec()) {
            self.end_link(state, id, handle, &Error::Overflow);
            self.disconnect_on(state, id, handle);
        }
    }

    /// Ends a link: whoever reads its indications learns why, and the commands that wait
    /// for the device fail.
    fn end_link(&self, state: &mut State, id: u64, handle: u16, why: &Error) {
        let Some(client) = state.clients.get_mut(&id) else {
            return;
        };
        let Some(link) = client.links.remove(&handle) else {
            return;
        };
        link.shared.end(why.clone());
        let waiting: Vec<u64> = client
            .pending
            .iter()
            .filter(|(_, pending)| pending.link == Some(handle))
            .map(|(command, _)| *command)
            .collect();
        for command in waiting {
            if let Some(pending) = client.pending.remove(&command) {
                let _ = pending.reply.send(Err(why.clone()));
            }
        }
    }

    /// Starts a scan for devices that advertise the Matter service on every client, and
    /// waits until one of them scans.
    ///
    /// # Errors
    ///
    /// [`Error::NoClient`] without a client, [`Error::Busy`] while another scan runs, and
    /// what the clients answered when none of them scans.
    pub async fn scan(&self) -> Result<Scan, Error> {
        let mut changes = self.inner.generation.subscribe();
        let id = {
            let mut state = lock(&self.inner.state);
            if state.scan.is_some() {
                return Err(Error::Busy("a scan runs already"));
            }
            let ready: Vec<u64> = state
                .clients
                .iter()
                .filter(|(_, client)| client.ready)
                .map(|(id, _)| *id)
                .collect();
            if ready.is_empty() {
                return Err(Error::NoClient);
            }
            // A device nobody reported for a long time is rediscovered or gone.
            let now = Instant::now();
            let scan_ended = state.scan_ended;
            state.peripherals.retain(|_, peripheral| {
                let last = scan_ended.map_or(peripheral.last_report, |ended| {
                    ended.max(peripheral.last_report)
                });
                now.saturating_duration_since(last) <= OWNERSHIP_TIME
            });
            // What was reported a moment ago is there for this scan at once. It is not noted
            // as queued: a new report of the device is handed on as well.
            let remembered: VecDeque<Sighting> = state
                .peripherals
                .iter()
                .filter(|(_, peripheral)| {
                    now.saturating_duration_since(peripheral.last_report) <= REMEMBERED_TIME
                })
                .take(self.inner.limits.sighting_queue)
                .map(|(address, peripheral)| Sighting {
                    address: address.clone(),
                    service_data: peripheral.service_data.clone(),
                })
                .collect();
            let id = state.next_scan;
            state.next_scan += 1;
            state.scan = Some(ActiveScan {
                id,
                sightings: remembered,
                queued: BTreeSet::new(),
                refusal: None,
                ended: None,
            });
            // All of them count as starting before the first is told: one that cannot be
            // told must not end the scan for the others.
            for client in &ready {
                if let Some(entry) = state.clients.get_mut(client) {
                    entry.scan = ScanPhase::Starting(id);
                }
            }
            for client in ready {
                self.start_scan_on(&mut state, client, id);
            }
            id
        };
        // Dropping the scan stops it, also when this future is dropped while it waits.
        let scan = Scan {
            hub: self.clone(),
            id,
            changes: changes.clone(),
            stopped: false,
        };
        loop {
            changes.mark_unchanged();
            {
                let state = lock(&self.inner.state);
                match state.scan.as_ref() {
                    Some(active) if active.id == id => {
                        if let Some(ended) = &active.ended {
                            return Err(ended.clone());
                        }
                        if state
                            .clients
                            .values()
                            .any(|client| client.scan == ScanPhase::Scanning(id))
                        {
                            return Ok(scan);
                        }
                    }
                    _ => return Err(Error::ScanStopped),
                }
            }
            if changes.changed().await.is_err() {
                return Err(Error::Stopped);
            }
        }
    }

    /// Ends the scan `id` and tells the clients to stop. The answers to that arrive on what
    /// is returned.
    fn end_scan(&self, id: u64) -> Vec<oneshot::Receiver<Reply>> {
        let mut state = lock(&self.inner.state);
        if state.scan.as_ref().is_none_or(|scan| scan.id != id) {
            return Vec::new();
        }
        state.scan = None;
        state.scan_ended = Some(Instant::now());
        let scanning: Vec<u64> = state
            .clients
            .iter()
            .filter(|(_, client)| client.scan != ScanPhase::Idle)
            .map(|(client, _)| *client)
            .collect();
        let mut answers = Vec::new();
        for client in scanning {
            if let Some(entry) = state.clients.get_mut(&client) {
                entry.scan = ScanPhase::Idle;
            }
            if let Ok(answer) = self.command(
                &mut state,
                client,
                Kind::StopScan,
                None,
                protocol::stop_scan,
            ) {
                answers.push(answer);
            }
        }
        self.bump();
        answers
    }

    /// Connects to the device a scan saw at `address`, through the client that owns it, and
    /// finds the two characteristics of its Matter service.
    ///
    /// Dropping the future gives up the connection, also one the client reports later.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownDevice`] when no connected client reported the device,
    /// [`Error::Refused`] when the client could not connect, [`Error::NoMatterService`]
    /// when the device has no Matter service, [`Error::ClientLost`] when the client went
    /// away meanwhile.
    pub async fn connect(&self, address: &str) -> Result<Link, Error> {
        let limits = &self.inner.limits;
        let (sink, indications) = mpsc::channel(limits.indication_queue.max(1));
        let shared = Arc::new(LinkShared::default());
        let (client, answer) = {
            let mut state = lock(&self.inner.state);
            let Some(client) = state
                .peripherals
                .get(address)
                .and_then(|peripheral| peripheral.seen_by.first().copied())
            else {
                return Err(Error::UnknownDevice);
            };
            if state.links() >= limits.max_links {
                return Err(Error::Busy("too many devices are connected"));
            }
            let kind = Kind::Connect {
                sink,
                shared: Arc::clone(&shared),
            };
            let answer = self.command(&mut state, client, kind, None, |id| {
                protocol::connect(id, address, CONNECT_TIMEOUT_MS)
            })?;
            (client, answer)
        };
        let result = answer.await.map_err(|_| Error::ClientLost)??;
        let (handle, mtu) =
            protocol::connected(&result).ok_or(Error::Protocol { command: "connect" })?;
        // From here on the link exists: dropping it disconnects.
        let mut link = Link {
            hub: self.clone(),
            client,
            handle,
            mtu,
            c1: String::new(),
            c2: String::new(),
            shared,
            indications: tokio::sync::Mutex::new(indications),
            closed: AtomicBool::new(false),
        };
        let services = link
            .ask("discover_services", |id| {
                protocol::discover_services(id, handle)
            })
            .await?;
        // The client is asked in its own words for what it listed.
        let service = protocol::services(&services)
            .into_iter()
            .find(|(_, uuid)| *uuid == Uuid::MATTER_SERVICE)
            .ok_or(Error::NoMatterService)?
            .0;
        let found = link
            .ask("discover_characteristics", |id| {
                protocol::discover_characteristics(id, handle, &service)
            })
            .await?;
        let characteristics = protocol::characteristics(&found);
        let named = |wanted: Uuid| {
            characteristics
                .iter()
                .find(|(_, uuid)| *uuid == wanted)
                .map(|(text, _)| text.clone())
                .ok_or(Error::NoMatterService)
        };
        link.c1 = named(Uuid::C1)?;
        link.c2 = named(Uuid::C2)?;
        Ok(link)
    }
}

/// A scan in progress on every client. Dropping it stops it.
#[derive(Debug)]
pub struct Scan {
    hub: Hub,
    id: u64,
    changes: watch::Receiver<u64>,
    stopped: bool,
}

impl Scan {
    /// The next device that advertises the Matter service. A device is reported again when
    /// a client reports it again. The future may be dropped and the call repeated.
    ///
    /// # Errors
    ///
    /// Why the scan ended by itself: [`Error::ClientLost`] when the last client that
    /// scanned went away, [`Error::ScanStopped`] when it stopped scanning.
    pub async fn next(&mut self) -> Result<Sighting, Error> {
        loop {
            self.changes.mark_unchanged();
            {
                let mut state = lock(&self.hub.inner.state);
                let Some(scan) = state.scan.as_mut().filter(|scan| scan.id == self.id) else {
                    return Err(Error::ScanStopped);
                };
                if let Some(sighting) = scan.sightings.pop_front() {
                    scan.queued.remove(&sighting.address);
                    return Ok(sighting);
                }
                if let Some(ended) = &scan.ended {
                    return Err(ended.clone());
                }
            }
            if self.changes.changed().await.is_err() {
                return Err(Error::Stopped);
            }
        }
    }

    /// Stops the scan and waits until every client that scanned has answered, or is known
    /// not to.
    pub async fn stop(mut self) {
        self.stopped = true;
        for answer in self.hub.end_scan(self.id) {
            // A client that says it does not scan has stopped as well.
            let _ = answer.await;
        }
    }
}

impl Drop for Scan {
    fn drop(&mut self) {
        if !self.stopped {
            drop(self.hub.end_scan(self.id));
        }
    }
}

/// A connection to a device through one client. Dropping it disconnects.
pub struct Link {
    hub: Hub,
    client: u64,
    handle: u16,
    mtu: u16,
    /// The two characteristics as the client spells them.
    c1: String,
    c2: String,
    shared: Arc<LinkShared>,
    indications: tokio::sync::Mutex<mpsc::Receiver<Vec<u8>>>,
    closed: AtomicBool,
}

impl fmt::Debug for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Link")
            .field("client", &self.client)
            .field("handle", &self.handle)
            .field("mtu", &self.mtu)
            .finish_non_exhaustive()
    }
}

impl Link {
    /// The size of an attribute protocol packet on the link, as the client reported it: at
    /// least 23.
    #[must_use]
    pub fn mtu(&self) -> u16 {
        self.mtu
    }

    /// Sends a command about this link and waits for its answer.
    async fn ask(
        &self,
        name: &'static str,
        build: impl FnOnce(u64) -> String,
    ) -> Result<Map<String, Value>, Error> {
        let answer = {
            let mut state = lock(&self.hub.inner.state);
            let exists = state
                .clients
                .get(&self.client)
                .is_some_and(|client| client.links.contains_key(&self.handle));
            if !exists {
                return Err(self.shared.ended().unwrap_or(Error::ClientLost));
            }
            self.hub.command(
                &mut state,
                self.client,
                Kind::Other(name),
                Some(self.handle),
                build,
            )?
        };
        answer.await.map_err(|_| Error::ClientLost)?
    }

    /// Begins the transport: writes `handshake` to C1 and, once the device confirmed it,
    /// subscribes to the indications of C2, in one step of the client, so that no
    /// indication is lost between the two.
    ///
    /// # Errors
    ///
    /// What the client answered, or why the link is gone.
    pub async fn begin(&self, handshake: &[u8]) -> Result<(), Error> {
        self.ask("write_and_subscribe", |id| {
            protocol::write_and_subscribe(id, self.handle, &self.c1, handshake, &self.c2)
        })
        .await
        .map(|_| ())
    }

    /// Writes `data` to C1 and waits for the device to confirm it.
    ///
    /// # Errors
    ///
    /// What the client answered, or why the link is gone.
    pub async fn write(&self, data: &[u8]) -> Result<(), Error> {
        self.ask("write_characteristic", |id| {
            protocol::write_characteristic(id, self.handle, &self.c1, data)
        })
        .await
        .map(|_| ())
    }

    /// Subscribes to the indications of C2 by itself, for a transport that was begun with
    /// a plain write.
    ///
    /// # Errors
    ///
    /// What the client answered, or why the link is gone.
    pub async fn subscribe(&self) -> Result<(), Error> {
        self.ask("subscribe_characteristic", |id| {
            protocol::subscribe_characteristic(id, self.handle, &self.c2)
        })
        .await
        .map(|_| ())
    }

    /// The next indication of C2. The future may be dropped and the call repeated.
    ///
    /// # Errors
    ///
    /// Why the link is gone: [`Error::Disconnected`] for a device that disconnected,
    /// [`Error::ClientLost`] for a client that went away.
    pub async fn indication(&self) -> Result<Vec<u8>, Error> {
        let mut indications = self.indications.lock().await;
        match indications.recv().await {
            Some(data) => Ok(data),
            None => Err(self.shared.ended().unwrap_or(Error::Disconnected)),
        }
    }

    /// Takes the link out of the hub and tells the client to disconnect.
    fn release(&self) -> Option<oneshot::Receiver<Reply>> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return None;
        }
        let mut state = lock(&self.hub.inner.state);
        state
            .clients
            .get_mut(&self.client)?
            .links
            .remove(&self.handle)?;
        self.hub
            .command(&mut state, self.client, Kind::Disconnect, None, |id| {
                protocol::disconnect(id, self.handle)
            })
            .ok()
    }

    /// Disconnects and waits until the client has answered, or is known not to.
    pub async fn disconnect(self) {
        if let Some(answer) = self.release() {
            // A client that says the device is not connected has nothing left to do.
            let _ = answer.await;
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        drop(self.release());
    }
}
