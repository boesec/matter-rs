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

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::contract::controller::{ControllerFixture, DeviceUnderControl};
use matter_rs_engine::{
    AttestationFindingKind as Kind, AttestationPolicy, AttestationTrust, CommissioningStep,
    ControllerEvent, ControllerRunning, Error, MemoryStorage, NodeId, Running,
};

use crate::contract_on_rsmatter::capture;
use crate::controller_on_rsmatter::{Fixture, Light};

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
