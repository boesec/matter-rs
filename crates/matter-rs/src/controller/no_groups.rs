//! The controller of a build without groups (no Cargo feature `groups`): nothing is loaded,
//! nothing is kept, and a request about groups is answered with
//! [`ErrorCode::GroupsNotEnabled`].

use std::convert::Infallible;
use std::sync::Arc;

use matter_rs_controller::NodeState;
use matter_rs_engine::{ControllerRunning, NodeId, Storage};
use serde_json::Value;

use super::actor::Nodes;
use super::{ControllerService, Shared};
use crate::control::protocol::{ErrorCode, Failure, Request};

/// Nothing ever happens.
pub(super) type Event = Infallible;

pub(super) struct Sender;

impl Sender {
    pub(super) fn new(_controller: Arc<dyn ControllerRunning>) -> Arc<Self> {
        Arc::new(Self)
    }
}

pub(super) struct Events;

impl Events {
    pub(super) async fn next(&mut self) -> Event {
        std::future::pending().await
    }
}

pub(super) struct Part;

impl Part {
    pub(super) fn load(
        _storage: Arc<dyn Storage>,
        _controller: Arc<dyn ControllerRunning>,
        _sender: Arc<Sender>,
        _shared: Arc<Shared>,
    ) -> (Self, Events) {
        (Self, Events)
    }

    #[allow(
        clippy::unused_self,
        reason = "the same calls as in a build with groups"
    )]
    pub(super) const fn start(&mut self, _registry: &Nodes<'_>) {}

    #[allow(
        clippy::unused_self,
        reason = "the same calls as in a build with groups"
    )]
    pub(super) fn event(&mut self, event: Event, _registry: &Nodes<'_>) {
        match event {}
    }

    #[allow(
        clippy::unused_self,
        reason = "the same calls as in a build with groups"
    )]
    pub(super) const fn node_state(
        &mut self,
        _node: NodeId,
        _state: NodeState,
        _registry: &Nodes<'_>,
    ) {
    }

    #[allow(
        clippy::unused_self,
        reason = "the same calls as in a build with groups"
    )]
    pub(super) const fn node_removed(&mut self, _node: NodeId, _registry: &Nodes<'_>) {}

    #[allow(
        clippy::unused_self,
        reason = "the same calls as in a build with groups"
    )]
    pub(super) const fn fabric_restored(&self) {}
}

impl ControllerService {
    /// A build without the feature has no groups, and says so.
    #[allow(
        clippy::unused_async,
        clippy::unused_self,
        reason = "the same call as in a build that has groups"
    )]
    pub(super) async fn group_request(&self, _request: Request) -> Result<Value, Failure> {
        Err(Failure::new(
            ErrorCode::GroupsNotEnabled,
            "this build has no groups (Cargo feature `groups`)",
        ))
    }
}
