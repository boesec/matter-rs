//! Devices a controller commissioned, for the tests of the mirror: one sample per kind,
//! described from a device structure as the host describes it, and a host that remembers
//! what it is asked for.
//!
//! The ids are written out as the Matter 1.6 data model has them
//! (<https://github.com/project-chip/connectedhomeip>, `data_model/1.6`).

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use matter_rs_adapter_api::controlled::{
    ControlRequest, ControlledDevice, ControlledHost, SetError, reverse,
};
use matter_rs_bridge::{Attribute, DeviceKind};
use matter_rs_controller::NodeStructure;
use matter_rs_controller::registry::{ClusterStructure, EndpointStructure};
use matter_rs_engine::{
    AttributeId, BoxFuture, ClusterId, DeviceType, DeviceTypeId, EndpointId, NodeId, Value,
};

/// The values of a controlled device as the hub takes them.
pub type Values = BTreeMap<(EndpointId, Attribute), Value>;

/// A cluster of a sample: id, feature map, attributes.
type Cluster = (u32, u32, &'static [u32]);

const ON_OFF: Cluster = (0x0006, 0, &[0x0000]);
const LEVEL: Cluster = (0x0008, 0, &[0x0000]);

/// The device type of a kind and its clusters.
fn shape(kind: DeviceKind) -> (u32, Vec<Cluster>) {
    match kind {
        DeviceKind::OnOffLight => (0x0100, vec![ON_OFF]),
        DeviceKind::OnOffPlugInUnit => (0x010A, vec![ON_OFF]),
        DeviceKind::DimmableLight => (0x0101, vec![ON_OFF, LEVEL]),
        DeviceKind::ColorTemperatureLight => (
            0x010C,
            vec![ON_OFF, LEVEL, (0x0300, 0x10, &[0x0007, 0x0008])],
        ),
        DeviceKind::ExtendedColorLight => (
            0x010D,
            vec![
                ON_OFF,
                LEVEL,
                (0x0300, 0x19, &[0x0000, 0x0001, 0x0003, 0x0004, 0x0007]),
            ],
        ),
        DeviceKind::ContactSensor => (0x0015, vec![(0x0045, 0, &[0x0000])]),
        DeviceKind::TemperatureSensor => (0x0302, vec![(0x0402, 0, &[0x0000, 0x0001, 0x0002])]),
        DeviceKind::HumiditySensor => (0x0307, vec![(0x0405, 0, &[0x0000, 0x0001, 0x0002])]),
        DeviceKind::PressureSensor => (0x0305, vec![(0x0403, 0, &[0x0000, 0x0001, 0x0002])]),
        DeviceKind::LightSensor => (0x0106, vec![(0x0400, 0, &[0x0000, 0x0001, 0x0002])]),
        DeviceKind::OccupancySensor => (0x0107, vec![(0x0406, 0, &[0x0000, 0x0001, 0x0002])]),
        // Momentary, release, long press, multi press.
        DeviceKind::GenericSwitch => (0x000F, vec![(0x003B, 0b1_1110, &[0x0000, 0x0001, 0x0002])]),
        // Lift and tilt, both position aware, with the operational status.
        DeviceKind::WindowCovering => (
            0x0202,
            vec![(
                0x0102,
                0b1_0111,
                &[0x0000, 0x000A, 0x000B, 0x000C, 0x000E, 0x000F],
            )],
        ),
        // Heating, cooling and the automatic mode, with what it does right now.
        DeviceKind::Thermostat => (
            0x0301,
            vec![(
                0x0201,
                0b10_0011,
                &[0x0000, 0x0011, 0x0012, 0x001B, 0x001C, 0x0029],
            )],
        ),
        other => panic!("no sample for {other:?}"),
    }
}

fn endpoint(kind: DeviceKind) -> EndpointStructure {
    let (device_type, clusters) = shape(kind);
    EndpointStructure {
        device_types: vec![DeviceType {
            id: DeviceTypeId::new(device_type),
            revision: 1,
        }],
        clusters: clusters
            .into_iter()
            .map(|(id, features, attributes)| {
                (
                    ClusterId::new(id),
                    ClusterStructure {
                        attributes: attributes.iter().map(|id| AttributeId::new(*id)).collect(),
                        feature_map: Some(features),
                        revision: Some(1),
                        ..ClusterStructure::default()
                    },
                )
            })
            .collect(),
        ..EndpointStructure::default()
    }
}

/// A device with one part per kind, on the endpoints 1, 2, ... in the order of `kinds`,
/// mirrored and controllable.
pub fn device(node: u64, name: &str, topic: &str, kinds: &[DeviceKind]) -> ControlledDevice {
    let structure = NodeStructure {
        endpoints: kinds
            .iter()
            .zip(1u16..)
            .map(|(kind, number)| (EndpointId::new(number), endpoint(*kind)))
            .collect(),
    };
    let (parts, not_exposed) = reverse::describe(&structure, |_, _, _| None);
    assert_eq!(parts.len(), kinds.len(), "{not_exposed:?}");
    ControlledDevice {
        node: NodeId::new(node),
        name: name.into(),
        topic: topic.into(),
        mirrored: true,
        set_allowed: true,
        parts,
        not_exposed,
    }
}

/// The values of a device from `(endpoint, attribute, value)`.
pub fn values(values: &[(u16, Attribute, Value)]) -> Values {
    values
        .iter()
        .map(|(endpoint, attribute, value)| {
            ((EndpointId::new(*endpoint), *attribute), value.clone())
        })
        .collect()
}

/// What a host was asked for.
pub type Asked = (NodeId, Vec<ControlRequest>);

/// A host that remembers every request and answers as the test says.
#[derive(Default)]
pub struct Host {
    asked: Mutex<Vec<Asked>>,
    answer: Mutex<Option<SetError>>,
}

impl Host {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// From now on every request fails with `error`; `None` lets them succeed again.
    pub fn answer(&self, error: Option<SetError>) {
        *self.answer.lock().unwrap_or_else(PoisonError::into_inner) = error;
    }

    pub fn asked(&self) -> Vec<Asked> {
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ControlledHost for Host {
    fn request(
        &self,
        node: NodeId,
        requests: Vec<ControlRequest>,
    ) -> BoxFuture<'static, Result<(), SetError>> {
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((node, requests));
        let answer = self
            .answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Box::pin(async move { answer.map_or(Ok(()), Err) })
    }
}
