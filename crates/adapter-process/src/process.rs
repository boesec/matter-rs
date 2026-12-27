//! Starting the program and ending it for certain.

use std::process::Stdio;

use tokio::process::{Child, Command};

use crate::config::Config;

/// Starts the program of `config`: directly, without a shell, with the three standard streams
/// as pipes, with the variables of `config` as its whole environment and, on Unix, as the
/// leader of a process group of its own.
///
/// The group is what lets the service end the program together with everything the program
/// started, and it keeps a Ctrl-C in the terminal of a foreground service away from the
/// program: the service asks it to stop itself.
pub(crate) fn spawn(config: &Config) -> std::io::Result<Child> {
    let mut command = Command::new(&config.command);
    command.args(&config.args).env_clear();
    // Windows programs do not start without it; it names the Windows directory and is no
    // secret.
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    for (name, value) in &config.env {
        if let Some(value) = value.plain() {
            command.env(name, value.expose());
        }
    }
    if let Some(directory) = &config.cwd {
        command.current_dir(directory);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // The last resort when the adapter's task is dropped without a word.
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    command.spawn()
}

/// Ends the program and everything it started when it is dropped, and before that on request.
pub(crate) struct Guard {
    #[cfg(unix)]
    group: Option<rustix::process::Pid>,
}

impl Guard {
    /// The guard of a program that was just started.
    pub(crate) fn new(child: &Child) -> Self {
        #[cfg(not(unix))]
        let _ = child;
        Self {
            #[cfg(unix)]
            group: child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .and_then(rustix::process::Pid::from_raw),
        }
    }

    /// Ends the process group of the program at once (`SIGKILL`). On other systems than Unix
    /// the program itself is ended.
    ///
    /// The group is named by the number of the program's process. After a program that ended
    /// on its own has been waited for, that number could in theory belong to a new group; the
    /// system hands numbers out in a circle of millions, and the call follows the wait at
    /// once.
    pub(crate) fn end(&mut self, child: &mut Child) {
        #[cfg(unix)]
        if let Some(group) = self.group.take() {
            // No such group: everything has ended already.
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        // Ended already, or ending: both are fine.
        let _ = child.start_kill();
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self.group.take() {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }
}

/// The file descriptors of the service, besides the three standard streams, that a program it
/// starts would inherit: those not marked close-on-exec. Everything the service opens itself
/// is marked; what is listed here was handed to the service by whoever started it.
///
/// Read from `/proc`, so Linux only; empty elsewhere and where `/proc` cannot be read.
pub(crate) fn inheritable_descriptors() -> Vec<u32> {
    #[cfg(target_os = "linux")]
    {
        /// `O_CLOEXEC` as `/proc/<pid>/fdinfo/<fd>` shows it in `flags`, in octal.
        const CLOSE_ON_EXEC: u64 = 0o2_000_000;
        let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
            return Vec::new();
        };
        let mut found: Vec<u32> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .filter(|descriptor| *descriptor > 2)
            .filter(|descriptor| {
                // A descriptor that is gone by now (the one of this listing) is not inherited.
                std::fs::read_to_string(format!("/proc/self/fdinfo/{descriptor}"))
                    .ok()
                    .and_then(|info| {
                        let flags = info.lines().find_map(|line| line.strip_prefix("flags:"))?;
                        u64::from_str_radix(flags.trim(), 8).ok()
                    })
                    .is_some_and(|flags| flags & CLOSE_ON_EXEC == 0)
            })
            .collect();
        found.sort_unstable();
        found
    }
    #[cfg(not(target_os = "linux"))]
    Vec::new()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::fd::AsRawFd;

    use super::inheritable_descriptors;

    /// A file the service opens itself is not inherited by a program; one that lost its
    /// close-on-exec mark, as a descriptor handed in by a launcher has none, is found.
    #[test]
    fn descriptors_a_program_would_inherit_are_found() {
        let file = std::fs::File::open("/dev/null").unwrap();
        let number = u32::try_from(file.as_raw_fd()).unwrap();
        assert!(!inheritable_descriptors().contains(&number));
        rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::empty()).unwrap();
        assert!(inheritable_descriptors().contains(&number));
        rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::CLOEXEC).unwrap();
        assert!(!inheritable_descriptors().contains(&number));
    }
}
