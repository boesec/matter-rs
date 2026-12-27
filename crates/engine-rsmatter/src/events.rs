//! The size of rs-matter's event store.
//!
//! rs-matter keeps the events a node emits in three ring buffers of `N` bytes each, one per
//! priority, and fixes `N` at compile time (`Events<N>`, carried by `InteractionModelState`).
//! A client that reads events without a subscription sees only what is still in the rings, so
//! the rings must hold the longest burst of events the product emits before a client can read
//! them. The burst that sets the size is a Switch press sequence: the MQTT import turns the
//! longest press it reports, a quadruple press, into twelve Switch cluster events at once.
//!
//! How rs-matter fills the rings (see `EventsInner` in `rs-matter-im`'s `events.rs`): every
//! event is written to the debug ring; when that ring is full, its oldest event is evicted and,
//! if its priority is at least Info, moved to the info ring, which evicts its own oldest event
//! the same way into the critical ring, where only critical events move on. The engine emits
//! every product event with Info priority, so a burst lives in the debug and the info ring
//! together, twice `N`; the critical ring holds critical events only and is not counted.

/// The encoded size, in bytes, of the largest Switch cluster event the engine emits, as rs-matter
/// stores it in its rings.
///
/// Measured with rs-matter's own encoder (see the test `switch_event_max_len_is_measured`): an
/// event is a structure of its path (endpoint, cluster and event id), its event number, its
/// priority, its system timestamp and its data. The largest Switch events are
/// `MultiPressOngoing` and `MultiPressComplete` with two `u8` fields; with a 16-bit endpoint id
/// and the event number and timestamp at their largest encoding (64 bits each), one takes
/// 48 bytes. Smaller numbers encode shorter, so real events take at most this.
pub(crate) const SWITCH_EVENT_MAX_LEN: usize = 48;

/// The Switch cluster events of a quadruple press, the longest press the MQTT import reports:
/// `InitialPress` and `ShortRelease` for the first press; `InitialPress`, `MultiPressOngoing`
/// and `ShortRelease` for each of the presses two to four; `MultiPressComplete` at the end.
pub(crate) const QUADRUPLE_PRESS_EVENTS: usize = 2 + 3 * 3 + 1;

/// The switches whose quadruple presses the rings hold at once, pressed at the same time.
pub(crate) const SIMULTANEOUS_SWITCHES: usize = 4;

/// The rings that hold Info events: the debug ring and the info ring (see the module
/// documentation).
const INFO_RINGS: usize = 2;

/// The size of each of rs-matter's three event rings, in bytes.
///
/// Four switches pressed four times at the same time emit 4 × 12 = 48 events. Spread over the
/// two rings that hold Info events, each ring takes 24 of them at 48 bytes, so 1152 bytes per
/// ring and 3456 bytes for the three rings (rs-matter's default, 256 bytes per ring, holds five
/// such events per ring). An older event is evicted first, so whatever was emitted before the
/// burst never pushes out an event of the burst.
pub(crate) const EVENT_BUFFER_SIZE: usize =
    (SIMULTANEOUS_SWITCHES * QUADRUPLE_PRESS_EVENTS).div_ceil(INFO_RINGS) * SWITCH_EVENT_MAX_LEN;

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    use matter_rs_engine::{
        ClusterDescription, ClusterId, DeviceType, DeviceTypeId, EndpointDescription, EndpointId,
        EventId, MemoryStorage, Storage, Value,
    };
    use rs_matter::crypto::{Crypto, test_only_crypto};
    use rs_matter::dm::EVENT_DATA_TAG;
    use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
    use rs_matter::dm::endpoints::{EthSysHandlerBuilder, ROOT_ENDPOINT_ID};
    use rs_matter::dm::networks::SysNetifs;
    use rs_matter::im::encoding::{
        EventData, EventDataTimestamp, EventPath, EventPriority, EventRespTag,
    };
    use rs_matter::im::events::DEFAULT_MAX_EVENTS_BUF_SIZE;
    use rs_matter::im::subscriptions::DEFAULT_MAX_SUBSCRIPTIONS;
    use rs_matter::im::{InteractionModel, InteractionModelState};
    use rs_matter::persist::{EVENT_EPOCH_KEY, KvBlobStore};
    use rs_matter::tlv::{TLVElement, TLVTag, TLVWrite};
    use rs_matter::transport::MatterBuffers;
    use rs_matter::utils::storage::WriteBuf;

    use crate::channel::Shared;
    use crate::handler::{DynamicHandler, TableMetadata};
    use crate::matter::new_matter;
    use crate::node::{block_on, emit};
    use crate::store::{FacadeKvStore, KeyIndex};
    use crate::table::Table;
    use crate::tlv::write_event_fields;

    use super::{
        EVENT_BUFFER_SIZE, QUADRUPLE_PRESS_EVENTS, SIMULTANEOUS_SWITCHES, SWITCH_EVENT_MAX_LEN,
    };

    const SWITCH: ClusterId = ClusterId::new(0x003B);
    const INITIAL_PRESS: u32 = 0x01;
    const LONG_PRESS: u32 = 0x02;
    const SHORT_RELEASE: u32 = 0x03;
    const LONG_RELEASE: u32 = 0x04;
    const MULTI_PRESS_ONGOING: u32 = 0x05;
    const MULTI_PRESS_COMPLETE: u32 = 0x06;
    const PRESSED: u8 = 1;
    const AGGREGATOR: EndpointId = EndpointId::new(1);
    /// The endpoint of the first switch; the others follow.
    const FIRST_SWITCH: u16 = 2;

    /// One Switch event: its id and its fields.
    type SwitchEvent = (u32, Vec<(u32, u8)>);

    fn payload(fields: &[(u32, u8)]) -> Value {
        Value::Struct(
            fields
                .iter()
                .map(|&(tag, v)| (u64::from(tag), Value::U8(v)))
                .collect(),
        )
    }

    /// The Switch events the MQTT import emits for an `n`-fold press of position 1: the
    /// sequence of the Matter Application Cluster Specification, section "Switch".
    fn multi_press(n: u8) -> Vec<SwitchEvent> {
        let mut events = vec![
            (INITIAL_PRESS, vec![(0, PRESSED)]),
            (SHORT_RELEASE, vec![(0, PRESSED)]),
        ];
        for count in 2..=n {
            events.push((INITIAL_PRESS, vec![(0, PRESSED)]));
            events.push((MULTI_PRESS_ONGOING, vec![(0, PRESSED), (1, count)]));
            events.push((SHORT_RELEASE, vec![(0, PRESSED)]));
        }
        events.push((MULTI_PRESS_COMPLETE, vec![(0, PRESSED), (1, n)]));
        events
    }

    /// Encodes an event the way rs-matter's event store does (`EventsInner::push`: the
    /// preamble, then the data written by the emitter, then the end of the structure) and
    /// returns its length.
    fn encoded_len(
        endpoint: u16,
        event: u32,
        event_number: u64,
        timestamp_ms: u64,
        fields: &[(u32, u8)],
    ) -> usize {
        let mut buffer = [0u8; 256];
        let mut wb = WriteBuf::new(&mut buffer);
        EventData {
            path: EventPath {
                endpoint: Some(endpoint),
                cluster: Some(SWITCH.raw()),
                event: Some(event),
                ..Default::default()
            },
            event_number,
            priority: EventPriority::Info,
            timestamp: EventDataTimestamp::SystemTimestamp(timestamp_ms),
            data: TLVElement::new(&[]),
        }
        .write_preamble(&TLVTag::Context(EventRespTag::Data as u8), &mut wb)
        .unwrap();
        write_event_fields(&payload(fields), &EVENT_DATA_TAG, &mut wb).unwrap();
        wb.end_container().unwrap();
        wb.get_tail()
    }

    /// The constant is the encoded size of the largest Switch event at the largest encoding of
    /// every number in it, and no Switch event the engine can emit is larger.
    #[test]
    fn switch_event_max_len_is_measured() {
        let all_events = [
            (INITIAL_PRESS, vec![(0, u8::MAX)]),
            (LONG_PRESS, vec![(0, u8::MAX)]),
            (SHORT_RELEASE, vec![(0, u8::MAX)]),
            (LONG_RELEASE, vec![(0, u8::MAX)]),
            (MULTI_PRESS_ONGOING, vec![(0, u8::MAX), (1, u8::MAX)]),
            (MULTI_PRESS_COMPLETE, vec![(0, u8::MAX), (1, u8::MAX)]),
        ];
        let largest = all_events
            .iter()
            .map(|(event, fields)| encoded_len(u16::MAX, *event, u64::MAX, u64::MAX, fields))
            .max()
            .unwrap();
        assert_eq!(largest, SWITCH_EVENT_MAX_LEN);
        // Small numbers encode shorter: the constant is an upper bound, not a typical size.
        assert!(encoded_len(2, MULTI_PRESS_COMPLETE, 1, 1, &[(0, 1), (1, 4)]) < largest);
    }

    /// The sequence the derivation counts is the one the MQTT import produces.
    #[test]
    fn a_quadruple_press_is_twelve_events() {
        assert_eq!(multi_press(4).len(), QUADRUPLE_PRESS_EVENTS);
        assert_eq!(QUADRUPLE_PRESS_EVENTS, 12);
    }

    /// An Info-priority event as it is read back from the store: endpoint, event id, event
    /// number and fields.
    type Stored = (u16, u32, u64, Vec<(u32, u8)>);

    fn switch_description(id: EndpointId) -> EndpointDescription {
        EndpointDescription {
            id,
            device_types: vec![DeviceType {
                id: DeviceTypeId::new(0x000F),
                revision: 3,
            }],
            clusters: vec![ClusterDescription {
                id: SWITCH,
                revision: 2,
                feature_map: 0x1E,
                attributes: vec![],
                accepted_commands: vec![],
                generated_commands: vec![],
                events: [
                    INITIAL_PRESS,
                    LONG_PRESS,
                    SHORT_RELEASE,
                    LONG_RELEASE,
                    MULTI_PRESS_ONGOING,
                    MULTI_PRESS_COMPLETE,
                ]
                .into_iter()
                .map(EventId::new)
                .collect(),
                manage_writes: vec![],
            }],
            parent: None,
            initial_values: vec![],
            tags: vec![],
            groups: false,
        }
    }

    /// Runs a node's interaction model with event rings of `NE` bytes, emits `bursts` times the
    /// quadruple presses of four switches pressed at the same time through the engine's emit
    /// path, and returns the events of the last burst as emitted, and every Switch event a read
    /// without a subscription finds in the store afterwards.
    ///
    /// The event numbers start beyond 32 bits, so that they take their largest encoding, as
    /// they do on a node whose stored event counter could not be read (rs-matter then starts
    /// from the current time in microseconds).
    fn emit_and_read_back<const NE: usize>(bursts: usize) -> (Vec<Stored>, Vec<Stored>) {
        let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let index = Arc::new(KeyIndex::load(Arc::clone(&storage)).unwrap());
        let first_number: u64 = (u64::from(u32::MAX) + 1).next_multiple_of(10_000);
        {
            let mut kv_store = FacadeKvStore::new(Arc::clone(&storage), Arc::clone(&index));
            let mut epoch = [0u8; 16];
            let mut wb = WriteBuf::new(&mut epoch);
            wb.u64(&TLVTag::Anonymous, first_number).unwrap();
            let len = wb.get_tail();
            let mut scratch = [0u8; 64];
            kv_store
                .store(EVENT_EPOCH_KEY, &epoch[..len], &mut scratch)
                .unwrap();
        }

        let matter = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
        let kv = matter.kv(FacadeKvStore::new(storage, index));
        matter.startup(&kv).unwrap();
        let crypto = test_only_crypto();
        let buffers: MatterBuffers = MatterBuffers::new();
        let im_state: InteractionModelState<DEFAULT_MAX_SUBSCRIPTIONS, NE> =
            InteractionModelState::new();

        let switches: Vec<EndpointId> = (0..SIMULTANEOUS_SWITCHES)
            .map(|i| EndpointId::new(FIRST_SWITCH + u16::try_from(i).unwrap()))
            .collect();
        let table = Rc::new(RefCell::new(Table::new(
            AGGREGATOR,
            SIMULTANEOUS_SWITCHES + 1,
        )));
        for &switch in &switches {
            table.borrow_mut().add(switch_description(switch)).unwrap();
        }
        let handler = DynamicHandler::new(
            Rc::clone(&table),
            Arc::new(Shared::new()),
            Duration::from_millis(100),
            &matter,
        );
        let data_model = (
            TableMetadata(Rc::clone(&table)),
            EthSysHandlerBuilder::new()
                .netif_diag(&SysNetifs)
                .build(&matter, crypto.rand().unwrap())
                .chain(|endpoint, _| endpoint != ROOT_ENDPOINT_ID, handler),
        );
        let im = InteractionModel::new(&matter, &crypto, &buffers, data_model, &kv, &im_state);
        block_on(im.startup()).unwrap();

        // The four sequences interleaved, as switches pressed at the same time report them.
        let sequence = multi_press(4);
        let mut number = first_number;
        let mut last_burst = Vec::new();
        for _ in 0..bursts {
            last_burst.clear();
            for (event, fields) in &sequence {
                for &switch in &switches {
                    emit(&im, switch, SWITCH, EventId::new(*event), &payload(fields)).unwrap();
                    last_burst.push((switch.raw(), *event, number, fields.clone()));
                    number += 1;
                }
            }
        }

        let stored = im_state.events().fetch(|events| {
            events
                .filter(|e| e.path.cluster == Some(SWITCH.raw()))
                .map(|e| {
                    let data = e.data.structure().unwrap();
                    let fields = [0u8, 1]
                        .into_iter()
                        .filter_map(|tag| {
                            data.find_ctx(tag)
                                .ok()
                                .filter(|v| !v.is_empty())
                                .map(|v| (u32::from(tag), v.u8().unwrap()))
                        })
                        .collect();
                    (
                        e.path.endpoint.unwrap(),
                        e.path.event.unwrap(),
                        e.event_number,
                        fields,
                    )
                })
                .collect::<Vec<Stored>>()
        });
        (last_burst, stored)
    }

    /// Four switches pressed four times at the same time: after a first such burst has filled
    /// the rings, every event of a second one, its first included, is still in the store.
    #[test]
    fn quadruple_presses_of_four_switches_are_read_back_whole() {
        let (emitted, stored) = emit_and_read_back::<EVENT_BUFFER_SIZE>(2);
        assert_eq!(
            emitted.len(),
            SIMULTANEOUS_SWITCHES * QUADRUPLE_PRESS_EVENTS
        );
        assert!(
            emitted.iter().all(|e| e.2 > u64::from(u32::MAX)),
            "the event numbers take their largest encoding"
        );
        // The store returns the events in the order they were emitted, oldest first; what is
        // left of the first burst comes before the second.
        let tail = &stored[stored.len() - emitted.len()..];
        assert_eq!(tail, emitted.as_slice());
    }

    /// rs-matter's default ring size loses the first events of the same burst: the test above
    /// tells a sufficient size from an insufficient one.
    #[test]
    fn the_default_ring_size_loses_the_first_events() {
        let (emitted, stored) = emit_and_read_back::<DEFAULT_MAX_EVENTS_BUF_SIZE>(1);
        assert!(stored.len() < emitted.len());
        assert!(!stored.contains(&emitted[0]));
        assert_eq!(stored.last(), emitted.last());
    }
}
