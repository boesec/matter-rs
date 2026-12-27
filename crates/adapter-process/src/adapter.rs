//! The adapter: one program, started and supervised, and the session with it.
//!
//! One run of the adapter is one run of the program. The adapter starts it, greets it, and
//! then carries its messages to the bridge and the commands of the bridge to it. Whatever goes
//! wrong with the program (it ends, cannot be started, does not greet, does not answer, does
//! not read, writes a line without end) ends the run with an error: the supervisor marks the
//! devices of the instance unreachable and starts a fresh run after a growing pause. The
//! program is ended, with everything it started, on every way out of the run.
//!
//! Nothing the program does can hold the service: its output is read in bounded pieces and
//! no faster than [`Limits::messages_per_second`], what it sent wrong is logged within a
//! budget, and what is written to it waits in a bounded queue behind a task of its own.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use matter_rs_adapter_api::{Adapter, AdapterContext, AdapterFactory, AdapterId, Error, Health};
use matter_rs_bridge::{
    CommandEvent, Confirmation, DeviceCommand, DeviceHandle, DeviceKey, DeviceOptions,
};
use matter_rs_engine::{BoxFuture, Status};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until, timeout};

use crate::config::Config;
use crate::lines::{LineError, LineReader, TooLong};
use crate::process::{Guard, inheritable_descriptors, spawn};
use crate::protocol::{
    self, Announcement, MAX_LINE_BYTES, PROTOCOL_VERSION, ProgramHealth, ProgramMessage, Refusal,
};
use crate::text::{excerpt, excerpt_bytes};

/// The bounds of a session with a program. [`Default`] holds the values of the contract
/// (`doc/process-adapter.md`); they are no keys of the configuration. Tests shorten the times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// How long the program has for its greeting after it was started.
    pub hello_timeout: Duration,
    /// How often the service sends a `ping`.
    pub ping_interval: Duration,
    /// How long the program has to answer a `ping`.
    pub ping_timeout: Duration,
    /// How long one line for the program may wait to be read by it.
    pub write_timeout: Duration,
    /// How long the program has to end after it was asked to stop.
    pub stop_timeout: Duration,
    /// The longest line of the program's standard output, in bytes.
    pub max_line_bytes: usize,
    /// How much of a line of the program's standard error is logged, in bytes.
    pub max_log_line_bytes: usize,
    /// How many messages of the program are taken at once before the rate applies.
    pub message_burst: u32,
    /// How many messages of the program are taken per second in the long run.
    pub messages_per_second: u32,
    /// How many log lines the program may cause at once.
    pub log_burst: u32,
    /// How many log lines the program may cause per minute in the long run.
    pub log_lines_per_minute: u32,
    /// How many commands may wait for their `result` at a time.
    pub max_pending_results: usize,
    /// How many lines may wait to be written to the program.
    pub outbound_queue: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            hello_timeout: Duration::from_secs(10),
            ping_interval: Duration::from_secs(15),
            ping_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_secs(10),
            stop_timeout: Duration::from_secs(3),
            max_line_bytes: MAX_LINE_BYTES,
            max_log_line_bytes: 1024,
            message_burst: 500,
            messages_per_second: 100,
            log_burst: 30,
            log_lines_per_minute: 60,
            max_pending_results: 64,
            outbound_queue: 256,
        }
    }
}

/// How long the service waits for a program it has ended to be gone.
const REAP_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the exit status of a program that closed its output is waited for.
const STATUS_TIMEOUT: Duration = Duration::from_secs(1);

/// The process adapter: the factory of its instances and one instance.
#[derive(Debug)]
pub struct ProcessAdapter {
    config: Config,
    limits: Limits,
}

impl AdapterFactory for ProcessAdapter {
    const KIND: &'static str = "process";
    type Config = Config;

    fn build(id: AdapterId, config: Config) -> Result<Box<dyn Adapter>, Error> {
        Self::build_with_limits(id, config, Limits::default())
    }
}

impl ProcessAdapter {
    /// Builds an instance with other bounds than those of the contract.
    ///
    /// # Errors
    ///
    /// [`Error::Config`] when the configuration is refused by [`Config::check`], or a value of
    /// `env` still names its source instead of holding its text.
    pub fn build_with_limits(
        _id: AdapterId,
        config: Config,
        limits: Limits,
    ) -> Result<Box<dyn Adapter>, Error> {
        if let Some(issue) = config.check().into_iter().next() {
            return Err(Error::Config(format!("`{}` {}", issue.key, issue.message)));
        }
        if let Some((name, _)) = config.env.iter().find(|(_, value)| value.plain().is_none()) {
            return Err(Error::Config(format!(
                "the value of the variable `{}` of `env` is not resolved",
                excerpt(name, 64)
            )));
        }
        Ok(Box::new(Self { config, limits }))
    }
}

impl Adapter for ProcessAdapter {
    fn run(self: Box<Self>, ctx: AdapterContext) -> BoxFuture<'static, Result<(), Error>> {
        Box::pin(run(*self, ctx))
    }
}

/// An error and its sources as one line.
fn chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(inner) = source {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        source = inner.source();
    }
    text
}

/// How a session ended.
enum End {
    /// The host asked the adapter to stop.
    Stop,
    /// The program closed its standard output: as a rule it has ended.
    OutputClosed,
    /// The session failed.
    Failed(Error),
}

/// One run: starts the program, serves it, and ends it.
async fn run(adapter: ProcessAdapter, ctx: AdapterContext) -> Result<(), Error> {
    let ProcessAdapter { config, limits } = adapter;
    let id = ctx.instance().clone();
    let inherited = inheritable_descriptors();
    if !inherited.is_empty() {
        log::warn!(
            "{id}: the service was started with open file descriptors that the program \
             inherits: {inherited:?}; start the service without them"
        );
    }
    let program = excerpt(&config.command.display().to_string(), 200);
    log::info!("{id}: starting the program {program}");
    let mut child = spawn(&config)
        .map_err(|error| Error::Connection(format!("the program cannot be started: {error}")))?;
    let mut guard = Guard::new(&child);
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        guard.end(&mut child);
        return Err(Error::Internal(String::from(
            "the program was started without its pipes",
        )));
    };
    let mut stdout = LineReader::new(stdout, limits.max_line_bytes, TooLong::Fail);
    let mut stderr = LineReader::new(stderr, limits.max_log_line_bytes, TooLong::Cut);
    let (out, queue) = mpsc::channel(limits.outbound_queue.max(1));
    let (stalled, mut stalled_reason) = oneshot::channel();
    let writer = tokio::spawn(write_lines(stdin, queue, limits.write_timeout, stalled));

    let mut session = Session::new(ctx, limits.clone(), out);
    session.send(protocol::hello(&id.instance));
    let end = session
        .serve(&mut stdout, &mut stderr, &mut stalled_reason)
        .await;
    let log = session.close().await;

    match end {
        End::Stop => {
            // The writer has the request to stop and closes the program's input after it.
            let exit = timeout(
                limits.stop_timeout,
                wait_for_exit(&mut child, &mut stdout, &mut stderr, &id, log, &limits),
            )
            .await;
            guard.end(&mut child);
            writer.abort();
            match exit {
                Ok(status) => log::info!("{id}: the program stopped ({status})"),
                Err(_) => {
                    log::warn!(
                        "{id}: the program did not stop within {:?} and was ended",
                        limits.stop_timeout
                    );
                    let _ = timeout(REAP_TIMEOUT, child.wait()).await;
                }
            }
            Ok(())
        }
        End::OutputClosed => {
            // Why the program ended, if it has: its exit status tells.
            let status = timeout(STATUS_TIMEOUT, child.wait()).await;
            guard.end(&mut child);
            writer.abort();
            Err(Error::Connection(match status {
                Ok(Ok(status)) => format!("the program ended ({status})"),
                _ => {
                    let _ = timeout(REAP_TIMEOUT, child.wait()).await;
                    String::from("the program closed its standard output")
                }
            }))
        }
        End::Failed(error) => {
            guard.end(&mut child);
            writer.abort();
            let _ = timeout(REAP_TIMEOUT, child.wait()).await;
            Err(error)
        }
    }
}

/// Writes the queued lines to the program, each within `limit`, and closes the program's
/// input when the queue is closed. A line that cannot be written in time, or at all, ends the
/// task with the reason.
async fn write_lines(
    mut stdin: ChildStdin,
    mut queue: mpsc::Receiver<String>,
    limit: Duration,
    stalled: oneshot::Sender<String>,
) {
    while let Some(mut line) = queue.recv().await {
        line.push('\n');
        let reason = match timeout(limit, stdin.write_all(line.as_bytes())).await {
            Ok(Ok(())) => continue,
            Ok(Err(error)) => format!("the program takes no input: {}", error.kind()),
            Err(_) => format!("the program has not read its input for {limit:?}"),
        };
        let _ = stalled.send(reason);
        return;
    }
}

/// Waits until the program has ended, reading what it still writes so that it is not held up
/// by a full pipe.
async fn wait_for_exit(
    child: &mut Child,
    stdout: &mut LineReader<ChildStdout>,
    stderr: &mut LineReader<ChildStderr>,
    id: &AdapterId,
    mut log: LogBudget,
    limits: &Limits,
) -> String {
    let (mut stdout_open, mut stderr_open) = (true, true);
    loop {
        tokio::select! {
            status = child.wait() => {
                return match status {
                    Ok(status) => status.to_string(),
                    Err(error) => format!("its end could not be observed: {}", error.kind()),
                };
            }
            line = stdout.next(), if stdout_open => {
                stdout_open = matches!(line, Ok(Some(_)));
            }
            line = stderr.next(), if stderr_open => match line {
                Ok(Some(line)) => log_program_line(id, &mut log, &line, limits),
                _ => stderr_open = false,
            },
        }
    }
}

/// Logs one line of the program's standard error, within the budget.
fn log_program_line(id: &AdapterId, log: &mut LogBudget, line: &[u8], limits: &Limits) {
    if line.is_empty() {
        return;
    }
    if log.allow(id) {
        log::info!(
            "{id}: program: {}",
            excerpt_bytes(line, limits.max_log_line_bytes)
        );
    }
}

/// How many log lines a program may cause: a number at once, then a rate.
struct LogBudget {
    left: u32,
    burst: u32,
    /// The time one line takes to come back.
    refill: Duration,
    refilled: Instant,
    dropped: u64,
}

impl LogBudget {
    fn new(limits: &Limits) -> Self {
        Self {
            left: limits.log_burst,
            burst: limits.log_burst,
            refill: Duration::from_secs(60) / limits.log_lines_per_minute.max(1),
            refilled: Instant::now(),
            dropped: 0,
        }
    }

    /// Whether another line may be logged now. Says, before the first line after a gap, how
    /// many were left out.
    fn allow(&mut self, id: &AdapterId) -> bool {
        let now = Instant::now();
        let earned = now.duration_since(self.refilled).as_nanos() / self.refill.as_nanos().max(1);
        if earned > 0 {
            let earned = u32::try_from(earned).unwrap_or(u32::MAX);
            self.left = self.left.saturating_add(earned).min(self.burst);
            self.refilled = now;
        }
        if self.left == 0 {
            self.dropped += 1;
            return false;
        }
        self.left -= 1;
        if self.dropped > 0 {
            log::warn!(
                "{id}: {} log lines about the program were left out",
                self.dropped
            );
            self.dropped = 0;
        }
        true
    }
}

/// When the next message of the program may be read: a number at once, then a rate.
struct Rate {
    /// The time one message takes.
    interval: Duration,
    /// How far reading may run ahead of the rate.
    ahead: Duration,
    /// When the messages taken so far are paid for.
    paid: Instant,
}

impl Rate {
    fn new(limits: &Limits) -> Self {
        let interval = Duration::from_secs(1) / limits.messages_per_second.max(1);
        Self {
            interval,
            ahead: interval * limits.message_burst,
            paid: Instant::now(),
        }
    }

    /// Counts one message and says when the next one may be read.
    fn next(&mut self) -> Instant {
        let now = Instant::now();
        self.paid = self.paid.max(now) + self.interval;
        self.paid.checked_sub(self.ahead).unwrap_or(now)
    }
}

/// The state of one session with a program.
struct Session {
    ctx: AdapterContext,
    id: AdapterId,
    limits: Limits,
    /// The lines for the program; the writer task takes them.
    out: mpsc::Sender<String>,
    log: LogBudget,
    /// Whether the program has greeted.
    greeted: bool,
    /// Whether the program has said that it announced its devices.
    ready: bool,
    /// The devices the program announced in this run.
    announced: BTreeSet<DeviceKey>,
    /// Whether the program can reach each of them, as it said.
    reachable: BTreeMap<DeviceKey, bool>,
    /// The commands whose `result` is awaited, by their id.
    pending: BTreeMap<u64, Confirmation>,
    last_command_id: u64,
    last_ping_id: u64,
    /// The ping that is not answered yet, and until when it has to be.
    awaited_pong: Option<(u64, Instant)>,
}

impl Session {
    fn new(ctx: AdapterContext, limits: Limits, out: mpsc::Sender<String>) -> Self {
        Self {
            id: ctx.instance().clone(),
            log: LogBudget::new(&limits),
            ctx,
            limits,
            out,
            greeted: false,
            ready: false,
            announced: BTreeSet::new(),
            reachable: BTreeMap::new(),
            pending: BTreeMap::new(),
            last_command_id: 0,
            last_ping_id: 0,
            awaited_pong: None,
        }
    }

    /// Queues a line for the program; `false` when the queue is full or closed.
    fn send(&self, line: String) -> bool {
        self.out.try_send(line).is_ok()
    }

    /// Ends the session: the commands that still wait are answered `Failure`, the program is
    /// asked to stop, and its input is closed once the writer is through with the queue.
    async fn close(mut self) -> LogBudget {
        for (_, confirmation) in std::mem::take(&mut self.pending) {
            let _ = confirmation.fail(Status::Failure).await;
        }
        self.send(protocol::stop());
        self.log
    }

    /// Serves the program until the host asks to stop or the session fails.
    async fn serve(
        &mut self,
        stdout: &mut LineReader<ChildStdout>,
        stderr: &mut LineReader<ChildStderr>,
        stalled: &mut oneshot::Receiver<String>,
    ) -> End {
        let mut shutdown = self.ctx.shutdown();
        let mut commands = self.ctx.commands();
        let hello_deadline = Instant::now() + self.limits.hello_timeout;
        let mut next_ping = Instant::now() + self.limits.ping_interval;
        let mut rate = Rate::new(&self.limits);
        let mut read_at = Instant::now();
        let (mut stderr_open, mut writer_runs) = (true, true);
        loop {
            let timer = match (self.greeted, self.awaited_pong) {
                (false, _) => hello_deadline,
                (true, Some((_, deadline))) => deadline,
                (true, None) => next_ping,
            };
            tokio::select! {
                () = &mut shutdown => return End::Stop,
                reason = &mut *stalled, if writer_runs => match reason {
                    Ok(reason) => return End::Failed(Error::Connection(reason)),
                    Err(_) => writer_runs = false,
                },
                line = async {
                    sleep_until(read_at).await;
                    stdout.next().await
                } => match line {
                    Ok(Some(line)) => {
                        if let Err(error) = self.on_line(&line).await {
                            return End::Failed(error);
                        }
                        read_at = rate.next();
                        // The time the service makes the program wait is not the program's:
                        // its answer to a ping stands in the line behind what it wrote before.
                        let now = Instant::now();
                        if let Some((_, deadline)) = &mut self.awaited_pong
                            && read_at > now
                        {
                            *deadline += read_at - now;
                        }
                    }
                    Ok(None) => return End::OutputClosed,
                    Err(LineError::TooLong) => {
                        return End::Failed(Error::Connection(format!(
                            "the program wrote a line of more than {} bytes",
                            self.limits.max_line_bytes
                        )));
                    }
                    Err(LineError::Io(error)) => {
                        return End::Failed(Error::Connection(format!(
                            "the output of the program cannot be read: {}",
                            error.kind()
                        )));
                    }
                },
                line = stderr.next(), if stderr_open => match line {
                    Ok(Some(line)) => {
                        log_program_line(&self.id, &mut self.log, &line, &self.limits);
                    }
                    _ => stderr_open = false,
                },
                command = commands.next() => match command {
                    Some(command) => self.on_command(command).await,
                    None => return End::Stop,
                },
                () = sleep_until(timer) => {
                    if !self.greeted {
                        return End::Failed(Error::Connection(format!(
                            "the program did not greet within {:?}",
                            self.limits.hello_timeout
                        )));
                    }
                    if self.awaited_pong.is_some() {
                        return End::Failed(Error::Connection(format!(
                            "the program did not answer a ping within {:?}",
                            self.limits.ping_timeout
                        )));
                    }
                    self.last_ping_id += 1;
                    // A ping that finds no room in the queue is as good as sent: a program
                    // that does not read is found by the writer.
                    self.send(protocol::ping(self.last_ping_id));
                    let now = Instant::now();
                    self.awaited_pong = Some((self.last_ping_id, now + self.limits.ping_timeout));
                    next_ping = now + self.limits.ping_interval;
                }
            }
        }
    }

    /// Tells the operator and the program that a line of the program was not used.
    fn refuse(&mut self, refusal: &Refusal) {
        if self.log.allow(&self.id) {
            log::warn!(
                "{}: a message of the program was not used: {refusal}",
                self.id
            );
        }
        // Without room in the queue the program is not told: it has enough to read.
        self.send(protocol::error(refusal));
    }

    /// Refuses with the reason an operation of the bridge gave.
    fn refuse_operation(&mut self, what: &str, key: &DeviceKey, error: &Error) {
        self.refuse(&Refusal::new(format!(
            "{what} of device `{key}`: {}",
            chain(error)
        )));
    }

    /// Takes one line of the program's standard output.
    async fn on_line(&mut self, line: &[u8]) -> Result<(), Error> {
        let message = match protocol::parse(line) {
            Ok(message) => message,
            Err(refusal) if self.greeted => {
                self.refuse(&refusal);
                return Ok(());
            }
            Err(refusal) => {
                return Err(Error::Connection(format!(
                    "the program did not greet: {refusal}"
                )));
            }
        };
        if !self.greeted {
            return match message {
                ProgramMessage::Hello { protocol } if protocol == PROTOCOL_VERSION => {
                    self.greeted = true;
                    log::info!("{}: the program greeted", self.id);
                    Ok(())
                }
                // The program does not change by being started again.
                ProgramMessage::Hello { protocol } => Err(Error::Config(format!(
                    "the program speaks version {protocol} of the protocol, this service \
                     speaks version {PROTOCOL_VERSION}"
                ))),
                ProgramMessage::Ignored => Ok(()),
                _ => Err(Error::Connection(String::from(
                    "the program sent a message before its greeting",
                ))),
            };
        }
        match message {
            ProgramMessage::Hello { .. } | ProgramMessage::Ignored => {}
            ProgramMessage::Device(announcement) => self.on_device(*announcement).await,
            ProgramMessage::Values { key, part, values } => {
                let Some(handle) = self.announced_device(&key) else {
                    return Ok(());
                };
                for (attribute, value) in values {
                    if let Err(error) = handle.set(part, attribute, value).await {
                        self.refuse_operation("a value", &key, &error.into());
                    }
                }
                self.settle_reachability(&handle).await;
            }
            ProgramMessage::Event { key, part, event } => {
                let Some(handle) = self.announced_device(&key) else {
                    return Ok(());
                };
                if let Err(error) = handle.emit(part, event).await {
                    self.refuse_operation("an event", &key, &error.into());
                }
            }
            ProgramMessage::Reachable { key, reachable } => {
                let Some(handle) = self.announced_device(&key) else {
                    return Ok(());
                };
                self.reachable.insert(key, reachable);
                self.settle_reachability(&handle).await;
            }
            ProgramMessage::Remove { key, forget } => {
                self.announced.remove(&key);
                self.reachable.remove(&key);
                let devices = self.ctx.devices();
                let removed = if forget {
                    devices.forget(&key).await
                } else {
                    devices.remove(&key).await
                };
                match removed {
                    Ok(()) => log::debug!("{}: device `{key}` removed", self.id),
                    Err(error) => self.refuse_operation("the removal", &key, &error),
                }
            }
            ProgramMessage::Ready => self.on_ready().await,
            ProgramMessage::Health(health) => self.ctx.set_health(match health {
                ProgramHealth::Healthy => Health::Healthy,
                ProgramHealth::Degraded(reason) => Health::Degraded(reason),
            }),
            ProgramMessage::Result { id, status } => {
                // An answer that comes after the bridge gave up finds nothing, as does one
                // without a command.
                let Some(confirmation) = self.pending.remove(&id) else {
                    log::debug!("{}: a result without a waiting command (id {id})", self.id);
                    return Ok(());
                };
                let answered = if status.is_success() {
                    confirmation.confirm().await.map(|_| ())
                } else {
                    confirmation.fail(status).await
                };
                if let Err(error) = answered {
                    log::debug!("{}: result {id} came too late: {}", self.id, chain(&error));
                }
            }
            ProgramMessage::Pong { id } => {
                if self.awaited_pong.is_some_and(|(awaited, _)| awaited == id) {
                    self.awaited_pong = None;
                }
            }
        }
        Ok(())
    }

    /// The device `key` if the program announced it in this run; refuses otherwise.
    fn announced_device(&mut self, key: &DeviceKey) -> Option<DeviceHandle> {
        let handle = self
            .announced
            .contains(key)
            .then(|| self.ctx.devices().get(key))
            .flatten();
        if handle.is_none() {
            self.refuse(&Refusal::new(format!(
                "device `{key}` is not announced; send a `device` message first"
            )));
        }
        handle
    }

    /// Adds, or replaces, a device the program announces.
    async fn on_device(&mut self, announcement: Announcement) {
        let Announcement {
            spec,
            initial,
            confirm,
            reachable,
        } = announcement;
        let key = spec.key.clone();
        // The same device as before, as after a restart of the program: it stays on the node
        // as it is and takes the values of the announcement. Controllers see values change,
        // not a device leave and come back.
        if let Some(handle) = self.ctx.devices().get(&key)
            && handle.confirms_commands() == confirm
            && handle.spec().is_ok_and(|kept| *kept == spec)
            && initial
                .iter()
                .all(|(part, attribute, _)| !initial.is_unknown(part, attribute))
        {
            for (part, attribute, value) in initial.iter() {
                if let Err(error) = handle.set(part, attribute, value.clone()).await {
                    self.refuse_operation("a value", &key, &error.into());
                }
            }
            log::debug!("{}: device `{key}` announced again, unchanged", self.id);
            self.announced.insert(key.clone());
            self.reachable.insert(key, reachable);
            self.settle_reachability(&handle).await;
            return;
        }
        let options = DeviceOptions::new().with_confirm_commands(confirm);
        match self.ctx.devices().add_with(spec, initial, options).await {
            Ok(handle) => {
                log::debug!("{}: device `{key}` announced", self.id);
                self.announced.insert(key.clone());
                self.reachable.insert(key, reachable);
                self.settle_reachability(&handle).await;
            }
            Err(error) => self.refuse_operation("the announcement", &key, &error),
        }
    }

    /// Shows a device as reachable when the program can reach it and no value of it is a
    /// stand-in any more: a device whose state nobody knows must not look as if it had one.
    async fn settle_reachability(&mut self, handle: &DeviceHandle) {
        let wanted = self.reachable.get(handle.key()).copied().unwrap_or(true);
        let reachable = wanted && handle.awaited().is_empty();
        if handle.is_reachable() != reachable
            && let Err(error) = handle.set_reachable(reachable).await
        {
            let key = handle.key().clone();
            self.refuse_operation("the reachability", &key, &error.into());
        }
    }

    /// The program has announced what it has: devices of earlier runs that it did not
    /// announce again leave the node, and the node may answer its controllers.
    async fn on_ready(&mut self) {
        if self.ready {
            return;
        }
        self.ready = true;
        let devices = self.ctx.devices();
        for key in devices.keys() {
            if self.announced.contains(&key) || devices.get(&key).is_none() {
                continue;
            }
            match devices.remove(&key).await {
                Ok(()) => log::info!(
                    "{}: device `{key}` is no longer announced by the program and was removed",
                    self.id
                ),
                Err(error) => log::warn!(
                    "{}: device `{key}` could not be removed: {}",
                    self.id,
                    chain(&error)
                ),
            }
        }
        devices.all_added();
        if self.ctx.health() == Health::Starting {
            self.ctx.set_health(Health::Healthy);
        }
        log::info!(
            "{}: the program is ready with {} devices",
            self.id,
            self.announced.len()
        );
    }

    /// Passes a command of the bridge on to the program.
    async fn on_command(&mut self, event: CommandEvent) {
        let CommandEvent {
            key,
            part,
            command,
            confirmation,
        } = event;
        let command = match command {
            // The escapes of extra clusters, which a device of a program does not have.
            DeviceCommand::Raw { response, .. } | DeviceCommand::Write { response, .. } => {
                let _ = response.fail(Status::Failure).await;
                return;
            }
            other => other,
        };
        let id = confirmation.as_ref().map(|_| {
            self.last_command_id += 1;
            self.last_command_id
        });
        let line = self
            .announced
            .contains(&key)
            .then(|| protocol::command(&key, part, &command, id))
            .flatten();
        let Some(line) = line else {
            // A device of an earlier run, or a command this version does not carry.
            log::debug!("{}: a command for `{key}` was not passed on", self.id);
            if let Some(confirmation) = confirmation {
                let _ = confirmation.fail(Status::Failure).await;
            }
            return;
        };
        let Some(confirmation) = confirmation else {
            if !self.send(line) && self.log.allow(&self.id) {
                log::warn!(
                    "{}: a command for `{key}` was dropped: the program does not read",
                    self.id
                );
            }
            return;
        };
        // The bridge has answered what waited too long.
        self.pending
            .retain(|_, confirmation| !confirmation.is_answered());
        if self.pending.len() >= self.limits.max_pending_results || !self.send(line) {
            let _ = confirmation.fail(Status::Busy).await;
            return;
        }
        if let Some(id) = id {
            self.pending.insert(id, confirmation);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use matter_rs_adapter_api::{AdapterFactory, AdapterId, Error};
    use matter_rs_engine::Secret;

    use super::{Limits, LogBudget, ProcessAdapter, Rate};
    use crate::config::{Config, SecretValue};

    fn config() -> Config {
        Config {
            command: std::env::temp_dir().join("program"),
            args: Vec::new(),
            env: std::collections::BTreeMap::new(),
            cwd: None,
        }
    }

    fn id() -> AdapterId {
        AdapterId::new(ProcessAdapter::KIND, "test")
    }

    #[test]
    fn the_factory_refuses_what_cannot_be_started() {
        assert!(ProcessAdapter::build(id(), config()).is_ok());

        let mut relative = config();
        relative.command = "program".into();
        let Err(Error::Config(message)) = ProcessAdapter::build(id(), relative) else {
            panic!("a relative path is refused");
        };
        assert!(message.contains("`command`"), "{message}");

        let mut unresolved = config();
        unresolved
            .env
            .insert("TOKEN".into(), SecretValue::Env("SERVICE_TOKEN".into()));
        let Err(Error::Config(message)) = ProcessAdapter::build(id(), unresolved) else {
            panic!("an unresolved value is refused");
        };
        assert!(message.contains("`TOKEN`"), "{message}");

        let mut secret = config();
        secret.env.insert(
            "TOKEN".into(),
            SecretValue::Plain(Secret::new("hunter2\0".into())),
        );
        let Err(Error::Config(message)) = ProcessAdapter::build(id(), secret) else {
            panic!("a value with a NUL character is refused");
        };
        assert!(!message.contains("hunter2"), "{message}");
    }

    #[test]
    fn the_limits_of_the_contract() {
        let limits = Limits::default();
        assert_eq!(limits.hello_timeout, Duration::from_secs(10));
        assert_eq!(limits.ping_interval, Duration::from_secs(15));
        assert_eq!(limits.ping_timeout, Duration::from_secs(10));
        assert_eq!(limits.write_timeout, Duration::from_secs(10));
        assert_eq!(limits.stop_timeout, Duration::from_secs(3));
        assert_eq!(limits.max_line_bytes, 65_536);
        assert_eq!(limits.max_log_line_bytes, 1024);
        assert_eq!(
            (limits.message_burst, limits.messages_per_second),
            (500, 100)
        );
        assert_eq!((limits.log_burst, limits.log_lines_per_minute), (30, 60));
        assert_eq!(limits.max_pending_results, 64);
        assert_eq!(limits.outbound_queue, 256);
    }

    #[tokio::test(start_paused = true)]
    async fn the_log_budget_is_a_burst_and_then_a_rate() {
        let mut log = LogBudget::new(&Limits::default());
        let allowed = (0..1000).filter(|_| log.allow(&id())).count();
        assert_eq!(allowed, 30);
        assert_eq!(log.dropped, 970);
        tokio::time::advance(Duration::from_secs(5)).await;
        let allowed = (0..1000).filter(|_| log.allow(&id())).count();
        assert_eq!(allowed, 5);
        // A long silence does not save up more than the burst.
        tokio::time::advance(Duration::from_secs(3600)).await;
        let allowed = (0..1000).filter(|_| log.allow(&id())).count();
        assert_eq!(allowed, 30);
    }

    #[tokio::test(start_paused = true)]
    async fn messages_are_read_at_a_burst_and_then_a_rate() {
        let mut rate = Rate::new(&Limits::default());
        let start = tokio::time::Instant::now();
        // The burst is read at once.
        for _ in 0..500 {
            assert!(rate.next() <= start);
        }
        // What follows is spread over time: 100 a second.
        let mut at = start;
        for _ in 0..300 {
            at = rate.next();
        }
        assert_eq!(at - start, Duration::from_secs(3));
        // Time that passes is not saved up beyond the burst.
        tokio::time::advance(Duration::from_secs(3600)).await;
        let now = tokio::time::Instant::now();
        for _ in 0..500 {
            assert!(rate.next() <= now);
        }
        assert!(rate.next() > now);
    }
}
