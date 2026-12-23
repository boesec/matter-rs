//! `matter-rs commissioning open|close`: asks the running service to open or close its
//! commissioning window (Unix).
//!
//! The command finds the service through the PID file in the state directory, leaves the
//! duration for `open` in the request file, sends `SIGUSR1` (open) or `SIGUSR2` (close) and
//! waits for the result file, in which the service says what the node did. It prints that and
//! nothing else: the window uses the setup code of the bridge, which `matter-rs pairing-info`
//! shows and this command never touches.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use matter_rs_config::{Error, SystemEnvironment, load};
use rustix::process::Signal;

use super::files::{self, NotRunning};
use super::{Action, Outcome};
use crate::{config_path, error_chain, fail};

/// How long the command waits for the service's answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
/// How often it looks for the answer.
const POLL: Duration = Duration::from_millis(25);

/// Runs the command; the exit code is 0 when the service did what was asked (also when there
/// was no window to close) and 1 otherwise.
pub(crate) fn run(config: Option<PathBuf>, state_dir: Option<PathBuf>, action: Action) -> ExitCode {
    let state_dir = match state_dir.map_or_else(|| configured_state_dir(config), Ok) {
        Ok(state_dir) => state_dir,
        Err(message) => return fail(&message),
    };
    match request(&state_dir, action, ANSWER_TIMEOUT) {
        Ok(outcome) => {
            println!("{outcome}");
            if matches!(outcome, Outcome::Opened { .. }) {
                println!(
                    "a controller joins with the setup code of the bridge; `matter-rs \
                     pairing-info` prints it"
                );
            }
            ExitCode::SUCCESS
        }
        Err(message) => fail(&message),
    }
}

/// The state directory of the configuration file.
fn configured_state_dir(config: Option<PathBuf>) -> Result<PathBuf, String> {
    let path = config_path(config)?;
    match load(&path, &SystemEnvironment) {
        Ok(loaded) => Ok(loaded.config.state.dir),
        Err(Error::Invalid(report)) => {
            eprint!("{report}");
            Err(format!(
                "{} is not valid; `--state-dir` names the state directory of the running \
                 service without the configuration",
                path.display()
            ))
        }
        Err(error) => Err(error_chain(&error)),
    }
}

/// Asks the service whose PID file is in `state_dir` for `action` and waits up to `timeout`
/// for what it did.
///
/// # Errors
///
/// A message for the operator when no service runs on the directory, it cannot be signalled,
/// it does not answer in time, or the node refused.
pub(crate) fn request(
    state_dir: &Path,
    action: Action,
    timeout: Duration,
) -> Result<Outcome, String> {
    let service = files::running_service(state_dir).map_err(|reason| {
        let directory = state_dir.display();
        match reason {
            NotRunning::NoPidFile => format!(
                "no matter-rs service runs on the state directory {directory}: it has no \
                 {}. Start the service, or name its state directory with `--state-dir`",
                files::PID_FILE
            ),
            NotRunning::Unreadable(why) => {
                format!("{} in {directory} cannot be used: {why}", files::PID_FILE)
            }
            NotRunning::Refused(why) => format!(
                "{} in {directory} is not trusted: {why}. No signal was sent",
                files::PID_FILE
            ),
            NotRunning::Stale(pid) => format!(
                "no matter-rs service runs on the state directory {directory}: its {} is \
                 stale, process {pid} is not the service any more",
                files::PID_FILE
            ),
        }
    })?;

    // An answer of an earlier request must not be taken for this one's.
    files::remove_result(state_dir).map_err(|error| {
        format!(
            "cannot remove {} in {}: {error}; run the command as root or as the user of the \
             service",
            files::RESULT_FILE,
            state_dir.display()
        )
    })?;
    let (signal, name) = match action {
        Action::Open(duration) => {
            files::write_request(state_dir, duration).map_err(|error| {
                format!(
                    "cannot write {} in {}: {error}; run the command as root or as the user \
                     of the service",
                    files::REQUEST_FILE,
                    state_dir.display()
                )
            })?;
            (Signal::USR1, "SIGUSR1")
        }
        Action::Close => (Signal::USR2, "SIGUSR2"),
    };
    if let Err(error) = service.signal(signal) {
        files::remove_request(state_dir);
        return Err(format!(
            "cannot send {name} to the service (process {}): {error}; run the command as root \
             or as the user of the service",
            service.pid
        ));
    }

    let deadline = Instant::now() + timeout;
    loop {
        if let Some(result) = files::read_result(state_dir) {
            let _ = files::remove_result(state_dir);
            return result;
        }
        if Instant::now() >= deadline {
            // A request the service never read must not decide a later signal.
            files::remove_request(state_dir);
            return Err(format!(
                "{name} was sent to the service (process {}), but it did not answer within \
                 {} seconds; its log says what happened",
                service.pid,
                timeout.as_secs()
            ));
        }
        thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::Duration;

    use matter_rs_adapter_api::WindowDuration;

    use super::super::files::{PID_FILE, REQUEST_FILE, RESULT_FILE};
    use super::{Action, request};

    fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "matter-rs-commissioning-cli-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create the scratch directory");
        path
    }

    #[test]
    fn without_a_service_nothing_is_sent_or_left_behind() {
        let directory = scratch("no-service");
        let error = request(&directory, Action::Close, Duration::ZERO).unwrap_err();
        assert!(error.contains("no matter-rs service runs"), "{error}");
        assert!(error.contains("it has no matter-rs.pid"), "{error}");
        assert!(error.contains("--state-dir"), "{error}");

        // A stale PID file: the process it names gets no signal and no request is written.
        fs::write(directory.join(PID_FILE), "2147483647\n").unwrap();
        let action = Action::Open(WindowDuration::DEFAULT);
        let error = request(&directory, action, Duration::ZERO).unwrap_err();
        assert!(error.contains("is stale"), "{error}");
        assert!(error.contains("process 2147483647"), "{error}");
        assert!(!directory.join(REQUEST_FILE).exists());
        assert!(!directory.join(RESULT_FILE).exists());

        // A forged one: a live process of another user, with its real start time. It is
        // refused before anything is written or sent.
        if let Some(forged) = super::super::files::tests::forged_pid_file() {
            fs::write(directory.join(PID_FILE), forged).unwrap();
            for action in [Action::Open(WindowDuration::DEFAULT), Action::Close] {
                let error = request(&directory, action, Duration::ZERO).unwrap_err();
                assert!(error.contains("matter-rs.pid in"), "{error}");
                assert!(
                    error.contains("is not trusted: it names process 1"),
                    "{error}"
                );
                assert!(error.contains("No signal was sent"), "{error}");
                assert!(!directory.join(REQUEST_FILE).exists());
                assert!(!directory.join(RESULT_FILE).exists());
            }
        }

        fs::write(directory.join(PID_FILE), "not a number\n").unwrap();
        let error = request(&directory, Action::Close, Duration::ZERO).unwrap_err();
        assert!(error.contains("cannot be used"), "{error}");
        let _ = fs::remove_dir_all(&directory);
    }
}
