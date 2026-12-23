//! The three small files in the state directory through which `matter-rs commissioning` and
//! the running service find and understand each other (Unix).
//!
//! | File | Written by | Content |
//! |---|---|---|
//! | `matter-rs.pid` | the service, at start; removed at a clean stop | the process id, and on Linux the start time of the process |
//! | `commissioning.request` | the command, before `SIGUSR1` | the seconds the window is to stay open |
//! | `commissioning.result` | the service, after `SIGUSR1` or `SIGUSR2` | what the node did, one line |
//!
//! The service removes the request file when it reads it; without one, `SIGUSR1` opens for the
//! default duration, which is what a plain `systemctl kill -s USR1` does. The result file
//! holds the outcome of the last request by signal until the next one or the service's stop.
//!
//! Every file is written to a temporary name and renamed, so a reader never sees half of one.
//! The names contain a dot, which no file of the engine's storage in the same directory does.
//! None of them ever holds a secret.
//!
//! A PID file can outlive its process (a crash, a kill), and the number can be given to
//! another process later. A signal to that process would end it, so the file also carries the
//! start time of the service's process where the system tells it (Linux, from `/proc`), and
//! [`running_service`] only names a process that is alive and started at that time.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use matter_rs_adapter_api::WindowDuration;

use super::Outcome;

/// The file with the process id of the running service.
pub(crate) const PID_FILE: &str = "matter-rs.pid";
/// The file with the duration `matter-rs commissioning open` asks for.
pub(crate) const REQUEST_FILE: &str = "commissioning.request";
/// The file with the outcome of the last request by signal.
pub(crate) const RESULT_FILE: &str = "commissioning.result";

/// Writes `text` to `path` through a temporary file next to it. The file is readable by
/// everybody who can enter the directory: the command may run as root while the service runs
/// as its own user, and each has to read what the other wrote.
fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    let written = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o644)
        .open(&temporary)
        .and_then(|mut file| {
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
fn remove(path: &Path) -> io::Result<()> {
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
        let note = match running_service(state_dir) {
            Ok(other) if other.pid != std::process::id() => Some(format!(
                "the PID file names process {}, which is running: is another matter-rs using \
                 this state directory?",
                other.pid
            )),
            _ => None,
        };
        let _ = remove(&state_dir.join(REQUEST_FILE));
        let _ = remove(&state_dir.join(RESULT_FILE));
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
            let _ = remove(&self.state_dir.join(REQUEST_FILE));
            let _ = remove(&self.state_dir.join(RESULT_FILE));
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
}

/// The running service whose PID file is in `state_dir`.
///
/// # Errors
///
/// [`NotRunning`] when there is no PID file, or the process it names is not the service that
/// wrote it any more.
pub(crate) fn running_service(state_dir: &Path) -> Result<ProcessId, NotRunning> {
    let path = state_dir.join(PID_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(NotRunning::NoPidFile);
        }
        Err(error) => return Err(NotRunning::Unreadable(error.to_string())),
    };
    let process = ProcessId::parse(&text)
        .ok_or_else(|| NotRunning::Unreadable(String::from("it does not hold a process id")))?;
    if is_alive(process) {
        Ok(process)
    } else {
        Err(NotRunning::Stale(process.pid))
    }
}

/// Whether `process` exists and is the process the PID file was written by: its start time is
/// the recorded one, where one was recorded and the system tells it.
fn is_alive(process: ProcessId) -> bool {
    let Some(pid) = i32::try_from(process.pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    // The null signal: only the checks of a signal, nothing is sent. A process that exists
    // but belongs to somebody else answers with a permission error.
    let exists = match rustix::process::test_kill_process(pid) {
        Ok(()) => true,
        Err(error) => error == rustix::io::Errno::PERM,
    };
    exists
        && match (process.started, start_time(process.pid)) {
            (Some(recorded), Some(now)) => recorded == now,
            _ => true,
        }
}

/// Writes the request file: the duration `SIGUSR1` is to open the window for.
pub(crate) fn write_request(state_dir: &Path, duration: WindowDuration) -> io::Result<()> {
    write_atomic(
        &state_dir.join(REQUEST_FILE),
        &format!("{}\n", duration.seconds()),
    )
}

/// Removes the request file, if there is one.
pub(crate) fn remove_request(state_dir: &Path) {
    let _ = remove(&state_dir.join(REQUEST_FILE));
}

/// Reads and removes the request file: the duration it asks for, `None` when there is no
/// file.
///
/// # Errors
///
/// The reason when the file is there but does not hold a duration a window can have; the file
/// is removed all the same, so that it does not decide the next request too.
pub(crate) fn take_request(state_dir: &Path) -> Result<Option<WindowDuration>, String> {
    let path = state_dir.join(REQUEST_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            let _ = remove(&path);
            return Err(format!(
                "the request file {REQUEST_FILE} cannot be read: {error}"
            ));
        }
    };
    let _ = remove(&path);
    let seconds = text.trim();
    seconds
        .parse::<u64>()
        .map_err(|_| format!("the request file {REQUEST_FILE} does not hold a number of seconds"))
        .and_then(|seconds| {
            WindowDuration::from_seconds(seconds)
                .map_err(|error| format!("the request file {REQUEST_FILE} is refused: {error}"))
        })
        .map(Some)
}

/// The one line of a result file.
fn result_text(result: &Result<Outcome, String>) -> String {
    match result {
        Ok(Outcome::Opened {
            duration,
            replaced: false,
        }) => format!("opened {}\n", duration.seconds()),
        Ok(Outcome::Opened {
            duration,
            replaced: true,
        }) => format!("replaced {}\n", duration.seconds()),
        Ok(Outcome::Closed) => String::from("closed\n"),
        Ok(Outcome::NotOpen) => String::from("not-open\n"),
        // One line: an error text never spans several, and must not here.
        Err(reason) => format!("error {}\n", reason.replace(['\n', '\r'], " ")),
    }
}

/// Reads the line of a result file; `None` when it is not one.
fn parse_result(text: &str) -> Option<Result<Outcome, String>> {
    let line = text.lines().next()?.trim();
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    let opened = |replaced| {
        let duration = WindowDuration::from_seconds(rest.trim().parse().ok()?).ok()?;
        Some(Ok(Outcome::Opened { duration, replaced }))
    };
    match word {
        "opened" => opened(false),
        "replaced" => opened(true),
        "closed" if rest.is_empty() => Some(Ok(Outcome::Closed)),
        "not-open" if rest.is_empty() => Some(Ok(Outcome::NotOpen)),
        "error" => Some(Err(rest.to_owned())),
        _ => None,
    }
}

/// Writes the result file: what the node did with the last request by signal.
pub(crate) fn write_result(state_dir: &Path, result: &Result<Outcome, String>) -> io::Result<()> {
    write_atomic(&state_dir.join(RESULT_FILE), &result_text(result))
}

/// Removes the result file, if there is one.
///
/// # Errors
///
/// The system's error when the file is there and cannot be removed.
pub(crate) fn remove_result(state_dir: &Path) -> io::Result<()> {
    remove(&state_dir.join(RESULT_FILE))
}

/// Reads the result file; `None` while there is none (or none that is complete).
pub(crate) fn read_result(state_dir: &Path) -> Option<Result<Outcome, String>> {
    parse_result(&fs::read_to_string(state_dir.join(RESULT_FILE)).ok()?)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use matter_rs_adapter_api::WindowDuration;

    use super::{
        NotRunning, Outcome, PID_FILE, PidFile, ProcessId, REQUEST_FILE, RESULT_FILE, parse_result,
        read_result, remove_request, remove_result, result_text, running_service, start_time,
        stat_start_time, take_request, write_request, write_result,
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
        // No file: the default is the caller's.
        assert_eq!(take_request(&scratch.0), Ok(None));
        for duration in [180, 300, 900] {
            write_request(&scratch.0, seconds(duration)).unwrap();
            assert_eq!(names(&scratch), [REQUEST_FILE]);
            assert_eq!(take_request(&scratch.0), Ok(Some(seconds(duration))));
            // Read once: the file is gone, and no temporary file stays behind.
            assert_eq!(names(&scratch), [] as [&str; 0]);
            assert_eq!(take_request(&scratch.0), Ok(None));
        }
        write_request(&scratch.0, seconds(300)).unwrap();
        remove_request(&scratch.0);
        assert_eq!(take_request(&scratch.0), Ok(None));
    }

    #[test]
    fn request_file_with_a_bad_duration_is_refused_and_removed() {
        let scratch = Scratch::new("bad-request");
        for (text, expected) in [
            (
                "60\n",
                "is refused: a commissioning window stays open for 180 to 900 seconds, not 60",
            ),
            ("901", "180 to 900 seconds, not 901"),
            ("0", "not 0"),
            ("", "does not hold a number of seconds"),
            ("soon\n", "does not hold a number of seconds"),
            ("-300", "does not hold a number of seconds"),
            ("300 400", "does not hold a number of seconds"),
        ] {
            fs::write(scratch.0.join(REQUEST_FILE), text).unwrap();
            let error = take_request(&scratch.0).unwrap_err();
            assert!(error.contains(expected), "{text:?}: {error}");
            // It must not decide the next signal as well.
            assert_eq!(take_request(&scratch.0), Ok(None), "{text:?}");
        }
    }

    #[test]
    fn result_file_round_trip() {
        let scratch = Scratch::new("result");
        assert_eq!(read_result(&scratch.0), None);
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
            write_result(&scratch.0, &result).unwrap();
            assert_eq!(names(&scratch), [RESULT_FILE]);
            assert_eq!(read_result(&scratch.0), Some(result));
        }
        remove_result(&scratch.0).unwrap();
        assert_eq!(read_result(&scratch.0), None);
        // Removing what is not there is fine.
        remove_result(&scratch.0).unwrap();
    }

    #[test]
    fn result_lines_are_one_line_and_unknown_ones_are_no_result() {
        assert_eq!(
            result_text(&Err(String::from("first\nsecond\r\nthird"))),
            "error first second  third\n"
        );
        for text in [
            "",
            "\n",
            "open 900",
            "opened",
            "opened 60",
            "opened many",
            "closed 3",
            "not-open x",
        ] {
            assert_eq!(parse_result(text), None, "{text:?}");
        }
        assert_eq!(parse_result("error"), Some(Err(String::new())));
    }

    #[test]
    fn pid_file_is_written_at_start_and_removed_at_a_clean_stop() {
        let scratch = Scratch::new("pid");
        assert_eq!(running_service(&scratch.0), Err(NotRunning::NoPidFile));
        // Leftovers of a run that was killed.
        fs::write(scratch.0.join(REQUEST_FILE), "300\n").unwrap();
        fs::write(scratch.0.join(RESULT_FILE), "closed\n").unwrap();

        let (pid_file, note) = PidFile::create(&scratch.0).unwrap();
        assert_eq!(note, None);
        assert_eq!(names(&scratch), [PID_FILE]);
        let service = running_service(&scratch.0).expect("this process runs");
        assert_eq!(service.pid, std::process::id());
        assert_eq!(service.started, start_time(std::process::id()));
        let text = fs::read_to_string(scratch.0.join(PID_FILE)).unwrap();
        assert_eq!(ProcessId::parse(&text), Some(service));

        write_result(&scratch.0, &Ok(Outcome::Closed)).unwrap();
        drop(pid_file);
        assert_eq!(names(&scratch), [] as [&str; 0]);
        assert_eq!(running_service(&scratch.0), Err(NotRunning::NoPidFile));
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
        assert_eq!(running_service(&scratch.0), Err(NotRunning::Stale(gone)));

        // A number no process can have.
        fs::write(&path, "2147483647\n").unwrap();
        assert_eq!(
            running_service(&scratch.0),
            Err(NotRunning::Stale(2_147_483_647))
        );
        fs::write(&path, "4294967295\n").unwrap();
        assert_eq!(
            running_service(&scratch.0),
            Err(NotRunning::Stale(u32::MAX))
        );

        // A live process with the number, but not the one that wrote the file: this test
        // process with another start time. Only where the system tells the start time.
        let own = std::process::id();
        if let Some(started) = start_time(own) {
            fs::write(&path, format!("{own}\n{}\n", started + 1)).unwrap();
            assert_eq!(running_service(&scratch.0), Err(NotRunning::Stale(own)));
            fs::write(&path, format!("{own}\n{started}\n")).unwrap();
            assert_eq!(running_service(&scratch.0).map(|p| p.pid), Ok(own));
        }
        // Without a start time on record the live process counts.
        fs::write(&path, format!("{own}\n")).unwrap();
        assert_eq!(running_service(&scratch.0).map(|p| p.pid), Ok(own));

        // A stale file is replaced by the next start, without a note.
        fs::write(&path, "2147483647\n").unwrap();
        let (_pid_file, note) = PidFile::create(&scratch.0).unwrap();
        assert_eq!(note, None);
        assert_eq!(running_service(&scratch.0).map(|p| p.pid), Ok(own));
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
                matches!(running_service(&scratch.0), Err(NotRunning::Unreadable(_))),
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
