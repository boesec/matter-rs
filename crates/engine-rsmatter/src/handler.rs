//! The one rs-matter handler for every endpoint the engine serves: the aggregator and the
//! product's endpoints.
//!
//! rs-matter's handler chains are compile-time types, so endpoints that come and go at run
//! time cannot be new chain links. This handler is chained once, for every endpoint but the
//! root, and dispatches by endpoint id into the [`Table`]: reads are answered from the value
//! map (Descriptor attributes are computed, global attributes come from the cluster metadata),
//! writes and commands become facade events and wait for the product's response, with a
//! timeout after which the client gets `Failure`.
//!
//! With the feature `groups` two things differ. The commands of the Groups cluster, on the
//! endpoints that were described with it, go to rs-matter's own handler of that cluster and
//! never to the product: it keeps the group table in the fabric, where rs-matter's access
//! check and its transport look for it. And a command that arrived for a group is not waited
//! for: rs-matter hands the handler one command for every member of the group, one after the
//! other, and nobody gets an answer to any of them, so the event is queued and the next
//! member is served at once. A member whose adapter is slow, or gone, would otherwise hold up
//! every member behind it for the response timeout.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use embassy_time::Timer;
use matter_rs_engine::{
    AttributeId, ClusterId, CommandId, EndpointId, Event, FabricIndex, Response, Status, Value,
};
use rs_matter::Matter;
use rs_matter::dm::{
    AsyncHandler, AttrDetails, DmError, DmErrorCode, ImStatusErrorCode, InvokeContext, InvokeReply,
    MatchContext, Metadata, Node, ReadContext, ReadReply, Reply, WriteContext,
};
use rs_matter::tlv::{TLVWrite, TagType, TlvError, TlvErrorCode, ToTLV};
use rs_matter::utils::futures::{Either, select};

use crate::channel::Shared;
use crate::table::Table;
use crate::tlv::{ValueTlv, value_from_tlv};

/// The node metadata view over the table.
pub(crate) struct TableMetadata(pub(crate) Rc<RefCell<Table>>);

impl Metadata for TableMetadata {
    fn access<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&Node<'_>) -> R,
    {
        let table = self.0.borrow();
        f(&Node::new(table.endpoints()))
    }
}

/// The handler of the aggregator and the product's endpoints.
pub(crate) struct DynamicHandler<'a> {
    table: Rc<RefCell<Table>>,
    shared: Arc<Shared>,
    timeout: Duration,
    /// The node, whose fabrics hold the groups; a build without groups never looks at it.
    #[cfg_attr(not(feature = "groups"), allow(dead_code))]
    matter: &'a Matter<'a>,
}

impl<'a> DynamicHandler<'a> {
    /// A handler over `table` on the node `matter`, reporting to the product through
    /// `shared`, giving the product `timeout` to answer a command or a write.
    pub(crate) fn new(
        table: Rc<RefCell<Table>>,
        shared: Arc<Shared>,
        timeout: Duration,
        matter: &'a Matter<'a>,
    ) -> Self {
        Self {
            table,
            shared,
            timeout,
            matter,
        }
    }

    /// Whether the request of `ctx` arrived for a group, over a group session: nobody waits
    /// for an answer to it.
    #[cfg(feature = "groups")]
    fn for_a_group(&self, ctx: &impl InvokeContext) -> bool {
        use rs_matter::Transaction as _;
        use rs_matter::transport::session::SessionMode;

        let transaction = ctx.transaction_id();
        transaction
            .with_state(self.matter, |state| {
                Ok(matches!(
                    transaction.session(state.sessions).get_session_mode(),
                    SessionMode::Group { .. }
                ))
            })
            .unwrap_or(false)
    }

    /// Hands a command of the Groups cluster to rs-matter's handler of it, which keeps the
    /// group table of the fabric and stores it.
    #[cfg(feature = "groups")]
    fn invoke_groups(
        &self,
        ctx: impl InvokeContext,
        reply: impl InvokeReply,
    ) -> Result<(), DmError> {
        use rs_matter::dm::clusters::groups::GroupsHandler;
        use rs_matter::dm::clusters::identify::IdentifyStatus;
        use rs_matter::dm::{Dataver, Handler as _};

        /// Whether the endpoint of the command identifies itself right now, which
        /// `AddGroupIfIdentifying` asks.
        struct Identifying(bool);

        impl IdentifyStatus for Identifying {
            fn is_identifying(&self) -> bool {
                self.0
            }
        }

        let identifying = Identifying(self.table.borrow().identifying(ctx.cmd().endpoint_id));
        // The cluster has no attribute that changes, and its reads are answered from the
        // table: the data version of this handler is never looked at.
        let changes_the_table = matches!(ctx.cmd().cmd_id, 0x00 | 0x03 | 0x04 | 0x05);
        GroupsHandler::new_with_identify(Dataver::new(0), self.matter, &identifying)
            .adapt()
            .invoke(&ctx, reply)?;
        if changes_the_table {
            // AddGroup, RemoveGroup, RemoveAllGroups and AddGroupIfIdentifying change what
            // the root endpoint shows as `GroupTable` of Group Key Management. rs-matter's
            // handler does not say so, and a subscriber would keep the old table.
            /// The Group Key Management cluster of the root endpoint and its `GroupTable`.
            const GROUP_KEY_MANAGEMENT: u32 = 0x003F;
            const GROUP_TABLE: u32 = 0x0001;
            ctx.notify_attr_changed(0, GROUP_KEY_MANAGEMENT, GROUP_TABLE);
        }
        Ok(())
    }

    /// Waits for the product's response to `correlation`, at most for the timeout.
    pub(crate) async fn response(
        &self,
        correlation: matter_rs_engine::Correlation,
    ) -> Result<Response, DmError> {
        let timeout = embassy_time::Duration::from_millis(
            u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX),
        );
        match select(
            self.shared.await_response(correlation),
            Timer::after(timeout),
        )
        .await
        {
            Either::First(Some(response)) => Ok(response),
            Either::First(None) => {
                log::warn!("request {correlation}: the node stopped before the product answered");
                Err(status_error(ImStatusErrorCode::Failure))
            }
            Either::Second(()) => {
                self.shared.forget(correlation);
                log::warn!(
                    "request {correlation}: no response from the product within {:?}, answering Failure",
                    self.timeout
                );
                Err(status_error(ImStatusErrorCode::Failure))
            }
        }
    }
}

fn fabric_of(fab_idx: u8) -> Option<FabricIndex> {
    (fab_idx != 0).then(|| FabricIndex::new(fab_idx))
}

/// The handler error that makes the Interaction Model answer with `status`.
fn status_error(status: ImStatusErrorCode) -> DmError {
    DmErrorCode::Status(status).into()
}

/// The rs-matter error that makes the Interaction Model answer with `status`.
///
/// A handler error carries the status for the client itself, so every failure status the
/// facade and rs-matter both know reaches the client unchanged. The two statuses rs-matter
/// does not know (`PersistFailReject`, `PersistFailAccept`), a status added to the facade
/// later, and `Success`, which is no failure, reach the client as `Failure`.
pub(crate) fn error_for_status(status: Status) -> DmError {
    let status = match status {
        Status::InvalidSubscription => ImStatusErrorCode::InvalidSubscription,
        Status::UnsupportedAccess => ImStatusErrorCode::UnsupportedAccess,
        Status::UnsupportedEndpoint => ImStatusErrorCode::UnsupportedEndpoint,
        Status::InvalidAction => ImStatusErrorCode::InvalidAction,
        Status::UnsupportedCommand => ImStatusErrorCode::UnsupportedCommand,
        Status::InvalidCommand => ImStatusErrorCode::InvalidCommand,
        Status::UnsupportedAttribute => ImStatusErrorCode::UnsupportedAttribute,
        Status::ConstraintError => ImStatusErrorCode::ConstraintError,
        Status::UnsupportedWrite => ImStatusErrorCode::UnsupportedWrite,
        Status::ResourceExhausted => ImStatusErrorCode::ResourceExhausted,
        Status::NotFound => ImStatusErrorCode::NotFound,
        Status::UnreportableAttribute => ImStatusErrorCode::UnreportableAttribute,
        Status::InvalidDataType => ImStatusErrorCode::InvalidDataType,
        Status::UnsupportedRead => ImStatusErrorCode::UnsupportedRead,
        Status::DataVersionMismatch => ImStatusErrorCode::DataVersionMismatch,
        Status::Timeout => ImStatusErrorCode::Timeout,
        Status::Busy => ImStatusErrorCode::Busy,
        Status::AccessRestricted => ImStatusErrorCode::AccessRestricted,
        Status::UnsupportedCluster => ImStatusErrorCode::UnsupportedCluster,
        Status::NoUpstreamSubscription => ImStatusErrorCode::NoUpstreamSubscription,
        Status::NeedsTimedInteraction => ImStatusErrorCode::NeedsTimedInteraction,
        Status::UnsupportedEvent => ImStatusErrorCode::UnsupportedEvent,
        Status::PathsExhausted => ImStatusErrorCode::PathsExhausted,
        Status::TimedRequestMismatch => ImStatusErrorCode::TimedRequestMisMatch,
        Status::FailsafeRequired => ImStatusErrorCode::FailSafeRequired,
        Status::InvalidInState => ImStatusErrorCode::InvalidInState,
        Status::NoCommandResponse => ImStatusErrorCode::NoCommandResponse,
        Status::DynamicConstraintError => ImStatusErrorCode::DynamicConstraintError,
        Status::AlreadyExists => ImStatusErrorCode::AlreadyExists,
        Status::InvalidTransportType => ImStatusErrorCode::InvalidTransportType,
        _ => ImStatusErrorCode::Failure,
    };
    status_error(status)
}

/// The room, in bytes, that stays free in the report buffer behind every attribute this handler
/// writes.
///
/// rs-matter keeps a reserve at the end of a report for the closing elements of the message,
/// but closes the list of attribute reports and opens the list of event reports before it
/// releases that reserve: one byte for the end of the attribute reports, two for the start of
/// the event reports and one for their end. When the last attribute of a report fills the
/// buffer to within those four bytes, the report fails with `NoSpace` instead of continuing in
/// another message; a read is abandoned, a subscription is dropped while it is primed. The
/// content of a report follows from the node's endpoints and the request alone, so a
/// controller that retries meets the same failure again. Seen at the pinned revision with
/// twenty bridged devices and a wildcard subscription.
///
/// A wildcard report ends with the highest endpoint, which this handler serves. Refusing an
/// attribute that would leave less than this room makes rs-matter start the next message
/// with it, where it fits with room to spare. The value is the four bytes and as many again.
const REPORT_TAIL_ROOM: usize = 8;

/// The two container ends that complete an attribute report after its value.
const REPORT_END_LEN: usize = 2;

/// A read reply that completes only when [`REPORT_TAIL_ROOM`] bytes stay free behind it, and
/// is `NoSpace` otherwise, the error on which rs-matter continues in the next message.
struct WithTailRoom<R>(R);

impl<R: Reply> WithTailRoom<R> {
    /// Checks that the end of the attribute report and the room behind it fit, by writing
    /// that many bytes and taking them back.
    fn check_room(&mut self) -> Result<(), TlvError> {
        let mut tw = self.0.writer();
        let tail = tw.get_tail();
        let fits = (0..REPORT_END_LEN + REPORT_TAIL_ROOM).try_for_each(|_| tw.write(0));
        tw.rewind_to(tail);
        fits.map_err(|_| TlvErrorCode::NoSpace.into())
    }
}

impl<R: Reply> Reply for WithTailRoom<R> {
    const TAG: TagType = R::TAG;

    fn set<T: ToTLV>(mut self, value: T) -> Result<(), TlvError> {
        value.to_tlv(&Self::TAG, self.0.writer())?;
        self.complete()
    }

    fn reset(&mut self) {
        self.0.reset();
    }

    fn writer(&mut self) -> impl TLVWrite + Send + '_ {
        self.0.writer()
    }

    fn complete(mut self) -> Result<(), TlvError> {
        self.check_room()?;
        self.0.complete()
    }
}

/// Writes `value` as the reply to `attr`, honouring the array read protocol: an empty array
/// first, then one element per index until the end.
fn reply_with_value(
    attr: &AttrDetails,
    value: &Value,
    mut writer: impl Reply,
) -> Result<(), DmError> {
    match attr.list_index.clone().map(|index| index.into_option()) {
        None => Ok(writer.set(ValueTlv(value))?),
        Some(None) => {
            let tag = writer.tag().clone();
            {
                let mut tw = writer.writer();
                tw.start_array(&tag)?;
                tw.end_container()?;
            }
            Ok(writer.complete()?)
        }
        Some(Some(index)) => match value {
            Value::List(items) => match items.get(usize::from(index)) {
                Some(item) => Ok(writer.set(ValueTlv(item))?),
                None => Err(status_error(ImStatusErrorCode::ConstraintError)),
            },
            _ => Err(status_error(ImStatusErrorCode::InvalidAction)),
        },
    }
}

impl AsyncHandler for DynamicHandler<'_> {
    async fn read(&self, ctx: impl ReadContext, reply: impl ReadReply) -> Result<(), DmError> {
        let attr = ctx.attr();
        // rs-matter's own trace of a read names the endpoint only for the ones it knows at
        // compile time; this line is what tells which bridged endpoint a controller asked.
        log::debug!(
            "read: endpoint {} cluster {:#06X} attribute {:#06X}",
            attr.endpoint_id,
            attr.cluster_id,
            attr.attr_id
        );
        let (dataver, value) = {
            let table = self.table.borrow();
            let dataver = table.dataver(attr.endpoint_id, attr.cluster_id)?;
            let value = if attr.is_system() {
                None
            } else {
                Some(table.read(attr.endpoint_id, attr.cluster_id, attr.attr_id)?)
            };
            (dataver, value)
        };
        let Some(writer) = reply.with_dataver(dataver)? else {
            return Ok(());
        };
        let writer = WithTailRoom(writer);
        match value {
            None => attr.cluster(ctx.metadata(), |cluster| cluster.read(attr, writer)),
            Some(value) => reply_with_value(attr, &value, writer),
        }
    }

    async fn write(&self, ctx: impl WriteContext) -> Result<(), DmError> {
        let attr = ctx.attr();
        let (endpoint, cluster, attribute) = (attr.endpoint_id, attr.cluster_id, attr.attr_id);
        {
            let table = self.table.borrow();
            let dataver = table.dataver(endpoint, cluster)?;
            attr.check_dataver(dataver)?;
            if attr.is_system() {
                return Err(status_error(ImStatusErrorCode::InvalidAction));
            }
            table.check_write(endpoint, cluster, attribute)?;
        }
        if attr.list_index.is_some() {
            // A write of single list elements (chunked list writes) is not supported; the
            // product receives whole values only.
            return Err(status_error(ImStatusErrorCode::InvalidAction));
        }
        let value = value_from_tlv(ctx.data())?;
        let correlation = self.shared.issue();
        self.shared.push_event(Event::WriteRequested {
            correlation,
            endpoint: EndpointId::new(endpoint),
            cluster: ClusterId::new(cluster),
            attribute: AttributeId::new(attribute),
            value: value.clone(),
            fabric: fabric_of(attr.fab_idx),
        });
        let response = self.response(correlation).await?;
        if response.status.is_success() {
            self.table.borrow_mut().store(
                EndpointId::new(endpoint),
                ClusterId::new(cluster),
                AttributeId::new(attribute),
                value,
            );
            Ok(())
        } else {
            Err(error_for_status(response.status))
        }
    }

    async fn invoke(
        &self,
        ctx: impl InvokeContext,
        reply: impl InvokeReply,
    ) -> Result<(), DmError> {
        let cmd = ctx.cmd();
        let (endpoint, cluster, command) = (cmd.endpoint_id, cmd.cluster_id, cmd.cmd_id);
        let response_id = self
            .table
            .borrow()
            .check_command(endpoint, cluster, command)?;
        #[cfg(feature = "groups")]
        if cluster == matter_rs_engine::groups::CLUSTER.raw()
            && self.table.borrow().serves_groups(endpoint)
        {
            return self.invoke_groups(ctx, reply);
        }
        let payload = if ctx.data().is_empty() {
            Value::Null
        } else {
            match value_from_tlv(ctx.data())? {
                Value::Struct(fields) if fields.is_empty() => Value::Null,
                other => other,
            }
        };
        #[cfg(feature = "groups")]
        if self.for_a_group(&ctx) {
            let correlation = self.shared.issue_unawaited();
            log::debug!(
                "command {command:#06X} of cluster {cluster:#06X} for a group reaches endpoint \
                 {endpoint} as request {correlation}"
            );
            self.shared.push_event(Event::CommandInvoked {
                correlation,
                endpoint: EndpointId::new(endpoint),
                cluster: ClusterId::new(cluster),
                command: CommandId::new(command),
                payload,
                fabric: fabric_of(cmd.fab_idx),
            });
            return Ok(());
        }
        let correlation = self.shared.issue();
        self.shared.push_event(Event::CommandInvoked {
            correlation,
            endpoint: EndpointId::new(endpoint),
            cluster: ClusterId::new(cluster),
            command: CommandId::new(command),
            payload,
            fabric: fabric_of(cmd.fab_idx),
        });
        let response = self.response(correlation).await?;
        if !response.status.is_success() {
            return Err(error_for_status(response.status));
        }
        match (response.payload, response_id) {
            (Some(payload), Some(response_id)) => {
                Ok(reply.with_command(response_id)?.set(ValueTlv(&payload))?)
            }
            (Some(_), None) => {
                log::warn!(
                    "command {command:#06X} of cluster {cluster:#06X} on endpoint {endpoint}: \
                     the response payload is dropped because the engine knows no response \
                     command id for it"
                );
                Ok(())
            }
            (None, _) => Ok(()),
        }
    }

    fn bump_dataver(&self, ctx: impl MatchContext) {
        self.table.borrow().bump(ctx.endpt(), ctx.cluster());
    }
}

#[cfg(test)]
mod tests {
    use matter_rs_engine::Status;
    use rs_matter::dm::{DmErrorCode, ImStatusErrorCode, Reply};
    use rs_matter::tlv::{TLVTag, TLVWrite, TagType, TlvError, TlvErrorCode, ToTLV};
    use rs_matter::utils::storage::WriteBuf;

    use super::{REPORT_END_LEN, REPORT_TAIL_ROOM, WithTailRoom, error_for_status};

    /// A reply over a buffer that completes like rs-matter's attribute reply: two container
    /// ends behind the value.
    struct BufferReply<'a, 'b>(&'a mut WriteBuf<'b>);

    impl Reply for BufferReply<'_, '_> {
        const TAG: TagType = TLVTag::Context(2);

        fn set<T: ToTLV>(mut self, value: T) -> Result<(), TlvError> {
            value.to_tlv(&Self::TAG, self.writer())?;
            self.complete()
        }

        fn reset(&mut self) {
            self.0.reset();
        }

        fn writer(&mut self) -> impl TLVWrite + Send + '_ {
            &mut *self.0
        }

        fn complete(self) -> Result<(), TlvError> {
            self.0.end_container()?;
            self.0.end_container()?;
            Ok(())
        }
    }

    /// The bytes a `u8` value takes under the reply's context tag: control, tag, value.
    const VALUE_LEN: usize = 3;

    /// Writes a `u8` through the guarded reply into a buffer of `size` bytes; returns the
    /// outcome and how many bytes the buffer holds afterwards.
    fn set_into(size: usize) -> (Result<(), TlvErrorCode>, usize) {
        let mut buffer = vec![0_u8; size];
        let mut wb = WriteBuf::new(&mut buffer);
        let outcome = WithTailRoom(BufferReply(&mut wb))
            .set(7_u8)
            .map_err(|error| error.code());
        (outcome, wb.get_tail())
    }

    #[test]
    fn reply_completes_when_the_tail_room_stays_free() {
        let needed = VALUE_LEN + REPORT_END_LEN + REPORT_TAIL_ROOM;
        assert_eq!(set_into(needed), (Ok(()), VALUE_LEN + REPORT_END_LEN));
        assert_eq!(set_into(needed + 100), (Ok(()), VALUE_LEN + REPORT_END_LEN));
    }

    #[test]
    fn reply_is_no_space_when_it_would_end_within_the_tail_room() {
        let needed = VALUE_LEN + REPORT_END_LEN + REPORT_TAIL_ROOM;
        // Every size from "the reply fits exactly" up to one byte short of the room: without
        // the guard the reply would complete and leave the buffer too full to be closed.
        for size in VALUE_LEN + REPORT_END_LEN..needed {
            let (outcome, _) = set_into(size);
            assert_eq!(
                outcome,
                Err(TlvErrorCode::NoSpace),
                "buffer of {size} bytes"
            );
        }
        // A value that does not fit at all stays the same error.
        assert_eq!(set_into(1).0, Err(TlvErrorCode::NoSpace));
    }

    #[test]
    fn manual_reply_is_guarded_like_a_set_value() {
        let write = |size: usize| {
            let mut buffer = vec![0_u8; size];
            let mut wb = WriteBuf::new(&mut buffer);
            let mut reply = WithTailRoom(BufferReply(&mut wb));
            let tag = reply.tag().clone();
            let outcome = (|| {
                {
                    let mut tw = reply.writer();
                    tw.start_array(&tag)?;
                    tw.end_container()?;
                }
                reply.complete()
            })()
            .map_err(|error: TlvError| error.code());
            (outcome, wb.get_tail())
        };
        // An empty array under a context tag: control, tag, end.
        let needed = 3 + REPORT_END_LEN + REPORT_TAIL_ROOM;
        assert_eq!(write(needed), (Ok(()), 3 + REPORT_END_LEN));
        assert_eq!(write(needed - 1).0, Err(TlvErrorCode::NoSpace));
    }

    /// The status a handler error makes the Interaction Model answer with.
    fn answered(status: Status) -> ImStatusErrorCode {
        match error_for_status(status).code() {
            DmErrorCode::Status(status) => status,
            other => panic!("{status} became {other:?}, which is no status"),
        }
    }

    #[test]
    fn statuses_reach_the_client_with_their_own_code() {
        // Every status of the facade, found through its wire code.
        let statuses: Vec<Status> = (0..=u8::MAX).filter_map(Status::from_code).collect();
        assert_eq!(statuses.len(), 34);
        for status in statuses {
            let expected = match status {
                // No failure, and the two statuses rs-matter does not know.
                Status::Success | Status::PersistFailReject | Status::PersistFailAccept => {
                    ImStatusErrorCode::Failure as u8
                }
                other => other.code(),
            };
            assert_eq!(answered(status) as u8, expected, "{status}");
        }
        assert_eq!(
            answered(Status::UnsupportedCommand),
            ImStatusErrorCode::UnsupportedCommand
        );
        // Two statuses that were a general failure while rs-matter carried a status to the
        // client as one of its global error codes.
        assert_eq!(
            answered(Status::UnsupportedWrite),
            ImStatusErrorCode::UnsupportedWrite
        );
        assert_eq!(answered(Status::Timeout), ImStatusErrorCode::Timeout);
    }
}
