//! The three small files in the state directory through which `matter-rs commissioning` and
//! the running service find and understand each other (Unix).
//!
//! | File | Written by | Content |
//! |---|---|---|
//! | `matter-rs.pid` | the service, at start; removed at a clean stop | the process id, and on Linux the start time of the process |
//! | `commissioning.request` | the command, before its signal | `open` with the seconds the window is to stay open, or `close`; a token; when it was written |
//! | `commissioning.result` | the service, after `SIGUSR1` or `SIGUSR2` | the token of the request, and what the node did, one line |
//!
//! The service removes the request file when it reads it; without one, `SIGUSR1` opens for the
//! default duration and `SIGUSR2` closes, which is what a plain `systemctl kill` does. The
//! result file holds the outcome of the last signal until the next one or the service's stop.
//!
//! Signals carry nothing, and the service answers plain ones as well, so the files say which
//! answer belongs to which request: the command puts a token of its own making into its
//! request, the service copies it into the result, and the command waits for the result with
//! its token and takes no other. The answer to an earlier signal, which may be written at any
//! moment, is therefore never taken for the answer to a later request. A request file whose
//! command died before the signal is ignored once it is older than [`REQUEST_MAX_AGE`].
//!
//! Every file is written to a temporary name and renamed, so a reader never sees half of one.
//! The names contain a dot, which no file of the engine's storage in the same directory does.
//! None of them ever holds a secret.
//!
//! A PID file can outlive its process (a crash, a kill), and the number can be given to
//! another process later. A signal to that process would end it, so the file also carries the
//! start time of the service's process where the system tells it (Linux, from `/proc`), and
//! [`running_service`] only names a process that is alive and started at that time.
//!
//! The directory belongs to the user of the service, and the command may run as root. What
//! root does on the word of these files is therefore limited to what their writer could do
//! itself: a process is only signalled when it runs as the owner of the PID file (see
//! [`running_service`]), and a file is never written through a link somebody left at its name
//! (see `write_atomic`).

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use matter_rs_adapter_api::WindowDuration;
use rustix::io::Errno;
use rustix::process::{Pid, Signal};

use super::{Action, Outcome};

/// The file with the process id of the running service.
pub(crate) const PID_FILE: &str = "matter-rs.pid";
/// The file with the duration `matter-rs commissioning open` asks for.
pub(crate) const REQUEST_FILE: &str = "commissioning.request";
/// The file with the outcome of the last request by signal.
pub(crate) const RESULT_FILE: &str = "commissioning.result";
/// The files of requests and their answers, which mean nothing to a later run of the service.
const EXCHANGED: [&str; 4] = [
    REQUEST_FILE,
    RESULT_FILE,
    crate::fabrics::files::REQUEST_FILE,
    crate::fabrics::files::RESULT_FILE,
];

/// Removes what is left of the request and result files in `state_dir`.
fn clear_exchanged(state_dir: &Path) {
    for name in EXCHANGED {
        let _ = remove(&state_dir.join(name));
    }
}

/// Writes `text` to `path` through a temporary file next to it. The file is readable by
/// everybody who can enter the directory: the command may run as root while the service runs
/// as its own user, and each has to read what the other wrote.
fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    write_with_mode(path, text, 0o644)
}

/// Writes `text` to `path` like [`write_atomic`], as a file with `mode`: exactly that one,
/// whatever the umask of the writer is.
pub(crate) fn write_with_mode(path: &Path, text: &str, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    // A new file, and only a new one: whatever is at the name already is removed (a link is
    // removed, not followed), and creating fails rather than opens when a name is there again.
    // So a link planted in the directory never makes the writer, which may be root, write
    // into the file the link points to.
    remove(&temporary)?;
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temporary)
        .and_then(|mut file| {
            // The umask takes bits from the mode a file is created with, and one of root's
            // that leaves others none would keep the service from reading the request. Set
            // on the open file, not by its name, and before the rename: nobody sees the file
            // under its name with another mode.
            file.set_permissions(fs::Permissions::from_mode(mode))?;
            file.write_all(text.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Removes a file; one that is not there is fine.
pub(crate) fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// A process as the PID file names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcessId {
    /// The process id.
    pub(crate) pid: u32,
    /// When the process started, in the clock ticks since boot that `/proc/<pid>/stat` counts
    /// in; `None` where the system does not tell.
    pub(crate) started: Option<u64>,
}

impl ProcessId {
    /// This process.
    fn current() -> Self {
        let pid = std::process::id();
        Self {
            pid,
            started: start_time(pid),
        }
    }

    fn to_text(self) -> String {
        match self.started {
            Some(started) => format!("{}\n{started}\n", self.pid),
            None => format!("{}\n", self.pid),
        }
    }

    /// Reads the text of a PID file: the process id on the first line, the start time on the
    /// second if there is one.
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let pid = lines.next()?.trim().parse().ok().filter(|pid| *pid > 0)?;
        let started = match lines.next().map(str::trim) {
            None | Some("") => None,
            Some(started) => Some(started.parse().ok()?),
        };
        Some(Self { pid, started })
    }
}

/// When the process `pid` started, from `/proc/<pid>/stat`; `None` when there is no such
/// process or no `/proc`.
fn start_time(pid: u32) -> Option<u64> {
    stat_start_time(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// The start time in the text of a `/proc/<pid>/stat`: field 22. The second field is the
/// command name in parentheses and may contain spaces and parentheses itself, so the fields
/// are counted from the last closing one, after which field 3 follows.
fn stat_start_time(stat: &str) -> Option<u64> {
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_ascii_whitespace().nth(19)?.parse().ok()
}

/// The PID file of the running service; dropping it removes the file and what is left of the
/// request and result files, which is what a clean stop does.
pub(crate) struct PidFile {
    state_dir: PathBuf,
}

impl PidFile {
    /// Writes the PID file of this process into `state_dir` and removes a request or result
    /// file an earlier run left behind. A PID file that is there already belongs to a run
    /// that did not stop cleanly, or to a service that still runs on the same directory; the
    /// second is said in the returned note, and the file is replaced in both cases.
    ///
    /// # Errors
    ///
    /// The system's error when the file cannot be written.
    pub(crate) fn create(state_dir: &Path) -> io::Result<(Self, Option<String>)> {
        // Without a handle on the process: nothing is signalled here, and a service manager's
        // system call filter may not know the call that makes one.
        let note = match locate(state_dir, false) {
            Ok(other) if other.pid != std::process::id() => Some(format!(
                "the PID file names process {}, which is running: is another matter-rs using \
                 this state directory?",
                other.pid
            )),
            _ => None,
        };
        clear_exchanged(state_dir);
        write_atomic(&state_dir.join(PID_FILE), &ProcessId::current().to_text())?;
        Ok((
            Self {
                state_dir: state_dir.to_owned(),
            },
            note,
        ))
    }
}

impl Drop for PidFile {
    fn drop(&mut self) {
        // Only the file of this process: another service that replaced it keeps its own.
        let path = self.state_dir.join(PID_FILE);
        let own = fs::read_to_string(&path)
            .ok()
            .and_then(|text| ProcessId::parse(&text))
            .is_some_and(|process| process.pid == std::process::id());
        if own {
            let _ = remove(&path);
            clear_exchanged(&self.state_dir);
        }
    }
}

/// Why no running service was found through the PID file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NotRunning {
    /// There is no PID file.
    NoPidFile,
    /// The PID file cannot be read or is not one.
    Unreadable(String),
    /// The PID file names a process that is gone, or another process that got its number.
    Stale(u32),
    /// The PID file, or the process it names, is not what a service leaves behind: the reason.
    /// Such a process is never signalled.
    Refused(String),
}

/// The running service a PID file names, checked and ready to be signalled.
#[derive(Debug)]
pub(crate) struct Service {
    /// The process id.
    pub(crate) pid: u32,
    target: Pid,
    /// The process itself rather than its number, where the kernel hands that out (Linux 5.3
    /// and later): a signal through it can never reach a later process with the same number.
    #[cfg(target_os = "linux")]
    handle: Option<std::os::fd::OwnedFd>,
}

impl Service {
    /// Sends `signal` to the service.
    ///
    /// # Errors
    ///
    /// The system's error, among them that the process has ended meanwhile.
    pub(crate) fn signal(&self, signal: Signal) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(handle) = &self.handle {
            return Ok(rustix::process::pidfd_send_signal(handle, signal)?);
        }
        Ok(rustix::process::kill_process(self.target, signal)?)
    }
}

/// The running service whose PID file is in `state_dir`.
///
/// The state directory belongs to the user of the service, while the command that signals
/// may run as root. So the file is not believed on its word: whoever can write the directory
/// could name any process in it, with its start time, and a `SIGUSR1` from root ends a
/// process that does not handle it. A process is only named here when
///
/// - the PID file is a regular file that belongs to the owner of the state directory,
/// - the process is alive and started when the file says (where that is recorded), and
/// - the process runs as the owner of the PID file, with all its user ids (see [`trusted`]).
///
/// What is left to the writer of the directory is a signal to a process of its own, which it
/// can send itself.
///
/// # Errors
///
/// [`NotRunning`] when there is no PID file, the process it names is not the service that
/// wrote it any more, or one of the checks above refuses it.
pub(crate) fn running_service(state_dir: &Path) -> Result<Service, NotRunning> {
    locate(state_dir, true)
}

/// [`running_service`], with a handle on the process only when `with_handle` asks for one.
fn locate(state_dir: &Path, with_handle: bool) -> Result<Service, NotRunning> {
    let (text, owner) = read_pid_file(state_dir)?;
    let process = ProcessId::parse(&text)
        .ok_or_else(|| NotRunning::Unreadable(String::from("it does not hold a process id")))?;
    let stale = || NotRunning::Stale(process.pid);
    let target = i32::try_from(process.pid)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(stale)?;

    // The handle comes first, and everything below is read after it. If the number went to
    // another process in between, the process of the handle has ended: the checks may then
    // have looked at the wrong one, but the signal reaches nobody.
    #[cfg(target_os = "linux")]
    let handle = if with_handle {
        match rustix::process::pidfd_open(target, rustix::process::PidfdFlags::empty()) {
            Ok(handle) => Some(handle),
            Err(error) if error == Errno::SRCH => return Err(stale()),
            // A kernel without it, or a sandbox that forbids it: the number has to do.
            Err(_) => None,
        }
    } else {
        None
    };
    #[cfg(not(target_os = "linux"))]
    let _ = with_handle;

    // The null signal: only the checks of a signal, nothing is sent. A process that exists
    // but belongs to somebody else answers with a permission error.
    let exists = match rustix::process::test_kill_process(target) {
        Ok(()) => true,
        Err(error) => error == Errno::PERM,
    };
    if !exists {
        return Err(stale());
    }
    if let (Some(recorded), Some(now)) = (process.started, start_time(process.pid))
        && recorded != now
    {
        return Err(stale());
    }
    trusted(
        process.pid,
        owner,
        process_uids(process.pid),
        rustix::process::geteuid().as_raw(),
    )
    .map_err(NotRunning::Refused)?;
    Ok(Service {
        pid: process.pid,
        target,
        #[cfg(target_os = "linux")]
        handle,
    })
}

/// Reads the PID file in `state_dir`: its text and the user it belongs to. The owner is the
/// one of the file that was read (asked of the open file, not of the name), and has to be the
/// owner of the state directory: the service writes its own file into its own directory, so
/// anything else, a link to somebody else's file included, was put there by another hand.
fn read_pid_file(state_dir: &Path) -> Result<(String, u32), NotRunning> {
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;

    let path = state_dir.join(PID_FILE);
    let missing_or = |error: io::Error| {
        if error.kind() == io::ErrorKind::NotFound {
            NotRunning::NoPidFile
        } else {
            NotRunning::Unreadable(error.to_string())
        }
    };
    let not_regular = || NotRunning::Refused(String::from("it is not a regular file"));
    // Before opening: opening a pipe would wait for its writer.
    if !fs::metadata(&path).map_err(missing_or)?.is_file() {
        return Err(not_regular());
    }
    let directory = fs::metadata(state_dir)
        .map_err(|error| NotRunning::Unreadable(error.to_string()))?
        .uid();
    let file = fs::File::open(&path).map_err(missing_or)?;
    let metadata = file
        .metadata()
        .map_err(|error| NotRunning::Unreadable(error.to_string()))?;
    if !metadata.is_file() {
        return Err(not_regular());
    }
    if metadata.uid() != directory {
        return Err(NotRunning::Refused(format!(
            "it belongs to user {}, but the state directory to user {directory}; the service \
             writes the file itself, into its own directory",
            metadata.uid()
        )));
    }
    let mut text = String::new();
    // A PID file is two short lines; nothing longer is one.
    file.take(128)
        .read_to_string(&mut text)
        .map_err(|error| NotRunning::Unreadable(error.to_string()))?;
    Ok((text, metadata.uid()))
}

/// Whether process `pid` may be signalled on the word of a PID file that belongs to user
/// `owner`.
///
/// `uids` are the user ids the process runs with (real, effective, saved, file system), where
/// the system tells them. All of them have to be `owner`: the service runs as the user that
/// wrote the file, and a process that has any other identity is not one the writer of the
/// file is entitled to signal through somebody else.
///
/// Where the system does not tell them (no Linux `/proc`, or one that hides other users'
/// processes), the signal is only safe when the `caller` is the owner of the file itself:
/// then the kernel allows exactly the signals that user could send anyway, and a file that
/// belongs to root was written by root.
fn trusted(pid: u32, owner: u32, uids: Option<[u32; 4]>, caller: u32) -> Result<(), String> {
    match uids {
        Some(uids) if uids.iter().all(|uid| *uid == owner) => Ok(()),
        Some(uids) => Err(format!(
            "it names process {pid}, which runs as user {}, but it belongs to user {owner}; a \
             service runs as the user that wrote its file",
            uids.iter()
                .find(|uid| **uid != owner)
                .copied()
                .unwrap_or(owner)
        )),
        None if caller == owner => Ok(()),
        None => Err(format!(
            "this system does not tell which user runs process {pid}, so it cannot be \
             checked against the owner of the file (user {owner}); run the command as that \
             user"
        )),
    }
}

/// The user ids process `pid` runs with, from `/proc/<pid>/status`; `None` when there is no
/// such process or the system does not tell.
fn process_uids(pid: u32) -> Option<[u32; 4]> {
    status_uids(&fs::read_to_string(format!("/proc/{pid}/status")).ok()?)
}

/// The `Uid:` line in the text of a `/proc/<pid>/status`: the real, effective, saved and file
/// system user id.
fn status_uids(status: &str) -> Option<[u32; 4]> {
    let line = status.lines().find_map(|line| line.strip_prefix("Uid:"))?;
    let mut fields = line.split_ascii_whitespace().map(str::parse::<u32>);
    let uids = [
        fields.next()?.ok()?,
        fields.next()?.ok()?,
        fields.next()?.ok()?,
        fields.next()?.ok()?,
    ];
    fields.next().is_none().then_some(uids)
}

/// What ties a request of the command to the service's answer to it: the command makes one
/// up for every request, the service copies it into its result, and the command takes no
/// result that carries another or none. Unique is all it has to be, not secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token(String);

impl Token {
    /// The longest text that is one.
    const MAX_LENGTH: usize = 64;

    /// A token no other request has: the process id of the command, the time, and a count
    /// within the process.
    pub(crate) fn new() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let nanoseconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        Self(format!(
            "{:x}-{nanoseconds:x}-{:x}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// The token as a request and its answer carry it.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// Reads a token: letters, digits and hyphens, and not the lone hyphen that stands for
    /// "none" in a result.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let valid = !text.is_empty()
            && text.len() <= Self::MAX_LENGTH
            && text != NO_TOKEN
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
        valid.then(|| Self(text.to_owned()))
    }
}

/// What a result says in the place of the token when the signal came without a request.
const NO_TOKEN: &str = "-";

/// How old a request file may be when its signal arrives. The command waits a few seconds for
/// its answer and removes its request when none comes; a file older than this was left by a
/// command that could not (it was killed), and must not decide a signal somebody sends later.
pub(crate) const REQUEST_MAX_AGE: Duration = Duration::from_secs(30);

/// The seconds since the Unix epoch, as request files carry them.
pub(crate) fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The line of a request file: `open <seconds> <token> <written>` or `close <token>
/// <written>`, `written` in seconds since the Unix epoch.
fn request_text(action: Action, token: &Token, written: u64) -> String {
    match action {
        Action::Open(duration) => {
            format!("open {} {} {written}\n", duration.seconds(), token.0)
        }
        Action::Close => format!("close {} {written}\n", token.0),
    }
}

/// Writes the request file: what the signal that follows is to do, and the token its result
/// is to carry.
pub(crate) fn write_request(state_dir: &Path, action: Action, token: &Token) -> io::Result<()> {
    write_atomic(
        &state_dir.join(REQUEST_FILE),
        &request_text(action, token, unix_seconds()),
    )
}

/// Removes the request file if it is still the one with `token`: the command's own request,
/// which the service never read. A request another command wrote meanwhile stays.
pub(crate) fn remove_request(state_dir: &Path, token: &Token) {
    let path = state_dir.join(REQUEST_FILE);
    let own = fs::read_to_string(&path).is_ok_and(|text| {
        let mut words = text.split_ascii_whitespace();
        let position = if words.next() == Some("open") { 1 } else { 0 };
        words.nth(position) == Some(token.0.as_str())
    });
    if own {
        let _ = remove(&path);
    }
}

/// Which of the two signals arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asked {
    /// `SIGUSR1`.
    Open,
    /// `SIGUSR2`.
    Close,
}

/// What the request file says to a signal.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Taken {
    /// Nothing: there is no request file, or it is for the other signal (and stays for it).
    /// The signal is a plain one.
    Plain,
    /// Nothing any more: the file was older than [`REQUEST_MAX_AGE`] and is removed. The
    /// signal is a plain one.
    Outdated,
    /// A request for this signal, removed now.
    Request {
        /// The token the result is to carry, where the file held one that can be read.
        token: Option<Token>,
        /// What is asked for, or why the file is refused.
        action: Result<Action, String>,
    },
}

/// Reads the request file for the signal `asked`, at the time `now` (seconds since the Unix
/// epoch), and removes it unless it is meant for the other signal.
///
/// A file that is no request at all is removed and refuses this signal: something was asked
/// for, and doing the default instead would not be it.
pub(crate) fn take_request(state_dir: &Path, asked: Asked, now: u64) -> Taken {
    let path = state_dir.join(REQUEST_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Taken::Plain,
        Err(error) => {
            let _ = remove(&path);
            return Taken::Request {
                token: None,
                action: Err(format!(
                    "the request file {REQUEST_FILE} cannot be read: {error}"
                )),
            };
        }
    };
    let words: Vec<&str> = text.split_ascii_whitespace().collect();
    let (seconds, rest) = match (words.first().copied(), asked) {
        (Some("open"), Asked::Open) => (words.get(1).copied(), words.get(2..)),
        (Some("close"), Asked::Close) => (None, words.get(1..)),
        (Some("open" | "close"), _) => return Taken::Plain,
        _ => {
            let _ = remove(&path);
            return Taken::Request {
                token: None,
                action: Err(format!("the request file {REQUEST_FILE} is not a request")),
            };
        }
    };
    let _ = remove(&path);
    let rest = rest.unwrap_or_default();
    let token = rest.first().and_then(|token| Token::parse(token));
    let written = rest.get(1).and_then(|written| written.parse::<u64>().ok());
    let (Some(_), Some(written), 2) = (&token, written, rest.len()) else {
        return Taken::Request {
            token,
            action: Err(format!("the request file {REQUEST_FILE} is not a request")),
        };
    };
    if now.abs_diff(written) > REQUEST_MAX_AGE.as_secs() {
        return Taken::Outdated;
    }
    let action = match asked {
        Asked::Close => Ok(Action::Close),
        Asked::Open => seconds
            .and_then(|seconds| seconds.parse::<u64>().ok())
            .ok_or_else(|| {
                format!("the request file {REQUEST_FILE} does not hold a number of seconds")
            })
            .and_then(|seconds| {
                WindowDuration::from_seconds(seconds)
                    .map(Action::Open)
                    .map_err(|error| format!("the request file {REQUEST_FILE} is refused: {error}"))
            }),
    };
    Taken::Request { token, action }
}

/// The one line of a result file: the token of the request it answers (a hyphen when the
/// signal came without one), then what the node did.
fn result_text(token: Option<&Token>, result: &Result<Outcome, String>) -> String {
    let token = token.map_or(NO_TOKEN, |token| token.0.as_str());
    match result {
        Ok(Outcome::Opened {
            duration,
            replaced: false,
        }) => format!("{token} opened {}\n", duration.seconds()),
        Ok(Outcome::Opened {
            duration,
            replaced: true,
        }) => format!("{token} replaced {}\n", duration.seconds()),
        Ok(Outcome::Closed) => format!("{token} closed\n"),
        Ok(Outcome::NotOpen) => format!("{token} not-open\n"),
        // One line: an error text never spans several, and must not here.
        Err(reason) => format!("{token} error {}\n", reason.replace(['\n', '\r'], " ")),
    }
}

/// Reads the line of a result file: the token it carries, if any, and the outcome; `None`
/// when it is not one.
fn parse_result(text: &str) -> Option<(Option<Token>, Result<Outcome, String>)> {
    let line = text.lines().next()?.trim();
    let (token, line) = line.split_once(' ')?;
    let token = if token == NO_TOKEN {
        None
    } else {
        Some(Token::parse(token)?)
    };
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    let opened = |replaced| {
        let duration = WindowDuration::from_seconds(rest.trim().parse().ok()?).ok()?;
        Some(Ok(Outcome::Opened { duration, replaced }))
    };
    let result = match word {
        "opened" => opened(false),
        "replaced" => opened(true),
        "closed" if rest.is_empty() => Some(Ok(Outcome::Closed)),
        "not-open" if rest.is_empty() => Some(Ok(Outcome::NotOpen)),
        "error" => Some(Err(rest.to_owned())),
        _ => None,
    }?;
    Some((token, result))
}

/// Writes the result file: what the node did with the last request by signal, and the token
/// of that request if it had one.
pub(crate) fn write_result(
    state_dir: &Path,
    token: Option<&Token>,
    result: &Result<Outcome, String>,
) -> io::Result<()> {
    write_atomic(&state_dir.join(RESULT_FILE), &result_text(token, result))
}

/// Reads the result file for the request with `token`; `None` while there is no result, or
/// only that of another request or of a plain signal.
///
/// The service answers every signal, and the file holds the answer to the last one. An answer
/// to an earlier signal can still be on its way when the command asks, so the command only
/// ever takes the one that names its own request.
pub(crate) fn read_result(state_dir: &Path, token: &Token) -> Option<Result<Outcome, String>> {
    let (answered, result) = parse_result(&fs::read_to_string(state_dir.join(RESULT_FILE)).ok()?)?;
    (answered.as_ref() == Some(token)).then_some(result)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::path::PathBuf;

    use matter_rs_adapter_api::WindowDuration;

    use super::{
        Action, Asked, NotRunning, Outcome, PID_FILE, PidFile, ProcessId, REQUEST_FILE,
        REQUEST_MAX_AGE, RESULT_FILE, Taken, Token, parse_result, read_result, remove_request,
        request_text, result_text, running_service, start_time, stat_start_time, status_uids,
        take_request, trusted, unix_seconds, write_request, write_result,
    };

    /// A fresh directory for one test, removed when the value is dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "matter-rs-commissioning-{}-{name}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create the scratch directory");
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn seconds(seconds: u64) -> WindowDuration {
        WindowDuration::from_seconds(seconds).unwrap()
    }

    /// The command may run as root under a strict umask, while the service that has to read
    /// the file runs as another user: a file has the mode it was asked for, whatever the
    /// umask says. The umask belongs to the whole process, so the test runs once more in a
    /// process of its own, which a shell starts with the strict one.
    #[test]
    fn a_file_has_the_asked_mode_under_a_strict_umask() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::process::Command;

        const STRICT: &str = "MATTER_RS_TEST_STRICT_UMASK";
        let name = "a_file_has_the_asked_mode_under_a_strict_umask";
        if std::env::var_os(STRICT).is_none() {
            let module = module_path!();
            let module = module.split_once("::").map_or(module, |(_, path)| path);
            let output = Command::new("sh")
                .args(["-c", r#"umask 077; exec "$0" "$@""#])
                .arg(std::env::current_exe().expect("the test binary"))
                .args([&format!("{module}::{name}"), "--exact", "--nocapture"])
                .env(STRICT, "1")
                .output()
                .expect("the shell starts");
            let said = String::from_utf8_lossy(&output.stdout);
            print!("{said}{}", String::from_utf8_lossy(&output.stderr));
            assert!(output.status.success(), "{name} failed, see above");
            assert!(said.contains("1 passed"), "{name} did not run");
            return;
        }

        let scratch = Scratch::new("umask");
        let mode = |file: &str| {
            fs::metadata(scratch.0.join(file))
                .expect("the file")
                .permissions()
                .mode()
                & 0o7777
        };
        // The umask is in force: an ordinary file is closed to everybody else.
        fs::write(scratch.0.join("plain"), "").unwrap();
        assert_eq!(mode("plain"), 0o600);

        write_request(&scratch.0, Action::Close, &Token::new()).unwrap();
        assert_eq!(mode(REQUEST_FILE), 0o644);
        crate::fabrics::files::write_request(
            &scratch.0,
            crate::fabrics::files::Request::List,
            &Token::new(),
        )
        .unwrap();
        assert_eq!(mode(crate::fabrics::files::REQUEST_FILE), 0o644);
        // What the service answers about the fabrics stays for its own user and root.
        super::write_with_mode(
            &scratch.0.join(crate::fabrics::files::RESULT_FILE),
            "{}\n",
            0o600,
        )
        .unwrap();
        assert_eq!(mode(crate::fabrics::files::RESULT_FILE), 0o600);
    }

    /// The process id of the running service the PID file in `scratch` names.
    fn found(scratch: &Scratch) -> Result<u32, NotRunning> {
        running_service(&scratch.0).map(|service| service.pid)
    }

    fn names(scratch: &Scratch) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&scratch.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn request_file_round_trip() {
        let scratch = Scratch::new("request");
        let now = unix_seconds();
        // No file: the signal is a plain one.
        assert_eq!(take_request(&scratch.0, Asked::Open, now), Taken::Plain);
        assert_eq!(take_request(&scratch.0, Asked::Close, now), Taken::Plain);
        for (action, asked, other) in [
            (Action::Open(seconds(180)), Asked::Open, Asked::Close),
            (Action::Open(seconds(300)), Asked::Open, Asked::Close),
            (Action::Open(seconds(900)), Asked::Open, Asked::Close),
            (Action::Close, Asked::Close, Asked::Open),
        ] {
            let token = Token::new();
            write_request(&scratch.0, action, &token).unwrap();
            assert_eq!(names(&scratch), [REQUEST_FILE]);
            // The other signal is a plain one and leaves the request to the one it is for.
            assert_eq!(take_request(&scratch.0, other, now), Taken::Plain);
            assert_eq!(names(&scratch), [REQUEST_FILE]);
            assert_eq!(
                take_request(&scratch.0, asked, now),
                Taken::Request {
                    token: Some(token),
                    action: Ok(action),
                }
            );
            // Read once: the file is gone, and no temporary file stays behind.
            assert_eq!(names(&scratch), [] as [&str; 0]);
            assert_eq!(take_request(&scratch.0, asked, now), Taken::Plain);
        }
    }

    #[test]
    fn tokens_differ_and_are_read_back() {
        let first = Token::new();
        let second = Token::new();
        assert_ne!(first, second);
        assert_eq!(Token::parse(&first.0), Some(first));
        for text in ["", "-", "a b", "a\n", "tökén", &"a".repeat(65)] {
            assert_eq!(Token::parse(text), None, "{text:?}");
        }
        assert!(Token::parse(&"a".repeat(64)).is_some());
        assert!(Token::parse("by-hand").is_some());
    }

    /// The command removes the request the service never read, and only that one.
    #[test]
    fn a_request_is_only_removed_by_the_command_that_wrote_it() {
        let scratch = Scratch::new("remove-request");
        let (own, other) = (Token::new(), Token::new());
        for action in [Action::Open(seconds(300)), Action::Close] {
            write_request(&scratch.0, action, &other).unwrap();
            remove_request(&scratch.0, &own);
            assert_eq!(names(&scratch), [REQUEST_FILE]);
            remove_request(&scratch.0, &other);
            assert_eq!(names(&scratch), [] as [&str; 0]);
        }
        // Nothing there: fine.
        remove_request(&scratch.0, &own);
    }

    /// A command that was killed leaves its request behind. Once the command would have
    /// given up long ago, the file decides no signal any more.
    #[test]
    fn an_old_request_file_is_ignored_and_removed() {
        let scratch = Scratch::new("old-request");
        let token = Token(String::from("t1"));
        let limit = REQUEST_MAX_AGE.as_secs();
        for (action, asked) in [
            (Action::Open(seconds(300)), Asked::Open),
            (Action::Close, Asked::Close),
        ] {
            let request = || Taken::Request {
                token: Some(token.clone()),
                action: Ok(action),
            };
            let write = || {
                fs::write(
                    scratch.0.join(REQUEST_FILE),
                    request_text(action, &token, 1000),
                )
                .unwrap();
            };
            // Still good at the limit, and with a clock that went back a little.
            for now in [1000, 1000 + limit, 1000 - limit] {
                write();
                assert_eq!(take_request(&scratch.0, asked, now), request(), "{now}");
            }
            for now in [1000 + limit + 1, 1000 - limit - 1, 1_000_000, 0] {
                write();
                assert_eq!(take_request(&scratch.0, asked, now), Taken::Outdated);
                assert_eq!(names(&scratch), [] as [&str; 0]);
            }
        }
    }

    #[test]
    fn request_file_that_is_no_request_is_refused_and_removed() {
        let scratch = Scratch::new("bad-request");
        let now = 1000;
        let token = || Some(Token(String::from("t1")));
        for (text, asked, expected_token, expected) in [
            (
                "open 60 t1 1000\n",
                Asked::Open,
                token(),
                "is refused: a commissioning window stays open for 180 to 900 seconds, not 60",
            ),
            (
                "open 901 t1 1000",
                Asked::Open,
                token(),
                "180 to 900 seconds, not 901",
            ),
            ("open 0 t1 1000", Asked::Open, token(), "not 0"),
            (
                "open soon t1 1000",
                Asked::Open,
                token(),
                "does not hold a number of seconds",
            ),
            (
                "open -300 t1 1000",
                Asked::Open,
                token(),
                "does not hold a number of seconds",
            ),
            // No time, or more than a request has: the token is still the answer's.
            ("open 300 t1", Asked::Open, token(), "is not a request"),
            (
                "open 300 t1 1000 more",
                Asked::Open,
                token(),
                "is not a request",
            ),
            ("open 300 t1 then", Asked::Open, token(), "is not a request"),
            ("close t1", Asked::Close, token(), "is not a request"),
            (
                "close t1 1000 more",
                Asked::Close,
                token(),
                "is not a request",
            ),
            ("open 300", Asked::Open, None, "is not a request"),
            ("open", Asked::Open, None, "is not a request"),
            ("close", Asked::Close, None, "is not a request"),
            ("close - 1000", Asked::Close, None, "is not a request"),
            ("open 300 - 1000", Asked::Open, None, "is not a request"),
            // Neither word: whichever signal comes is refused.
            ("", Asked::Open, None, "is not a request"),
            ("", Asked::Close, None, "is not a request"),
            ("300\n", Asked::Open, None, "is not a request"),
            ("shut t1 1000\n", Asked::Close, None, "is not a request"),
            ("OPEN 300 t1 1000\n", Asked::Open, None, "is not a request"),
        ] {
            fs::write(scratch.0.join(REQUEST_FILE), text).unwrap();
            match take_request(&scratch.0, asked, now) {
                Taken::Request {
                    token,
                    action: Err(error),
                } => {
                    assert_eq!(token, expected_token, "{text:?}");
                    assert!(error.contains(expected), "{text:?}: {error}");
                }
                other => panic!("{text:?} was not refused: {other:?}"),
            }
            // It must not decide the next signal as well.
            assert_eq!(
                take_request(&scratch.0, asked, now),
                Taken::Plain,
                "{text:?}"
            );
        }
        // Not text at all.
        fs::write(scratch.0.join(REQUEST_FILE), [0xff, 0xfe, 0x00]).unwrap();
        assert!(matches!(
            take_request(&scratch.0, Asked::Close, now),
            Taken::Request {
                token: None,
                action: Err(_)
            }
        ));
        assert_eq!(names(&scratch), [] as [&str; 0]);
    }

    #[test]
    fn result_file_round_trip() {
        let scratch = Scratch::new("result");
        let (own, other) = (Token::new(), Token::new());
        assert_eq!(read_result(&scratch.0, &own), None);
        for result in [
            Ok(Outcome::Opened {
                duration: seconds(900),
                replaced: false,
            }),
            Ok(Outcome::Opened {
                duration: seconds(300),
                replaced: true,
            }),
            Ok(Outcome::Closed),
            Ok(Outcome::NotOpen),
            Err(String::from(
                "the commissioning window cannot be opened: engine error",
            )),
        ] {
            write_result(&scratch.0, Some(&own), &result).unwrap();
            assert_eq!(names(&scratch), [RESULT_FILE]);
            assert_eq!(read_result(&scratch.0, &own), Some(result.clone()));
            // It is the answer to that request and to no other ...
            assert_eq!(read_result(&scratch.0, &other), None);
            // ... and the answer to a plain signal is nobody's.
            write_result(&scratch.0, None, &result).unwrap();
            assert_eq!(read_result(&scratch.0, &own), None);
            let text = fs::read_to_string(scratch.0.join(RESULT_FILE)).unwrap();
            assert_eq!(parse_result(&text), Some((None, result)));
        }
    }

    #[test]
    fn result_lines_are_one_line_and_unknown_ones_are_no_result() {
        let token = Token(String::from("t1"));
        assert_eq!(
            result_text(Some(&token), &Err(String::from("first\nsecond\r\nthird"))),
            "t1 error first second  third\n"
        );
        assert_eq!(result_text(None, &Ok(Outcome::Closed)), "- closed\n");
        for text in [
            "",
            "\n",
            "closed",
            "opened 900",
            "t1",
            "t1 open 900",
            "t1 opened",
            "t1 opened 60",
            "t1 opened many",
            "t1 closed 3",
            "t1 not-open x",
            "t/1 closed",
        ] {
            assert_eq!(parse_result(text), None, "{text:?}");
        }
        assert_eq!(
            parse_result("t1 error"),
            Some((Some(token), Err(String::new())))
        );
    }

    #[test]
    fn pid_file_is_written_at_start_and_removed_at_a_clean_stop() {
        let scratch = Scratch::new("pid");
        assert_eq!(found(&scratch), Err(NotRunning::NoPidFile));
        // Leftovers of a run that was killed.
        fs::write(scratch.0.join(REQUEST_FILE), "300\n").unwrap();
        fs::write(scratch.0.join(RESULT_FILE), "closed\n").unwrap();

        let (pid_file, note) = PidFile::create(&scratch.0).unwrap();
        assert_eq!(note, None);
        assert_eq!(names(&scratch), [PID_FILE]);
        let service = running_service(&scratch.0).expect("this process runs");
        assert_eq!(service.pid, std::process::id());
        let text = fs::read_to_string(scratch.0.join(PID_FILE)).unwrap();
        assert_eq!(
            ProcessId::parse(&text),
            Some(ProcessId {
                pid: std::process::id(),
                started: start_time(std::process::id()),
            })
        );

        write_result(&scratch.0, None, &Ok(Outcome::Closed)).unwrap();
        drop(pid_file);
        assert_eq!(names(&scratch), [] as [&str; 0]);
        assert_eq!(found(&scratch), Err(NotRunning::NoPidFile));
    }

    #[test]
    fn stale_pid_file_is_detected() {
        let scratch = Scratch::new("stale");
        let path = scratch.0.join(PID_FILE);

        // A process that has ended: a child that was waited for, so its number is free.
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("run `true`");
        let gone = child.id();
        child.wait().expect("wait for `true`");
        // Its number may have been given to a new process meanwhile; a start time no process
        // has makes the file stale in that case as well.
        fs::write(&path, format!("{gone}\n1\n")).unwrap();
        assert_eq!(found(&scratch), Err(NotRunning::Stale(gone)));

        // A number no process can have.
        fs::write(&path, "2147483647\n").unwrap();
        assert_eq!(found(&scratch), Err(NotRunning::Stale(2_147_483_647)));
        fs::write(&path, "4294967295\n").unwrap();
        assert_eq!(found(&scratch), Err(NotRunning::Stale(u32::MAX)));

        // A live process with the number, but not the one that wrote the file: this test
        // process with another start time. Only where the system tells the start time.
        let own = std::process::id();
        if let Some(started) = start_time(own) {
            fs::write(&path, format!("{own}\n{}\n", started + 1)).unwrap();
            assert_eq!(found(&scratch), Err(NotRunning::Stale(own)));
            fs::write(&path, format!("{own}\n{started}\n")).unwrap();
            assert_eq!(found(&scratch), Ok(own));
        }
        // Without a start time on record the live process counts.
        fs::write(&path, format!("{own}\n")).unwrap();
        assert_eq!(found(&scratch), Ok(own));

        // A stale file is replaced by the next start, without a note.
        fs::write(&path, "2147483647\n").unwrap();
        let (_pid_file, note) = PidFile::create(&scratch.0).unwrap();
        assert_eq!(note, None);
        assert_eq!(found(&scratch), Ok(own));
    }

    #[test]
    fn a_pid_file_that_is_none_is_unreadable() {
        let scratch = Scratch::new("unreadable");
        for text in [
            "",
            "\n",
            "matter-rs",
            "0\n",
            "-5\n",
            "12 34\n",
            "12\nlater\n",
        ] {
            fs::write(scratch.0.join(PID_FILE), text).unwrap();
            assert!(
                matches!(found(&scratch), Err(NotRunning::Unreadable(_))),
                "{text:?}"
            );
        }
    }

    /// The PID file of a service that still runs is kept by a second process that stops: it
    /// only removes its own.
    #[test]
    fn a_stop_leaves_the_pid_file_of_another_process() {
        let scratch = Scratch::new("foreign");
        let (pid_file, _) = PidFile::create(&scratch.0).unwrap();
        fs::write(scratch.0.join(PID_FILE), "1\n").unwrap();
        drop(pid_file);
        assert_eq!(names(&scratch), [PID_FILE]);
    }

    /// The process a forged PID file can name with everything right but the user: process 1,
    /// with its real start time. `None`, with the reason on standard error, where the test
    /// cannot tell the difference: it runs as the user of process 1, or there is no `/proc`.
    pub(crate) fn forged_pid_file() -> Option<String> {
        let own = status_uids(&fs::read_to_string("/proc/self/status").ok()?)?;
        let first = status_uids(&fs::read_to_string("/proc/1/status").ok()?)?;
        if own == first {
            eprintln!("skipped: this test runs as the user of process 1");
            return None;
        }
        let Some(started) = start_time(1) else {
            eprintln!("skipped: /proc does not tell when process 1 started");
            return None;
        };
        Some(format!("1\n{started}\n"))
    }

    /// The owner of the state directory can write any process into the PID file, with its
    /// start time. A process of another user is refused all the same.
    #[test]
    fn a_pid_file_that_names_a_process_of_another_user_is_refused() {
        let scratch = Scratch::new("forged");
        let Some(forged) = forged_pid_file() else {
            if fs::read_to_string("/proc/self/status").is_err() {
                eprintln!("skipped: no /proc on this system");
            }
            return;
        };
        fs::write(scratch.0.join(PID_FILE), forged).unwrap();
        match found(&scratch) {
            Err(NotRunning::Refused(why)) => {
                assert!(
                    why.contains("it names process 1, which runs as user"),
                    "{why}"
                );
            }
            other => panic!("process 1 was not refused: {other:?}"),
        }
        // And without a start time, which a file may leave out.
        fs::write(scratch.0.join(PID_FILE), "1\n").unwrap();
        assert!(matches!(found(&scratch), Err(NotRunning::Refused(_))));
        // The start of a service on the directory makes no difference between that and a
        // stale file: it replaces the file.
        let (_pid_file, note) = PidFile::create(&scratch.0).unwrap();
        assert_eq!(note, None);
        assert_eq!(found(&scratch), Ok(std::process::id()));
    }

    #[test]
    fn a_process_is_trusted_when_all_its_user_ids_are_the_owner_of_the_file() {
        assert_eq!(trusted(7, 990, Some([990; 4]), 0), Ok(()));
        assert_eq!(trusted(7, 0, Some([0; 4]), 0), Ok(()));
        // Root's process named in the service user's file, whoever asks.
        for caller in [0, 990] {
            let why = trusted(7, 990, Some([0; 4]), caller).unwrap_err();
            assert!(why.contains("process 7, which runs as user 0"), "{why}");
            assert!(why.contains("belongs to user 990"), "{why}");
        }
        // One identity that differs is enough: a set-user-id program the owner started.
        for uids in [
            [990, 0, 0, 0],
            [990, 0, 990, 990],
            [990, 990, 0, 990],
            [990, 990, 990, 0],
            [0, 990, 990, 990],
        ] {
            let why = trusted(7, 990, Some(uids), 0).unwrap_err();
            assert!(why.contains("runs as user 0"), "{uids:?}: {why}");
        }
        // A system that does not tell: only the owner of the file itself may signal.
        assert_eq!(trusted(7, 990, None, 990), Ok(()));
        assert_eq!(trusted(7, 0, None, 0), Ok(()));
        let why = trusted(7, 990, None, 0).unwrap_err();
        assert!(
            why.contains("does not tell which user runs process 7"),
            "{why}"
        );
        assert!(why.contains("user 990"), "{why}");
        assert!(trusted(7, 0, None, 990).is_err());
    }

    #[test]
    fn user_ids_are_the_uid_line_of_the_status() {
        let status = "Name:\tmatter-rs\nUmask:\t0077\nState:\tS (sleeping)\nPid:\t77\n\
                      Uid:\t990\t991\t992\t993\nGid:\t5\t5\t5\t5\n";
        assert_eq!(status_uids(status), Some([990, 991, 992, 993]));
        // A command name is on the `Name:` line and cannot start another one.
        assert_eq!(
            status_uids("Name:\tUid: 0 0 0 0\nUid:\t1\t1\t1\t1\n"),
            Some([1; 4])
        );
        for text in [
            "",
            "Name:\tmatter-rs\n",
            "Uid:\n",
            "Uid:\t1\t1\t1\n",
            "Uid:\t1\t1\t1\t1\t1\n",
            "Uid:\t1\t1\t1\troot\n",
            "Uid:\t-1\t1\t1\t1\n",
        ] {
            assert_eq!(status_uids(text), None, "{text:?}");
        }
    }

    /// The service writes a regular file of its own. A link to a file of somebody else, or
    /// something that is no file, is not a PID file whatever it holds.
    #[test]
    fn a_pid_file_that_is_not_the_services_own_file_is_refused() {
        use std::os::unix::fs::MetadataExt as _;

        let scratch = Scratch::new("foreign-file");
        let path = scratch.0.join(PID_FILE);

        fs::create_dir(&path).unwrap();
        assert_eq!(
            found(&scratch),
            Err(NotRunning::Refused(String::from(
                "it is not a regular file"
            )))
        );
        fs::remove_dir(&path).unwrap();

        // A link to nothing is no PID file at all.
        std::os::unix::fs::symlink(scratch.0.join("nothing"), &path).unwrap();
        assert_eq!(found(&scratch), Err(NotRunning::NoPidFile));
        fs::remove_file(&path).unwrap();

        // A link to the test's own file is the test's own file.
        fs::write(
            scratch.0.join("elsewhere"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        std::os::unix::fs::symlink(scratch.0.join("elsewhere"), &path).unwrap();
        assert_eq!(found(&scratch), Ok(std::process::id()));
        fs::remove_file(&path).unwrap();

        // A link to a file of another user: any file that is always there and never the
        // test's.
        let own = fs::metadata(&scratch.0).unwrap().uid();
        let Some(foreign) = ["/etc/passwd", "/etc/hosts", "/bin/sh"]
            .into_iter()
            .find(|path| fs::metadata(path).is_ok_and(|file| file.is_file() && file.uid() != own))
        else {
            eprintln!("skipped: no file of another user to link to");
            return;
        };
        std::os::unix::fs::symlink(foreign, &path).unwrap();
        match found(&scratch) {
            Err(NotRunning::Refused(why)) => {
                assert!(why.contains("but the state directory to user"), "{why}");
            }
            other => panic!("a link to {foreign} was not refused: {other:?}"),
        }
    }

    /// The command may run as root in a directory another user writes. A link left at the
    /// name of the temporary file must not make it write into the file the link points to.
    #[test]
    fn a_write_does_not_follow_a_link_at_its_temporary_name() {
        let scratch = Scratch::new("link");
        let victim = scratch.0.join("victim");
        fs::write(&victim, "untouched").unwrap();
        let temporary = scratch
            .0
            .join(format!("{REQUEST_FILE}.{}.tmp", std::process::id()));
        std::os::unix::fs::symlink(&victim, &temporary).unwrap();

        let token = Token::new();
        write_request(&scratch.0, Action::Open(seconds(300)), &token).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        assert_eq!(
            take_request(&scratch.0, Asked::Open, unix_seconds()),
            Taken::Request {
                token: Some(token),
                action: Ok(Action::Open(seconds(300))),
            }
        );
        assert_eq!(names(&scratch), ["victim"]);
    }

    #[test]
    fn start_time_is_field_22_whatever_the_command_is_called() {
        let fields = "S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 4242 20 21";
        assert_eq!(
            stat_start_time(&format!("77 (matter-rs) {fields}")),
            Some(4242)
        );
        assert_eq!(
            stat_start_time(&format!("77 (a (b) c) d) {fields}")),
            Some(4242)
        );
        assert_eq!(stat_start_time("77 (matter-rs) S 1 2"), None);
        assert_eq!(stat_start_time("nothing"), None);
        assert_eq!(stat_start_time(""), None);
    }
}
