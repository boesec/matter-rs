//! The cases of the engine contract suite about a node that takes updates of its own
//! software.
//!
//! They pin the rules of the [`self_update`](crate::self_update) module. The provider is the
//! fixture's ([`ProviderUnderTest`](super::ProviderUnderTest)): a node that commissions the node under test into a
//! fabric of its own and provides what a case tells it to. An engine that takes no updates
//! passes them by saying so: its [`EngineUnderTest::self_update`] is `None`, and what is
//! left to check is that its node has no such side.

// Every case panics exactly when the engine breaks the rule it pins; that is what a test case
// is for, and a `# Panics` section on each would repeat its first sentence.
#![allow(clippy::missing_panics_doc)]

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use std::time::Instant;

use super::{EngineUnderTest, SelfUpdateFixture, block_on_within, run, start_on, stop};
use crate::engine::{Engine, Event, Running};
use crate::error::Error;
use crate::id::{FabricIndex, NodeId};
use crate::identity::{NodeIdentity, NodeRole};
use crate::self_update::{
    AppliedUpdate, ApplyAnswer, FetchEnd, ProviderAnswer, SelfUpdate, StateReason, UpdateOffer,
    UpdateProvider,
};
use crate::storage::Storage;
use crate::testing::update::{SharedSink, TestImage};
use crate::update::{ImageFault, RequestorState};

/// More than any image of these cases has.
const ROOM: u64 = 1024 * 1024;

/// The side of `node` that takes updates.
#[track_caller]
fn side(node: &dyn Running) -> &dyn SelfUpdate {
    node.self_update()
        .expect("a node whose engine was told to take updates has the side that does")
}

/// Runs a conversation with the provider to its end, within the patience of the fixture.
fn talk<T>(fixture: &SelfUpdateFixture, future: impl Future<Output = T>) -> T {
    block_on_within(future, fixture.patience)
}

/// Pulls the events of `node` until one fits `wanted`, and returns it.
#[track_caller]
fn wait_for(
    fixture: &SelfUpdateFixture,
    node: &dyn Running,
    what: &str,
    wanted: impl Fn(&Event) -> bool,
) -> Event {
    let end = Instant::now() + fixture.patience;
    let mut seen = Vec::new();
    loop {
        let left = end.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "{what} never came; the events were {seen:?}"
        );
        let event = block_on_within(node.next_event(), fixture.patience)
            .unwrap_or_else(|error| panic!("{what} never came ({error}) after {seen:?}"));
        if wanted(&event) {
            return event;
        }
        seen.push(event);
    }
}

/// Stops `node`, whatever events it still has.
fn stop_draining(fixture: &SelfUpdateFixture, node: &dyn Running) {
    block_on_within(node.stop(), fixture.patience).expect("the node stops");
    wait_for(fixture, node, "the stop event", |event| {
        matches!(event, Event::Stopped(_))
    });
}

/// Starts a node on the engine of the fixture as `identity`, and says that its endpoints
/// are there: it has none of the product's.
fn start_as(
    eut: &dyn EngineUnderTest,
    engine: &dyn Engine,
    identity: NodeIdentity,
    storage: Arc<dyn Storage>,
) -> Arc<dyn Running> {
    let node = block_on_within(
        engine.start(
            identity,
            eut.network(),
            eut.attestation(),
            NodeRole::Bridge {
                aggregator: eut.aggregator(),
            },
            storage,
        ),
        eut.timeout(),
    )
    .expect("the node starts");
    let node: Arc<dyn Running> = Arc::from(node);
    run(eut, node.endpoints_ready()).expect("the node answers");
    node
}

/// The image file of the version after the one `identity` runs, and that version.
fn next_image(identity: &NodeIdentity) -> (Vec<u8>, u32) {
    let version = identity.software_version + 1;
    (
        TestImage::new(identity.vendor_id, identity.product_id, version).build(),
        version,
    )
}

/// Has the provider offer `image`, waits for its announcement and asks it: the offer.
#[track_caller]
fn offered(
    fixture: &SelfUpdateFixture,
    node: &dyn Running,
    provider: UpdateProvider,
    image: Vec<u8>,
) -> UpdateOffer {
    fixture.provider.offer(image);
    let announced = wait_for(fixture, node, "the announcement of the provider", |event| {
        matches!(event, Event::UpdateProviderAnnounced(_))
    });
    assert_eq!(announced, Event::UpdateProviderAnnounced(provider));
    match talk(fixture, side(node).ask_provider(provider, false)) {
        Ok(ProviderAnswer::Offered(offer)) => offer,
        other => panic!("the provider that announced an update was asked and said {other:?}"),
    }
}

/// A node whose engine was not told to take updates has no side that takes them, and a node
/// whose engine was told has it from its start.
///
/// Rule: off unless asked for.
pub fn self_update_is_off_unless_asked_for(eut: &dyn EngineUnderTest) {
    let engine = eut.engine();
    let node = start_on(eut, &*engine, eut.storage());
    assert!(
        node.self_update().is_none(),
        "a node that was not told to take updates has a side that takes them"
    );
    stop(eut, &*node);

    let Some(fixture) = eut.self_update() else {
        return;
    };
    let node = start_on(eut, &*fixture.engine, eut.storage());
    assert!(node.self_update().is_some());
    assert_eq!(
        run(eut, side(&*node).providers()),
        Ok(Vec::new()),
        "a node nobody told about a provider knows one"
    );
    stop_draining(&fixture, &*node);
    assert_eq!(
        run(eut, side(&*node).providers()),
        Err(Error::NotRunning),
        "a node that stopped answers"
    );
}

/// The default provider of a fabric is what an administrator of that fabric wrote: it is
/// listed from then on, a change of the list is an event, the list is kept across a restart
/// of the node, and a fabric that is removed takes its provider along.
///
/// Rule: providers belong to their fabric.
pub fn self_update_providers_belong_to_their_fabric(eut: &dyn EngineUnderTest) {
    let Some(fixture) = eut.self_update() else {
        return;
    };
    let storage = eut.storage();
    let node = start_as(eut, &*fixture.engine, eut.identity(), Arc::clone(&storage));
    let provider = fixture.provider.join(&*node);
    assert_eq!(
        run(eut, side(&*node).providers()),
        Ok(Vec::new()),
        "an administrator is no provider before it says so"
    );

    fixture.provider.become_default();
    wait_for(&fixture, &*node, "the change of the providers", |event| {
        matches!(event, Event::UpdateProvidersChanged)
    });
    assert_eq!(run(eut, side(&*node).providers()), Ok(vec![provider]));

    stop_draining(&fixture, &*node);
    let node = start_as(eut, &*fixture.engine, eut.identity(), storage);
    assert_eq!(
        run(eut, side(&*node).providers()),
        Ok(vec![provider]),
        "the default provider is kept across a restart"
    );

    run(eut, node.remove_fabric(provider.fabric)).expect("the fabric is removed");
    wait_for(&fixture, &*node, "the change of the providers", |event| {
        matches!(event, Event::UpdateProvidersChanged)
    });
    assert_eq!(
        run(eut, side(&*node).providers()),
        Ok(Vec::new()),
        "a fabric that is removed takes its provider along"
    );
    stop_draining(&fixture, &*node);
}

/// A provider announces an update; the node asks it, fetches the image into the sink of
/// the product, is told to apply it, starts again with the new version and tells the
/// provider. The node shows the state the product reports on the way, and the announcement
/// is kept nowhere.
///
/// Rules: an answer has a name; the image is checked as it arrives; the node says what the
/// product says.
pub fn self_update_fetches_and_applies_an_offered_image(eut: &dyn EngineUnderTest) {
    let Some(fixture) = eut.self_update() else {
        return;
    };
    let identity = eut.identity();
    let storage = eut.storage();
    let node = start_as(
        eut,
        &*fixture.engine,
        identity.clone(),
        Arc::clone(&storage),
    );
    let updates = side(&*node);
    let provider = fixture.provider.join(&*node);
    assert_eq!(fixture.provider.node_state(), Some(RequestorState::Idle));

    let (image, version) = next_image(&identity);
    let offer = offered(&fixture, &*node, provider, image.clone());
    assert_eq!(offer.provider, provider);
    assert_eq!(offer.version, version);
    assert!(
        !offer.consent_needed,
        "a provider leaves the consent to a node that said it cannot ask"
    );
    assert_eq!(
        run(eut, updates.providers()),
        Ok(Vec::new()),
        "a provider that announced itself is kept as a default provider"
    );

    let report = |state, target| {
        talk(
            &fixture,
            updates.report_state(state, StateReason::Success, target),
        )
        .expect("the node takes the state");
    };
    report(RequestorState::Downloading, Some(version));
    assert_eq!(
        fixture.provider.node_state(),
        Some(RequestorState::Downloading)
    );
    let sink = SharedSink::new();
    let end = talk(
        &fixture,
        updates.fetch(offer.clone(), Box::new(sink.clone()), ROOM),
    );
    let Ok(FetchEnd::Fetched(header)) = end else {
        panic!("the image was not fetched: {end:?}");
    };
    assert_eq!(header.software_version, version);
    assert_eq!(header.vendor_id, identity.vendor_id);
    assert_eq!(
        sink.bytes(),
        image,
        "the sink has another file than the provider"
    );

    let answer = talk(&fixture, updates.ask_to_apply(offer.clone()));
    assert!(
        matches!(answer, Ok(ApplyAnswer::Proceed { .. })),
        "the provider was asked whether the image may be applied and said {answer:?}"
    );
    report(RequestorState::Applying, Some(version));
    assert_eq!(
        fixture.provider.node_state(),
        Some(RequestorState::Applying)
    );

    // The image is applied: the node starts again and runs the new version.
    stop_draining(&fixture, &*node);
    let node = start_as(
        eut,
        &*fixture.engine,
        NodeIdentity {
            software_version: version,
            software_version_string: alloc::format!("0.0.{version}"),
            ..identity
        },
        storage,
    );
    let updates = side(&*node);
    let applied = AppliedUpdate {
        provider,
        token: offer.token,
        version,
    };
    // A provider that has seen by itself that the node runs the new version may have
    // stopped listening: then it cannot be told, and that is all that may go wrong.
    let told = talk(&fixture, updates.notify_applied(applied));
    assert!(
        matches!(told, Ok(()) | Err(Error::ProviderUnreachable(_))),
        "the provider was told that the image is applied: {told:?}"
    );
    assert_eq!(
        fixture.provider.saw_applied(fixture.patience),
        Some(version),
        "the provider does not know that the node runs the new version"
    );
    talk(
        &fixture,
        updates.report_state(RequestorState::Idle, StateReason::Success, None),
    )
    .expect("the node takes the state");
    stop_draining(&fixture, &*node);
}

/// What is not the image that was offered never reaches the sink: a file larger than the
/// product allows, and a file of another version than the offer named. An offer that was
/// taken back is not applied, and is not made again. A provider of a fabric the node is
/// not on, a provider nobody is, and a state no node can be in are errors with a name.
///
/// Rules: the image is checked as it arrives; an answer has a name, and so has none.
pub fn self_update_refuses_what_was_not_offered(eut: &dyn EngineUnderTest) {
    let Some(fixture) = eut.self_update() else {
        return;
    };
    let identity = eut.identity();
    let node = start_as(eut, &*fixture.engine, identity.clone(), eut.storage());
    let updates = side(&*node);
    let provider = fixture.provider.join(&*node);
    let (image, version) = next_image(&identity);

    // Larger than the product allows.
    let offer = offered(&fixture, &*node, provider, image.clone());
    let sink = SharedSink::new();
    let limit = image.len() as u64 - 1;
    let end = talk(
        &fixture,
        updates.fetch(offer, Box::new(sink.clone()), limit),
    );
    assert_eq!(end, Ok(FetchEnd::TooLarge { limit }));
    assert!(sink.bytes().is_empty(), "the sink was given a part of it");

    // Another version than the offer names.
    let offer = offered(&fixture, &*node, provider, image.clone());
    let sink = SharedSink::new();
    let other = UpdateOffer {
        version: version + 1,
        ..offer
    };
    let end = talk(&fixture, updates.fetch(other, Box::new(sink.clone()), ROOM));
    assert_eq!(
        end,
        Ok(FetchEnd::Refused(ImageFault::WrongVersion {
            image: version,
            requested: version + 1,
        }))
    );
    assert!(sink.bytes().is_empty(), "the sink was given a part of it");

    // A sink that does not take the file.
    let offer = offered(&fixture, &*node, provider, image.clone());
    let end = talk(
        &fixture,
        updates.fetch(offer, Box::new(SharedSink::failing_after(100)), ROOM),
    );
    assert!(
        matches!(end, Ok(FetchEnd::SinkFailed { .. })),
        "a sink that failed: {end:?}"
    );

    // An offer that is taken back after the image was fetched.
    let offer = offered(&fixture, &*node, provider, image);
    let end = talk(
        &fixture,
        updates.fetch(offer.clone(), Box::new(SharedSink::new()), ROOM),
    );
    assert!(matches!(end, Ok(FetchEnd::Fetched(_))), "{end:?}");
    fixture.provider.withdraw();
    assert_eq!(
        talk(&fixture, updates.ask_to_apply(offer)),
        Ok(ApplyAnswer::Discard)
    );
    let answer = talk(&fixture, updates.ask_provider(provider, false));
    assert!(
        matches!(
            answer,
            Ok(ProviderAnswer::Nothing | ProviderAnswer::Refused)
        ),
        "a provider that took its offer back was asked and said {answer:?}"
    );

    // A fabric the node is not on.
    let nowhere = FabricIndex::new(provider.fabric.raw().wrapping_add(100));
    let stranger = UpdateProvider {
        fabric: nowhere,
        ..provider
    };
    assert_eq!(
        talk(&fixture, updates.ask_provider(stranger, false)),
        Err(Error::UnknownFabric(nowhere))
    );
    // A node nobody is.
    let nobody = UpdateProvider {
        node: NodeId::new(provider.node.raw() ^ 0x5A5A_0000),
        ..provider
    };
    assert_eq!(
        talk(&fixture, updates.ask_provider(nobody, false)),
        Err(Error::ProviderUnreachable(nobody))
    );

    // A state no node is in.
    for state in [RequestorState::Unknown, RequestorState::Other(200)] {
        assert_eq!(
            talk(
                &fixture,
                updates.report_state(state, StateReason::Success, None)
            ),
            Err(Error::InvalidUpdateState(state))
        );
    }
    assert_eq!(fixture.provider.node_state(), Some(RequestorState::Idle));

    stop_draining(&fixture, &*node);
    assert_eq!(
        talk(&fixture, updates.ask_provider(provider, false)),
        Err(Error::NotRunning)
    );
    assert_eq!(
        talk(
            &fixture,
            updates.report_state(RequestorState::Querying, StateReason::Success, None)
        ),
        Err(Error::NotRunning)
    );
}
