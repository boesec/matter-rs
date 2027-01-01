//! The fake engine as a node that takes updates of its own software: what its scripted
//! providers let a product test that the contract suite, which runs against every engine
//! with a real provider, cannot ask of one.

use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use matter_rs_engine::testing::update::{SharedSink, TestImage};
use matter_rs_engine::testing::{FakeEngine, FakeProvider, FakeQuery, ReportedState, block_on};
use matter_rs_engine::{
    ApplyAnswer, Attestation, EndpointId, Engine, Error, Event, FabricIndex, FabricInfo, FetchEnd,
    MemoryStorage, NetworkConfig, NodeId, NodeIdentity, NodeRole, ProductId, ProviderAnswer,
    RequestorState, Running, Secret, SelfUpdate, StateReason, UpdateProvider, VendorId,
};

const VENDOR: VendorId = VendorId::new(0xFFF1);
const PRODUCT: ProductId = ProductId::new(0x8001);
const FABRIC: FabricIndex = FabricIndex::new(1);
const PROVIDER: UpdateProvider = UpdateProvider {
    fabric: FABRIC,
    node: NodeId::new(0x77),
    endpoint: EndpointId::new(0),
};
const ROOM: u64 = 1024 * 1024;

fn start(fake: &FakeEngine) -> Arc<dyn Running> {
    let engine: &dyn Engine = fake;
    let node = block_on(engine.start(
        NodeIdentity {
            vendor_id: VENDOR,
            product_id: PRODUCT,
            vendor_name: "matter-rs".into(),
            product_name: "Bridge".into(),
            node_label: "Bridge".into(),
            serial_number: None,
            product: Default::default(),
            software_version: 1,
            software_version_string: "0.1.0".into(),
            unique_id: "bridge-1".into(),
            setup: Secret::new(20_202_021).into(),
            discriminator: 3840,
        },
        NetworkConfig::default(),
        Attestation::Test,
        NodeRole::Bridge {
            aggregator: EndpointId::new(1),
        },
        Arc::new(MemoryStorage::new()),
    ))
    .expect("the node starts");
    Arc::from(node)
}

/// A fake that takes updates, on the fabric of [`PROVIDER`].
fn taking_updates() -> (FakeEngine, Arc<dyn Running>) {
    let fake = FakeEngine::new().taking_updates();
    let node = start(&fake);
    fake.add_fabric(FabricInfo {
        index: FABRIC,
        vendor_id: VENDOR,
        fabric_id: 1,
        node_id: 2,
        label: String::new(),
    })
    .expect("the fabric is added");
    (fake, node)
}

fn side(node: &dyn Running) -> &dyn SelfUpdate {
    node.self_update().expect("the node takes updates")
}

fn image(version: u32) -> Vec<u8> {
    TestImage::new(VENDOR, PRODUCT, version).build()
}

fn offer(fake: &FakeEngine, node: &dyn Running, script: FakeProvider) -> ProviderAnswer {
    fake.set_provider(PROVIDER, script).expect("the provider");
    block_on(side(node).ask_provider(PROVIDER, false)).expect("the provider answers")
}

/// A fake that was not told to take updates has nothing of them: its node has no such
/// side, and the hooks of a test say so instead of pretending.
#[test]
fn a_fake_that_takes_no_updates_says_so() {
    let fake = FakeEngine::new();
    let node = start(&fake);
    assert!(node.self_update().is_none());
    assert_eq!(fake.update_state(), None);
    assert!(matches!(
        fake.write_default_provider(FABRIC, Some(PROVIDER)),
        Err(Error::Unsupported { .. })
    ));
    assert!(matches!(
        fake.announce_provider(PROVIDER),
        Err(Error::Unsupported { .. })
    ));
    assert!(fake.applied_updates().is_empty());
}

/// Every answer a provider can give has its name: busy with the time to wait, nothing, a
/// status, and an image that is not newer than what the node runs is nothing either.
#[test]
fn what_a_provider_answers_has_a_name() {
    let (fake, node) = taking_updates();
    let busy = FakeProvider {
        query: FakeQuery::Busy(Duration::from_secs(90)),
        ..FakeProvider::empty()
    };
    assert_eq!(
        offer(&fake, &*node, busy),
        ProviderAnswer::Busy {
            delay: Duration::from_secs(90)
        }
    );
    assert_eq!(
        offer(&fake, &*node, FakeProvider::empty()),
        ProviderAnswer::Nothing
    );
    let refusing = FakeProvider {
        query: FakeQuery::Refused,
        ..FakeProvider::empty()
    };
    assert_eq!(offer(&fake, &*node, refusing), ProviderAnswer::Refused);
    assert_eq!(
        offer(&fake, &*node, FakeProvider::offering(image(1))),
        ProviderAnswer::Nothing,
        "the version the node runs is no update"
    );
    assert!(matches!(
        offer(&fake, &*node, FakeProvider::offering(image(2))),
        ProviderAnswer::Offered(offer) if offer.version == 2 && offer.version_text.as_deref() == Some("2.0")
    ));

    fake.remove_provider(PROVIDER);
    assert_eq!(
        block_on(side(&*node).ask_provider(PROVIDER, false)),
        Err(Error::ProviderUnreachable(PROVIDER))
    );
}

/// A provider leaves the consent of the user only to a node that said it can ask, and the
/// fake records what the node said.
#[test]
fn consent_is_left_only_to_a_node_that_can_ask() {
    let (fake, node) = taking_updates();
    let script = FakeProvider {
        leaves_consent: true,
        ..FakeProvider::offering(image(2))
    };
    fake.set_provider(PROVIDER, script).expect("the provider");
    let ask = |can_consent| match block_on(side(&*node).ask_provider(PROVIDER, can_consent)) {
        Ok(ProviderAnswer::Offered(offer)) => offer.consent_needed,
        other => panic!("no offer: {other:?}"),
    };
    assert!(!ask(false));
    assert!(ask(true));
    assert_eq!(
        fake.provider_questions(),
        vec![(PROVIDER, false), (PROVIDER, true)]
    );
}

/// A provider that wants the node to wait before it applies, or not to apply at all, is
/// answered as that.
#[test]
fn what_a_provider_says_about_applying_has_a_name() {
    let (fake, node) = taking_updates();
    let ProviderAnswer::Offered(offered) = offer(&fake, &*node, FakeProvider::offering(image(2)))
    else {
        panic!("no offer");
    };
    let wait = ApplyAnswer::Wait {
        delay: Duration::from_secs(120),
    };
    for answer in [
        wait,
        ApplyAnswer::Discard,
        ApplyAnswer::Proceed {
            delay: Duration::from_secs(3),
        },
    ] {
        let script = FakeProvider {
            apply: answer,
            ..FakeProvider::offering(image(2))
        };
        fake.set_provider(PROVIDER, script).expect("the provider");
        assert_eq!(
            block_on(side(&*node).ask_to_apply(offered.clone())),
            Ok(answer)
        );
    }
}

/// A transfer that the provider breaks off, and one whose fabric is removed on the way,
/// end as interrupted with what had arrived; the sink keeps what it was given.
#[test]
fn a_transfer_that_breaks_is_interrupted() {
    let (fake, node) = taking_updates();
    let file = image(2);
    let breaking = FakeProvider {
        breaks_after: Some(2048),
        ..FakeProvider::offering(file.clone())
    };
    let ProviderAnswer::Offered(offered) = offer(&fake, &*node, breaking) else {
        panic!("no offer");
    };
    let sink = SharedSink::new();
    assert_eq!(
        block_on(side(&*node).fetch(offered.clone(), Box::new(sink.clone()), ROOM)),
        Ok(FetchEnd::Interrupted { fetched: 2048 })
    );
    assert_eq!(sink.bytes(), file[..2048]);

    // The fabric of the provider is removed: the provider is gone with it.
    block_on(node.remove_fabric(FABRIC)).expect("the fabric is removed");
    assert_eq!(
        block_on(side(&*node).fetch(offered, Box::new(SharedSink::new()), ROOM)),
        Err(Error::UnknownFabric(FABRIC))
    );
}

/// The node shows the state the product reported last, tells its subscribers of every
/// change once, shows the progress of a transfer while it is downloading, and is idle
/// after a start.
#[test]
fn the_node_shows_the_state_the_product_reports() {
    let (fake, node) = taking_updates();
    let updates = side(&*node);
    assert_eq!(fake.update_state(), Some(RequestorState::Idle));
    let report = |state, reason, target| {
        block_on(updates.report_state(state, reason, target)).expect("the state is taken");
    };
    report(RequestorState::Querying, StateReason::Success, None);
    report(RequestorState::Querying, StateReason::Success, None);
    report(RequestorState::Downloading, StateReason::Success, Some(2));
    assert_eq!(fake.update_progress(), None);
    let ProviderAnswer::Offered(offered) = offer(&fake, &*node, FakeProvider::offering(image(2)))
    else {
        panic!("no offer");
    };
    let end = block_on(updates.fetch(offered, Box::new(SharedSink::new()), ROOM));
    assert!(matches!(end, Ok(FetchEnd::Fetched(_))), "{end:?}");
    assert_eq!(fake.update_progress(), Some(100));
    report(RequestorState::Idle, StateReason::Failure, None);
    assert_eq!(fake.update_progress(), None);
    assert_eq!(
        fake.reported_update_states(),
        vec![
            ReportedState {
                state: RequestorState::Querying,
                reason: StateReason::Success,
                target_version: None,
            },
            ReportedState {
                state: RequestorState::Downloading,
                reason: StateReason::Success,
                target_version: Some(2),
            },
            ReportedState {
                state: RequestorState::Idle,
                reason: StateReason::Failure,
                target_version: None,
            },
        ]
    );

    report(RequestorState::Applying, StateReason::Success, Some(2));
    block_on(node.stop()).expect("the node stops");
    let _node = start(&fake);
    assert_eq!(
        fake.update_state(),
        Some(RequestorState::Idle),
        "a node that starts is idle"
    );
}

/// The default provider of a fabric is written by an administrator of that fabric only for
/// that fabric, replaced by the next write, and cleared with an empty one; only a change is
/// an event.
#[test]
fn a_default_provider_is_written_replaced_and_cleared() {
    let (fake, node) = taking_updates();
    let providers = || block_on(side(&*node).providers()).expect("the providers");
    let changes = || {
        let mut count = 0;
        let mut context = Context::from_waker(Waker::noop());
        loop {
            let mut next = node.next_event();
            match next.as_mut().poll(&mut context) {
                Poll::Ready(Ok(Event::UpdateProvidersChanged)) => count += 1,
                Poll::Ready(Ok(_)) => {}
                _ => return count,
            }
        }
    };
    assert_eq!(changes(), 0);
    // Whatever fabric the provider names, it is written for the fabric of the writer.
    let elsewhere = UpdateProvider {
        fabric: FabricIndex::new(9),
        ..PROVIDER
    };
    fake.write_default_provider(FABRIC, Some(elsewhere))
        .expect("the write");
    assert_eq!(providers(), vec![PROVIDER]);
    fake.write_default_provider(FABRIC, Some(PROVIDER))
        .expect("the write");
    assert_eq!(changes(), 1, "the same provider again is no change");
    let other = UpdateProvider {
        node: NodeId::new(0x78),
        ..PROVIDER
    };
    fake.write_default_provider(FABRIC, Some(other))
        .expect("the write");
    assert_eq!(providers(), vec![other]);
    fake.write_default_provider(FABRIC, None)
        .expect("the write");
    assert_eq!(providers(), Vec::new());
    assert_eq!(changes(), 2);
    assert_eq!(
        fake.write_default_provider(FabricIndex::new(9), Some(PROVIDER)),
        Err(Error::UnknownFabric(FabricIndex::new(9)))
    );
}
