//! Firmware updates against a device in the same process: a node of this engine that takes
//! them with rs-matter's own OTA requestor (see `update_device`).
//!
//! The cases of the controller suite cover what every engine does with an update. These are
//! about what is this engine's own: that the image is never held in memory, that the access
//! the device is given on the controller's node ends with the update, that an update leaves
//! the subscriptions and requests of the other nodes alone, that the provider
//! cluster is there only while the controller is, what a transfer that goes silent ends as,
//! and that the facade reads an image header as rs-matter does.

use std::future::poll_fn;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::{
    ControllerFixture, DeviceUnderControl, UpdatableLight, UpdateBehaviour,
};
use matter_rs_engine::testing::update::{PatternImage, TestImage};
#[cfg(target_os = "linux")]
use matter_rs_engine::update::MAX_READ_LEN;
use matter_rs_engine::{
    AttributeId, AttributeOutcome, AttributePath, BoxFuture, ClusterId, CommandId, CommandPath,
    ConcreteAttributePath, ControllerEvent, ControllerRunning, DigestAlgorithm, Error, ImageHeader,
    ImageReadError, ImageSource, MemoryStorage, NodeId, ProductId, ROOT_ENDPOINT, RequestorState,
    SubscribeRequest, SubscriptionId, UpdateEnd, UpdateRequest, UpdateStep, UpdateTiming, Value,
    VendorId,
};
use rs_matter::ota::OtaImageHeader;

use super::update_device::Answer;
#[cfg(target_os = "linux")]
use crate::controller_on_rsmatter::alone;
use crate::controller_on_rsmatter::{
    ControllerNode, Fixture, Light, SecondAdmin, UpdatingLight, accepting,
};

const NODE: NodeId = NodeId::new(0x41);

const TIMEOUT: Duration = Duration::from_secs(120);

/// A second light, whose updates nobody asks for.
const OTHER_NODE: NodeId = NodeId::new(0x42);

const ON_OFF: ClusterId = ClusterId::new(0x0006);
const ON_OFF_ATTRIBUTE: AttributeId = AttributeId::new(0x0000);
const OFF: CommandId = CommandId::new(0x00);
const ON: CommandId = CommandId::new(0x01);

const DESCRIPTOR: ClusterId = ClusterId::new(0x001D);
const SERVER_LIST: AttributeId = AttributeId::new(0x0001);
const OTA_PROVIDER: u64 = 0x0029;
const BASIC_INFORMATION: ClusterId = ClusterId::new(0x0028);
const CONFIGURATION_VERSION: AttributeId = AttributeId::new(0x0018);

/// A controller on its node with one commissioned light that takes updates.
struct World {
    controller: Box<dyn ControllerRunning>,
    light: UpdatingLight,
    node: ControllerNode,
    _fixture: Fixture,
}

impl World {
    fn new(behaviour: UpdateBehaviour) -> Self {
        Self::on(Fixture::new(), Arc::new(MemoryStorage::new()), behaviour)
    }

    /// As [`World::new`], on the node of `fixture` with `storage`.
    fn on(fixture: Fixture, storage: Arc<MemoryStorage>, behaviour: UpdateBehaviour) -> Self {
        let node = fixture.node(storage);
        let controller = block_on_within(
            ControllerFixture::engine(&fixture).start_controller(
                ControllerFixture::identity(&fixture),
                ControllerFixture::trust(&fixture),
            ),
            TIMEOUT,
        )
        .expect("the controller starts");
        let light = UpdatingLight::new(behaviour);
        block_on_within(
            controller.commission(light.light().pairing_target(), NODE, accepting()),
            TIMEOUT,
        )
        .expect("the light is commissioned");
        Self {
            controller,
            light,
            node,
            _fixture: fixture,
        }
    }

    /// Pulls the controller's events until one fits `wanted`; the events before it.
    fn wait(&self, wanted: impl Fn(&ControllerEvent) -> bool) -> Vec<ControllerEvent> {
        let mut before = Vec::new();
        loop {
            let event = block_on_within(self.controller.next_event(), TIMEOUT)
                .unwrap_or_else(|error| panic!("the events ended ({error}) after {before:?}"));
            if wanted(&event) {
                return before;
            }
            before.push(event);
        }
    }

    /// The events the controller has right now.
    fn events(&self) -> Vec<ControllerEvent> {
        let mut context = Context::from_waker(Waker::noop());
        let mut events = Vec::new();
        loop {
            let mut next = self.controller.next_event();
            match next.as_mut().poll(&mut context) {
                Poll::Ready(Ok(event)) => events.push(event),
                _ => return events,
            }
        }
    }

    /// Updates the light and returns how the update ended, with the events it left.
    fn update(&self, request: UpdateRequest) -> (UpdateEnd, Vec<ControllerEvent>) {
        let end = block_on_within(self.controller.update(NODE, request), TIMEOUT)
            .expect("the update begins");
        // Everything about an update is queued before its call resolves.
        (end, self.events())
    }

    /// Runs `during` while the light is updated; how the update ended.
    fn update_while(&self, request: UpdateRequest, during: impl FnOnce()) -> UpdateEnd {
        thread::scope(|scope| {
            let update = scope.spawn(|| {
                block_on_within(self.controller.update(NODE, request), TIMEOUT)
                    .expect("the update begins")
            });
            during();
            update.join().expect("the update ends")
        })
    }

    /// The next image for the light: one version above what it runs.
    fn next_image(&self) -> (TestImage, u32) {
        let firmware = self.light.firmware();
        let version = firmware.software_version + 1;
        (
            TestImage::new(firmware.vendor_id, firmware.product_id, version),
            version,
        )
    }

    fn end(self) {
        drop(self.controller);
        matter_rs_engine::contract::controller::NodeUnderController::stop(&self.node);
    }
}

fn request(version: u32, image: Arc<dyn ImageSource>, timing: UpdateTiming) -> UpdateRequest {
    UpdateRequest {
        timing,
        ..UpdateRequest::new(version, image)
    }
}

fn is_step(event: &ControllerEvent, step: UpdateStep) -> bool {
    matches!(event, ControllerEvent::UpdateStep { node, step: at } if *node == NODE && *at == step)
}

/// The most memory the process ever had resident, in bytes.
#[cfg(target_os = "linux")]
fn peak_resident() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("the process status");
    let line = status
        .lines()
        .find(|line| line.starts_with("VmHWM:"))
        .expect("the peak of the resident memory");
    let kib: u64 = line
        .split_whitespace()
        .nth(1)
        .and_then(|number| number.parse().ok())
        .expect("a number of kB");
    kib * 1024
}

/// An image of 24 MiB goes to the device, and the process needs no more memory for it than
/// for one of 64 KiB: the engine reads the file in pieces of at most `MAX_READ_LEN` bytes,
/// for its checks and for the transfer, and keeps none of them. Measured as the peak of the
/// resident memory of a process that does nothing else.
#[cfg(target_os = "linux")]
#[test]
fn memory_does_not_grow_with_the_size_of_the_image() {
    alone(
        "controller::update_tests::memory_does_not_grow_with_the_size_of_the_image",
        memory_case,
    );
}

#[cfg(target_os = "linux")]
fn memory_case() {
    const SMALL: u64 = 64 * 1024;
    const LARGE: u64 = 24 * 1024 * 1024;

    let world = World::new(UpdateBehaviour::Takes);
    let firmware = world.light.firmware();
    let mut version = firmware.software_version;
    let mut update = |payload: u64| {
        version += 1;
        let image = Arc::new(PatternImage::new(
            firmware.vendor_id,
            firmware.product_id,
            version,
            payload,
        ));
        let fetched = world.light.fetched();
        let (end, _) = world.update(request(
            version,
            Arc::clone(&image) as Arc<dyn ImageSource>,
            UpdateTiming::default(),
        ));
        assert_eq!(end, UpdateEnd::Updated { version });
        assert_eq!(world.light.fetched() - fetched, image.size());
        assert!(
            image.longest_read() <= MAX_READ_LEN,
            "one read asked for {} bytes",
            image.longest_read()
        );
    };

    // Twice, so that everything an update needs once is there before it is measured.
    update(SMALL);
    update(SMALL);
    let before = peak_resident();
    update(LARGE);
    let grown = peak_resident().saturating_sub(before);
    assert!(
        grown < LARGE / 8,
        "the process grew by {grown} bytes for an image of {LARGE} bytes"
    );
    world.end();
}

/// A device that fetched a part of the image and then goes silent, but says that it is
/// still downloading, is given the time once more, which the product is told; after that
/// the transfer is broken, with what was sent.
#[test]
fn a_transfer_that_goes_silent_is_broken_after_the_device_was_given_more_time() {
    let world = World::new(UpdateBehaviour::Stalls);
    let (image, version) = world.next_image();
    let file = image.with_payload(vec![0x5A; 40_000]).build();
    let size = file.len() as u64;
    let timing = UpdateTiming {
        transfer: Duration::from_secs(1),
        extensions: 1,
        ..UpdateTiming::default()
    };

    let (end, events) = world.update(request(version, Arc::new(file), timing));
    let UpdateEnd::TransferBroken { sent, size: of } = end else {
        panic!("the update ended as {end:?}");
    };
    assert_eq!(of, size);
    assert!(sent > 0 && sent < size, "{sent} of {size} bytes were sent");
    let delays: Vec<_> = events
        .iter()
        .filter(|event| matches!(event, ControllerEvent::UpdateDelayed { .. }))
        .collect();
    assert_eq!(
        delays,
        [&ControllerEvent::UpdateDelayed {
            node: NODE,
            step: UpdateStep::Transferring,
            state: RequestorState::Downloading,
        }],
        "{events:?}"
    );
    world.end();
}

/// The access the device has on the controller's node is the update's: before it the node
/// does not take the device's question at all, while the update goes on it answers with the
/// version, and once the update is cancelled it does not take the question again.
#[test]
fn the_device_may_ask_only_while_it_is_updated() {
    let world = World::new(UpdateBehaviour::Ignores);
    assert_eq!(world.light.question(), Answer::Refused);

    let (image, version) = world.next_image();
    let request = request(version, Arc::new(image.build()), UpdateTiming::default());
    let end = world.update_while(request, || {
        world.wait(|event| is_step(event, UpdateStep::WaitingForQuery));
        assert_eq!(world.light.question(), Answer::Offered(version));
        block_on_within(world.controller.cancel_update(NODE), TIMEOUT)
            .expect("the update is cancelled");
    });
    assert_eq!(end, UpdateEnd::Cancelled);
    assert_eq!(world.light.question(), Answer::Refused);
    assert_eq!(
        block_on_within(world.controller.cancel_update(NODE), TIMEOUT),
        Err(Error::NoUpdate(NODE))
    );
    world.end();
}

/// The same after an update that went through: the device that runs the new version may
/// not ask any more.
#[test]
fn the_access_of_an_update_that_went_through_is_gone() {
    let world = World::new(UpdateBehaviour::Takes);
    let (image, version) = world.next_image();
    let file = image.build();
    let size = file.len() as u64;
    let (end, _) = world.update(request(version, Arc::new(file), UpdateTiming::default()));
    assert_eq!(end, UpdateEnd::Updated { version });
    assert_eq!(world.light.fetched(), size, "the device fetched the file");
    assert_eq!(world.light.question(), Answer::Refused);
    world.end();
}

/// Updates a light that does not say yet that it is updated: the controller saw the new
/// version by itself. Returns the version.
fn updated_without_a_word(world: &World) -> u32 {
    world.light.hold_notice();
    let (image, version) = world.next_image();
    let (end, _) = world.update(request(
        version,
        Arc::new(image.build()),
        UpdateTiming::default(),
    ));
    assert_eq!(end, UpdateEnd::Updated { version });
    version
}

/// A device that watches its new version before it says that it is updated says so when the
/// controller has ended the update already. It is heard, its access is gone with that, and
/// until then it is offered nothing.
#[test]
fn a_device_may_say_later_that_it_is_updated() {
    let world = World::new(UpdateBehaviour::Takes);
    updated_without_a_word(&world);
    assert_eq!(world.light.question(), Answer::NotAvailable);
    assert!(
        world.light.say_updated(),
        "the node refused the late notice"
    );
    assert_eq!(world.light.question(), Answer::Refused);
    world.end();
}

/// A device that never says so loses its access when its time is over.
#[test]
fn the_access_of_a_device_that_says_nothing_ends() {
    let world = World::on(
        Fixture::waiting_for_notices(Duration::from_secs(2)),
        Arc::new(MemoryStorage::new()),
        UpdateBehaviour::Takes,
    );
    updated_without_a_word(&world);
    let end = Instant::now() + TIMEOUT;
    while world.light.question() != Answer::Refused {
        assert!(Instant::now() < end, "the device still has its access");
        thread::sleep(Duration::from_millis(50));
    }
    assert!(!world.light.say_updated(), "the node took the notice");
    world.end();
}

/// A device that was updated and is forgotten has no access any more, whatever it still has
/// to say.
#[test]
fn a_forgotten_device_has_no_access() {
    let world = World::new(UpdateBehaviour::Takes);
    let version = updated_without_a_word(&world);
    assert_eq!(world.light.question(), Answer::NotAvailable);
    block_on_within(world.controller.forget(NODE), TIMEOUT).expect("the node is forgotten");
    // Our session with it ended too. The device starts again, so that it does not wait for
    // an answer over that one: what it gets is the answer of the access control.
    world.light.light().stop_cleanly();
    world.light.light().start_with_version(version);
    assert_eq!(world.light.question(), Answer::Refused);
    world.end();
}

/// The access of a device that may still say that it is updated does not outlive the
/// controller: not its stop, and not a node that ends without one after something stored the
/// fabric with the entry in it.
#[cfg(feature = "groups")]
#[test]
fn the_access_of_an_updated_device_ends_with_the_controller() {
    use matter_rs_engine::contract::controller::NodeUnderController as _;
    use matter_rs_engine::{GroupId, GroupKey, Secret};

    let start = |fixture: &Fixture| {
        block_on_within(
            ControllerFixture::engine(fixture).start_controller(
                ControllerFixture::identity(fixture),
                ControllerFixture::trust(fixture),
            ),
            TIMEOUT,
        )
        .expect("the controller starts")
    };
    let storage = Arc::new(MemoryStorage::new());
    let mut world = World::on(Fixture::new(), Arc::clone(&storage), UpdateBehaviour::Takes);
    updated_without_a_word(&world);
    // What stores the fabric while the device has its entry.
    let key = GroupKey {
        key_set: 1,
        epoch_key: Secret::new([7; 16]),
        epoch_start: 1,
    };
    block_on_within(
        world.controller.set_group_key(GroupId::new(1), key),
        TIMEOUT,
    )
    .expect("the key is stored");

    block_on_within(world.controller.stop(), TIMEOUT).expect("the controller stops");
    world.controller = start(&world._fixture);
    assert_eq!(world.light.question(), Answer::Refused);

    // The node comes back from its storage, where the fabric has the entry.
    world.node.stop();
    world.node = world._fixture.node(storage);
    world.controller = start(&world._fixture);
    assert!(!world.light.say_updated(), "the node took the notice");
    assert_eq!(world.light.question(), Answer::Refused);
    world.end();
}

/// And after an update the device broke off.
#[test]
fn the_access_of_an_update_that_broke_off_is_gone() {
    let world = World::new(UpdateBehaviour::Breaks);
    let (image, version) = world.next_image();
    let (end, _) = world.update(request(
        version,
        Arc::new(image.build()),
        UpdateTiming::default(),
    ));
    assert!(
        matches!(end, UpdateEnd::TransferBroken { .. }),
        "the update ended as {end:?}"
    );
    assert_eq!(world.light.question(), Answer::Refused);
    world.end();
}

/// An image whose transfer goes only as far as the test lets it, so that the test knows that
/// the transfer has begun and has not ended while it does something else.
///
/// The engine reads an image once from its start to its end to check it before the device is
/// told about it, and those reads pass. Every read after that is the transfer's, and one that
/// goes beyond the limit waits until the limit is raised. The wait is a pending future, as a
/// slow disk would be: whatever else the engine does meanwhile goes on.
struct PacedImage {
    image: PatternImage,
    state: Mutex<Pace>,
    changed: Condvar,
}

struct Pace {
    /// The image was read to its end once: what is read from now on is sent.
    checked: bool,
    /// How far into the file the transfer may read.
    limit: u64,
    /// The transfer wants to read beyond the limit, and this wakes it.
    held: Option<Waker>,
}

impl PacedImage {
    fn new(image: PatternImage, limit: u64) -> Self {
        Self {
            image,
            state: Mutex::new(Pace {
                checked: false,
                limit,
                held: None,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Pace> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lets the transfer read up to `limit`.
    fn allow(&self, limit: u64) {
        let held = {
            let mut pace = self.lock();
            pace.limit = limit;
            pace.held.take()
        };
        if let Some(held) = held {
            held.wake();
        }
    }

    /// Waits until the transfer has read all it may and asks for more.
    fn wait_until_held(&self) {
        let (pace, timeout) = self
            .changed
            .wait_timeout_while(self.lock(), TIMEOUT, |pace| pace.held.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        assert!(
            !timeout.timed_out(),
            "the transfer did not get to byte {}",
            pace.limit
        );
    }
}

impl ImageSource for PacedImage {
    fn size(&self) -> u64 {
        self.image.size()
    }

    fn read_at<'a>(
        &'a self,
        offset: u64,
        buffer: &'a mut [u8],
    ) -> BoxFuture<'a, Result<usize, ImageReadError>> {
        Box::pin(async move {
            let end = self.size().min(offset + buffer.len() as u64);
            poll_fn(|context| {
                let mut pace = self.lock();
                if !pace.checked || end <= pace.limit {
                    return Poll::Ready(());
                }
                pace.held = Some(context.waker().clone());
                self.changed.notify_all();
                Poll::Pending
            })
            .await;
            let read = self.image.read_at(offset, buffer).await;
            if end == self.size() {
                self.lock().checked = true;
            }
            read
        })
    }
}

/// Lets a held transfer run to its end when the test is over, also when it failed: the
/// update is waited for before the failure is reported.
struct LetRun<'a>(&'a PacedImage);

impl Drop for LetRun<'_> {
    fn drop(&mut self) {
        self.0.allow(u64::MAX);
    }
}

/// Pulls the controller's events into `seen` until one fits `wanted`.
fn pull_until(
    world: &World,
    seen: &mut Vec<ControllerEvent>,
    wanted: impl Fn(&ControllerEvent) -> bool,
) {
    loop {
        let event = block_on_within(world.controller.next_event(), TIMEOUT)
            .unwrap_or_else(|error| panic!("the events ended ({error}) after {seen:?}"));
        let found = wanted(&event);
        seen.push(event);
        if found {
            return;
        }
    }
}

/// The values of `OnOff` the reports of `subscription` in `event` carry.
fn reported(event: &ControllerEvent, subscription: SubscriptionId) -> Vec<bool> {
    let ControllerEvent::Report {
        subscription: of,
        attributes,
        ..
    } = event
    else {
        return Vec::new();
    };
    if *of != subscription {
        return Vec::new();
    }
    attributes
        .iter()
        .map(|report| match &report.outcome {
            AttributeOutcome::Value {
                value: Value::Bool(on),
                ..
            } => *on,
            other => panic!("OnOff was reported as {other:?}"),
        })
        .collect()
}

/// While one node fetches its image, another goes on as before: each change of it is
/// reported, in order, on the subscription it already had, and it answers requests. The
/// image is let through in slices: some changes are made while the transfer waits for the
/// next slice, some while the slice goes to the device, and the transfer cannot have ended
/// before the last of them.
#[test]
fn an_update_leaves_the_subscriptions_of_other_nodes_alone() {
    const PAYLOAD: u64 = 1024 * 1024;
    const ROUNDS: u64 = 4;

    let world = World::new(UpdateBehaviour::Takes);
    let other = Light::new();
    block_on_within(
        world
            .controller
            .commission(other.pairing_target(), OTHER_NODE, accepting()),
        TIMEOUT,
    )
    .expect("the other light is commissioned");
    let path = ConcreteAttributePath::new(other.endpoint(), ON_OFF, ON_OFF_ATTRIBUTE);
    let subscription = block_on_within(
        world.controller.subscribe(
            OTHER_NODE,
            SubscribeRequest {
                attributes: vec![path.into()],
                events: Vec::new(),
                min_interval: Duration::ZERO,
                max_interval: Duration::from_secs(30),
                event_min: None,
                keep_subscriptions: true,
            },
        ),
        TIMEOUT,
    )
    .expect("the other light is subscribed to");
    let mut seen = Vec::new();
    pull_until(&world, &mut seen, |event| {
        matches!(event, ControllerEvent::SubscriptionEstablished { subscription: id, .. }
            if *id == subscription)
    });
    let mut expected = vec![false];

    let firmware = world.light.firmware();
    let version = firmware.software_version + 1;
    let pattern = PatternImage::new(firmware.vendor_id, firmware.product_id, version, PAYLOAD);
    let size = pattern.size();
    // A slice before the first change, one for each round and one for the end.
    let slice = size / (ROUNDS + 2);
    let image = Arc::new(PacedImage::new(pattern, slice));
    let request = request(
        version,
        Arc::clone(&image) as Arc<dyn ImageSource>,
        UpdateTiming::default(),
    );

    let end = world.update_while(request, || {
        let _let_run = LetRun(&image);
        pull_until(&world, &mut seen, |event| {
            matches!(event, ControllerEvent::UpdateProgress { node, sent, .. }
                if *node == NODE && *sent > 0)
        });
        image.wait_until_held();

        // One change of the other light, by the controller's command or by the device itself,
        // then the report of it and a read.
        let mut change = |by_command: bool| {
            let on = !expected[expected.len() - 1];
            if by_command {
                let command = CommandPath::new(other.endpoint(), ON_OFF, if on { ON } else { OFF });
                let result = block_on_within(
                    world
                        .controller
                        .invoke(OTHER_NODE, command, Value::Null, None),
                    TIMEOUT,
                )
                .expect("the other light is invoked during the transfer");
                assert!(result.is_success(), "{result:?}");
            } else {
                other.set_on_off(on);
            }
            expected.push(on);
            pull_until(&world, &mut seen, |event| {
                reported(event, subscription).contains(&on)
            });
            let reports = block_on_within(
                world.controller.read(OTHER_NODE, vec![path.into()]),
                TIMEOUT,
            )
            .expect("the other light is read during the transfer");
            assert!(
                matches!(&reports[..], [report] if matches!(
                    &report.outcome,
                    AttributeOutcome::Value { value: Value::Bool(read), .. } if *read == on
                )),
                "{reports:?}"
            );
        };

        for round in 1..=ROUNDS {
            // While the transfer waits for the image, as for a slow disk.
            change(round % 2 == 0);
            // And while blocks of it go to the device.
            image.allow(slice * (round + 1));
            change(round % 2 != 0);
            // The slice is through, and the transfer is still not at its end.
            image.wait_until_held();
        }
    });
    assert_eq!(end, UpdateEnd::Updated { version });
    assert_eq!(world.light.fetched(), size);

    // The subscription is still the one it was.
    let on = !expected[expected.len() - 1];
    other.set_on_off(on);
    expected.push(on);
    pull_until(&world, &mut seen, |event| {
        reported(event, subscription).contains(&on)
    });
    seen.extend(world.events());

    let values: Vec<bool> = seen
        .iter()
        .flat_map(|event| reported(event, subscription))
        .collect();
    assert_eq!(values, expected, "{seen:?}");
    let established = seen
        .iter()
        .filter(|event| {
            matches!(event, ControllerEvent::SubscriptionEstablished { node, .. }
                if *node == OTHER_NODE)
        })
        .count();
    assert_eq!(established, 1, "{seen:?}");
    assert!(
        !seen
            .iter()
            .any(|event| matches!(event, ControllerEvent::SubscriptionLost { .. })),
        "{seen:?}"
    );
    world.end();
}

/// The clusters the root endpoint of the controller's node lists, as another administrator
/// of the node reads them.
fn root_clusters(admin: &SecondAdmin) -> Vec<u64> {
    let path = AttributePath::new(ROOT_ENDPOINT, DESCRIPTOR, SERVER_LIST);
    let reports = block_on_within(
        admin.controller().read(SecondAdmin::NODE, vec![path]),
        SecondAdmin::TIMEOUT,
    )
    .expect("the node is read");
    match reports.first().map(|report| &report.outcome) {
        Some(AttributeOutcome::Value {
            value: Value::List(ids),
            ..
        }) => ids
            .iter()
            .map(|id| match id {
                Value::U8(id) => u64::from(*id),
                Value::U16(id) => u64::from(*id),
                Value::U32(id) => u64::from(*id),
                other => panic!("a cluster id came as {other:?}"),
            })
            .collect(),
        other => panic!("ServerList was answered with {other:?}"),
    }
}

/// The configuration version of the controller's node, as another administrator reads it.
fn configuration_version(admin: &SecondAdmin) -> u64 {
    let path = AttributePath::new(ROOT_ENDPOINT, BASIC_INFORMATION, CONFIGURATION_VERSION);
    let reports = block_on_within(
        admin.controller().read(SecondAdmin::NODE, vec![path]),
        SecondAdmin::TIMEOUT,
    )
    .expect("the node is read");
    match reports.first().map(|report| &report.outcome) {
        Some(AttributeOutcome::Value { value, .. }) => match value {
            Value::U8(version) => u64::from(*version),
            Value::U16(version) => u64::from(*version),
            Value::U32(version) => u64::from(*version),
            other => panic!("ConfigurationVersion came as {other:?}"),
        },
        other => panic!("ConfigurationVersion was answered with {other:?}"),
    }
}

/// Waits until the root endpoint lists the provider cluster, or does not.
fn wait_for_provider(admin: &SecondAdmin, listed: bool) {
    let end = Instant::now() + TIMEOUT;
    while root_clusters(admin).contains(&OTA_PROVIDER) != listed {
        assert!(
            Instant::now() < end,
            "the provider cluster is listed: {}, expected {listed}",
            !listed
        );
        thread::sleep(Duration::from_millis(50));
    }
}

/// The node lists the OTA Software Update Provider cluster on its root endpoint while its
/// controller is started, and neither before nor after: a node that gives no updates does
/// not say that it could. Both changes are counted in the node's configuration version. A
/// controller whose fabric another administrator removed is still started and gets its
/// fabric back: the cluster stays, and nothing is counted for it.
#[test]
fn the_provider_cluster_is_listed_while_the_controller_is_started() {
    let fixture = Fixture::new();
    let node = fixture.node(Arc::new(MemoryStorage::new()));
    node.with_other_admin(|admin| {
        assert!(!root_clusters(admin).contains(&OTA_PROVIDER));
        let before = configuration_version(admin);

        let controller = block_on_within(
            ControllerFixture::engine(&fixture).start_controller(
                ControllerFixture::identity(&fixture),
                ControllerFixture::trust(&fixture),
            ),
            TIMEOUT,
        )
        .expect("the controller starts");
        wait_for_provider(admin, true);
        let started = configuration_version(admin);
        assert!(started > before, "{started} after {before}");

        admin.remove_fabric(ControllerFixture::identity(&fixture).fabric_id);
        loop {
            let event = block_on_within(controller.next_event(), TIMEOUT)
                .expect("the controller goes on without its fabric");
            if event == ControllerEvent::FabricRestored {
                break;
            }
        }
        assert!(root_clusters(admin).contains(&OTA_PROVIDER));
        assert_eq!(configuration_version(admin), started);

        block_on_within(controller.stop(), TIMEOUT).expect("the controller stops");
        wait_for_provider(admin, false);
        let stopped = configuration_version(admin);
        assert!(stopped > started, "{stopped} after {started}");
    });
    matter_rs_engine::contract::controller::NodeUnderController::stop(&node);
}

/// A factory reset ends the controller, and with it the node stops being a provider. That
/// is part of the reset: nothing is stored for it afterwards. The node counts a change of
/// its root endpoint in its configuration version, which it keeps in its storage, and a
/// count that followed the reset would put a record of the time before back into a storage
/// the reset has just emptied.
///
/// The node is asked something after the reset and before the storage is looked at, so
/// that whatever it does once a request is handled has been done by then, on a machine of
/// any speed.
#[test]
fn a_factory_reset_leaves_nothing_in_the_storage_for_the_provider_cluster() {
    let fixture = Fixture::new();
    let memory = Arc::new(MemoryStorage::new());
    let node = fixture.start(memory.clone());
    let controller = block_on_within(
        ControllerFixture::engine(&fixture).start_controller(
            ControllerFixture::identity(&fixture),
            ControllerFixture::trust(&fixture),
        ),
        TIMEOUT,
    )
    .expect("the controller starts");
    // The controller is started and the node has answered since: the cluster is listed.
    block_on_within(controller.fabric(), TIMEOUT).expect("the controller has its fabric");
    block_on_within(node.fabrics(), TIMEOUT).expect("the node answers");

    block_on_within(node.factory_reset(), TIMEOUT).expect("the node is reset");
    for _ in 0..3 {
        block_on_within(node.fabrics(), TIMEOUT).expect("the node answers after the reset");
        assert_eq!(memory.keys(), Vec::<String>::new());
    }

    // The node is no provider any more, and becomes one again with the next controller.
    let controller = block_on_within(
        ControllerFixture::engine(&fixture).start_controller(
            ControllerFixture::identity(&fixture),
            ControllerFixture::trust(&fixture),
        ),
        TIMEOUT,
    )
    .expect("a controller starts after the reset");
    block_on_within(controller.fabric(), TIMEOUT).expect("the new controller has its fabric");
    block_on_within(node.stop(), TIMEOUT).expect("the node stops");
}

/// The facade has a parser of its own for the header of an image file, so that the product
/// can read one without the engine. It reads what rs-matter reads, field by field, in a
/// file the facade wrote and in one rs-matter wrote.
#[test]
fn the_facade_reads_image_headers_as_rs_matter_does() {
    let vendor = VendorId::new(0xFFF1);
    let product = ProductId::new(0x8001);
    let images = [
        TestImage::new(vendor, product, 7),
        TestImage::new(vendor, product, 0x0102_0304).applicable_to(Some(3), Some(6)),
        TestImage::new(vendor, product, 9).applicable_to(None, Some(8)),
    ];
    for image in images {
        let file = image.build();
        let ours = ImageHeader::parse(&file).expect("the facade reads its own file");
        let (theirs, payload_offset) =
            OtaImageHeader::decode(&file).expect("rs-matter reads the file");
        assert_same(&ours, &theirs);
        assert_eq!(
            payload_offset as u64 + ours.payload_size,
            file.len() as u64,
            "the payload begins where rs-matter says"
        );
    }

    let digest = [0xA5_u8; 32];
    let theirs = OtaImageHeader {
        vendor_id: 0x1234,
        product_id: 0x5678,
        software_version: 42,
        software_version_str: "4.2-rc1",
        payload_size: 1000,
        min_applicable_software_version: Some(40),
        max_applicable_software_version: None,
        release_notes_url: Some("https://example.com/notes"),
        image_digest_type: DigestAlgorithm::Sha256.iana(),
        image_digest: rs_matter::tlv::OctetStr::new(&digest),
    };
    let mut file = vec![0_u8; 512];
    let payload_offset = theirs
        .encode(&mut file)
        .expect("rs-matter writes the header");
    file.truncate(payload_offset);
    let ours = ImageHeader::parse(&file).expect("the facade reads rs-matter's file");
    assert_same(&ours, &theirs);
    assert_eq!(
        ours.release_notes_url.as_deref(),
        Some("https://example.com/notes")
    );
}

fn assert_same(ours: &ImageHeader, theirs: &OtaImageHeader<'_>) {
    assert_eq!(ours.vendor_id.raw(), theirs.vendor_id);
    assert_eq!(ours.product_id.raw(), theirs.product_id);
    assert_eq!(ours.software_version, theirs.software_version);
    assert_eq!(ours.software_version_string, theirs.software_version_str);
    assert_eq!(ours.payload_size, theirs.payload_size);
    assert_eq!(
        ours.min_applicable_version,
        theirs.min_applicable_software_version
    );
    assert_eq!(
        ours.max_applicable_version,
        theirs.max_applicable_software_version
    );
    assert_eq!(ours.release_notes_url.as_deref(), theirs.release_notes_url);
    assert_eq!(ours.digest_algorithm, theirs.image_digest_type);
    assert_eq!(ours.digest, theirs.image_digest.0);
}
