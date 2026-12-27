//! Device attestation in a real commissioning, in process: a controller of this engine
//! commissions lights that are nodes of this engine too, over the loopback of the test
//! interface (see `controller_on_rsmatter`).
//!
//! The lights attest with rs-matter's test credentials, the example credentials of the Matter
//! SDKs: a chain to the SDKs' test root for vendor `0xFFF1`, and the example certification
//! declaration for that vendor's products. What the controller finds therefore depends on
//! whether it trusts that root, which is what these cases vary.

use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use matter_rs_engine::contract::controller::{ControllerFixture, DeviceUnderControl};
use matter_rs_engine::contract::{block_on_within, default_passcode_verifier};
use matter_rs_engine::{
    Attestation, AttestationFindingKind as Kind, AttestationPolicy, AttestationTrust, AttributeId,
    AttributeOutcome, ClusterId, CommissioningStep, ConcreteAttributePath, ControllerEvent,
    ControllerRunning, EndpointId, Engine as _, Error, MemoryStorage, NodeId, NodeRole,
    PairingTarget, ProductDetails, ProductId, Running, Value,
};

use crate::attestation_vectors::Vector;
use crate::contract_on_rsmatter::capture;
use crate::controller::attestation::seen;
use crate::controller_on_rsmatter::{Fixture, Light, identity, network};
use crate::{RsMatterEngine, pairing_info_for};

const TIMEOUT: Duration = Duration::from_secs(120);

/// The test root the lights' certificates chain to, as the interop harness has it.
fn test_root() -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/interop/paa/Chip-Test-PAA-FFF1-Cert.der");
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// A node with its controller, which trusts `roots`.
fn started(
    fixture: &Fixture,
    roots: Vec<Vec<u8>>,
) -> (Box<dyn Running>, Box<dyn ControllerRunning>) {
    let node = fixture.start(Arc::new(MemoryStorage::new()));
    let trust = AttestationTrust {
        built_in_roots: false,
        additional_roots: roots,
    };
    let controller = block_on_within(
        ControllerFixture::engine(fixture).start_controller(fixture.identity(), trust),
        TIMEOUT,
    )
    .expect("the controller starts");
    (node, controller)
}

fn stop(node: &dyn Running) {
    block_on_within(node.stop(), TIMEOUT).expect("the node stops");
}

/// The events the controller has for the product right now.
fn pending_events(controller: &dyn ControllerRunning) -> Vec<ControllerEvent> {
    let mut events = Vec::new();
    loop {
        let mut event = controller.next_event();
        let mut context = Context::from_waker(Waker::noop());
        match event.as_mut().poll(&mut context) {
            Poll::Ready(Ok(event)) => events.push(event),
            _ => return events,
        }
    }
}

/// The findings the events report for `node`, by kind, one list per event.
fn reported(events: &[ControllerEvent], node: NodeId) -> Vec<Vec<Kind>> {
    events
        .iter()
        .filter_map(|event| match event {
            ControllerEvent::AttestationFindings { node: of, findings } if *of == node => {
                Some(findings.iter().map(|finding| finding.kind).collect())
            }
            _ => None,
        })
        .collect()
}

fn steps(events: &[ControllerEvent]) -> Vec<CommissioningStep> {
    events
        .iter()
        .filter_map(|event| match event {
            ControllerEvent::CommissioningStep { step, .. } => Some(*step),
            _ => None,
        })
        .collect()
}

/// With the device's root trusted the attestation has no finding: the default policy
/// commissions the device, and no findings are reported.
#[test]
fn a_device_of_a_trusted_root_passes_the_default_policy() {
    const NODE: NodeId = NodeId::new(0x31);
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, vec![test_root()]);
    let light = Light::new();

    let commissioned = block_on_within(
        controller.commission(light.pairing_target(), NODE, AttestationPolicy::strict()),
        TIMEOUT,
    )
    .expect("a device without findings passes the default policy");
    assert!(
        commissioned.findings.is_empty(),
        "{:?}",
        commissioned.findings
    );
    assert!(light.commissioning_state().commissioned);

    let events = pending_events(&*controller);
    assert!(reported(&events, NODE).is_empty(), "{events:?}");
    // The attestation was asked for and checked on an armed fail-safe, before anything was
    // installed.
    let steps = steps(&events);
    let at = |step: CommissioningStep| {
        steps
            .iter()
            .position(|reached| *reached == step)
            .unwrap_or_else(|| panic!("{step} in {steps:?}"))
    };
    assert!(at(CommissioningStep::ArmingFailSafe) < at(CommissioningStep::RequestingAttestation));
    assert!(
        at(CommissioningStep::RequestingAttestation) < at(CommissioningStep::VerifyingAttestation)
    );
    assert!(at(CommissioningStep::VerifyingAttestation) < at(CommissioningStep::RequestingCsr));
    stop(&*node);
}

/// A device whose root the controller does not trust has the finding `unknown-root`. The
/// default policy refuses it: the finding is named in the event and in the error, nothing of
/// the fabric reaches the device, and the device is commissionable again at once. A policy
/// that accepts `unknown-root` admits it, and the finding is logged as a warning.
#[test]
fn unknown_root_is_refused_by_default_and_admitted_when_accepted() {
    const NODE: NodeId = NodeId::new(0x32);
    let capture = capture();
    let _recording = capture.record();
    let fixture = Fixture::new();
    // A root, but not the lights'.
    let other = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/interop/paa/Chip-Test-PAA-NoVID-Cert.der");
    let (node, controller) = started(&fixture, vec![std::fs::read(other).expect("a root")]);
    let light = Light::new();

    let refused = block_on_within(
        controller.commission(light.pairing_target(), NODE, AttestationPolicy::strict()),
        TIMEOUT,
    );
    assert_eq!(
        refused,
        Err(Error::AttestationRejected {
            node: NODE,
            findings: vec![Kind::UnknownRoot],
        })
    );
    let events = pending_events(&*controller);
    assert_eq!(reported(&events, NODE), [[Kind::UnknownRoot]]);
    assert_eq!(
        steps(&events).last(),
        Some(&CommissioningStep::VerifyingAttestation),
        "nothing was installed on the device"
    );
    assert!(!light.commissioning_state().commissioned);

    // No fail-safe is left to expire: the very next attempt gets through.
    let commissioned = block_on_within(
        controller.commission(
            light.pairing_target(),
            NODE,
            AttestationPolicy::accepting([Kind::UnknownRoot]),
        ),
        TIMEOUT,
    )
    .expect("the light is commissionable at once");
    assert_eq!(
        commissioned
            .findings
            .iter()
            .map(|finding| finding.kind)
            .collect::<Vec<_>>(),
        [Kind::UnknownRoot]
    );
    assert!(light.commissioning_state().commissioned);
    assert_eq!(
        reported(&pending_events(&*controller), NODE),
        [[Kind::UnknownRoot]]
    );
    stop(&*node);

    let lines = capture.lines();
    assert!(
        lines.iter().any(|line| line.starts_with("WARN ")
            && line.contains("attestation finding unknown-root accepted by the policy")),
        "the accepted finding is logged as a warning"
    );
    assert!(
        lines.iter().any(|line| line.starts_with("WARN ")
            && line.contains("the attestation policy does not accept unknown-root")),
        "the refusal is logged as a warning"
    );
}

/// A light with credentials from files presents exactly these: what the controller checked are
/// the bytes of the files, and the attestation is signed with the key among them. Nothing of
/// the key is in the log.
#[test]
fn a_device_with_its_own_credentials_attests_with_them() {
    const NODE: NodeId = NodeId::new(0x34);
    let vector = Vector::load("struct_cd_version_number_match");
    let capture = capture();
    let _recording = capture.record();
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, vec![test_root()]);
    let mut identity = identity("own-credentials");
    identity.product_id = ProductId::new(vector.product);
    let light = Light::attesting(identity, vector.credentials());

    let commissioned = block_on_within(
        controller.commission(
            light.pairing_target(),
            NODE,
            // The SDK's test key signed the declaration of the vector.
            AttestationPolicy::accepting([Kind::TestDeclarationSigner]),
        ),
        TIMEOUT,
    )
    .expect("the credentials are in order");
    assert_eq!(
        commissioned
            .findings
            .iter()
            .map(|finding| finding.kind)
            .collect::<Vec<_>>(),
        [Kind::TestDeclarationSigner]
    );
    let presented = [
        vector.dac.clone(),
        vector.pai.clone(),
        vector.declaration.clone(),
    ];
    assert!(
        seen::all().contains(&presented),
        "the controller saw other credentials"
    );

    let log = capture.lines().join("\n").to_lowercase();
    let key: String = vector
        .dac_key
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert!(!log.contains(&key), "the private key is in the log");
    let list = format!("{:?}", vector.dac_key);
    assert!(
        !log.contains(list.trim_matches(['[', ']'])),
        "the private key is in the log"
    );
    stop(&*node);
}

/// A node does not start on credentials that are not for it.
#[test]
fn credentials_of_another_product_do_not_start_a_node() {
    let vector = Vector::load("struct_cd_version_number_match");
    // The product of `identity` is 0x8001, the vector's 0x8000.
    let refused = block_on_within(
        RsMatterEngine::new().start(
            identity("other-product"),
            network(),
            vector.credentials(),
            NodeRole::Bridge {
                aggregator: EndpointId::new(1),
            },
            Arc::new(MemoryStorage::new()),
        ),
        TIMEOUT,
    );
    match refused {
        Err(Error::InvalidIdentity { reason }) => assert!(reason.contains("0x8001"), "{reason}"),
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("the node started"),
    }
}

const BASIC_INFORMATION: ClusterId = ClusterId::new(0x0028);

fn basic_information(
    controller: &dyn ControllerRunning,
    node: NodeId,
    attribute: u32,
) -> Result<Value, String> {
    let path = ConcreteAttributePath::new(
        EndpointId::new(0),
        BASIC_INFORMATION,
        AttributeId::new(attribute),
    );
    let mut read = block_on_within(controller.read(node, vec![path.into()]), TIMEOUT)
        .map_err(|error| error.to_string())?;
    assert_eq!(read.len(), 1, "{read:?}");
    match read.remove(0).outcome {
        AttributeOutcome::Value { value, .. } => Ok(value),
        AttributeOutcome::Status(status) => Err(format!("{status:?}")),
    }
}

/// What the product says about itself is read back over Matter; the values are the facade's.
#[test]
fn product_details_are_read_back_over_matter() {
    const NODE: NodeId = NodeId::new(0x35);
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, vec![test_root()]);
    let mut identity = identity("detailed");
    identity.serial_number = Some(String::from("SN-1"));
    identity.software_version = 1_002_004;
    identity.product = ProductDetails {
        hardware_version: Some(7),
        hardware_version_string: Some(String::from("rev C")),
        manufacturing_date: Some(String::from("20261227")),
        part_number: Some(String::from("PN-42")),
        product_url: Some(String::from("https://example.org/product")),
        product_label: Some(String::from("Hall bridge")),
    };
    let light = Light::attesting(identity, Attestation::Test);
    block_on_within(
        controller.commission(light.pairing_target(), NODE, AttestationPolicy::strict()),
        TIMEOUT,
    )
    .expect("the light is commissioned");

    let text = |text: &str| Ok(Value::Utf8(text.into()));
    // Matter sends a number in the fewest bytes that hold it.
    for (attribute, expected) in [
        (0x07, Ok(Value::U8(7))),
        (0x08, text("rev C")),
        (0x09, Ok(Value::U32(1_002_004))),
        (0x0B, text("20261227")),
        (0x0C, text("PN-42")),
        (0x0D, text("https://example.org/product")),
        (0x0E, text("Hall bridge")),
        (0x0F, text("SN-1")),
    ] {
        assert_eq!(
            basic_information(&*controller, NODE, attribute),
            expected,
            "attribute {attribute:#06x}"
        );
    }
    stop(&*node);
}

/// What the product does not say is not there: neither in the attribute list nor on a read.
#[test]
fn absent_product_details_are_not_reported() {
    const NODE: NodeId = NodeId::new(0x36);
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, vec![test_root()]);
    let light = Light::new();
    block_on_within(
        controller.commission(light.pairing_target(), NODE, AttestationPolicy::strict()),
        TIMEOUT,
    )
    .expect("the light is commissioned");

    let Ok(Value::List(listed)) = basic_information(&*controller, NODE, 0xFFFB) else {
        panic!("the attribute list is a list");
    };
    let listed: Vec<u64> = listed
        .iter()
        .map(|id| match id {
            Value::U8(id) => u64::from(*id),
            Value::U16(id) => u64::from(*id),
            Value::U32(id) => u64::from(*id),
            other => panic!("{other:?} is no attribute id"),
        })
        .collect();
    // Hardware and software version are mandatory, the unique id is always there.
    for present in [0x07, 0x08, 0x09, 0x0A, 0x12] {
        assert!(listed.contains(&present), "{present:#06x} in {listed:x?}");
    }
    for absent in 0x0B..=0x0F_u32 {
        assert!(
            !listed.contains(&u64::from(absent)),
            "{absent:#06x} in {listed:x?}"
        );
        assert!(basic_information(&*controller, NODE, absent).is_err());
    }
    stop(&*node);
}

/// A node that has only the verifier of the passcode is commissioned with the passcode, which
/// it never had.
#[test]
fn a_device_with_a_verifier_is_commissioned_with_the_passcode() {
    const NODE: NodeId = NodeId::new(0x37);
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, vec![test_root()]);
    let with_passcode = identity("verified");
    let mut with_verifier = with_passcode.clone();
    with_verifier.setup = default_passcode_verifier().into();
    let light = Light::attesting(with_verifier, Attestation::Test);

    let code = pairing_info_for(&with_passcode).expect("the code of the passcode");
    block_on_within(
        controller.commission(
            PairingTarget::Code(code.qr_text),
            NODE,
            AttestationPolicy::strict(),
        ),
        TIMEOUT,
    )
    .expect("the light is commissioned");
    assert!(light.commissioning_state().commissioned);
    stop(&*node);
}
