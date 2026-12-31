//! `matter-rs commissioning open|close`: asks the running service to open or close its
//! commissioning window (Unix).
//!
//! The command finds the service through the PID file in the state directory, leaves what it
//! asks for in the request file with a token of its own, sends `SIGUSR1` (open) or `SIGUSR2`
//! (close) and waits for the result that carries its token, in which the service says what
//! the node did. It prints that and
//! nothing else: the window uses the setup code of the bridge, which `matter-rs pairing-info`
//! shows and this command never touches.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use matter_rs_config::{Error, load};
use rustix::process::Signal;

use super::files::{self, NotRunning, Token};
use super::{Action, Outcome};
use crate::identity::ServiceEnvironment;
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
                     pairing-info` prints it, unless the bridge has only a passcode verifier"
                );
            }
            ExitCode::SUCCESS
        }
        Err(message) => fail(&message),
    }
}

/// The state directory of the configuration file.
pub(crate) fn configured_state_dir(config: Option<PathBuf>) -> Result<PathBuf, String> {
    let path = config_path(config)?;
    match load(&path, &ServiceEnvironment) {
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

/// The service whose PID file is in `state_dir`.
///
/// # Errors
///
/// A message for the operator when none runs on the directory or its file is not trusted.
pub(crate) fn find_service(state_dir: &Path) -> Result<files::Service, String> {
    files::running_service(state_dir).map_err(|reason| {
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
    })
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
    let service = find_service(state_dir)?;

    // The service answers every signal into the same file, plain ones included, and the
    // answer to an earlier one may be written at any moment. The token says which answer is
    // this request's: only the result that carries it is taken, whatever else is or comes
    // to be in the file meanwhile.
    let token = Token::new();
    files::write_request(state_dir, action, &token).map_err(|error| {
        format!(
            "cannot write {} in {}: {error}; run the command as root or as the user of the \
             service",
            files::REQUEST_FILE,
            state_dir.display()
        )
    })?;
    let (signal, name) = match action {
        Action::Open(_) => (Signal::USR1, "SIGUSR1"),
        Action::Close => (Signal::USR2, "SIGUSR2"),
    };
    if let Err(error) = service.signal(signal) {
        files::remove_request(state_dir, &token);
        return Err(format!(
            "cannot send {name} to the service (process {}): {error}; run the command as root \
             or as the user of the service",
            service.pid
        ));
    }

    let deadline = Instant::now() + timeout;
    loop {
        if let Some(result) = files::read_result(state_dir, &token) {
            return result;
        }
        if Instant::now() >= deadline {
            // A request the service never read must not decide a later signal.
            files::remove_request(state_dir, &token);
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
    use std::path::{Path, PathBuf};
    use std::thread;
    use std::time::{Duration, Instant};

    use matter_rs_adapter_api::WindowDuration;

    use super::super::files::{PID_FILE, REQUEST_FILE, RESULT_FILE};
    use super::{Action, Outcome, POLL, request};

    fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "matter-rs-commissioning-cli-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create the scratch directory");
        path
    }

    /// A process of this user that stands where the service would: the command's signal
    /// ends it, and the test writes the answers itself.
    struct StandIn(std::process::Child);

    impl StandIn {
        fn start(directory: &Path) -> Self {
            let child = std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .expect("run `sleep`");
            fs::write(directory.join(PID_FILE), format!("{}\n", child.id())).unwrap();
            Self(child)
        }
    }

    impl Drop for StandIn {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The token of the request file, once the command has written it.
    fn token_of_the_request(directory: &Path, position: usize) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = fs::read_to_string(directory.join(REQUEST_FILE)).unwrap_or_default();
            if let Some(token) = text.split_ascii_whitespace().nth(position) {
                return token.to_owned();
            }
            assert!(Instant::now() < deadline, "the command wrote no request");
            thread::sleep(POLL);
        }
    }

    /// The service answers every signal into the one result file, and the answer to an
    /// earlier signal can be written while a command waits for its own. Whatever is in the
    /// file, the command takes the answer with its token and no other.
    #[test]
    fn only_the_answer_to_its_own_request_is_taken() {
        let directory = scratch("correlation");
        let _service = StandIn::start(&directory);
        // The answer to a plain signal is there before the command starts ...
        fs::write(directory.join(RESULT_FILE), "- opened 900\n").unwrap();
        let waiting = thread::spawn({
            let directory = directory.clone();
            move || {
                let action = Action::open(300).unwrap();
                request(&directory, action, Duration::from_secs(10))
            }
        });
        let token = token_of_the_request(&directory, 2);
        // ... and answers to other requests arrive while it waits.
        for foreign in [
            String::from("- opened 900\n"),
            String::from("- replaced 900\n"),
            String::from("another-command opened 900\n"),
            format!("{token}0 replaced 900\n"),
            String::from("- error the commissioning window cannot be opened\n"),
        ] {
            fs::write(directory.join(RESULT_FILE), &foreign).unwrap();
            thread::sleep(POLL * 4);
            assert!(
                !waiting.is_finished(),
                "{foreign:?} was taken as the answer"
            );
        }
        fs::write(
            directory.join(RESULT_FILE),
            format!("{token} replaced 300\n"),
        )
        .unwrap();
        assert_eq!(
            waiting.join().unwrap(),
            Ok(Outcome::Opened {
                duration: WindowDuration::from_seconds(300).unwrap(),
                replaced: true,
            })
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// Without an answer of its own the command gives up, takes its request back and leaves
    /// the answers of others where they are.
    #[test]
    fn answers_to_other_requests_do_not_end_the_wait() {
        let directory = scratch("no-answer");
        for (action, name, foreign) in [
            (Action::Close, "SIGUSR2", "- closed\n"),
            (Action::Close, "SIGUSR2", "another-command not-open\n"),
            (
                Action::Open(WindowDuration::DEFAULT),
                "SIGUSR1",
                "another-command opened 900\n",
            ),
        ] {
            let _service = StandIn::start(&directory);
            fs::write(directory.join(RESULT_FILE), foreign).unwrap();
            let error = request(&directory, action, POLL * 6).unwrap_err();
            assert!(error.contains(name), "{error}");
            assert!(error.contains("did not answer"), "{error}");
            assert!(!directory.join(REQUEST_FILE).exists());
            assert_eq!(
                fs::read_to_string(directory.join(RESULT_FILE)).unwrap(),
                foreign
            );
        }
        let _ = fs::remove_dir_all(&directory);
    }

    /// `close` asks with a request of its own as well, so its answer is told apart too.
    #[test]
    fn close_is_answered_by_token() {
        let directory = scratch("close");
        let _service = StandIn::start(&directory);
        let waiting = thread::spawn({
            let directory = directory.clone();
            move || request(&directory, Action::Close, Duration::from_secs(10))
        });
        let token = token_of_the_request(&directory, 1);
        assert!(
            fs::read_to_string(directory.join(REQUEST_FILE))
                .unwrap()
                .starts_with("close ")
        );
        fs::write(directory.join(RESULT_FILE), "- closed\n").unwrap();
        thread::sleep(POLL * 4);
        assert!(!waiting.is_finished());
        fs::write(directory.join(RESULT_FILE), format!("{token} not-open\n")).unwrap();
        assert_eq!(waiting.join().unwrap(), Ok(Outcome::NotOpen));
        let _ = fs::remove_dir_all(&directory);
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
