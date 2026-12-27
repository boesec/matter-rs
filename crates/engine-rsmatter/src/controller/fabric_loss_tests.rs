//! The controller's fabric is removed from the node's fabric table, without a network: the
//! controller of the engine thread on a node that runs nothing. The table is changed by hand,
//! as rs-matter changes it when an administrator of another fabric sends `RemoveFabric`, and
//! the controller is looked at as the engine thread looks at it after every poll.

use std::future::{Future, pending};
use std::num::NonZeroU8;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use embassy_time::{Timer, with_timeout};
use matter_rs_engine::{ControllerEvent, Error, NodeId, StopReason, SubscriptionLossCause};
use rs_matter::cert::r#gen::VALID_FOREVER;
use rs_matter::crypto::{
    CanonAeadKeyRef, CanonPkcSecretKey, Crypto, SecretKey, SigningSecretKey, test_only_crypto,
};
use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
use rs_matter::fabric::FabricPersist;
use rs_matter::onboard::cac::RcacGenerator;
use rs_matter::onboard::noc::NocGenerator;
use rs_matter::utils::futures::select;

use super::super::fabric;
use super::super::interact::Primed;
use super::tests::Bench;
use super::{MAX_RESTORE_DELAY, RESTORE_DELAY, restore_delay};
use crate::channel::Reply;
use crate::matter::new_matter;
use crate::node::block_on;
use crate::store::{FacadeKvStore, KeyIndex};

const DEVICE: NodeId = NodeId::new(0x4001);
const OTHER: NodeId = NodeId::new(0x4002);
const THIRD: NodeId = NodeId::new(0x4003);

/// How many fabrics the node's table takes, the controller's included. Written out here and
/// not taken from the constant under test.
const FABRICS: usize = 16;

/// How long a test waits for something that has to happen. Far more than it takes: only a
/// defect makes a test wait this long.
const PATIENCE: embassy_time::Duration = embassy_time::Duration::from_secs(120);

/// The persistence of the bench's node, as the engine thread has it.
macro_rules! kv {
    ($bench:expr) => {{
        let index = Arc::new(KeyIndex::load(Arc::clone(&$bench.storage)).expect("key index"));
        $bench
            .matter
            .kv(FacadeKvStore::new(Arc::clone(&$bench.storage), index))
    }};
}

fn poll<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

/// Takes the controller's fabric out of the node's fabric table, with its sessions and its
/// stored entry: what rs-matter does when an administrator of another fabric removes it.
fn take_away(bench: &Bench) -> NonZeroU8 {
    let index = bench
        .controller
        .hidden_fabric()
        .expect("the table holds the controller's fabric");
    let kv = kv!(bench);
    bench.matter.with_state(|state| {
        state.fabrics.remove(index).expect("the fabric is removed");
        state.sessions.remove_for_fabric(index, None);
    });
    let mut persist = FabricPersist::new(&kv);
    persist.remove(index).expect("the stored fabric is removed");
    persist.run().expect("the storage is written");
    index
}

/// Adds the fabric of another administrator to the node's fabric table.
fn foreign(bench: &Bench, fabric_id: u64) -> NonZeroU8 {
    const NODE: u64 = 0x77;
    let crypto = test_only_crypto();
    let mut rcac_buffer = [0_u8; 1024];
    let mut rcac_generator = RcacGenerator::new(&mut rcac_buffer);
    let (rcac_key, rcac) = rcac_generator
        .generate(&crypto, fabric_id, VALID_FOREVER)
        .expect("root certificate");
    let node_key = crypto.generate_secret_key().expect("node key");
    let mut node_secret = CanonPkcSecretKey::new();
    node_key
        .write_canon(&mut node_secret)
        .expect("canonical key");
    let mut csr_buffer = [0_u8; 1024];
    let csr = node_key.csr(&mut csr_buffer).expect("csr");
    let mut noc_buffer = [0_u8; 1024];
    let mut generator = NocGenerator::create(rcac_key.reference(), rcac, &[], &mut noc_buffer)
        .expect("noc generator");
    let noc = generator
        .generate(&crypto, csr, NODE, &[], VALID_FOREVER)
        .expect("node certificate");
    bench.matter.with_state(|state| {
        state
            .fabrics
            .add(
                &crypto,
                node_secret.reference(),
                rcac,
                noc,
                &[],
                Some(CanonAeadKeyRef::new(&[0x5A; 16])),
                0xFFF2,
                NODE,
            )
            .expect("the table takes the fabric")
            .fab_idx()
    })
}

fn fabric_count(bench: &Bench) -> usize {
    bench
        .matter
        .with_state(|state| state.fabrics.iter().count())
}

#[test]
fn the_delay_grows_from_nothing_and_stays_bounded() {
    assert_eq!(restore_delay(0), Duration::ZERO);
    assert_eq!(restore_delay(1), RESTORE_DELAY);
    assert_eq!(restore_delay(2), RESTORE_DELAY * 2);
    assert_eq!(restore_delay(3), RESTORE_DELAY * 4);
    assert_eq!(restore_delay(9), Duration::from_secs(256));
    assert_eq!(restore_delay(10), MAX_RESTORE_DELAY);
    for step in 0..200 {
        assert!(
            restore_delay(step) <= restore_delay(step + 1),
            "step {step}"
        );
        assert!(restore_delay(step) <= MAX_RESTORE_DELAY, "step {step}");
    }
    assert_eq!(restore_delay(u32::MAX), MAX_RESTORE_DELAY);
}

/// Another administrator removes the controller's fabric while a subscription is
/// established, another is being set up and a commissioning runs. The next look at the node
/// ends all three and reports the loss, once; the job installs the fabric again in its next
/// poll, under a new index that is hidden from the node's view and persisted, and the
/// controller goes on with it.
#[test]
fn a_removed_fabric_ends_what_stood_on_it_and_is_installed_again_at_once() {
    let bench = Bench::holding(4, None);
    let crypto = test_only_crypto();
    let kv = kv!(bench);
    let info = |bench: &Bench| {
        let active = bench.controller.active.borrow();
        active
            .as_ref()
            .expect("the controller is started")
            .info
            .clone()
    };
    let before = info(&bench);
    let session = bench.open_session(DEVICE);
    let established = bench.subscribe_over(DEVICE, 7, session);
    let (pending_subscription, end) = bench.controller.reserve_subscription(OTHER).unwrap();
    let cancel = bench.controller.begin_commissioning(THIRD).unwrap();
    let _ = bench.events();
    let mut job = pin!(bench.controller.keep_fabric(&bench.matter, &crypto, &kv));
    assert!(poll(job.as_mut()).is_pending());
    bench.controller.check_fabric(&bench.matter);
    assert_eq!(bench.events(), [], "a fabric that is there is no news");

    let old = take_away(&bench);
    bench.controller.check_fabric(&bench.matter);

    assert_eq!(bench.controller.hidden_fabric(), None);
    assert_eq!(bench.controller.fabric_index(), Err(Error::FabricMissing));
    assert_eq!(
        bench.events(),
        [
            ControllerEvent::SubscriptionLost {
                subscription: established,
                node: DEVICE,
                cause: SubscriptionLossCause::SessionLost,
            },
            ControllerEvent::FabricLost,
        ]
    );
    assert!(end.is_raised(), "the subscription being set up is ended");
    assert!(cancel.is_raised(), "the commissioning is cancelled");
    assert!(
        bench
            .controller
            .subscription_deadline(established)
            .is_none()
    );
    assert!(
        bench
            .controller
            .subscription_deadline(pending_subscription)
            .is_none()
    );
    bench.controller.check_fabric(&bench.matter);
    assert_eq!(bench.events(), [], "the loss is reported once");

    assert!(poll(job.as_mut()).is_pending());

    assert_eq!(bench.events(), [ControllerEvent::FabricRestored]);
    let new = bench.controller.fabric_index().expect("the fabric is back");
    assert_ne!(new, old, "rs-matter does not hand the index out again");
    assert_eq!(bench.controller.hidden_fabric(), Some(new));
    assert_eq!(info(&bench), before, "it is the fabric from before");
    // A node that starts on this storage finds the fabric where it is now.
    let restarted = new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540);
    let index = Arc::new(KeyIndex::load(Arc::clone(&bench.storage)).unwrap());
    let restarted_kv = restarted.kv(FacadeKvStore::new(Arc::clone(&bench.storage), index));
    restarted.startup(&restarted_kv).unwrap();
    assert_eq!(fabric::stored_index(&restarted, &bench.storage), Some(new));
    // And the controller goes on: sessions and subscriptions stand on the new entry.
    let session = bench.open_session(DEVICE);
    let again = bench.subscribe_over(DEVICE, 8, session);
    assert_ne!(again, established);
    bench.controller.check_fabric(&bench.matter);
    assert!(poll(job.as_mut()).is_pending());
    assert!(
        !bench
            .events()
            .iter()
            .any(|event| matches!(event, ControllerEvent::FabricLost)),
        "the fabric that came back stays"
    );
}

/// The fabric table is full when the fabric is to be installed again: that is reported once,
/// however often the node is looked at and the job is polled, and the controller stays
/// without its fabric. The moment the table has room the fabric is back, without waiting
/// for the delay.
#[test]
fn a_full_table_is_reported_once_and_the_fabric_returns_when_there_is_room() {
    let bench = Bench::holding(4, None);
    let crypto = test_only_crypto();
    let kv = kv!(bench);
    for number in 1..FABRICS {
        foreign(&bench, 0x100 + u64::try_from(number).unwrap());
    }
    assert_eq!(fabric_count(&bench), FABRICS);
    let _ = bench.events();
    let mut job = pin!(bench.controller.keep_fabric(&bench.matter, &crypto, &kv));
    assert!(poll(job.as_mut()).is_pending());

    take_away(&bench);
    // Somebody else takes the place before the controller does.
    let late = foreign(&bench, 0x200);
    bench.controller.check_fabric(&bench.matter);
    assert!(poll(job.as_mut()).is_pending());

    assert_eq!(
        bench.events(),
        [
            ControllerEvent::FabricLost,
            ControllerEvent::FabricRestoreFailed {
                error: Error::CapacityExceeded { what: "fabrics" },
            },
        ]
    );
    for _ in 0..5 {
        bench.controller.check_fabric(&bench.matter);
        assert!(poll(job.as_mut()).is_pending());
    }
    assert_eq!(bench.events(), [], "the reason is reported once");
    assert_eq!(bench.controller.fabric_index(), Err(Error::FabricMissing));
    assert_eq!(fabric_count(&bench), FABRICS);

    bench
        .matter
        .with_state(|state| state.fabrics.remove(late))
        .expect("a fabric leaves the table");
    bench.controller.check_fabric(&bench.matter);
    assert!(poll(job.as_mut()).is_pending());

    assert_eq!(bench.events(), [ControllerEvent::FabricRestored]);
    assert!(bench.controller.fabric_index().is_ok());
    assert_eq!(fabric_count(&bench), FABRICS, "nobody else lost a place");
}

/// Removed a second time right after it came back: the fabric is not installed again in the
/// same breath but after the delay, and it does come back.
#[test]
fn a_fabric_removed_again_right_away_returns_after_a_delay() {
    let bench = Bench::holding(4, None);
    let crypto = test_only_crypto();
    let kv = kv!(bench);
    let mut job = pin!(bench.controller.keep_fabric(&bench.matter, &crypto, &kv));
    take_away(&bench);
    bench.controller.check_fabric(&bench.matter);
    assert!(poll(job.as_mut()).is_pending());
    assert_eq!(
        bench.events(),
        [ControllerEvent::FabricLost, ControllerEvent::FabricRestored],
        "the first time there is no delay"
    );

    let removed = Instant::now();
    take_away(&bench);
    bench.controller.check_fabric(&bench.matter);
    assert!(poll(job.as_mut()).is_pending());
    assert_eq!(
        bench.events(),
        [ControllerEvent::FabricLost],
        "the second time the job waits first"
    );

    let back = async {
        while bench.controller.hidden_fabric().is_none() {
            Timer::after(embassy_time::Duration::from_millis(5)).await;
        }
    };
    block_on(with_timeout(PATIENCE, select(job.as_mut(), back))).expect("the fabric comes back");
    assert!(
        removed.elapsed() >= RESTORE_DELAY,
        "after {:?}",
        removed.elapsed()
    );
    assert_eq!(bench.events(), [ControllerEvent::FabricRestored]);
    assert_eq!(bench.controller.recovery.borrow().streak, 2);
}

/// A subscription whose device has not answered yet when the fabric goes is answered with
/// the reason, not as an unreachable node, and holds no place afterwards.
#[test]
fn a_subscription_that_is_being_set_up_ends_with_the_reason() {
    let bench = Bench::holding(1, None);
    let (id, end) = bench.controller.reserve_subscription(DEVICE).unwrap();
    let (reply, mut answer) = Reply::new();
    let mut task = pin!(bench.controller.subscribe(
        DEVICE,
        id,
        &end,
        reply,
        pending::<Result<Primed, Error>>,
        || None,
    ));
    assert!(
        poll(task.as_mut()).is_pending(),
        "the device is being asked"
    );

    take_away(&bench);
    bench.controller.check_fabric(&bench.matter);

    assert!(poll(task.as_mut()).is_ready());
    assert_eq!(
        poll(Pin::new(&mut answer)),
        Poll::Ready(Some(Err(Error::FabricMissing)))
    );
    assert_eq!(bench.events(), [ControllerEvent::FabricLost]);
    // The one place for a subscription is free again.
    bench
        .controller
        .reserve_subscription(DEVICE)
        .expect("the place is free");
}

/// The fabrics of other administrators, and the sessions on them, are none of the
/// controller's business when it loses its own and takes it back.
#[test]
fn other_fabrics_and_their_sessions_stay_as_they_are() {
    let bench = Bench::holding(4, None);
    let crypto = test_only_crypto();
    let kv = kv!(bench);
    let other = foreign(&bench, 0x99);
    let theirs = bench.open_session_on(other, NodeId::new(0x77));
    bench.open_session(DEVICE);
    let mut job = pin!(bench.controller.keep_fabric(&bench.matter, &crypto, &kv));

    take_away(&bench);
    bench.controller.check_fabric(&bench.matter);
    assert!(poll(job.as_mut()).is_pending());

    assert_eq!(
        bench.events(),
        [ControllerEvent::FabricLost, ControllerEvent::FabricRestored]
    );
    assert_eq!(bench.sessions(), [theirs]);
    let fabric_id = bench.matter.with_state(|state| {
        state
            .fabrics
            .get(other)
            .map(rs_matter::fabric::Fabric::fabric_id)
    });
    assert_eq!(fabric_id, Some(0x99));
    assert_ne!(bench.controller.hidden_fabric(), Some(other));
    assert_eq!(fabric_count(&bench), 2);
}

/// The fabric of a controller that is not started is only no longer hidden: nothing is
/// reported to anybody and nothing is installed.
#[test]
fn the_fabric_of_a_controller_that_is_not_started_is_left_removed() {
    let bench = Bench::holding(4, None);
    let crypto = test_only_crypto();
    let kv = kv!(bench);
    bench.controller.finish(StopReason::Requested);
    let _ = bench.events();
    let mut job = pin!(bench.controller.keep_fabric(&bench.matter, &crypto, &kv));

    take_away(&bench);
    bench.controller.check_fabric(&bench.matter);
    assert!(poll(job.as_mut()).is_pending());

    assert_eq!(bench.controller.hidden_fabric(), None);
    assert_eq!(bench.controller.fabric_index(), Err(Error::NotRunning));
    assert_eq!(fabric_count(&bench), 0);
    assert_eq!(bench.events(), []);
}
