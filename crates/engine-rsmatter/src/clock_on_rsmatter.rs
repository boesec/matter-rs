//! The node's time as an administrator sees it, in process: a light of this engine on a host
//! whose clock the test sets, and the engine's controller, which reads the light's Time
//! Synchronization cluster and tries to set its time.
//!
//! The clock of the host stands still, and that of the node goes on from it between two of its
//! polls; the times of a test are days apart, so that nothing here depends on how long a test
//! takes. The controller sends no `SetUTCTime` by itself.

use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant, UNIX_EPOCH};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::DeviceUnderControl as _;
use matter_rs_engine::{
    AttributeId, AttributeOutcome, ClusterId, CommandId, CommandPath, ConcreteAttributePath,
    ControllerEvent, ControllerRunning, EndpointId, InvokeResult, MemoryStorage, NodeId,
    PeerStatus, Running, SubscribeRequest, Value,
};

use crate::clock::simulated::{DAY, SimulatedClock, after_build};
use crate::controller_on_rsmatter::{Fixture, Light, accepting, started};

const STEP_TIMEOUT: Duration = Duration::from_secs(120);

const NODE: NodeId = NodeId::new(0x41);
const ROOT: EndpointId = EndpointId::new(0);
const TIME_SYNC: ClusterId = ClusterId::new(0x0038);
const UTC_TIME: AttributeId = AttributeId::new(0);
const GRANULARITY: AttributeId = AttributeId::new(1);
const TIME_SOURCE: AttributeId = AttributeId::new(2);
const SET_UTC_TIME: CommandId = CommandId::new(0);

/// `Granularity` and `TimeSource` of a node without a time, of one with the time of its host
/// and of one that an administrator told the time with milliseconds.
const NO_TIME: (u64, u64) = (0, 0);
const OF_THE_HOST: (u64, u64) = (1, 1);
const OF_AN_ADMIN: (u64, u64) = (2, 2);

/// The answer of a node that does not take the time it is given: `Failure` with the cluster's
/// `TimeNotAccepted`.
const NOT_ACCEPTED: PeerStatus = PeerStatus {
    code: 1,
    cluster_code: Some(2),
};

/// A light on a host with a clock of its own, commissioned to a controller.
struct Bench {
    controller: Box<dyn ControllerRunning>,
    node: Box<dyn Running>,
    _fixture: Fixture,
    _light: Light,
}

impl Bench {
    fn new(host: &SimulatedClock) -> Self {
        let light = Light::on_clock(host.reader());
        let fixture = Fixture::new();
        let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
        block_on_within(
            controller.commission(light.pairing_target(), NODE, accepting()),
            STEP_TIMEOUT,
        )
        .expect("the light is commissioned");
        Self {
            controller,
            node,
            _fixture: fixture,
            _light: light,
        }
    }

    fn read(&self, attribute: AttributeId) -> Value {
        let path = ConcreteAttributePath::new(ROOT, TIME_SYNC, attribute);
        let mut reports =
            block_on_within(self.controller.read(NODE, vec![path.into()]), STEP_TIMEOUT)
                .expect("the light answers");
        match reports.remove(0).outcome {
            AttributeOutcome::Value { value, .. } => value,
            AttributeOutcome::Status(status) => panic!("{attribute:?}: {status:?}"),
        }
    }

    /// `Granularity` and `TimeSource`.
    fn says(&self) -> (u64, u64) {
        let number = |attribute| u64::try_from(self.read(attribute)).expect("a number");
        (number(GRANULARITY), number(TIME_SOURCE))
    }

    /// Expects the light to have the time `expected`.
    fn expect_time(&self, expected: u64) {
        let now = u64::try_from(self.read(UTC_TIME)).expect("a time");
        assert!(
            (expected..expected + DAY * 1_000_000).contains(&now),
            "{now} instead of {expected}"
        );
    }

    /// Sends `SetUTCTime` with a granularity of milliseconds.
    fn set_time(&self, time: u64) -> PeerStatus {
        let fields = Value::Struct(vec![(0, Value::U64(time)), (1, Value::U8(3))]);
        let command = CommandPath::new(ROOT, TIME_SYNC, SET_UTC_TIME);
        match block_on_within(
            self.controller.invoke(NODE, command, fields, None),
            STEP_TIMEOUT,
        )
        .expect("the light answers")
        {
            InvokeResult::Status(status) => status,
            other @ InvokeResult::Response { .. } => panic!("{other:?}"),
        }
    }

    /// Waits until a subscription reports `TimeSource` as `source`.
    fn reported(&self, source: u64) {
        let deadline = Instant::now() + STEP_TIMEOUT;
        let path = ConcreteAttributePath::new(ROOT, TIME_SYNC, TIME_SOURCE);
        let mut event = pin!(self.controller.next_event());
        loop {
            let mut context = Context::from_waker(Waker::noop());
            if let Poll::Ready(next) = event.as_mut().poll(&mut context) {
                if let ControllerEvent::Report { attributes, .. } =
                    next.expect("the controller runs")
                    && attributes.iter().any(|report| {
                        report.path == path
                            && report.value().cloned().map(u64::try_from) == Some(Ok(source))
                    })
                {
                    return;
                }
                event.set(self.controller.next_event());
                continue;
            }
            assert!(Instant::now() < deadline, "source {source} is not reported");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = block_on_within(self.node.stop(), STEP_TIMEOUT);
    }
}

/// The node has the time of its host without anybody telling it, and follows a correction in
/// both directions. An administrator with another time is told that it is not accepted, and
/// what the node says about its time stays what it goes by.
#[test]
fn a_node_has_the_time_of_its_host() {
    let host = SimulatedClock::at(after_build(100));
    let bench = Bench::new(&host);
    bench.expect_time(after_build(100));
    assert_eq!(bench.says(), OF_THE_HOST);

    for wrong in [after_build(900), after_build(3), 0] {
        assert_eq!(bench.set_time(wrong), NOT_ACCEPTED);
        bench.expect_time(after_build(100));
        assert_eq!(bench.says(), OF_THE_HOST);
    }

    for days in [130, 70] {
        host.set(after_build(days));
        bench.expect_time(after_build(days));
        assert_eq!(bench.says(), OF_THE_HOST);
    }
}

/// On a host whose clock was never set the node has no time until an administrator gives it
/// one. Once the clock of the host is set, it counts, and subscribers are told.
#[test]
fn a_host_takes_over_once_its_clock_is_set() {
    let host = SimulatedClock::unset();
    let bench = Bench::new(&host);
    assert_eq!(bench.read(UTC_TIME), Value::Null);
    assert_eq!(bench.says(), NO_TIME);

    assert_eq!(bench.set_time(after_build(900)), PeerStatus::SUCCESS);
    bench.expect_time(after_build(900));
    assert_eq!(bench.says(), OF_AN_ADMIN);

    block_on_within(
        bench.controller.subscribe(
            NODE,
            SubscribeRequest {
                attributes: vec![ConcreteAttributePath::new(ROOT, TIME_SYNC, TIME_SOURCE).into()],
                events: vec![],
                min_interval: Duration::ZERO,
                max_interval: Duration::from_secs(600),
                event_min: None,
                keep_subscriptions: false,
            },
        ),
        STEP_TIMEOUT,
    )
    .expect("the light accepts the subscription");
    bench.reported(OF_AN_ADMIN.1);

    host.set(after_build(100));
    bench.expect_time(after_build(100));
    assert_eq!(bench.says(), OF_THE_HOST);
    bench.reported(OF_THE_HOST.1);
    assert_eq!(bench.set_time(after_build(900)), NOT_ACCEPTED);

    // A host that loses its clock again: the node keeps its time and takes another one.
    host.show(UNIX_EPOCH);
    bench.expect_time(after_build(100));
    assert_eq!(bench.set_time(after_build(500)), PeerStatus::SUCCESS);
    bench.expect_time(after_build(500));
    assert_eq!(bench.says(), OF_AN_ADMIN);
}
