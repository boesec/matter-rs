//! Firmware updates against a device in the same process: a node of this engine that takes
//! them with rs-matter's own OTA requestor (see `update_device`).
//!
//! The cases of the controller suite cover what every engine does with an update. These are
//! about what is this engine's own: that the image is never held in memory, that the access
//! the device is given on the controller's node ends with the update, that the provider
//! cluster is there only while the controller is, what a transfer that goes silent ends as,
//! and that the facade reads an image header as rs-matter does.

use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::{
    ControllerFixture, DeviceUnderControl, UpdatableLight, UpdateBehaviour,
};
#[cfg(target_os = "linux")]
use matter_rs_engine::testing::update::PatternImage;
use matter_rs_engine::testing::update::TestImage;
#[cfg(target_os = "linux")]
use matter_rs_engine::update::MAX_READ_LEN;
use matter_rs_engine::{
    AttributeId, AttributeOutcome, AttributePath, ClusterId, ControllerEvent, ControllerRunning,
    DigestAlgorithm, Error, ImageHeader, ImageSource, MemoryStorage, NodeId, ProductId,
    ROOT_ENDPOINT, RequestorState, UpdateEnd, UpdateRequest, UpdateStep, UpdateTiming, Value,
    VendorId,
};
use rs_matter::ota::OtaImageHeader;

use super::update_device::Answer;
#[cfg(target_os = "linux")]
use crate::controller_on_rsmatter::alone;
use crate::controller_on_rsmatter::{
    ControllerNode, Fixture, SecondAdmin, UpdatingLight, accepting,
};

const NODE: NodeId = NodeId::new(0x41);

const TIMEOUT: Duration = Duration::from_secs(120);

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
        let fixture = Fixture::new();
        let node = fixture.node(Arc::new(MemoryStorage::new()));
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
