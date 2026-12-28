//! Interactions with commissioned nodes: read, write, invoke and subscribe over an operational
//! session, with the facade's dynamic values on rs-matter's Interaction Model client.
//!
//! Every interaction is one exchange. The exchange is opened on the session with the node;
//! rs-matter establishes that session when there is none, which resolves the node over DNS-SD
//! first. A session the controller still holds may be dead on the other side, because the node
//! restarted: when the node does not acknowledge a request on a session that was there before,
//! that session is dropped and the request is sent once more, over another session the node
//! opened meanwhile or a fresh one. Only a request that was never acknowledged is sent again,
//! so a command is not carried out twice. Dropping a session loses only the subscriptions that
//! report over it: a restarted device that resumed its subscriptions over a session of its own
//! keeps them.
//!
//! What a device answers is passed on as it came: a value with its data version, or the status
//! of the path. A status rs-matter has no name for cannot be decoded by its parser; such an
//! answer fails the request as a malformed response instead of being turned into something
//! else.

use std::num::NonZeroU8;
use std::time::Duration;

use embassy_time::Instant;
use matter_rs_engine::{AttributeId, ClusterId, EndpointId, EventId};
use matter_rs_engine::{
    AttributeOutcome, AttributePath, AttributeReport, AttributeWrite, CommandId, CommandPath,
    ConcreteAttributePath, ConcreteEventPath, ControllerEvent, Error, EventOutcome, EventPath,
    EventPriority, EventRecord, EventReport, EventTimestamp, InvokeResult, NodeId, PeerStatus,
    Status, SubscribeRequest, SubscriptionId, Value, WriteResult,
};
use rs_matter::Matter;
use rs_matter::crypto::Crypto;
use rs_matter::error::ErrorCode;
use rs_matter::im::{
    AttrDataTag, AttrPath, AttrResp, CmdDataTag, CmdResp, EventDataTimestamp, EventFilter,
    EventResp, ImClient, ReportDataResp, SubscribeOutcome,
};
use rs_matter::sc::ExchangeInitiator;
use rs_matter::tlv::{TLVTag, TLVWrite, TlvError};
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::MatterRemoteService;

use super::state::Controller;
use crate::tlv::{value_from_tlv, write_value};

type RsError = rs_matter::error::Error;

/// How long after the agreed maximum interval a report may still arrive before the
/// subscription counts as lost: the time a device's retransmissions of one report take.
pub(crate) const LIVENESS_ALLOWANCE: Duration = Duration::from_secs(10);

/// What a device answered to a subscribe request.
pub(crate) struct Primed {
    /// What the priming reports carried.
    pub(crate) gathered: Gathered,
    /// The id the device gave the subscription.
    pub(crate) peer_id: u32,
    /// The maximum interval the device agreed to.
    pub(crate) max_interval: Duration,
    /// The session the device answered on.
    pub(crate) session: u32,
}

/// What a task needs to talk to devices: the node, its crypto back-end and the controller's
/// state. All three live on the engine thread's stack for the life of the node.
pub(crate) struct Link<'t, C> {
    pub(crate) matter: &'t Matter<'t>,
    pub(crate) crypto: &'t C,
    pub(crate) controller: &'t Controller,
    /// The Bluetooth side of the node.
    #[cfg(feature = "ble-transport")]
    pub(crate) bluetooth: &'t super::bluetooth::Bluetooth,
}

impl<C> Clone for Link<'_, C> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<C> Copy for Link<'_, C> {}

/// The status of a failure status code rs-matter turned into one of its error codes, for an
/// interaction the device refused as a whole.
fn refusal_status(code: ErrorCode) -> Option<Status> {
    Some(match code {
        ErrorCode::UnsupportedAccess => Status::UnsupportedAccess,
        ErrorCode::InvalidAction => Status::InvalidAction,
        ErrorCode::CommandNotFound => Status::UnsupportedCommand,
        ErrorCode::InvalidCommand => Status::InvalidCommand,
        ErrorCode::AttributeNotFound => Status::UnsupportedAttribute,
        ErrorCode::ConstraintError => Status::ConstraintError,
        ErrorCode::DynamicConstraintError => Status::DynamicConstraintError,
        ErrorCode::ResourceExhausted => Status::ResourceExhausted,
        ErrorCode::NotFound => Status::NotFound,
        ErrorCode::AlreadyExists => Status::AlreadyExists,
        ErrorCode::InvalidDataType => Status::InvalidDataType,
        ErrorCode::DataVersionMismatch => Status::DataVersionMismatch,
        ErrorCode::Busy => Status::Busy,
        ErrorCode::EndpointNotFound => Status::UnsupportedEndpoint,
        ErrorCode::ClusterNotFound => Status::UnsupportedCluster,
        ErrorCode::EventNotFound => Status::UnsupportedEvent,
        ErrorCode::NeedsTimedInteraction => Status::NeedsTimedInteraction,
        ErrorCode::FailSafeRequired => Status::FailsafeRequired,
        ErrorCode::InvalidTransportType => Status::InvalidTransportType,
        ErrorCode::InvalidInState => Status::InvalidInState,
        ErrorCode::Failure => Status::Failure,
        _ => return None,
    })
}

/// Whether the error says that no operational session with the node could be had: it was not
/// found on the network, did not answer, or does not know the controller's fabric any more.
fn is_unreachable(error: &RsError) -> bool {
    error.is_peer_unresponsive()
        || matches!(
            error.code(),
            ErrorCode::NotFound
                | ErrorCode::NoSession
                | ErrorCode::NoSharedTrustRoots
                | ErrorCode::NoNetworkInterface
                | ErrorCode::InvalidPeerAddr
        )
}

/// The facade's error for a failed interaction on an established session.
fn interaction_error(node: NodeId, error: &RsError) -> Error {
    if error.is_peer_unresponsive() || error.code() == ErrorCode::NoSession {
        return Error::NodeUnreachable(node);
    }
    match refusal_status(error.code()) {
        Some(status) => Error::InteractionRefused {
            node,
            status: status.into(),
        },
        None => Error::Engine(format!("rs-matter: {:?}", error.code())),
    }
}

/// A request that does not fit one message is a capacity limit, not a failure of the device.
fn request_error(node: NodeId, error: &RsError) -> Error {
    if matches!(error.code(), ErrorCode::NoSpace | ErrorCode::BufferTooSmall) {
        Error::CapacityExceeded {
            what: "data in one request",
        }
    } else {
        interaction_error(node, error)
    }
}

fn peer_status(status: &rs_matter::im::Status) -> PeerStatus {
    PeerStatus {
        code: status.status.to_u8(),
        cluster_code: status.cluster_status.map(NonZeroU8::get),
    }
}

fn timed_ms(timed: Option<Duration>) -> Option<u16> {
    timed.map(|timeout| u16::try_from(timeout.as_millis()).unwrap_or(u16::MAX))
}

fn seconds(duration: Duration) -> u16 {
    u16::try_from(duration.as_secs()).unwrap_or(u16::MAX)
}

fn attr_path(path: &AttributePath) -> AttrPath {
    AttrPath {
        tag_compression: None,
        node: None,
        endpoint: path.endpoint.map(EndpointId::raw),
        cluster: path.cluster.map(ClusterId::raw),
        attr: path.attribute.map(AttributeId::raw),
        list_index: None,
    }
}

fn event_path(path: &EventPath) -> rs_matter::im::EventPath {
    rs_matter::im::EventPath {
        node: None,
        endpoint: path.endpoint.map(EndpointId::raw),
        cluster: path.cluster.map(ClusterId::raw),
        event: path.event.map(EventId::raw),
        is_urgent: None,
    }
}

/// Writes the fields of a command: a structure as it is, no fields as the empty structure
/// every command carries, anything else as the one field 0 of a structure.
pub(crate) fn write_fields<W: TLVWrite>(
    fields: &Value,
    tag: &TLVTag,
    writer: &mut W,
) -> Result<(), TlvError> {
    match fields {
        Value::Struct(_) => write_value(fields, tag, writer),
        Value::Null => {
            writer.start_struct(tag)?;
            writer.end_container()
        }
        other => {
            writer.start_struct(tag)?;
            write_value(other, &TLVTag::Context(0), writer)?;
            writer.end_container()
        }
    }
}

/// What one report message carries, gathered over its chunks.
#[derive(Default)]
pub(crate) struct Gathered {
    pub(crate) attributes: Vec<AttributeReport>,
    pub(crate) events: Vec<EventReport>,
    /// The time base the delta timestamps of the events continue.
    last_timestamp: Option<EventTimestamp>,
}

impl Gathered {
    /// Adds what `report` carries.
    ///
    /// # Errors
    ///
    /// The TLV reader's error for an entry that cannot be decoded, among them a status
    /// rs-matter has no name for and a value without its data version.
    pub(crate) fn add(&mut self, report: &ReportDataResp<'_>) -> Result<(), RsError> {
        if let Some(attributes) = &report.attr_reports {
            for entry in attributes {
                self.add_attribute(&entry?)?;
            }
        }
        if let Some(events) = &report.event_reports {
            for entry in events {
                self.add_event(&entry?)?;
            }
        }
        Ok(())
    }

    fn add_attribute(&mut self, entry: &AttrResp<'_>) -> Result<(), RsError> {
        let malformed = || RsError::from(ErrorCode::InvalidData);
        let concrete = |path: &AttrPath| {
            Some(ConcreteAttributePath::new(
                EndpointId::new(path.endpoint?),
                ClusterId::new(path.cluster?),
                AttributeId::new(path.attr?),
            ))
        };
        match entry {
            AttrResp::Status(status) => {
                // A status for a path with a wildcard names nothing the product asked for.
                if let Some(path) = concrete(&status.path) {
                    self.attributes.push(AttributeReport {
                        path,
                        outcome: AttributeOutcome::Status(peer_status(&status.status)),
                    });
                }
            }
            AttrResp::Data(data) => {
                let path = concrete(&data.path).ok_or_else(malformed)?;
                let value = value_from_tlv(&data.data)?;
                if let Some(index) = &data.path.list_index {
                    // A list too long for one message arrives as the list so far, followed
                    // by its further items, each addressed with a null list index.
                    if index.is_some() {
                        // An item replaced by index is not something a device reports.
                        return Err(malformed());
                    }
                    let list = self
                        .attributes
                        .iter_mut()
                        .rev()
                        .find(|report| report.path == path)
                        .and_then(|report| match &mut report.outcome {
                            AttributeOutcome::Value {
                                value: Value::List(items),
                                ..
                            } => Some(items),
                            _ => None,
                        })
                        .ok_or_else(malformed)?;
                    list.push(value);
                } else {
                    self.attributes.push(AttributeReport {
                        path,
                        outcome: AttributeOutcome::Value {
                            value,
                            data_version: data.data_ver.ok_or_else(malformed)?,
                        },
                    });
                }
            }
        }
        Ok(())
    }

    fn add_event(&mut self, entry: &EventResp<'_>) -> Result<(), RsError> {
        let concrete = |path: &rs_matter::im::EventPath| {
            Some(ConcreteEventPath {
                endpoint: EndpointId::new(path.endpoint?),
                cluster: ClusterId::new(path.cluster?),
                event: EventId::new(path.event?),
            })
        };
        match entry {
            EventResp::Status(status) => {
                if let Some(path) = concrete(&status.path) {
                    self.events.push(EventReport {
                        path,
                        outcome: EventOutcome::Status(peer_status(&status.status)),
                    });
                }
            }
            EventResp::Data(data) => {
                let malformed = || RsError::from(ErrorCode::InvalidData);
                let path = concrete(&data.path).ok_or_else(malformed)?;
                // A delta continues the time base of the event before it in the report.
                let timestamp = match (data.timestamp.clone(), self.last_timestamp) {
                    (EventDataTimestamp::EpochTimestamp(ms), _) => EventTimestamp::Epoch(ms),
                    (EventDataTimestamp::SystemTimestamp(ms), _) => EventTimestamp::System(ms),
                    (
                        EventDataTimestamp::DeltaEpochTimestamp(delta),
                        Some(EventTimestamp::Epoch(base)),
                    ) => EventTimestamp::Epoch(base.saturating_add(delta)),
                    (
                        EventDataTimestamp::DeltaSystemTimestamp(delta),
                        Some(EventTimestamp::System(base)),
                    ) => EventTimestamp::System(base.saturating_add(delta)),
                    _ => return Err(malformed()),
                };
                self.last_timestamp = Some(timestamp);
                self.events.push(EventReport {
                    path,
                    outcome: EventOutcome::Event(EventRecord {
                        number: data.event_number,
                        priority: match data.priority {
                            rs_matter::im::EventPriority::Debug => EventPriority::Debug,
                            rs_matter::im::EventPriority::Info => EventPriority::Info,
                            rs_matter::im::EventPriority::Critical => EventPriority::Critical,
                        },
                        timestamp,
                        payload: value_from_tlv(&data.data)?,
                    }),
                });
            }
        }
        Ok(())
    }

    /// Whether nothing was gathered.
    pub(crate) fn is_empty(&self) -> bool {
        self.attributes.is_empty() && self.events.is_empty()
    }
}

impl<'t, C: Crypto> Link<'t, C> {
    /// Opens an exchange with `node`, establishing the session when there is none. Returns
    /// the exchange and whether the session was there before.
    async fn exchange(self, node: NodeId) -> Result<(Exchange<'t>, bool), Error> {
        let index = self.controller.fabric_index()?;
        let reused = self
            .matter
            .with_state(|state| state.sessions.get_for_node(index, node.raw()).is_some());
        // While the node is being looked for, its answer is no announcement of its own.
        let _looking = (!reused).then(|| self.controller.looking_for(node));
        match Exchange::initiate(self.matter, self.crypto, index, node.raw()).await {
            Ok(exchange) => Ok((exchange, reused)),
            Err(error) if is_unreachable(&error) => {
                log::debug!("node {node} not reached: {:?}", error.code());
                Err(Error::NodeUnreachable(node))
            }
            Err(error) => Err(Error::Engine(format!("rs-matter: {:?}", error.code()))),
        }
    }

    /// Since when `node` is being looked for over DNS-SD without an answer, while it is: the
    /// lookup that precedes the handshake of a new session. `None` before and after it.
    pub(crate) fn lookup_since(self, node: NodeId) -> Option<Instant> {
        let since = self.controller.discovery.looking_since(node)?;
        let service = MatterRemoteService::Operational {
            compressed_fabric_id: self.controller.compressed_fabric_id()?,
            node_id: node.raw(),
        };
        self.matter
            .transport()
            .mdns_resolve_in_flight_for(&service)
            .then_some(since)
    }

    /// Drops the session `session` with `node` and the subscriptions that report over it.
    /// Other sessions with the node stay, and so do the subscriptions on them: a device that
    /// restarted may have resumed its subscriptions over a session of its own while a request
    /// was still waiting for an answer on the one from before.
    pub(crate) fn drop_session(self, node: NodeId, session: u32) {
        let removed = self.matter.with_state(|state| {
            let owned = state.sessions.iter().any(|candidate| {
                candidate.id() == session
                    && !candidate.is_reserved()
                    && candidate.get_peer_node_id() == Some(node.raw())
            });
            owned && state.sessions.remove(session).is_some()
        });
        if removed {
            self.matter.transport().notify_session_removed();
        }
        self.controller.lose_subscriptions_over(node, session);
    }

    /// Runs one interaction with `node`: `op` gets the exchange. A request the node never
    /// acknowledged on a session that was there before is sent once more over a fresh one.
    async fn with_node<T>(
        self,
        node: NodeId,
        op: impl AsyncFn(Exchange<'t>) -> Result<T, RsError>,
    ) -> Result<T, Error> {
        self.with_node_on_session(node, op)
            .await
            .map(|(value, _)| value)
    }

    /// [`Self::with_node`], with the session the interaction succeeded on.
    async fn with_node_on_session<T>(
        self,
        node: NodeId,
        op: impl AsyncFn(Exchange<'t>) -> Result<T, RsError>,
    ) -> Result<(T, u32), Error> {
        let mut retried = false;
        loop {
            let (exchange, reused) = self.exchange(node).await?;
            let session = exchange.id().session_id();
            let error = match op(exchange).await {
                Ok(value) => return Ok((value, session)),
                Err(error) => error,
            };
            log::debug!(
                "interaction with node {node} failed: {:?} (session reused: {reused})",
                error.code()
            );
            let unacknowledged =
                matches!(error.code(), ErrorCode::TxTimeout | ErrorCode::NoSession);
            if error.is_peer_unresponsive() || unacknowledged {
                // Whatever is on the other side of this session, it does not answer on it.
                // Only this session is given up; another one with the node may be fine.
                self.drop_session(node, session);
            }
            if reused && unacknowledged && !retried {
                log::debug!("node {node} did not answer on its session; trying another one");
                retried = true;
                continue;
            }
            return Err(request_error(node, &error));
        }
    }

    /// Reads `attributes` of `node`.
    pub(crate) async fn read(
        self,
        node: NodeId,
        attributes: &[AttributePath],
    ) -> Result<Vec<AttributeReport>, Error> {
        let paths: Vec<AttrPath> = attributes.iter().map(attr_path).collect();
        self.with_node(node, async |exchange| read_on(exchange, &paths, true).await)
            .await
    }

    /// Reads `attributes` of `node` without fabric filtering: a list whose entries belong to
    /// fabrics is reported with the entries of every fabric, not only with the controller's.
    pub(crate) async fn read_unfiltered(
        self,
        node: NodeId,
        attributes: &[AttributePath],
    ) -> Result<Vec<AttributeReport>, Error> {
        let paths: Vec<AttrPath> = attributes.iter().map(attr_path).collect();
        self.with_node(node, async |exchange| {
            read_on(exchange, &paths, false).await
        })
        .await
    }

    /// Writes `writes` to `node`.
    pub(crate) async fn write(
        self,
        node: NodeId,
        writes: &[AttributeWrite],
        timed: Option<Duration>,
    ) -> Result<Vec<WriteResult>, Error> {
        self.with_node(node, async |exchange| {
            write_on(exchange, writes, timed_ms(timed)).await
        })
        .await
    }

    /// Invokes `command` on `node`.
    pub(crate) async fn invoke(
        self,
        node: NodeId,
        command: CommandPath,
        fields: &Value,
        timed: Option<Duration>,
    ) -> Result<InvokeResult, Error> {
        self.with_node(node, async |exchange| {
            invoke_on(exchange, command, fields, timed_ms(timed)).await
        })
        .await
    }

    /// Makes the one attempt to establish a subscription on `node`: the subscribe request
    /// and its priming reports. `priming` is told the id the device gave the subscription as
    /// soon as its first priming report names it, which is before the device confirms the
    /// subscription and so before any report it sends on its own.
    pub(crate) async fn subscribe_attempt(
        self,
        node: NodeId,
        request: &SubscribeRequest,
        priming: &dyn Fn(u32),
    ) -> Result<Primed, Error> {
        let attributes: Vec<AttrPath> = request.attributes.iter().map(attr_path).collect();
        let events: Vec<rs_matter::im::EventPath> = request.events.iter().map(event_path).collect();
        let filters: Vec<EventFilter> = request
            .event_min
            .filter(|_| !events.is_empty())
            .map(|event_min| EventFilter {
                node: None,
                event_min: Some(event_min),
            })
            .into_iter()
            .collect();
        let ((gathered, peer_id, max_interval), session) = self
            .with_node_on_session(node, async |exchange| {
                subscribe_on(exchange, request, &attributes, &events, &filters, priming).await
            })
            .await?;
        Ok(Primed {
            gathered,
            peer_id,
            max_interval,
            session,
        })
    }

    /// Reads one attribute of `node` over the session `session`, for the commissioner: the
    /// value, or `None` when the node answered with a status.
    pub(crate) async fn read_on_session(
        self,
        session: u32,
        path: ConcreteAttributePath,
    ) -> Result<Option<Value>, RsError> {
        let exchange =
            Exchange::initiate_for_session(self.matter.transport(), self.crypto, session)?;
        let reports = read_on(exchange, &[attr_path(&path.into())], true).await?;
        Ok(reports
            .into_iter()
            .find(|report| report.path == path)
            .and_then(|report| match report.outcome {
                AttributeOutcome::Value { value, .. } => Some(value),
                AttributeOutcome::Status(_) => None,
            }))
    }
}

#[cfg(feature = "ble-transport")]
impl<C: Crypto> Link<'_, C> {
    /// Reads `paths` of the device at the other end of the session `session`, for the
    /// commissioner: what the device reported for them.
    pub(crate) async fn read_paths_on_session(
        self,
        session: u32,
        paths: &[AttributePath],
    ) -> Result<Vec<AttributeReport>, RsError> {
        let exchange =
            Exchange::initiate_for_session(self.matter.transport(), self.crypto, session)?;
        let paths: Vec<AttrPath> = paths.iter().map(attr_path).collect();
        read_on(exchange, &paths, true).await
    }

    /// Invokes `command` on the device at the other end of the session `session`, for the
    /// commissioner.
    pub(crate) async fn invoke_on_session(
        self,
        session: u32,
        command: CommandPath,
        fields: &Value,
    ) -> Result<InvokeResult, RsError> {
        let exchange =
            Exchange::initiate_for_session(self.matter.transport(), self.crypto, session)?;
        invoke_on(exchange, command, fields, None).await
    }
}

async fn read_on(
    exchange: Exchange<'_>,
    paths: &[AttrPath],
    fabric_filtered: bool,
) -> Result<Vec<AttributeReport>, RsError> {
    let mut chunk = exchange
        .read_with(|builder| {
            builder
                .attr_requests_from(paths)?
                .fabric_filtered(fabric_filtered)?
                .end()
        })
        .await?;
    let mut gathered = Gathered::default();
    loop {
        gathered.add(&chunk.response()?)?;
        match chunk.complete().await? {
            Some(next) => chunk = next,
            None => return Ok(gathered.attributes),
        }
    }
}

async fn write_on(
    exchange: Exchange<'_>,
    writes: &[AttributeWrite],
    timed: Option<u16>,
) -> Result<Vec<WriteResult>, RsError> {
    let handle = exchange
        .write_with(timed, |builder| {
            let mut requests = if timed.is_some() {
                builder.timed_request(true)?.write_requests()?
            } else {
                builder.write_requests()?
            };
            for write in writes {
                let path = write.path;
                let entry = requests.push()?;
                let entry = match write.data_version {
                    Some(version) => entry.data_version(version)?.path(
                        path.endpoint.raw(),
                        path.cluster.raw(),
                        path.attribute.raw(),
                    )?,
                    None => entry.path(
                        path.endpoint.raw(),
                        path.cluster.raw(),
                        path.attribute.raw(),
                    )?,
                };
                requests = entry
                    .data(|writer| {
                        write_value(
                            &write.value,
                            &TLVTag::Context(AttrDataTag::Data as u8),
                            writer,
                        )
                    })?
                    .end()?;
            }
            requests.end()?.end()
        })
        .await?;
    let response = handle.response()?;
    let mut results = Vec::with_capacity(writes.len());
    for entry in &response.write_responses {
        let entry = entry?;
        let (Some(endpoint), Some(cluster), Some(attribute)) =
            (entry.path.endpoint, entry.path.cluster, entry.path.attr)
        else {
            return Err(ErrorCode::InvalidData.into());
        };
        results.push(WriteResult {
            path: ConcreteAttributePath::new(
                EndpointId::new(endpoint),
                ClusterId::new(cluster),
                AttributeId::new(attribute),
            ),
            status: peer_status(&entry.status),
        });
    }
    Ok(results)
}

async fn invoke_on(
    exchange: Exchange<'_>,
    command: CommandPath,
    fields: &Value,
    timed: Option<u16>,
) -> Result<InvokeResult, RsError> {
    let mut chunk = exchange
        .invoke_with(timed, |builder| {
            let requests = if timed.is_some() {
                builder.timed_request(true)?.invoke_requests()?
            } else {
                builder.invoke_requests()?
            };
            requests
                .push()?
                .path(
                    command.endpoint.raw(),
                    command.cluster.raw(),
                    command.command.raw(),
                )?
                .data(|writer| {
                    write_fields(fields, &TLVTag::Context(CmdDataTag::Data as u8), writer)
                })?
                .end()?
                .end()?
                .end()
        })
        .await?;
    let result = match chunk.response()? {
        // A bare success status in place of a response: the command succeeded.
        None => InvokeResult::Status(PeerStatus::SUCCESS),
        Some(response) => {
            let entry = response
                .invoke_responses
                .as_ref()
                .and_then(|responses| responses.iter().next())
                .ok_or(ErrorCode::InvalidData)??;
            match entry {
                CmdResp::Status(status) => InvokeResult::Status(peer_status(&status.status)),
                CmdResp::Cmd(data) => InvokeResult::Response {
                    command: CommandId::new(data.path.cmd.ok_or(ErrorCode::InvalidData)?),
                    fields: value_from_tlv(&data.data)?,
                },
            }
        }
    };
    while let Some(next) = chunk.complete().await? {
        chunk = next;
    }
    Ok(result)
}

/// Sends the subscribe request and takes the priming reports: what they carried, the id the
/// device gave the subscription and the maximum interval it agreed to.
async fn subscribe_on(
    exchange: Exchange<'_>,
    request: &SubscribeRequest,
    attributes: &[AttrPath],
    events: &[rs_matter::im::EventPath],
    filters: &[EventFilter],
    priming: &dyn Fn(u32),
) -> Result<(Gathered, u32, Duration), RsError> {
    let mut chunk = exchange
        .subscribe_with(|builder| {
            let builder = builder
                .keep_subs(request.keep_subscriptions)?
                .min_int_floor(seconds(request.min_interval))?
                .max_int_ceil(seconds(request.max_interval))?;
            // The builder moves through the optional parts in order, a type for each state.
            match (attributes.is_empty(), events.is_empty(), filters.is_empty()) {
                (false, true, _) => builder
                    .attr_requests_from(attributes)?
                    .fabric_filtered(true)?
                    .end(),
                (false, false, true) => builder
                    .attr_requests_from(attributes)?
                    .event_requests_from(events)?
                    .fabric_filtered(true)?
                    .end(),
                (false, false, false) => builder
                    .attr_requests_from(attributes)?
                    .event_requests_from(events)?
                    .event_filters_from(filters)?
                    .fabric_filtered(true)?
                    .end(),
                (true, false, true) => builder
                    .event_requests_from(events)?
                    .fabric_filtered(true)?
                    .end(),
                (true, false, false) => builder
                    .event_requests_from(events)?
                    .event_filters_from(filters)?
                    .fabric_filtered(true)?
                    .end(),
                // Refused before anything is sent; a request without paths asks for nothing.
                (true, true, _) => builder.fabric_filtered(true)?.end(),
            }
        })
        .await?;
    let mut gathered = Gathered::default();
    loop {
        {
            let report = chunk.response()?;
            if let Some(peer_id) = report.subscription_id {
                priming(peer_id);
            }
            gathered.add(&report)?;
        }
        match chunk.complete().await? {
            SubscribeOutcome::NextChunk(next) => chunk = next,
            SubscribeOutcome::Established(established) => {
                return Ok((
                    gathered,
                    established.subscription_id,
                    Duration::from_secs(u64::from(established.max_int)),
                ));
            }
        }
    }
}

/// The report event of a subscription for what was gathered; `None` when there is nothing.
pub(crate) fn report_event(
    subscription: SubscriptionId,
    node: NodeId,
    gathered: Gathered,
) -> Option<ControllerEvent> {
    (!gathered.is_empty()).then_some(ControllerEvent::Report {
        subscription,
        node,
        attributes: gathered.attributes,
        events: gathered.events,
    })
}

#[cfg(test)]
mod tests {
    use matter_rs_engine::{Status, Value};
    use rs_matter::error::ErrorCode;
    use rs_matter::tlv::{TLVElement, TLVTag};
    use rs_matter::utils::storage::WriteBuf;

    use super::{RsError, interaction_error, is_unreachable, request_error, write_fields};
    use crate::tlv::value_from_tlv;
    use matter_rs_engine::{Error, NodeId};

    fn fields(value: &Value) -> Value {
        let mut buffer = [0_u8; 64];
        let mut writer = WriteBuf::new(&mut buffer);
        write_fields(value, &TLVTag::Anonymous, &mut writer).unwrap();
        value_from_tlv(&TLVElement::new(writer.as_slice())).unwrap()
    }

    #[test]
    fn command_fields_are_always_a_structure() {
        assert_eq!(fields(&Value::Null), Value::Struct(vec![]));
        let given = Value::Struct(vec![(1, Value::U8(3))]);
        assert_eq!(fields(&given), given);
        assert_eq!(
            fields(&Value::Bool(true)),
            Value::Struct(vec![(0, Value::Bool(true))])
        );
    }

    #[test]
    fn errors_name_unreachable_nodes_refusals_and_limits() {
        let node = NodeId::new(9);
        let error = |code: ErrorCode| RsError::from(code);
        assert!(is_unreachable(&error(ErrorCode::NotFound)));
        assert!(is_unreachable(&error(ErrorCode::RxTimeout)));
        assert!(is_unreachable(&error(ErrorCode::NoSharedTrustRoots)));
        assert!(!is_unreachable(&error(ErrorCode::NoSpaceSessions)));
        assert_eq!(
            interaction_error(node, &error(ErrorCode::TxTimeout)),
            Error::NodeUnreachable(node)
        );
        assert_eq!(
            interaction_error(node, &error(ErrorCode::Busy)),
            Error::InteractionRefused {
                node,
                status: Status::Busy.into()
            }
        );
        assert!(matches!(
            interaction_error(node, &error(ErrorCode::InvalidOpcode)),
            Error::Engine(_)
        ));
        assert!(matches!(
            request_error(node, &error(ErrorCode::NoSpace)),
            Error::CapacityExceeded { .. }
        ));
    }
}
