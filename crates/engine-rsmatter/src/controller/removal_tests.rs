//! What removing a node writes to the log: a removal the device confirms logs nothing at
//! `warn` or above, one that fails is not silenced.
//!
//! Each case runs in a process of its own: the logger is one per process, and the other tests
//! of this crate log warnings that are none of the removal's.

use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, ThreadId};
use std::time::Duration;

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::DeviceUnderControl;
use matter_rs_engine::{
    AttributePath, ControllerRunning, Error, EventPath, MemoryStorage, NodeId, Running,
    SubscribeRequest, SubscriptionId, Window,
};

use crate::controller_on_rsmatter::{
    Fixture, HANDED_DISCRIMINATORS, Light, accepting, started, stop, unique_discriminator,
};

const NODE: NodeId = NodeId::new(0x31);

const STEP_TIMEOUT: Duration = Duration::from_secs(120);

/// Set in the process that runs one case.
const ALONE: &str = "MATTER_RS_REMOVAL_CASE";

/// What rs-matter logs on a node that was asked to remove a fabric: names the device's thread.
const DEVICE_MARK: &str = "Got Remove Fabric Request";

/// What the controller warns about when it commissions a test device: the finding its policy
/// accepted. No matter of the removal.
const ACCEPTED_FINDING: &str = "accepted by the policy";

/// The records at `info` and above, each with the thread that logged it.
struct Records(Mutex<Vec<(ThreadId, log::Level, String)>>);

static RECORDS: Records = Records(Mutex::new(Vec::new()));

impl log::Log for Records {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            let line = format!("{} {}: {}", record.level(), record.target(), record.args());
            self.0.lock().unwrap_or_else(PoisonError::into_inner).push((
                thread::current().id(),
                record.level(),
                line,
            ));
        }
    }

    fn flush(&self) {}
}

impl Records {
    fn forget_all(&self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// The lines at `warn` and above, with or without those of the device.
    fn complaints(&self, device_too: bool) -> Vec<String> {
        let records = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let device = records
            .iter()
            .find(|(_, _, line)| line.contains(DEVICE_MARK))
            .map(|(thread, _, _)| *thread);
        records
            .iter()
            .filter(|(thread, level, line)| {
                *level <= log::Level::Warn
                    && (device_too || Some(*thread) != device)
                    && !line.contains(ACCEPTED_FINDING)
            })
            .map(|(_, _, line)| line.clone())
            .collect()
    }
}

/// Runs `case`, the test called `name`, in a process of its own.
fn alone(name: &str, case: fn()) {
    if std::env::var_os(ALONE).is_some() {
        log::set_logger(&RECORDS).expect("the case is alone in its process");
        log::set_max_level(log::LevelFilter::Info);
        case();
        return;
    }
    let output = Command::new(std::env::current_exe().expect("the test binary"))
        .args([
            "--exact",
            &format!("controller::removal_tests::{name}"),
            "--nocapture",
        ])
        .env(ALONE, "1")
        // One for the controller's node, one for the light.
        .env(
            HANDED_DISCRIMINATORS,
            format!("{},{}", unique_discriminator(), unique_discriminator()),
        )
        .output()
        .expect("the test binary runs");
    let out = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && out.contains("1 passed"),
        "{out}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A controller that has commissioned a light and subscribed to all it has, as the node
/// registry does.
struct Subscribed {
    node: Box<dyn Running>,
    controller: Box<dyn ControllerRunning>,
    light: Light,
    subscription: SubscriptionId,
    _fixture: Fixture,
}

impl Subscribed {
    fn new() -> Self {
        let fixture = Fixture::new();
        let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
        let light = Light::new();
        commission(&*controller, &light);
        let request = SubscribeRequest {
            attributes: vec![AttributePath::ALL],
            events: vec![EventPath::ALL],
            min_interval: Duration::ZERO,
            max_interval: Duration::from_secs(600),
            event_min: None,
            keep_subscriptions: false,
        };
        let subscription = block_on_within(controller.subscribe(NODE, request), STEP_TIMEOUT)
            .expect("the light accepts the subscription");
        Self {
            node,
            controller,
            light,
            subscription,
            _fixture: fixture,
        }
    }

    fn end(self) {
        drop(self.controller);
        stop(&*self.node);
    }
}

fn commission(controller: &dyn ControllerRunning, light: &Light) {
    block_on_within(
        controller.commission(light.pairing_target(), NODE, accepting()),
        STEP_TIMEOUT,
    )
    .expect("the light is commissioned");
}

/// Commissions the removed light again under its old node id. Everything the removal left to
/// be sent has gone to the network, or was dropped, long before this is through; and it gets
/// through only on a session of its own, not on the one of the removed node.
fn commission_again(controller: &dyn ControllerRunning, light: &Light) {
    if light.commissioning_state().window.is_none() {
        block_on_within(
            light
                .node()
                .open_commissioning_window(Window::Basic, Duration::from_secs(600)),
            STEP_TIMEOUT,
        )
        .expect("the light opens its window");
    }
    commission(controller, light);
}

#[test]
fn a_confirmed_removal_logs_no_warning() {
    alone("a_confirmed_removal_logs_no_warning", || {
        let subscribed = Subscribed::new();
        let controller = &*subscribed.controller;
        RECORDS.forget_all();
        block_on_within(
            controller.unsubscribe(subscribed.subscription),
            STEP_TIMEOUT,
        )
        .expect("the subscription ends");
        block_on_within(controller.decommission(NODE), STEP_TIMEOUT)
            .expect("the light confirms the removal");
        commission_again(controller, &subscribed.light);
        // The device's lines too: it repeats an answer that is not acknowledged, and says so.
        assert_eq!(RECORDS.complaints(true), Vec::<String>::new());
        subscribed.end();
    });
}

/// The device reports while it is being removed, so that reports are being handled when the
/// controller lets go of the session.
#[test]
fn a_removal_while_the_device_reports_logs_no_warning() {
    alone("a_removal_while_the_device_reports_logs_no_warning", || {
        let subscribed = Subscribed::new();
        let controller = &*subscribed.controller;
        let light = &subscribed.light;
        RECORDS.forget_all();
        let removed = AtomicBool::new(false);
        let changes = AtomicUsize::new(0);
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut on = false;
                while !removed.load(Ordering::SeqCst) {
                    on = !on;
                    light.set_on_off(on);
                    changes.fetch_add(1, Ordering::SeqCst);
                }
            });
            while changes.load(Ordering::SeqCst) < 100 {
                thread::yield_now();
            }
            let result = block_on_within(controller.decommission(NODE), STEP_TIMEOUT);
            removed.store(true, Ordering::SeqCst);
            result.expect("the light confirms the removal");
        });
        commission_again(controller, light);
        // The device may well complain about the subscription it lost in the middle of a
        // report; the controller has nothing to complain about.
        assert_eq!(RECORDS.complaints(false), Vec::<String>::new());
        subscribed.end();
    });
}

#[test]
fn a_removal_that_fails_is_still_logged() {
    alone("a_removal_that_fails_is_still_logged", || {
        let subscribed = Subscribed::new();
        subscribed.light.kill();
        RECORDS.forget_all();
        let result = block_on_within(subscribed.controller.decommission(NODE), STEP_TIMEOUT);
        assert_eq!(result, Err(Error::NodeUnreachable(NODE)));
        assert_ne!(RECORDS.complaints(true), Vec::<String>::new());
        subscribed.end();
    });
}
