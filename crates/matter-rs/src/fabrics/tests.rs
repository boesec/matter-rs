#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::Arc;

use matter_rs_engine::testing::FakeEngine;
use matter_rs_engine::{FabricIndex, FabricInfo, MemoryStorage, Storage, VendorId, Window};

use super::{
    CONTROLLER_FABRIC_KEY, Confirmation, Entry, NodeFabrics, RefusalKind, Route, parse_fabric_id,
    stored_controller_fabric, vendor_name,
};
use crate::commissioning::tests::bridge;

#[cfg(feature = "role-controller")]
#[allow(dead_code)] // The integration tests use all of it.
#[path = "../../tests/common/ecosystem.rs"]
mod ecosystem;

/// A fresh directory for one test, removed when the value is dropped. For the tests of the files,
/// which only Unix has.
#[cfg(unix)]
pub(crate) struct Scratch(PathBuf);

#[cfg(unix)]
impl Scratch {
    pub(crate) fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("matter-rs-fabrics-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create the scratch directory");
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(unix)]
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const GOOGLE: Confirmation = Confirmation {
    vendor_id: 0x6006,
    fabric_id: 0x11AA,
};
const OTHER: Confirmation = Confirmation {
    vendor_id: 0xFFF1,
    fabric_id: 0xB,
};

fn add(fake: &FakeEngine, index: u8, ids: Confirmation, label: &str) {
    fake.add_fabric(FabricInfo {
        index: FabricIndex::new(index),
        vendor_id: VendorId::new(ids.vendor_id),
        fabric_id: ids.fabric_id,
        node_id: 5,
        label: label.into(),
    })
    .unwrap();
}

fn fabrics(storage: &Arc<MemoryStorage>) -> NodeFabrics {
    NodeFabrics::new(
        Arc::<MemoryStorage>::clone(storage),
        #[cfg(feature = "role-controller")]
        None,
    )
}

fn entry(index: u8, ids: Confirmation, label: &str, ours: Option<bool>) -> Entry {
    Entry {
        fabric_index: Some(index),
        vendor_id: ids.vendor_id,
        fabric_id: ids.fabric_id,
        label: label.into(),
        ours,
    }
}

#[tokio::test]
async fn the_list_has_every_fabric_and_a_removal_takes_the_confirmed_one() {
    let fake = FakeEngine::new();
    let bridge = bridge(&fake).await;
    let fabrics = fabrics(&Arc::new(MemoryStorage::new()));
    assert_eq!(fabrics.list(&bridge).await, Ok(Vec::new()));

    add(&fake, 1, GOOGLE, "");
    add(&fake, 3, OTHER, "Flat");
    let google = entry(1, GOOGLE, "", Some(false));
    let other = entry(3, OTHER, "Flat", Some(false));
    assert_eq!(
        fabrics.list(&bridge).await,
        Ok(vec![google.clone(), other.clone()])
    );

    assert_eq!(
        fabrics.remove(&bridge, 1, Some(GOOGLE), Route::Cli).await,
        Ok(google)
    );
    assert_eq!(fabrics.list(&bridge).await, Ok(vec![other.clone()]));
    let state = || async { bridge.commissioning_state().await.unwrap() };
    assert_eq!(state().await.window, None);
    // After the last one the bridge can be paired with again.
    assert_eq!(
        fabrics.remove(&bridge, 3, Some(OTHER), Route::Cli).await,
        Ok(other)
    );
    assert!(!state().await.commissioned);
    assert_eq!(state().await.window, Some(Window::Basic));
    bridge.stop().await.unwrap();
    // A node that does not run has no list, which is not an empty one.
    let refusal = fabrics.list(&bridge).await.unwrap_err();
    assert_eq!(refusal.kind, RefusalKind::Unavailable);
}

#[tokio::test]
async fn each_refusal_has_its_own_reason_and_removes_nothing() {
    let fake = FakeEngine::new();
    let bridge = bridge(&fake).await;
    let fabrics = fabrics(&Arc::new(MemoryStorage::new()));
    add(&fake, 1, GOOGLE, "");
    add(&fake, 3, OTHER, "Flat");
    let before = fabrics.list(&bridge).await;

    let half_right = |vendor_id, fabric_id| {
        Some(Confirmation {
            vendor_id,
            fabric_id,
        })
    };
    for (index, confirmation, kind) in [
        (1, None, RefusalKind::NotConfirmed),
        (9, None, RefusalKind::NotConfirmed),
        (9, Some(GOOGLE), RefusalKind::Unknown),
        (0, Some(GOOGLE), RefusalKind::Unknown),
        (1, Some(OTHER), RefusalKind::Changed),
        (1, half_right(0x6006, 0xB), RefusalKind::Changed),
        (1, half_right(0xFFF1, 0x11AA), RefusalKind::Changed),
    ] {
        let refusal = fabrics
            .remove(&bridge, index, confirmation, Route::Cli)
            .await
            .unwrap_err();
        assert_eq!(refusal.kind, kind, "{index} {confirmation:?}");
    }
    assert_eq!(fabrics.list(&bridge).await, before);
    bridge.stop().await.unwrap();
}

/// The engine hides the controller's fabric. Should it ever list it, the service still knows
/// it, by the fabric id and by nothing else.
#[tokio::test]
async fn the_controllers_own_fabric_is_marked_and_never_removed() {
    let fake = FakeEngine::new();
    let bridge = bridge(&fake).await;
    let storage = Arc::new(MemoryStorage::new());
    storage
        .store(CONTROLLER_FABRIC_KEY, b"000000000000000B")
        .unwrap();
    let fabrics = fabrics(&storage);
    add(&fake, 1, GOOGLE, "matter-rs");
    add(&fake, 3, OTHER, "Flat");
    assert_eq!(
        fabrics.list(&bridge).await,
        Ok(vec![
            entry(1, GOOGLE, "matter-rs", Some(false)),
            entry(3, OTHER, "Flat", Some(true)),
        ])
    );
    for (index, confirmation) in [(3, OTHER), (3, GOOGLE), (1, OTHER), (9, OTHER)] {
        let refusal = fabrics
            .remove(&bridge, index, Some(confirmation), Route::Cli)
            .await
            .unwrap_err();
        assert_eq!(refusal.kind, RefusalKind::Own, "{index} {confirmation:?}");
    }
    assert_eq!(fabrics.list(&bridge).await.unwrap().len(), 2);
    bridge.stop().await.unwrap();
}

#[tokio::test]
async fn nothing_is_removed_while_the_own_fabric_cannot_be_told() {
    let fake = FakeEngine::new();
    let bridge = bridge(&fake).await;
    let storage = Arc::new(MemoryStorage::new());
    storage.store(CONTROLLER_FABRIC_KEY, b"garbage").unwrap();
    let fabrics = fabrics(&storage);
    add(&fake, 1, GOOGLE, "");
    assert_eq!(
        fabrics.list(&bridge).await,
        Ok(vec![entry(1, GOOGLE, "", None)])
    );
    let refusal = fabrics
        .remove(&bridge, 1, Some(GOOGLE), Route::Cli)
        .await
        .unwrap_err();
    assert_eq!(refusal.kind, RefusalKind::Unavailable);
    assert_eq!(fabrics.list(&bridge).await.unwrap().len(), 1);
    bridge.stop().await.unwrap();
}

#[test]
fn a_corrupt_fabric_id_is_an_error_and_a_missing_one_is_none() {
    let storage = MemoryStorage::new();
    assert_eq!(stored_controller_fabric(&storage), Ok(None));
    for bytes in [
        &b""[..],
        b"B",
        b"0000000000000000",
        b"+00000000000000B",
        b"\xff",
    ] {
        storage.store(CONTROLLER_FABRIC_KEY, bytes).unwrap();
        let result = stored_controller_fabric(&storage);
        // A sign counts as a character of the 16 and is no digit.
        assert!(result.is_err(), "{bytes:?} {result:?}");
    }
    storage
        .store(CONTROLLER_FABRIC_KEY, b"FFF100000000000B")
        .unwrap();
    assert_eq!(
        stored_controller_fabric(&storage),
        Ok(Some(0xFFF1_0000_0000_000B))
    );
}

#[test]
fn only_vendors_known_for_certain_have_a_name() {
    let named: Vec<u16> = (0..=u16::MAX)
        .filter(|id| vendor_name(*id).is_some())
        .collect();
    assert_eq!(named, [0x1217, 0x1349, 0x134B, 0x1384, 0x6006]);
    assert_eq!(vendor_name(0x1217), Some("Amazon"));
    assert_eq!(vendor_name(0x6006), Some("Google"));
    assert_eq!(vendor_name(0x1349), Some("Apple Home"));
    assert_eq!(vendor_name(0x134B), Some("Home Assistant"));
    assert_eq!(vendor_name(0x1384), Some("Apple Keychain"));
}

#[test]
fn a_fabric_id_is_read_from_its_hexadecimal_digits_only() {
    for (text, id) in [("b", 0xB), ("0x0B", 0xB), ("FFFFFFFFFFFFFFFF", u64::MAX)] {
        assert_eq!(parse_fabric_id(text), Some(id));
    }
    for text in ["", "0x", "+1", " 1", "g", "11112222333344445"] {
        assert_eq!(parse_fabric_id(text), None, "{text:?}");
    }
}

/// On the real engine: two ecosystems, paired with the bridge over the network of this machine.
#[cfg(feature = "role-controller")]
mod real {
    use std::sync::Arc;
    use std::time::Duration;

    use matter_rs_bridge::{Bridge, Options};
    use matter_rs_engine::contract::block_on_within;
    use matter_rs_engine::{
        Attestation, AttributeId, ClusterId, ConcreteAttributePath, EndpointId, MemoryStorage,
        NetworkConfig, NodeIdentity, ProductId, Secret, Value, VendorId, Window,
    };
    use matter_rs_engine_rsmatter::RsMatterEngine;

    use super::super::{Confirmation, Entry, RefusalKind, Route};
    use super::ecosystem::{Ecosystem, Named, STEP, interface};
    use super::fabrics;

    /// `NodeLabel` of the Basic Information cluster.
    const NODE_LABEL: ConcreteAttributePath = ConcreteAttributePath::new(
        EndpointId::new(0),
        ClusterId::new(0x0028),
        AttributeId::new(0x0005),
    );
    /// `CommissionedFabrics` of the Operational Credentials cluster: how many fabrics there are.
    const COMMISSIONED_FABRICS: ConcreteAttributePath = ConcreteAttributePath::new(
        EndpointId::new(0),
        ClusterId::new(0x003E),
        AttributeId::new(0x0003),
    );

    async fn start(storage: Arc<MemoryStorage>) -> Bridge {
        Bridge::start_with(
            Box::new(RsMatterEngine::new()),
            NodeIdentity {
                vendor_id: VendorId::new(0xFFF1),
                product_id: ProductId::new(0x8001),
                vendor_name: "matter-rs".into(),
                product_name: "Bridge".into(),
                node_label: "Bridge".into(),
                serial_number: None,
                product: Default::default(),
                software_version: 1,
                software_version_string: "0.0.0".into(),
                unique_id: format!("fabrics-{}", std::process::id()),
                setup: Secret::new(73_914_826).into(),
                discriminator: 0x0E00
                    + u16::try_from(std::process::id() % 0x100).expect("below 256"),
            },
            NetworkConfig {
                interface: interface(),
                port: 0,
                ..NetworkConfig::default()
            },
            Attestation::Test,
            storage,
            Options::default(),
        )
        .await
        .expect("the bridge starts")
    }

    fn pair(bridge: &Bridge, ecosystem: &Ecosystem) {
        let info = block_on_within(bridge.pairing_info(), STEP).expect("the pairing code");
        ecosystem.commission(info.qr_text);
    }

    fn ids_of(entry: &Entry) -> Confirmation {
        Confirmation {
            vendor_id: entry.vendor_id,
            fabric_id: entry.fabric_id,
        }
    }

    #[test]
    fn a_removal_leaves_the_other_ecosystem_its_fabric_and_its_subscription() {
        let storage = Arc::new(MemoryStorage::new());
        let bridge = block_on_within(start(Arc::clone(&storage)), STEP);
        let fabrics = fabrics(&storage);
        let list = || block_on_within(fabrics.list(&bridge), STEP).expect("the list");
        let window = || {
            block_on_within(bridge.commissioning_state(), STEP)
                .expect("the state")
                .window
        };

        let leaving = Ecosystem::start(Named {
            vendor_id: 0x6006,
            fabric_id: 0x11AA,
            label: "first",
            discriminator: 0x0D02,
        });
        let staying = Ecosystem::start(Named {
            vendor_id: 0xFFF1,
            fabric_id: 0x22BB,
            label: "second",
            discriminator: 0x0D03,
        });
        pair(&bridge, &leaving);
        // The window closes once the commissioning is complete.
        let deadline = std::time::Instant::now() + STEP;
        while window().is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "the window stays open"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        block_on_within(
            bridge.open_commissioning_window(Window::Basic, Duration::from_secs(300)),
            STEP,
        )
        .expect("a window for the second ecosystem");
        pair(&bridge, &staying);

        let both = list();
        let ids: Vec<_> = both.iter().map(|e| (e.vendor_id, e.fabric_id)).collect();
        assert_eq!(ids, [(0x6006, 0x11AA), (0xFFF1, 0x22BB)]);
        assert!(both.iter().all(|entry| entry.ours == Some(false)));
        let index = both[0].fabric_index.expect("an index");

        leaving.subscribe(&[NODE_LABEL]);
        leaving.reported_until(NODE_LABEL);
        staying.subscribe(&[NODE_LABEL, COMMISSIONED_FABRICS]);
        staying.reported_until(COMMISSIONED_FABRICS);

        // The other one's ids: refused, and both are still there.
        let refusal = block_on_within(
            fabrics.remove(&bridge, index, Some(ids_of(&both[1])), Route::Cli),
            STEP,
        )
        .unwrap_err();
        assert_eq!(refusal.kind, RefusalKind::Changed);
        assert_eq!(list(), both);

        let removed = block_on_within(
            fabrics.remove(&bridge, index, Some(ids_of(&both[0])), Route::Cli),
            STEP,
        )
        .expect("the bridge leaves the fabric");
        assert_eq!(removed, both[0]);
        assert_eq!(list(), both[1..]);

        // The subscription from before the removal goes on: it reports the removal itself, and
        // a change after it. `reported_until` fails when a subscription is lost.
        let reported = staying.reported_until(COMMISSIONED_FABRICS);
        assert_eq!(
            reported.last().map(|(_, value)| value),
            Some(&Value::U8(1)),
            "{reported:?}"
        );
        staying.write(NODE_LABEL, Value::Utf8("Renamed".into()));
        assert_eq!(
            staying.reported_until(NODE_LABEL),
            [(NODE_LABEL, Value::Utf8("Renamed".into()))]
        );

        // The last one: the node is in no fabric and takes a new one without being asked.
        let index = both[1].fabric_index.expect("an index");
        block_on_within(
            fabrics.remove(&bridge, index, Some(ids_of(&both[1])), Route::Cli),
            STEP,
        )
        .expect("the bridge leaves the last fabric");
        assert_eq!(list(), []);
        assert_eq!(window(), Some(Window::Basic));

        leaving.stop();
        staying.stop();
        block_on_within(bridge.stop(), STEP).expect("the bridge stops");
    }
}
