//! A part that carries a device type beside the one of its kind: a plug that measures the
//! electricity that flows through it, with the Electrical Sensor and its clusters on the
//! plug's own endpoint.
//!
//! The bridge serves what the part lists: the device type, the clusters as extra clusters,
//! their values and events as raw ones. It adds nothing, keeps every value as it was given
//! and writes nothing to its storage for a reading.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use matter_rs_bridge::ids::{
    bridged_device_basic_information as bdbi, device_type, electrical_energy_measurement as energy,
    electrical_power_measurement as power, identify, on_off, power_topology,
};
use matter_rs_bridge::{
    Attribute, Bridge, DeviceEvent, DeviceKey, DeviceKind, DeviceSpec, Error, InitialValues,
    Options,
};
use matter_rs_engine::testing::{FakeEngine, block_on};
use matter_rs_engine::{
    Attestation, AttributeId, ClusterDescription, ClusterId, DeviceType, EndpointDescription,
    EndpointId, EventId, MemoryStorage, NetworkConfig, NodeIdentity, ProductId, Secret, Storage,
    StorageError, Value, VendorId,
};

/// The first endpoint the bridge gives a device.
const PLUG: EndpointId = EndpointId::new(2);
/// The largest magnitude the measurement clusters allow: 2^62.
const LARGEST: i64 = 4_611_686_018_427_387_904;

fn identity() -> NodeIdentity {
    NodeIdentity {
        vendor_id: VendorId::new(0xFFF1),
        product_id: ProductId::new(0x8001),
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
    }
}

/// A storage that counts what is written to it.
#[derive(Default)]
struct Counting {
    inner: MemoryStorage,
    writes: AtomicUsize,
}

impl Storage for Counting {
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.load(key)
    }

    fn store(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.store(key, value)
    }

    fn remove(&self, key: &str) -> Result<(), StorageError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.remove(key)
    }
}

fn start() -> (FakeEngine, Bridge, Arc<Counting>) {
    let fake = FakeEngine::new();
    let storage = Arc::new(Counting::default());
    let bridge = block_on(Bridge::start_with(
        Box::new(fake.clone()),
        identity(),
        NetworkConfig::default(),
        Attestation::Test,
        Arc::clone(&storage) as Arc<dyn Storage>,
        Options::default(),
    ))
    .expect("the bridge starts");
    (fake, bridge, storage)
}

fn electrical_sensor() -> DeviceType {
    DeviceType {
        id: device_type::ELECTRICAL_SENSOR.0,
        revision: device_type::ELECTRICAL_SENSOR.1,
    }
}

fn cluster(
    id: ClusterId,
    revision: u16,
    feature_map: u32,
    attributes: &[AttributeId],
    events: &[EventId],
) -> ClusterDescription {
    ClusterDescription {
        id,
        revision,
        feature_map,
        attributes: attributes.to_vec(),
        accepted_commands: vec![],
        generated_commands: vec![],
        events: events.to_vec(),
        manage_writes: vec![],
    }
}

const VOLTAGE: AttributeId = AttributeId::new(0x0004);

/// One `MeasurementAccuracyStruct`, with 64-bit limits.
fn accuracy(measurement_type: u8) -> Value {
    Value::Struct(vec![
        (0, Value::U8(measurement_type)),
        (1, Value::Bool(true)),
        (2, Value::I64(-LARGEST)),
        (3, Value::I64(LARGEST)),
        (
            4,
            Value::List(vec![Value::Struct(vec![
                (0, Value::I64(-LARGEST)),
                (1, Value::I64(LARGEST)),
                (5, Value::U64(u64::MAX >> 2)),
            ])]),
        ),
    ])
}

/// An `EnergyMeasurementStruct`.
fn energy_of(milliwatt_hours: i64) -> Value {
    Value::Struct(vec![
        (0, Value::I64(milliwatt_hours)),
        (1, Value::U32(820_454_400)),
    ])
}

fn plain_plug(name: &str) -> (DeviceSpec, InitialValues) {
    (
        DeviceSpec::single(
            DeviceKey::new(name).unwrap(),
            name,
            DeviceKind::OnOffPlugInUnit,
        ),
        InitialValues::new().value(Attribute::OnOff, false),
    )
}

/// A plug with the Electrical Sensor: Power Topology (tree), the power measurement with a
/// voltage that is null and the energy measurement with what was imported.
fn measuring_plug(name: &str) -> (DeviceSpec, InitialValues) {
    let (mut spec, initial) = plain_plug(name);
    let part = &mut spec.parts[0];
    part.device_types.push(electrical_sensor());
    part.extra_clusters = vec![
        cluster(
            power_topology::CLUSTER,
            1,
            power_topology::FEATURE_TREE,
            &[],
            &[],
        ),
        cluster(
            power::CLUSTER,
            3,
            power::FEATURE_ALTERNATING_CURRENT,
            &[
                power::POWER_MODE,
                power::NUMBER_OF_MEASUREMENT_TYPES,
                power::ACCURACY,
                VOLTAGE,
                power::ACTIVE_POWER,
            ],
            &[],
        ),
        cluster(
            energy::CLUSTER,
            2,
            energy::FEATURE_IMPORTED | energy::FEATURE_CUMULATIVE,
            &[energy::ACCURACY, energy::CUMULATIVE_ENERGY_IMPORTED],
            &[energy::CUMULATIVE_ENERGY_MEASURED],
        ),
    ];
    let raw = |cluster, attribute| Attribute::Raw(cluster, attribute);
    let initial = initial
        .value(raw(power::CLUSTER, power::POWER_MODE), Value::U8(2))
        .value(
            raw(power::CLUSTER, power::NUMBER_OF_MEASUREMENT_TYPES),
            Value::U8(2),
        )
        .value(
            raw(power::CLUSTER, power::ACCURACY),
            Value::List(vec![accuracy(5), accuracy(1)]),
        )
        .value(raw(power::CLUSTER, VOLTAGE), Value::Null)
        .value(
            raw(power::CLUSTER, power::ACTIVE_POWER),
            Value::I64(LARGEST),
        )
        .value(raw(energy::CLUSTER, energy::ACCURACY), accuracy(14))
        .value(
            raw(energy::CLUSTER, energy::CUMULATIVE_ENERGY_IMPORTED),
            energy_of(LARGEST),
        );
    (spec, initial)
}

fn described(fake: &FakeEngine, endpoint: EndpointId) -> EndpointDescription {
    fake.endpoints()
        .into_iter()
        .find(|description| description.id == endpoint)
        .expect("the endpoint is described")
}

fn cluster_ids(description: &EndpointDescription) -> Vec<ClusterId> {
    description
        .clusters
        .iter()
        .map(|cluster| cluster.id)
        .collect()
}

/// A plug that lists no further device type is described exactly as the kind alone
/// describes it: the device types, the clusters and their order, every value.
#[test]
fn a_plug_without_a_further_device_type_is_described_as_its_kind_alone() {
    let (fake, bridge, _) = start();
    let (spec, initial) = plain_plug("plug");
    assert!(spec.parts[0].device_types.is_empty());
    block_on(bridge.add_device(spec, initial)).unwrap();
    let plug = described(&fake, PLUG);
    assert_eq!(
        plug.device_types,
        vec![
            DeviceKind::OnOffPlugInUnit.device_type(),
            DeviceType {
                id: device_type::BRIDGED_NODE.0,
                revision: device_type::BRIDGED_NODE.1,
            },
        ]
    );
    assert_eq!(
        cluster_ids(&plug),
        vec![identify::CLUSTER, on_off::CLUSTER, bdbi::CLUSTER]
    );

    // And a plug that measures differs from it in the sensor alone: without the further
    // device type and the extra clusters, its description is the same, value for value.
    let (measuring_fake, measuring_bridge, _) = start();
    let (spec, initial) = measuring_plug("plug");
    block_on(measuring_bridge.add_device(spec, initial)).unwrap();
    let mut measuring = described(&measuring_fake, PLUG);
    let sensor = [power_topology::CLUSTER, power::CLUSTER, energy::CLUSTER];
    measuring
        .device_types
        .retain(|listed| *listed != electrical_sensor());
    measuring
        .clusters
        .retain(|cluster| !sensor.contains(&cluster.id));
    let values_of = |description: &EndpointDescription| {
        let mut values: Vec<(ClusterId, AttributeId, Option<Value>)> = description
            .clusters
            .iter()
            .flat_map(|cluster| cluster.attributes.iter().map(|id| (cluster.id, *id)))
            .map(|(cluster, id)| (cluster, id, None))
            .collect();
        values.sort_by_key(|(cluster, id, _)| (*cluster, *id));
        values
    };
    assert_eq!(measuring.device_types, plug.device_types);
    assert_eq!(measuring.clusters, plug.clusters);
    assert_eq!(measuring.parent, plug.parent);
    assert_eq!(measuring.tags, plug.tags);
    assert_eq!(measuring.groups, plug.groups);
    assert_eq!(values_of(&measuring), values_of(&plug));
    for (cluster, attribute, _) in values_of(&plug) {
        assert_eq!(
            measuring_fake.read(PLUG, cluster, attribute),
            fake.read(PLUG, cluster, attribute),
            "{cluster} {attribute}"
        );
    }
}

/// The sensor is on the endpoint of the plug: one endpoint, the device type after the
/// plug's, the clusters as they were listed, every value as it was given.
#[test]
fn a_measuring_plug_carries_the_sensor_on_its_own_endpoint() {
    let (fake, bridge, _) = start();
    let (spec, initial) = measuring_plug("plug");
    let listed = spec.parts[0].extra_clusters.clone();
    let handle = block_on(bridge.add_device(spec, initial)).unwrap();

    // No endpoint more than a plain plug has.
    assert_eq!(handle.endpoints().unwrap().len(), 1);
    let plug = described(&fake, PLUG);
    assert_eq!(
        plug.device_types,
        vec![
            DeviceKind::OnOffPlugInUnit.device_type(),
            electrical_sensor(),
            DeviceType {
                id: device_type::BRIDGED_NODE.0,
                revision: device_type::BRIDGED_NODE.1,
            },
        ]
    );
    assert_eq!(
        cluster_ids(&plug),
        vec![
            identify::CLUSTER,
            on_off::CLUSTER,
            power_topology::CLUSTER,
            power::CLUSTER,
            energy::CLUSTER,
            bdbi::CLUSTER,
        ]
    );
    for cluster in &listed {
        assert_eq!(plug.cluster(cluster.id), Some(cluster));
    }

    // Nothing is narrowed, widened or filled in: 64 bits stay 64 bits, null stays null.
    let read = |cluster, attribute| fake.read(PLUG, cluster, attribute);
    assert_eq!(
        read(power::CLUSTER, power::ACTIVE_POWER),
        Some(Value::I64(LARGEST))
    );
    assert_eq!(read(power::CLUSTER, VOLTAGE), Some(Value::Null));
    assert_eq!(
        read(power::CLUSTER, power::ACCURACY),
        Some(Value::List(vec![accuracy(5), accuracy(1)]))
    );
    assert_eq!(read(energy::CLUSTER, energy::ACCURACY), Some(accuracy(14)));
    assert_eq!(
        read(energy::CLUSTER, energy::CUMULATIVE_ENERGY_IMPORTED),
        Some(energy_of(LARGEST))
    );
}

/// A reading that changes is one value set on the engine. It is neither remembered nor
/// persisted: the storage is not written, however often the device reports.
#[test]
fn readings_are_set_without_a_write_to_the_storage() {
    let (fake, bridge, storage) = start();
    let (spec, initial) = measuring_plug("plug");
    let handle = block_on(bridge.add_device(spec, initial)).unwrap();
    let written = storage.writes.load(Ordering::SeqCst);
    let told = fake.attribute_log().len();

    let active_power = Attribute::Raw(power::CLUSTER, power::ACTIVE_POWER);
    let imported = Attribute::Raw(energy::CLUSTER, energy::CUMULATIVE_ENERGY_IMPORTED);
    for reading in 0..500_i64 {
        block_on(handle.set(0, active_power, Value::I64(-LARGEST + reading))).unwrap();
        block_on(handle.set(0, imported, energy_of(reading))).unwrap();
    }
    block_on(handle.set(0, active_power, Value::Null)).unwrap();

    assert_eq!(storage.writes.load(Ordering::SeqCst), written);
    // One value per report, and nothing beside it.
    assert_eq!(fake.attribute_log().len() - told, 1001);
    assert_eq!(
        fake.read(PLUG, power::CLUSTER, power::ACTIVE_POWER),
        Some(Value::Null)
    );
    assert_eq!(
        fake.read(PLUG, energy::CLUSTER, energy::CUMULATIVE_ENERGY_IMPORTED),
        Some(energy_of(499))
    );
    assert_eq!(handle.value(0, imported), Some(energy_of(499)));

    // The stop writes what the bridge remembers; a reading is none of it.
    block_on(bridge.stop()).unwrap();
    assert_eq!(storage.writes.load(Ordering::SeqCst), written);
}

/// The event of the energy measurement carries a structure in a structure; it is emitted
/// as it was given. An event the cluster does not list is refused.
#[test]
fn the_energy_event_is_emitted_with_its_structure() {
    let (fake, bridge, _) = start();
    let (spec, initial) = measuring_plug("plug");
    let handle = block_on(bridge.add_device(spec, initial)).unwrap();
    let before = fake.event_log().len();

    let payload = Value::Struct(vec![(0, energy_of(LARGEST))]);
    block_on(handle.emit(
        0,
        DeviceEvent::Raw {
            cluster: energy::CLUSTER,
            event: energy::CUMULATIVE_ENERGY_MEASURED,
            payload: payload.clone(),
        },
    ))
    .unwrap();
    let log = fake.event_log();
    assert_eq!(log.len(), before + 1);
    let emitted = log.last().unwrap();
    assert_eq!(emitted.endpoint, PLUG);
    assert_eq!(emitted.cluster, energy::CLUSTER);
    assert_eq!(emitted.event, energy::CUMULATIVE_ENERGY_MEASURED);
    assert_eq!(emitted.payload, payload);

    // The plug has no periodic energy: its cluster does not list that event.
    let refused = block_on(handle.emit(
        0,
        DeviceEvent::Raw {
            cluster: energy::CLUSTER,
            event: energy::PERIODIC_ENERGY_MEASURED,
            payload,
        },
    ));
    assert!(matches!(refused, Err(Error::UnsupportedEvent { .. })));
    assert_eq!(fake.event_log().len(), before + 1);
}

/// A device that comes back under its key with the sensor, or without it, keeps its
/// endpoint: what a firmware update of the device changes is served in place.
#[test]
fn the_sensor_comes_and_goes_on_the_same_endpoint() {
    let (fake, bridge, _) = start();
    let (spec, initial) = plain_plug("plug");
    let key = spec.key.clone();
    block_on(bridge.add_device(spec, initial)).unwrap();
    assert_eq!(described(&fake, PLUG).device_types.len(), 2);

    block_on(bridge.remove_device(&key)).unwrap();
    let (spec, initial) = measuring_plug("plug");
    let handle = block_on(bridge.add_device(spec, initial)).unwrap();
    assert_eq!(handle.endpoints().unwrap()[0].endpoint, PLUG);
    assert!(
        described(&fake, PLUG)
            .device_types
            .contains(&electrical_sensor())
    );

    block_on(bridge.remove_device(&key)).unwrap();
    let (spec, initial) = plain_plug("plug");
    let handle = block_on(bridge.add_device(spec, initial)).unwrap();
    assert_eq!(handle.endpoints().unwrap()[0].endpoint, PLUG);
    let plug = described(&fake, PLUG);
    assert!(!plug.device_types.contains(&electrical_sensor()));
    assert_eq!(
        cluster_ids(&plug),
        vec![identify::CLUSTER, on_off::CLUSTER, bdbi::CLUSTER]
    );
    assert_eq!(fake.read(PLUG, power::CLUSTER, power::ACTIVE_POWER), None);
}

/// The device type of the kind and the Bridged Node are the bridge's to give; a device
/// type is listed once.
#[test]
fn a_further_device_type_the_bridge_gives_itself_is_refused() {
    let (_, bridge, _) = start();
    let refused = |device_types: Vec<DeviceType>, why: &str| {
        let (mut spec, initial) = plain_plug("plug");
        spec.parts[0].device_types = device_types;
        match block_on(bridge.add_device(spec, initial)) {
            Err(Error::InvalidSpec { reason, .. }) => {
                assert!(reason.contains(why), "{reason}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    };
    refused(
        vec![DeviceKind::OnOffPlugInUnit.device_type()],
        "gives it to the endpoint itself",
    );
    refused(
        vec![DeviceType {
            id: device_type::BRIDGED_NODE.0,
            revision: device_type::BRIDGED_NODE.1,
        }],
        "gives it to the endpoint itself",
    );
    refused(vec![electrical_sensor(), electrical_sensor()], "twice");
    // Nothing of the refused devices is left.
    assert!(bridge.device(&DeviceKey::new("plug").unwrap()).is_none());
}
