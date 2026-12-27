//! The error type of the crate.

/// Why a radio behind a proxy could not do what it was asked.
///
/// No variant carries anything a client wrote but the name of a protocol error, which is
/// reduced to lower-case letters, digits and `_` before it gets here; none carries the
/// secret of the route.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// No client is connected, so there is no radio.
    #[error("no Bluetooth proxy is connected")]
    NoClient,
    /// The client whose radio was in use went away: it closed its connection, stopped
    /// answering or was shut out. What ran over its radio has ended with it.
    #[error("the Bluetooth proxy went away")]
    ClientLost,
    /// No connected client has seen a device with this address.
    #[error("no connected Bluetooth proxy has seen the device")]
    UnknownDevice,
    /// The client answered a command with an error of the protocol.
    #[error("the Bluetooth proxy answered `{command}` with the error `{code}`")]
    Refused {
        /// The command.
        command: &'static str,
        /// The name of the error, as the protocol has it.
        code: String,
    },
    /// The client did not answer a command in time.
    #[error("the Bluetooth proxy did not answer `{command}` in time")]
    Timeout {
        /// The command.
        command: &'static str,
    },
    /// The client's answer to a command is none.
    #[error("the Bluetooth proxy answered `{command}` with something that is no answer to it")]
    Protocol {
        /// The command.
        command: &'static str,
    },
    /// The device does not serve the Matter service with its two characteristics.
    #[error("the device does not serve the Matter service")]
    NoMatterService,
    /// The device disconnected.
    #[error("the Bluetooth connection to the device was lost")]
    Disconnected,
    /// A limit is reached; the text names it.
    #[error("the Bluetooth proxy is busy: {0}")]
    Busy(&'static str),
    /// The device indicated faster than the indications were taken; the connection to it
    /// was given up, because the transport on top cannot lose one.
    #[error("the device sent more than was taken in time")]
    Overflow,
    /// Every client stopped scanning by itself.
    #[error("the scan of the Bluetooth proxy ended")]
    ScanStopped,
    /// The proxy was shut down with the service.
    #[error("the Bluetooth proxy is shut down")]
    Stopped,
    /// The system gave no random number for the secret of the route.
    #[error("the system has no random numbers for the secret of the route")]
    Random,
}

#[cfg(test)]
mod tests {
    use super::Error;

    /// Compile-time check that the crate error fulfils the contract of the error model.
    fn assert_error<T: core::error::Error + Send + Sync + 'static>() {}

    #[test]
    fn error_is_core_error() {
        assert_error::<Error>();
    }

    #[test]
    fn messages_name_the_command_and_the_error() {
        assert_eq!(
            Error::Refused {
                command: "connect",
                code: String::from("connection_failed"),
            }
            .to_string(),
            "the Bluetooth proxy answered `connect` with the error `connection_failed`"
        );
        assert_eq!(
            Error::Timeout { command: "connect" }.to_string(),
            "the Bluetooth proxy did not answer `connect` in time"
        );
        assert_eq!(
            Error::ClientLost.to_string(),
            "the Bluetooth proxy went away"
        );
    }
}
