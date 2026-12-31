//! The stop signals of the service, through tokio's signal handling.
//!
//! On Unix these are `SIGTERM` (what systemd and `docker stop` send) and `SIGINT` (Ctrl-C in a
//! terminal). On Windows they are Ctrl-C, Ctrl-Break, closing the console window, and the log-off
//! and shut-down notifications of the console. The handlers are installed before the node starts,
//! so a signal that arrives during start-up stops the node as soon as it runs instead of killing
//! the process.
//!
//! The reload signal is `SIGHUP` on Unix: the service reads its configuration file again.
//! Windows has no such signal; there a reload is asked for through the management API.
//!
//! `SIGUSR1` and `SIGUSR2` (Unix) open and close the commissioning window of the node; see
//! the `commissioning` module. Windows has no such signals either.
//!
//! `SIGURG` (Unix) announces a request of `matter-rs fabrics`; see the `fabrics` module.

use std::io;

/// The installed stop signal handlers.
pub(crate) struct StopSignals {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    #[cfg(windows)]
    ctrl_close: tokio::signal::windows::CtrlClose,
    #[cfg(windows)]
    ctrl_shutdown: tokio::signal::windows::CtrlShutdown,
    #[cfg(windows)]
    ctrl_logoff: tokio::signal::windows::CtrlLogoff,
}

impl StopSignals {
    /// Installs the handlers. Must be called inside the tokio runtime.
    ///
    /// # Errors
    ///
    /// The operating system's error when a handler cannot be installed.
    #[cfg(unix)]
    pub(crate) fn install() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    /// Installs the handlers. Must be called inside the tokio runtime.
    ///
    /// # Errors
    ///
    /// The operating system's error when a handler cannot be installed.
    #[cfg(windows)]
    pub(crate) fn install() -> io::Result<Self> {
        use tokio::signal::windows;
        Ok(Self {
            ctrl_c: windows::ctrl_c()?,
            ctrl_break: windows::ctrl_break()?,
            ctrl_close: windows::ctrl_close()?,
            ctrl_shutdown: windows::ctrl_shutdown()?,
            ctrl_logoff: windows::ctrl_logoff()?,
        })
    }

    /// Waits for the next stop signal and returns its name.
    #[cfg(unix)]
    pub(crate) async fn next(&mut self) -> &'static str {
        tokio::select! {
            _ = self.terminate.recv() => "SIGTERM",
            _ = self.interrupt.recv() => "SIGINT",
        }
    }

    /// Waits for the next stop signal and returns its name.
    #[cfg(windows)]
    pub(crate) async fn next(&mut self) -> &'static str {
        tokio::select! {
            _ = self.ctrl_c.recv() => "Ctrl-C",
            _ = self.ctrl_break.recv() => "Ctrl-Break",
            _ = self.ctrl_close.recv() => "console close",
            _ = self.ctrl_shutdown.recv() => "system shutdown",
            _ = self.ctrl_logoff.recv() => "log-off",
        }
    }
}

/// The installed reload signal handler.
pub(crate) struct ReloadSignal {
    #[cfg(unix)]
    hangup: tokio::signal::unix::Signal,
}

impl ReloadSignal {
    /// Installs the handler. Must be called inside the tokio runtime. Once it is installed, a
    /// `SIGHUP` no longer ends the process.
    ///
    /// # Errors
    ///
    /// The operating system's error when the handler cannot be installed.
    #[cfg(unix)]
    pub(crate) fn install() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            hangup: signal(SignalKind::hangup())?,
        })
    }

    /// Windows has no reload signal: there is nothing to install.
    ///
    /// # Errors
    ///
    /// None on this platform.
    #[cfg(not(unix))]
    #[allow(clippy::unnecessary_wraps)] // The same signature as on Unix.
    pub(crate) fn install() -> io::Result<Self> {
        Ok(Self {})
    }

    /// Waits for the next reload signal. Signals that arrive while nobody waits are remembered
    /// as one.
    #[cfg(unix)]
    pub(crate) async fn next(&mut self) {
        if self.hangup.recv().await.is_none() {
            // The signal stream ended; there will be no further signal.
            std::future::pending::<()>().await;
        }
    }

    /// Never resolves: Windows has no reload signal.
    #[cfg(not(unix))]
    pub(crate) async fn next(&mut self) {
        std::future::pending::<()>().await;
    }
}

/// What a commissioning window signal asks for.
#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowSignal {
    /// `SIGUSR1`: open a commissioning window.
    Open,
    /// `SIGUSR2`: close the commissioning window.
    Close,
}

/// The installed handlers of the commissioning window signals.
pub(crate) struct WindowSignals {
    #[cfg(unix)]
    open: tokio::signal::unix::Signal,
    #[cfg(unix)]
    close: tokio::signal::unix::Signal,
}

impl WindowSignals {
    /// Installs the handlers. Must be called inside the tokio runtime. Once they are
    /// installed, a `SIGUSR1` or `SIGUSR2` no longer ends the process.
    ///
    /// # Errors
    ///
    /// The operating system's error when a handler cannot be installed.
    #[cfg(unix)]
    pub(crate) fn install() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            open: signal(SignalKind::user_defined1())?,
            close: signal(SignalKind::user_defined2())?,
        })
    }

    /// Windows has no such signals: there is nothing to install.
    ///
    /// # Errors
    ///
    /// None on this platform.
    #[cfg(not(unix))]
    #[allow(clippy::unnecessary_wraps)] // The same signature as on Unix.
    pub(crate) fn install() -> io::Result<Self> {
        Ok(Self {})
    }

    /// Waits for the next of the two signals. Several signals of one kind that arrive while
    /// nobody waits are remembered as one.
    #[cfg(unix)]
    pub(crate) async fn next(&mut self) -> WindowSignal {
        tokio::select! {
            Some(()) = self.open.recv() => WindowSignal::Open,
            Some(()) = self.close.recv() => WindowSignal::Close,
            // Both signal streams ended; there will be no further signal.
            else => std::future::pending().await,
        }
    }

    /// Never resolves: Windows has no such signals.
    #[cfg(not(unix))]
    pub(crate) async fn next(&mut self) -> WindowSignal {
        std::future::pending().await
    }
}

/// The installed handler of the signal behind `matter-rs fabrics`: `SIGURG` says that a request
/// about the fabrics of the node is in the state directory.
///
/// It is a signal that does nothing by default, on purpose: a service that does not know it, or
/// one that finds no request, goes on as if nothing had happened. The commissioning signals do
/// something without a request file, so a list must not travel with one of them.
pub(crate) struct FabricSignal {
    #[cfg(unix)]
    urgent: tokio::signal::unix::Signal,
}

impl FabricSignal {
    /// Installs the handler. Must be called inside the tokio runtime.
    ///
    /// # Errors
    ///
    /// The operating system's error when the handler cannot be installed.
    #[cfg(unix)]
    pub(crate) fn install() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            urgent: signal(SignalKind::from_raw(rustix::process::Signal::URG.as_raw()))?,
        })
    }

    /// Windows has no such signal: there is nothing to install.
    ///
    /// # Errors
    ///
    /// None on this platform.
    #[cfg(not(unix))]
    #[allow(clippy::unnecessary_wraps)] // The same signature as on Unix.
    pub(crate) fn install() -> io::Result<Self> {
        Ok(Self {})
    }

    /// Waits for the next signal. Signals that arrive while nobody waits are remembered as one.
    #[cfg(unix)]
    pub(crate) async fn next(&mut self) {
        if self.urgent.recv().await.is_none() {
            // The signal stream ended; there will be no further signal.
            std::future::pending::<()>().await;
        }
    }

    /// Never resolves: Windows has no such signal.
    #[cfg(not(unix))]
    pub(crate) async fn next(&mut self) {
        std::future::pending::<()>().await;
    }
}
