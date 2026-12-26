//! A node of an engine behind a wrapper, for the tests that need to be between the bridge and
//! its engine.
//!
//! Each integration test is its own crate and uses only part of this module, hence the
//! dead-code allowance.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use matter_rs_engine::{
    AttributeId, AttributeValue, BoxFuture, Capabilities, ClusterId, CommissioningState,
    Correlation, EndpointDescription, EndpointId, Error, Event, EventId, FabricIndex, FabricInfo,
    PairingInfo, Response, Running, Value, Window,
};

/// What is called before the engine is given the value of an attribute.
type BeforeSet = Box<dyn Fn(EndpointId, ClusterId, AttributeId) + Send + Sync>;

/// Hands every call to the wrapped node.
pub struct Forward {
    node: Arc<dyn Running>,
    before_set: Option<BeforeSet>,
}

impl Forward {
    pub fn new(node: Arc<dyn Running>) -> Self {
        Self {
            node,
            before_set: None,
        }
    }

    /// Calls `before` whenever the bridge sets a single attribute, before the node does it.
    pub fn before_set(
        mut self,
        before: impl Fn(EndpointId, ClusterId, AttributeId) + Send + Sync + 'static,
    ) -> Self {
        self.before_set = Some(Box::new(before));
        self
    }
}

impl Running for Forward {
    fn add_endpoint(&self, description: EndpointDescription) -> BoxFuture<'_, Result<(), Error>> {
        self.node.add_endpoint(description)
    }
    fn remove_endpoint(&self, endpoint: EndpointId) -> BoxFuture<'_, Result<(), Error>> {
        self.node.remove_endpoint(endpoint)
    }
    fn endpoints_ready(&self) -> BoxFuture<'_, Result<(), Error>> {
        self.node.endpoints_ready()
    }
    fn set_attribute(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        attribute: AttributeId,
        value: Value,
    ) -> BoxFuture<'_, Result<(), Error>> {
        if let Some(before) = &self.before_set {
            before(endpoint, cluster, attribute);
        }
        self.node.set_attribute(endpoint, cluster, attribute, value)
    }
    fn set_attributes(&self, values: Vec<AttributeValue>) -> BoxFuture<'_, Result<(), Error>> {
        self.node.set_attributes(values)
    }
    fn emit_event(
        &self,
        endpoint: EndpointId,
        cluster: ClusterId,
        event: EventId,
        payload: Value,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.node.emit_event(endpoint, cluster, event, payload)
    }
    fn set_reachable(
        &self,
        endpoint: EndpointId,
        reachable: bool,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.node.set_reachable(endpoint, reachable)
    }
    fn respond(
        &self,
        correlation: Correlation,
        response: Response,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.node.respond(correlation, response)
    }
    fn commissioning_state(&self) -> BoxFuture<'_, Result<CommissioningState, Error>> {
        self.node.commissioning_state()
    }
    fn open_commissioning_window(
        &self,
        window: Window,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.node.open_commissioning_window(window, timeout)
    }
    fn close_commissioning_window(&self) -> BoxFuture<'_, Result<(), Error>> {
        self.node.close_commissioning_window()
    }
    fn fabrics(&self) -> BoxFuture<'_, Result<Vec<FabricInfo>, Error>> {
        self.node.fabrics()
    }
    fn remove_fabric(&self, fabric: FabricIndex) -> BoxFuture<'_, Result<(), Error>> {
        self.node.remove_fabric(fabric)
    }
    fn pairing_info(&self) -> BoxFuture<'_, Result<PairingInfo, Error>> {
        self.node.pairing_info()
    }
    fn factory_reset(&self) -> BoxFuture<'_, Result<(), Error>> {
        self.node.factory_reset()
    }
    fn capabilities(&self) -> Capabilities {
        self.node.capabilities()
    }
    fn next_event(&self) -> BoxFuture<'_, Result<Event, Error>> {
        self.node.next_event()
    }
    fn stop(&self) -> BoxFuture<'_, Result<(), Error>> {
        self.node.stop()
    }
}
