//! What a node on a host with a network says about its network, as a client reads it.
//!
//! A node whose host is on a network is a node on Ethernet: one fixed network that cannot
//! be changed, no command of Network Commissioning, the Ethernet diagnostics. These tests
//! pin that, attribute by attribute, so that nothing that is added for hosts without a
//! network changes what such a node is.

use std::sync::Arc;

use matter_rs_engine::contract::block_on_within;
use matter_rs_engine::{
    AttributeId, ClusterId, ConcreteAttributePath, ControllerRunning, EndpointId, MemoryStorage,
    NodeId, PairingTarget,
};

use crate::controller_on_rsmatter::{COMMISSION_TIMEOUT, Fixture, Light, accepting, started, stop};

const ROOT: EndpointId = EndpointId::new(0);
const DESCRIPTOR: ClusterId = ClusterId::new(0x001D);
const NETWORK_COMMISSIONING: ClusterId = ClusterId::new(0x0031);

/// What a client reads for the attributes `attributes` of `cluster` on the root endpoint,
/// one line for each.
pub(crate) fn root_attributes(
    controller: &dyn ControllerRunning,
    node: NodeId,
    cluster: ClusterId,
    attributes: &[u32],
) -> Vec<String> {
    let paths = attributes
        .iter()
        .map(|attribute| {
            ConcreteAttributePath::new(ROOT, cluster, AttributeId::new(*attribute)).into()
        })
        .collect();
    let reports = block_on_within(controller.read(node, paths), COMMISSION_TIMEOUT)
        .expect("the node answers");
    attributes
        .iter()
        .map(|attribute| {
            let report = reports
                .iter()
                .find(|report| report.path.attribute == AttributeId::new(*attribute));
            match report.map(|report| report.value()) {
                Some(Some(value)) => format!("{attribute:#06x} = {value:?}"),
                Some(None) => format!("{attribute:#06x} = a status"),
                None => format!("{attribute:#06x} is not reported"),
            }
        })
        .collect()
}

/// Every attribute of Network Commissioning a node could have.
pub(crate) const NETWORK_ATTRIBUTES: &[u32] = &[
    0x0000, 0x0001, 0x0002, 0x0003, 0x0004, 0x0005, 0x0006, 0x0007, 0x0008, 0x0009, 0x000A, 0xFFF8,
    0xFFF9, 0xFFFB, 0xFFFC, 0xFFFD,
];

/// Network Commissioning of a node on Ethernet, as a client reads [`NETWORK_ATTRIBUTES`]:
/// one network, `eth`, connected; the interface enabled; the last operation a success on
/// `eth`; no scan and no connect times, no Wi-Fi bands, no Thread attributes; no commands;
/// the feature "Ethernet network interface"; revision 2.
pub(crate) const ON_ETHERNET: &[&str] = &[
    "0x0000 = U8(1)",
    "0x0001 = List([Struct([(0, Octets([101, 116, 104])), (1, Bool(true))])])",
    "0x0002 = a status",
    "0x0003 = a status",
    "0x0004 = Bool(true)",
    "0x0005 = U8(0)",
    "0x0006 = Octets([101, 116, 104])",
    "0x0007 = Null",
    "0x0008 = a status",
    "0x0009 = a status",
    "0x000a = a status",
    "0xfff8 = List([])",
    "0xfff9 = List([])",
    "0xfffb = List([U8(0), U8(1), U8(4), U8(5), U8(6), U8(7), U16(65528), U16(65529), \
     U16(65531), U16(65532), U16(65533)])",
    "0xfffc = U8(4)",
    "0xfffd = U8(2)",
];

/// The clusters of the root endpoint of a node on Ethernet, as a client reads the server
/// list of its Descriptor: Network Commissioning (49) and the Ethernet diagnostics (55) at
/// the end.
pub(crate) const ROOT_ON_ETHERNET: &[&str] = &[
    "0x0001 = List([U8(29), U8(31), U8(40), U8(48), U8(51), U8(52), U8(56), U8(60), U8(62), \
     U8(63), U8(49), U8(55)])",
];

/// A node whose host has a network, as it always was: Ethernet, with the one network
/// `eth` that is connected, no scan, no credentials, no command.
#[test]
fn a_node_on_a_network_is_a_node_on_ethernet() {
    const NODE: NodeId = NodeId::new(0x71);
    let fixture = Fixture::new();
    let (node, controller) = started(&fixture, Arc::new(MemoryStorage::new()));
    let light = Light::new();
    block_on_within(
        controller.commission(PairingTarget::Code(light.qr_text()), NODE, accepting()),
        COMMISSION_TIMEOUT,
    )
    .expect("the light is commissioned");

    let network = root_attributes(
        &*controller,
        NODE,
        NETWORK_COMMISSIONING,
        NETWORK_ATTRIBUTES,
    );
    assert_eq!(
        network, ON_ETHERNET,
        "Network Commissioning of a node on Ethernet"
    );
    let servers = root_attributes(&*controller, NODE, DESCRIPTOR, &[0x0001]);
    assert_eq!(
        servers, ROOT_ON_ETHERNET,
        "the clusters of the root endpoint"
    );
    stop(&*node);
}
