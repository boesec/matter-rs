//! The cases of the controller contract suite about firmware updates.
//!
//! They pin the rule "a device is updated on request, one node and one version at a time" of
//! the [`controller`](crate::controller) module and the rules of the
//! [`update`](crate::update) module. An engine that gives no updates passes them by saying
//! so: its fixture has no [`ControllerFixture::updates`], and what is left to check is that
//! it answers [`Error::Unsupported`].

// Every case panics exactly when the engine breaks the rule it pins; that is what a test case
// is for, and a `# Panics` section on each would repeat its first sentence.
#![allow(clippy::missing_panics_doc)]

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use core::task::{Context, Poll, Waker};
use core::time::Duration;
use std::thread;
use std::time::Instant;

use super::controller::{
    ControllerFixture, ControllerUnderTest, DeviceUnderControl, StartedController, TIME_STEP,
    USER_PATIENCE, UpdatableLight, UpdateBehaviour, commission, run, run_passing_time,
    start_controller, stop_and_drain,
};
use crate::BoxFuture;
use crate::controller::{
    AttributeOutcome, ConcreteAttributePath, ControllerEvent, ControllerRunning, SubscribeRequest,
};
use crate::engine::StopReason;
use crate::error::Error;
use crate::id::{AttributeId, ClusterId, NodeId, ProductId, ROOT_ENDPOINT, VendorId};
use crate::testing::update::{TestImage, sha256};
use crate::update::{
    DeviceFirmware, ImageDigest, ImageFault, ImageReadError, ImageSource, RequestorState,
    UpdateEnd, UpdateRequest, UpdateStep, UpdateTiming,
};
use crate::value::Value;

const ON_OFF: ClusterId = ClusterId::new(0x0006);
const ON_OFF_ATTRIBUTE: AttributeId = AttributeId::new(0x0000);
const BASIC_INFORMATION: ClusterId = ClusterId::new(0x0028);
const SOFTWARE_VERSION: AttributeId = AttributeId::new(0x0009);

/// The node ids the cases give their devices.
const NODE: NodeId = NodeId::new(0x11);
const OTHER_NODE: NodeId = NodeId::new(0x12);
const THIRD_NODE: NodeId = NodeId::new(0x13);

/// How long a case waits for a device that is to stay silent.
const SHORT: Duration = Duration::from_secs(2);

/// The waits of an update that is to end because the device stays silent.
const IMPATIENT: UpdateTiming = UpdateTiming {
    query: SHORT,
    transfer: SHORT,
    apply: SHORT,
    extensions: 0,
};

/// What an engine without updates owes: it says so.
fn without_updates(eut: &dyn ControllerUnderTest, started: &StartedController) {
    let unsupported = |error: &Error| matches!(error, Error::Unsupported { .. });
    let image = TestImage::new(VendorId::new(0xFFF1), ProductId::new(0x8000), 2);
    let update = run(eut, started.update(NODE, request(2, image.build())));
    assert!(
        update.as_ref().is_err_and(unsupported),
        "an engine without updates says so: {update:?}"
    );
    let cancel = run(eut, started.cancel_update(NODE));
    assert!(
        cancel.as_ref().is_err_and(unsupported),
        "an engine without updates says so: {cancel:?}"
    );
    stop_and_drain(eut, started);
}

fn request(version: u32, file: Vec<u8>) -> UpdateRequest {
    UpdateRequest::new(version, Arc::new(file))
}

/// The image of the next version for what `light` runs, and that version.
fn next_image(light: &dyn UpdatableLight) -> (TestImage, u32) {
    let DeviceFirmware {
        vendor_id,
        product_id,
        software_version,
    } = light.firmware();
    let version = software_version + 1;
    (TestImage::new(vendor_id, product_id, version), version)
}

/// Carries out an update while it pulls the events of the controller, letting time pass
/// while there is none. `on_event` sees every event as it arrives, on the thread of the
/// case. Returns how the update ended and every event up to that moment.
fn follow(
    eut: &dyn ControllerUnderTest,
    fixture: &dyn ControllerFixture,
    controller: &dyn ControllerRunning,
    node: NodeId,
    request: UpdateRequest,
    mut on_event: impl FnMut(&ControllerEvent),
) -> (Result<UpdateEnd, Error>, Vec<ControllerEvent>) {
    thread::scope(|scope| {
        let update = scope.spawn(move || run(eut, controller.update(node, request)));
        let timeout = eut.timeout();
        let deadline = Instant::now() + timeout;
        let mut context = Context::from_waker(Waker::noop());
        let mut events = Vec::new();
        let mut next: Option<BoxFuture<'_, _>> = Some(controller.next_event());
        let mut ended = false;
        loop {
            if let Some(pending) = &mut next {
                match pending.as_mut().poll(&mut context) {
                    Poll::Ready(Ok(event)) => {
                        on_event(&event);
                        events.push(event);
                        next = Some(controller.next_event());
                        continue;
                    }
                    // The controller stopped: there is nothing more to pull.
                    Poll::Ready(Err(_)) => next = None,
                    Poll::Pending => {}
                }
            }
            if ended {
                // Everything the update queued was queued before it resolved.
                break;
            }
            if update.is_finished() {
                ended = true;
                continue;
            }
            assert!(
                Instant::now() < deadline,
                "the update did not end within {timeout:?}; the events so far: {events:?}"
            );
            fixture.pass_time(TIME_STEP);
        }
        (update.join().expect("the update thread ended"), events)
    })
}

/// [`follow`] for an update nothing is done to.
fn update(
    eut: &dyn ControllerUnderTest,
    fixture: &dyn ControllerFixture,
    controller: &dyn ControllerRunning,
    node: NodeId,
    request: UpdateRequest,
) -> (Result<UpdateEnd, Error>, Vec<ControllerEvent>) {
    follow(eut, fixture, controller, node, request, |_| {})
}

/// The steps of the update of `node` among `events`, in their order.
fn steps_of(events: &[ControllerEvent], node: NodeId) -> Vec<UpdateStep> {
    events
        .iter()
        .filter_map(|event| match event {
            ControllerEvent::UpdateStep { node: of, step } if *of == node => Some(*step),
            _ => None,
        })
        .collect()
}

/// Whether `event` says that the update of `node` got to `step`.
fn is_step(event: &ControllerEvent, node: NodeId, step: UpdateStep) -> bool {
    matches!(event, ControllerEvent::UpdateStep { node: of, step: at } if *of == node && *at == step)
}

/// Whether any event about an update of `node` is among `events`.
fn concerns_update(events: &[ControllerEvent], node: NodeId) -> bool {
    events.iter().any(|event| {
        matches!(event,
            ControllerEvent::UpdateStep { node: of, .. }
            | ControllerEvent::UpdateProgress { node: of, .. }
            | ControllerEvent::UpdateDelayed { node: of, .. } if *of == node)
    })
}

/// The software version the controller reads from `node`.
fn read_version(
    eut: &dyn ControllerUnderTest,
    fixture: &dyn ControllerFixture,
    controller: &dyn ControllerRunning,
    node: NodeId,
) -> u32 {
    let path = ConcreteAttributePath::new(ROOT_ENDPOINT, BASIC_INFORMATION, SOFTWARE_VERSION);
    let reports = run_passing_time(eut, fixture, controller.read(node, vec![path.into()]))
        .expect("the device is read after its update");
    // An engine gives an unsigned number in the width it came in on the wire.
    match reports.first().map(|report| &report.outcome) {
        Some(AttributeOutcome::Value { value, .. }) => match value {
            Value::U8(version) => u32::from(*version),
            Value::U16(version) => u32::from(*version),
            Value::U32(version) => *version,
            other => panic!("SoftwareVersion was answered with the value {other:?}"),
        },
        other => panic!("SoftwareVersion was answered with {other:?}"),
    }
}

/// Rule "a device is updated on request", the whole way: the steps are reported once each and
/// in their order, the progress grows up to the size of the file between the two steps of
/// the transfer, the update ends with the version that was asked for, and the device runs
/// it, by its own word and when the controller reads it.
pub fn update_reports_steps_in_order_and_the_new_version(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let Some(updates) = fixture.updates() else {
        return without_updates(eut, &started);
    };
    let light = updates.light(UpdateBehaviour::Takes);
    commission(eut, &*fixture, &*started, light.device(), NODE);
    let (image, version) = next_image(&*light);
    let file = image.build();
    let size = file.len() as u64;
    let mut request = request(version, file.clone());
    request.file_digest = Some(ImageDigest::sha256(sha256(&file)));

    let (end, events) = update(eut, &*fixture, &*started, NODE, request);
    assert_eq!(end, Ok(UpdateEnd::Updated { version }));
    assert_eq!(
        steps_of(&events, NODE),
        UpdateStep::ALL,
        "every step once, in order: {events:?}"
    );

    let transferring = events
        .iter()
        .position(|event| is_step(event, NODE, UpdateStep::Transferring))
        .expect("the transfer began");
    let transferred = events
        .iter()
        .position(|event| is_step(event, NODE, UpdateStep::Transferred))
        .expect("the transfer ended");
    let mut last = 0;
    let mut reports = 0;
    for (at, event) in events.iter().enumerate() {
        let ControllerEvent::UpdateProgress {
            node,
            sent,
            size: of,
        } = event
        else {
            continue;
        };
        assert_eq!(*node, NODE);
        assert_eq!(*of, size, "the progress names the size of the file");
        assert!(
            transferring < at && at < transferred,
            "progress is reported during the transfer: {events:?}"
        );
        assert!(
            *sent > last && *sent <= size,
            "the progress grows up to the size: {events:?}"
        );
        last = *sent;
        reports += 1;
    }
    assert_eq!(last, size, "the last progress is the whole file");
    assert!(
        reports <= 101,
        "progress is reported per hundredth, not per block: {reports} reports"
    );

    assert_eq!(
        light.firmware().software_version,
        version,
        "the device runs the new version"
    );
    assert_eq!(read_version(eut, &*fixture, &*started, NODE), version);
    assert_eq!(
        light.asks_for_update(),
        None,
        "the offer ended with the update"
    );
    stop_and_drain(eut, &started);
}

/// A source that cannot be read at all.
struct Unreadable;

impl ImageSource for Unreadable {
    fn size(&self) -> u64 {
        4096
    }

    fn read_at<'a>(
        &'a self,
        _offset: u64,
        _buffer: &'a mut [u8],
    ) -> BoxFuture<'a, Result<usize, ImageReadError>> {
        Box::pin(async { Err(ImageReadError(String::from("no such file"))) })
    }
}

/// Rule "the engine checks the image before anything is offered": a file that cannot be
/// read, is no image, is cut off, is for another vendor or product, has another version than
/// the one asked for, is not newer than what the device runs, does not apply to it, or whose
/// digests are of an unknown kind or wrong, ends the update as refused with the fault named.
/// The device is told nothing: the only step is the check, nothing is offered, and it runs
/// what it ran.
pub fn image_that_does_not_fit_is_refused_before_anything_is_offered(
    eut: &dyn ControllerUnderTest,
) {
    type Fits = fn(&ImageFault) -> bool;

    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let Some(updates) = fixture.updates() else {
        return without_updates(eut, &started);
    };
    let light = updates.light(UpdateBehaviour::Takes);
    commission(eut, &*fixture, &*started, light.device(), NODE);
    let device = light.firmware();
    let (good, version) = next_image(&*light);
    let other_vendor = VendorId::new(device.vendor_id.raw() ^ 1);
    let other_product = ProductId::new(device.product_id.raw() ^ 1);
    let image = |vendor, product, version| TestImage::new(vendor, product, version);

    let mut cut_off = good.build();
    cut_off.truncate(cut_off.len() - 10);
    let mut wrong_file_digest = request(version, good.build());
    wrong_file_digest.file_digest = Some(ImageDigest::sha256(sha256(b"another file")));
    let mut unknown_file_digest = request(version, good.build());
    unknown_file_digest.file_digest = Some(ImageDigest {
        algorithm: 0xEE,
        value: vec![0; 32],
    });

    let attempts: Vec<(&str, UpdateRequest, Fits)> = vec![
        (
            "a file that cannot be read",
            UpdateRequest::new(version, Arc::new(Unreadable)),
            |fault| matches!(fault, ImageFault::Unreadable { .. }),
        ),
        (
            "a file that is no image",
            request(version, vec![0xFF; 64]),
            |fault| matches!(fault, ImageFault::Malformed { .. }),
        ),
        (
            "an image that is cut off",
            request(version, cut_off),
            |fault| matches!(fault, ImageFault::SizeMismatch { .. }),
        ),
        (
            "an image of another vendor",
            request(
                version,
                image(other_vendor, device.product_id, version).build(),
            ),
            |fault| matches!(fault, ImageFault::WrongVendor { .. }),
        ),
        (
            "an image of another product",
            request(
                version,
                image(device.vendor_id, other_product, version).build(),
            ),
            |fault| matches!(fault, ImageFault::WrongProduct { .. }),
        ),
        (
            "an image of another version than the one asked for",
            request(version + 1, good.build()),
            |fault| matches!(fault, ImageFault::WrongVersion { .. }),
        ),
        (
            "an image of the version the device runs",
            request(
                device.software_version,
                image(device.vendor_id, device.product_id, device.software_version).build(),
            ),
            |fault| matches!(fault, ImageFault::NotNewer { .. }),
        ),
        (
            "an image for later versions only",
            request(
                version + 1,
                image(device.vendor_id, device.product_id, version + 1)
                    .applicable_to(Some(version), None)
                    .build(),
            ),
            |fault| matches!(fault, ImageFault::NotApplicable { .. }),
        ),
        (
            "an image with a digest of an unknown kind",
            request(version, good.build_with_digest_of(0xEE, 32)),
            |fault| matches!(fault, ImageFault::DigestUnsupported { .. }),
        ),
        (
            "an image whose payload was damaged",
            request(version, good.build_damaged()),
            |fault| matches!(fault, ImageFault::DigestMismatch),
        ),
        (
            "a file digest of an unknown kind",
            unknown_file_digest,
            |fault| matches!(fault, ImageFault::DigestUnsupported { .. }),
        ),
        (
            "a file with another digest than its origin states",
            wrong_file_digest,
            |fault| matches!(fault, ImageFault::FileDigestMismatch),
        ),
    ];
    for (what, request, fits) in attempts {
        let (end, events) = update(eut, &*fixture, &*started, NODE, request);
        match &end {
            Ok(UpdateEnd::ImageRefused(fault)) if fits(fault) => {}
            other => panic!("{what}: the update ended as {other:?}"),
        }
        assert_eq!(
            steps_of(&events, NODE),
            [UpdateStep::Checking],
            "{what}: the device is told nothing"
        );
    }
    assert_eq!(light.asks_for_update(), None, "nothing was offered");
    assert_eq!(light.firmware(), device, "the device runs what it ran");
    stop_and_drain(eut, &started);
}

/// Rule "nobody else is offered anything": a device that asks by itself is offered nothing
/// before an update, another device of the fabric is offered nothing during the update of
/// the first, the device that is updated is offered exactly the version asked for, and
/// nothing once the update has ended.
pub fn update_is_offered_to_its_node_only(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let Some(updates) = fixture.updates() else {
        return without_updates(eut, &started);
    };
    let controller = &*started;
    let light = updates.light(UpdateBehaviour::Ignores);
    let other = updates.light(UpdateBehaviour::Ignores);
    commission(eut, &*fixture, controller, light.device(), NODE);
    commission(eut, &*fixture, controller, other.device(), OTHER_NODE);
    let (image, version) = next_image(&*light);

    assert_eq!(light.asks_for_update(), None, "before any update");
    let mut asked = false;
    let (end, _) = follow(
        eut,
        &*fixture,
        controller,
        NODE,
        request(version, image.build()),
        |event| {
            if !is_step(event, NODE, UpdateStep::WaitingForQuery) {
                return;
            }
            assert_eq!(
                other.asks_for_update(),
                None,
                "another device asks during the update"
            );
            assert_eq!(
                light.asks_for_update(),
                Some(version),
                "the device that is updated asks"
            );
            asked = true;
            run(eut, controller.cancel_update(NODE)).expect("the update is cancelled");
        },
    );
    assert!(asked, "the update waited for the device to ask");
    assert_eq!(end, Ok(UpdateEnd::Cancelled));
    assert_eq!(light.asks_for_update(), None, "after the update");
    assert_eq!(other.asks_for_update(), None, "after the update");
    stop_and_drain(eut, &started);
}

/// Rule "every end has a name", before anything is announced: a device without an OTA
/// Software Update Requestor, one that says no update is possible now and one that is at
/// work on an update of its own are each named, and are told nothing.
pub fn device_that_cannot_take_an_update_is_named(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let Some(updates) = fixture.updates() else {
        return without_updates(eut, &started);
    };
    let controller = &*started;
    let plain = fixture.light();
    let not_possible = updates.light(UpdateBehaviour::NotPossible);
    let busy = updates.light(UpdateBehaviour::Busy);
    commission(eut, &*fixture, controller, &*plain, NODE);
    commission(
        eut,
        &*fixture,
        controller,
        not_possible.device(),
        OTHER_NODE,
    );
    commission(eut, &*fixture, controller, busy.device(), THIRD_NODE);

    let any = TestImage::new(VendorId::new(0xFFF1), ProductId::new(0x8000), 1000);
    let (end, events) = update(eut, &*fixture, controller, NODE, request(1000, any.build()));
    assert_eq!(end, Ok(UpdateEnd::NoRequestor));
    assert_eq!(steps_of(&events, NODE), [UpdateStep::Checking]);

    let (image, version) = next_image(&*not_possible);
    let (end, events) = update(
        eut,
        &*fixture,
        controller,
        OTHER_NODE,
        request(version, image.build()),
    );
    assert_eq!(end, Ok(UpdateEnd::NotPossible));
    assert_eq!(steps_of(&events, OTHER_NODE), [UpdateStep::Checking]);

    let (image, version) = next_image(&*busy);
    let (end, events) = update(
        eut,
        &*fixture,
        controller,
        THIRD_NODE,
        request(version, image.build()),
    );
    match end {
        Ok(UpdateEnd::DeviceBusy { state }) => {
            assert!(state.is_at_work(), "the state the device is in: {state:?}");
        }
        other => panic!("a device at work on an update of its own: {other:?}"),
    }
    assert_eq!(steps_of(&events, THIRD_NODE), [UpdateStep::Checking]);
    stop_and_drain(eut, &started);
}

/// Rule "every end has a name", the announcement: a device that refuses it is named with
/// the status it answered, and is offered nothing.
pub fn refusing_device_is_named(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let Some(updates) = fixture.updates() else {
        return without_updates(eut, &started);
    };
    let light = updates.light(UpdateBehaviour::Refuses);
    commission(eut, &*fixture, &*started, light.device(), NODE);
    let (image, version) = next_image(&*light);

    let (end, events) = update(
        eut,
        &*fixture,
        &*started,
        NODE,
        request(version, image.build()),
    );
    assert!(
        matches!(end, Ok(UpdateEnd::DeviceRefused { .. })),
        "a device that refuses the announcement: {end:?}"
    );
    assert_eq!(
        steps_of(&events, NODE),
        [UpdateStep::Checking, UpdateStep::Announcing]
    );
    assert_eq!(light.asks_for_update(), None, "nothing is offered");
    stop_and_drain(eut, &started);
}

/// Rule "every wait has a limit": a device that takes the announcement and never asks ends
/// the update as no answer, with the step it was in, once the time it was given is over; the
/// offer ends with it.
pub fn silent_device_ends_as_no_answer(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let Some(updates) = fixture.updates() else {
        return without_updates(eut, &started);
    };
    let light = updates.light(UpdateBehaviour::Ignores);
    commission(eut, &*fixture, &*started, light.device(), NODE);
    let (image, version) = next_image(&*light);
    let mut request = request(version, image.build());
    request.timing = IMPATIENT;

    let (end, events) = update(eut, &*fixture, &*started, NODE, request);
    assert_eq!(
        end,
        Ok(UpdateEnd::NoAnswer {
            step: UpdateStep::WaitingForQuery
        })
    );
    assert_eq!(
        steps_of(&events, NODE),
        [
            UpdateStep::Checking,
            UpdateStep::Announcing,
            UpdateStep::WaitingForQuery
        ]
    );
    assert_eq!(
        light.asks_for_update(),
        None,
        "the offer ended with the update"
    );
    stop_and_drain(eut, &started);
}

/// Rule "every end has a name", the transfer: a device that ends the transfer itself is
/// named with how much it had been sent, it runs what it ran, and the next update, of
/// another device, goes its whole way.
pub fn broken_transfer_is_named_and_the_next_update_goes_on(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let Some(updates) = fixture.updates() else {
        return without_updates(eut, &started);
    };
    let controller = &*started;
    let breaking = updates.light(UpdateBehaviour::Breaks);
    let taking = updates.light(UpdateBehaviour::Takes);
    commission(eut, &*fixture, controller, breaking.device(), NODE);
    commission(eut, &*fixture, controller, taking.device(), OTHER_NODE);
    let before = breaking.firmware();
    let (image, version) = next_image(&*breaking);
    let file = image.build();
    let size = file.len() as u64;

    let (end, events) = update(eut, &*fixture, controller, NODE, request(version, file));
    match end {
        Ok(UpdateEnd::TransferBroken { sent, size: of }) => {
            assert_eq!(of, size);
            assert!(sent < size, "the transfer broke before its end: {sent}");
        }
        other => panic!("a device that ends the transfer: {other:?}"),
    }
    assert_eq!(
        steps_of(&events, NODE).last(),
        Some(&UpdateStep::Transferring),
        "the update got as far as the transfer"
    );
    assert_eq!(breaking.firmware(), before, "the device runs what it ran");

    let (image, version) = next_image(&*taking);
    let (end, events) = update(
        eut,
        &*fixture,
        controller,
        OTHER_NODE,
        request(version, image.build()),
    );
    assert_eq!(end, Ok(UpdateEnd::Updated { version }));
    assert!(
        !concerns_update(&events, NODE),
        "the update that ended is not heard of again: {events:?}"
    );
    stop_and_drain(eut, &started);
}

/// An image whose end can be read once: for the checks, and not again for the transfer.
struct ReadableOnce {
    file: Vec<u8>,
    reads_of_the_end: AtomicU32,
}

impl ImageSource for ReadableOnce {
    fn size(&self) -> u64 {
        self.file.len() as u64
    }

    fn read_at<'a>(
        &'a self,
        offset: u64,
        buffer: &'a mut [u8],
    ) -> BoxFuture<'a, Result<usize, ImageReadError>> {
        Box::pin(async move {
            let start = usize::try_from(offset)
                .unwrap_or(usize::MAX)
                .min(self.file.len());
            let rest = &self.file[start..];
            let count = rest.len().min(buffer.len());
            if count > 0
                && count == rest.len()
                && self.reads_of_the_end.fetch_add(1, Ordering::Relaxed) > 0
            {
                return Err(ImageReadError(String::from("the disk is gone")));
            }
            buffer[..count].copy_from_slice(&rest[..count]);
            Ok(count)
        })
    }
}

/// Rule "the image is read in pieces from its source", when the source fails: the checks
/// read every byte of the file once, and the transfer reads it again as the device fetches
/// it. A source that cannot be read any more by then ends the update with what the source
/// said, and the device runs what it ran.
pub fn failing_image_source_is_named(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let Some(updates) = fixture.updates() else {
        return without_updates(eut, &started);
    };
    let light = updates.light(UpdateBehaviour::Takes);
    commission(eut, &*fixture, &*started, light.device(), NODE);
    let before = light.firmware();
    let (image, version) = next_image(&*light);
    // Long enough that the header is far from the end.
    let file = image.with_payload(vec![0x5A; 20_000]).build();
    let size = file.len() as u64;
    let source = Arc::new(ReadableOnce {
        file,
        reads_of_the_end: AtomicU32::new(0),
    });

    let (end, _) = update(
        eut,
        &*fixture,
        &*started,
        NODE,
        UpdateRequest::new(version, source),
    );
    match end {
        Ok(UpdateEnd::SourceFailed { sent, reason }) => {
            assert!(sent < size, "the end of the file was not sent: {sent}");
            assert!(
                reason.contains("the disk is gone"),
                "what the source said is passed on: {reason}"
            );
        }
        other => panic!("a source that fails during the transfer: {other:?}"),
    }
    assert_eq!(light.firmware(), before, "the device runs what it ran");
    stop_and_drain(eut, &started);
}

/// Rule "every end has a name", after the transfer: a device that is told to apply the image
/// and comes back with the version it had is named with that version.
pub fn device_that_keeps_its_version_is_named(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let Some(updates) = fixture.updates() else {
        return without_updates(eut, &started);
    };
    let light = updates.light(UpdateBehaviour::KeepsVersion);
    commission(eut, &*fixture, &*started, light.device(), NODE);
    let before = light.firmware();
    let (image, version) = next_image(&*light);

    let (end, events) = update(
        eut,
        &*fixture,
        &*started,
        NODE,
        request(version, image.build()),
    );
    assert_eq!(
        end,
        Ok(UpdateEnd::NotApplied {
            version: before.software_version
        })
    );
    assert_eq!(steps_of(&events, NODE), UpdateStep::ALL);
    assert_eq!(light.firmware(), before);
    stop_and_drain(eut, &started);
}

/// Rule "every wait has a limit", its extension: a device that is silent for longer than it
/// was given and says, when asked, that it waits for its user, is waited for once more; the
/// engine says so, and the update goes its whole way.
pub fn device_that_waits_prolongs_the_update(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let Some(updates) = fixture.updates() else {
        return without_updates(eut, &started);
    };
    let light = updates.light(UpdateBehaviour::AsksUser);
    commission(eut, &*fixture, &*started, light.device(), NODE);
    let (image, version) = next_image(&*light);
    let mut request = request(version, image.build());
    request.timing.transfer = USER_PATIENCE;
    request.timing.extensions = 2;

    let (end, events) = update(eut, &*fixture, &*started, NODE, request);
    assert_eq!(end, Ok(UpdateEnd::Updated { version }));
    let delays: Vec<&ControllerEvent> = events
        .iter()
        .filter(|event| matches!(event, ControllerEvent::UpdateDelayed { .. }))
        .collect();
    assert_eq!(
        delays,
        [&ControllerEvent::UpdateDelayed {
            node: NODE,
            step: UpdateStep::Offered,
            state: RequestorState::DelayedOnUserConsent,
        }],
        "the wait for the user is reported once: {events:?}"
    );
    assert_eq!(steps_of(&events, NODE), UpdateStep::ALL);
    stop_and_drain(eut, &started);
}

/// Rule "one node and one version at a time", and cancelling: without an update there is
/// nothing to cancel; while one is in progress a second is refused with the node of the
/// first, and only the node that is updated can be cancelled; a cancelled update ends as
/// cancelled, once. From the moment the device is told to apply the image the update cannot
/// be cancelled any more and ends by itself.
pub fn update_is_cancelled_until_the_device_applies_it(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let Some(updates) = fixture.updates() else {
        return without_updates(eut, &started);
    };
    let controller = &*started;
    let silent = updates.light(UpdateBehaviour::Ignores);
    let vanishing = updates.light(UpdateBehaviour::Vanishes);
    commission(eut, &*fixture, controller, silent.device(), NODE);
    commission(eut, &*fixture, controller, vanishing.device(), OTHER_NODE);
    let no_update = |node: NodeId| {
        let cancelled = run(eut, controller.cancel_update(node));
        assert_eq!(cancelled, Err(Error::NoUpdate(node)));
    };
    no_update(NODE);

    let (image, version) = next_image(&*silent);
    let (other_image, other_version) = next_image(&*vanishing);
    let mut cancelled = false;
    let (end, events) = follow(
        eut,
        &*fixture,
        controller,
        NODE,
        request(version, image.build()),
        |event| {
            if !is_step(event, NODE, UpdateStep::WaitingForQuery) {
                return;
            }
            let second = run(
                eut,
                controller.update(OTHER_NODE, request(other_version, other_image.build())),
            );
            assert_eq!(second, Err(Error::UpdateInProgress(NODE)));
            no_update(OTHER_NODE);
            run(eut, controller.cancel_update(NODE)).expect("the update is cancelled");
            cancelled = true;
        },
    );
    assert!(cancelled, "the update waited for the device to ask");
    assert_eq!(end, Ok(UpdateEnd::Cancelled));
    assert!(
        !concerns_update(&events, OTHER_NODE),
        "a refused update reports nothing: {events:?}"
    );
    no_update(NODE);

    let mut request = request(other_version, other_image.build());
    request.timing.apply = SHORT;
    request.timing.extensions = 0;
    let mut refused = false;
    let (end, _) = follow(eut, &*fixture, controller, OTHER_NODE, request, |event| {
        if is_step(event, OTHER_NODE, UpdateStep::Applying) {
            let late = run(eut, controller.cancel_update(OTHER_NODE));
            assert_eq!(late, Err(Error::UpdateNotCancellable(OTHER_NODE)));
            refused = true;
        }
    });
    assert!(refused, "the device was told to apply the image");
    assert_eq!(
        end,
        Ok(UpdateEnd::NoAnswer {
            step: UpdateStep::Applying
        }),
        "a device that does not come back"
    );
    stop_and_drain(eut, &started);
}

/// Rule "the engine keeps no update over a stop": an update in progress when the controller
/// stops ends as interrupted. The controller that is started again offers nothing, and a new
/// update of the same node begins.
pub fn stopped_controller_interrupts_the_update(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let storage = fixture.storage();
    let started = start_controller(eut, &*fixture, Arc::clone(&storage));
    let Some(updates) = fixture.updates() else {
        return without_updates(eut, &started);
    };
    let light = updates.light(UpdateBehaviour::Ignores);
    commission(eut, &*fixture, &*started, light.device(), NODE);
    let (image, version) = next_image(&*light);

    let (end, events) = follow(
        eut,
        &*fixture,
        &*started,
        NODE,
        request(version, image.build()),
        |event| {
            if is_step(event, NODE, UpdateStep::WaitingForQuery) {
                run(eut, started.stop()).expect("the controller stops");
            }
        },
    );
    assert_eq!(end, Ok(UpdateEnd::Interrupted));
    assert_eq!(
        events.last(),
        Some(&ControllerEvent::Stopped(StopReason::Requested)),
        "the stop event is the last event: {events:?}"
    );
    started.node().stop();
    drop(started);

    let started = start_controller(eut, &*fixture, storage);
    assert_eq!(
        light.asks_for_update(),
        None,
        "nothing is offered after the restart"
    );
    let mut again = false;
    let (end, _) = follow(
        eut,
        &*fixture,
        &*started,
        NODE,
        request(version, image.build()),
        |event| {
            if is_step(event, NODE, UpdateStep::WaitingForQuery) {
                run(eut, started.cancel_update(NODE)).expect("the update is cancelled");
                again = true;
            }
        },
    );
    assert!(again, "a new update of the node begins");
    assert_eq!(end, Ok(UpdateEnd::Cancelled));
    stop_and_drain(eut, &started);
}

/// Rule "one device never blocks another", during a transfer: while one device is in the
/// middle of fetching an image, a change on another device is reported through its
/// subscription.
pub fn subscriptions_of_other_nodes_go_on_during_a_transfer(eut: &dyn ControllerUnderTest) {
    let fixture = eut.fixture();
    let started = start_controller(eut, &*fixture, fixture.storage());
    let Some(updates) = fixture.updates() else {
        return without_updates(eut, &started);
    };
    let controller = &*started;
    let stalling = updates.light(UpdateBehaviour::Stalls);
    let watched = fixture.light();
    commission(eut, &*fixture, controller, stalling.device(), NODE);
    commission(eut, &*fixture, controller, &*watched, OTHER_NODE);
    let path = on_off_path(&*watched);
    let subscription = run_passing_time(
        eut,
        &*fixture,
        controller.subscribe(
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
    )
    .expect("the subscription is established");
    let (image, version) = next_image(&*stalling);

    let mut reported = false;
    let (end, _) = follow(
        eut,
        &*fixture,
        controller,
        NODE,
        request(version, image.build()),
        |event| {
            if is_step(event, NODE, UpdateStep::Transferring) {
                watched.set_on_off(true);
            }
            let turned_on = matches!(event,
            ControllerEvent::Report { subscription: id, attributes, .. }
            if *id == subscription && attributes.iter().any(|report| {
                report.path == path && report.value() == Some(&Value::Bool(true))
            }));
            if turned_on {
                reported = true;
                run(eut, controller.cancel_update(NODE)).expect("the update is cancelled");
            }
        },
    );
    assert!(reported, "the change was reported during the transfer");
    assert_eq!(end, Ok(UpdateEnd::Cancelled));
    stop_and_drain(eut, &started);
}

fn on_off_path(device: &dyn DeviceUnderControl) -> ConcreteAttributePath {
    ConcreteAttributePath::new(device.endpoint(), ON_OFF, ON_OFF_ATTRIBUTE)
}
