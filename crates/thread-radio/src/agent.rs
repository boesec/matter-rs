//! The agent as the service uses it: its state, a look around, and the three things that
//! change the network of the radio.

use matter_rs_engine::{BoxFuture, Secret};

use crate::state::{Beacon, RadioState, Reason};

/// Why the agent did not do what it was asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum AgentError {
    /// The agent could not be asked.
    #[error("{}", .0.text())]
    Down(Reason),
    /// The agent refused; the name is `OpenThread`'s for the error, such as `InvalidState`.
    #[error("the border router agent refused: {0}")]
    Refused(String),
    /// The agent or the bus answered something else than the interface says.
    #[error("the border router agent answered something unexpected")]
    Protocol,
}

/// The border router agent of this machine.
///
/// A dataset is a secret: it is in no error and no formatted text of an implementation.
pub trait Agent: Send + Sync {
    /// The state of the radio. Never fails: what cannot be found out is part of the state.
    fn state(&self) -> BoxFuture<'_, RadioState>;

    /// Lets the radio look for IEEE 802.15.4 networks around.
    fn scan(&self) -> BoxFuture<'_, Result<Vec<Beacon>, AgentError>>;

    /// The dataset of the network the radio is on; `None` when it is on none.
    fn dataset(&self) -> BoxFuture<'_, Result<Option<Secret<Vec<u8>>>, AgentError>>;

    /// Forms a new network with this network name, on `channel` or on one the agent
    /// chooses. The agent makes the keys; [`Agent::dataset`] gives them afterwards.
    fn form<'a>(
        &'a self,
        network_name: &'a str,
        channel: Option<u8>,
    ) -> BoxFuture<'a, Result<(), AgentError>>;

    /// Gives the radio the dataset of a network and lets it attach.
    fn join<'a>(&'a self, dataset: &'a Secret<Vec<u8>>) -> BoxFuture<'a, Result<(), AgentError>>;

    /// Lets the radio leave its network and forget it.
    fn leave(&self) -> BoxFuture<'_, Result<(), AgentError>>;
}

/// The agent of a platform that has none.
#[derive(Debug, Clone, Copy, Default)]
pub struct Unsupported;

impl Agent for Unsupported {
    fn state(&self) -> BoxFuture<'_, RadioState> {
        Box::pin(async { RadioState::Down(crate::state::Down::new(Reason::NotSupported)) })
    }

    fn scan(&self) -> BoxFuture<'_, Result<Vec<Beacon>, AgentError>> {
        Box::pin(async { Err(AgentError::Down(Reason::NotSupported)) })
    }

    fn dataset(&self) -> BoxFuture<'_, Result<Option<Secret<Vec<u8>>>, AgentError>> {
        Box::pin(async { Err(AgentError::Down(Reason::NotSupported)) })
    }

    fn form<'a>(
        &'a self,
        _network_name: &'a str,
        _channel: Option<u8>,
    ) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async { Err(AgentError::Down(Reason::NotSupported)) })
    }

    fn join<'a>(&'a self, _dataset: &'a Secret<Vec<u8>>) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async { Err(AgentError::Down(Reason::NotSupported)) })
    }

    fn leave(&self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async { Err(AgentError::Down(Reason::NotSupported)) })
    }
}
