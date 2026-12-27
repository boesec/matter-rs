//! What the controller answers, as JSON: the nodes of the registry, their structure and
//! values, the commissionable devices a discovery found.
//!
//! The control socket and the management API hand these values on unchanged, so a node looks
//! the same on both. Ids are numbers. A value keeps the shape of its Matter type (see
//! [`value`]); a value that is not known is absent, never a default.

use std::collections::BTreeMap;

use matter_rs_controller::{Freshness, NodeState, NodeView};
use matter_rs_engine::{ClusterId, Commissionable, EndpointId, NodeFabric, Value, Window};
use serde_json::{Map, Value as Json, json};

/// A freshness as answers spell it.
pub(crate) const fn freshness_name(freshness: Freshness) -> &'static str {
    match freshness {
        Freshness::Current => "current",
        Freshness::LastKnown => "last-known",
    }
}

/// A dynamic value as JSON.
///
/// Null, booleans, integers and text are themselves. A float that JSON has no number for
/// (not finite) is its text. An octet string is `{"octets": "<hex>"}`, so that it is not
/// taken for text; a list is an array; a structure is `{"struct": {"<tag>": <value>, ..}}`
/// with the field tags as keys, so that it is not taken for the two other objects.
pub(crate) fn value(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(v) => json!(v),
        Value::U8(v) => json!(v),
        Value::U16(v) => json!(v),
        Value::U32(v) => json!(v),
        Value::U64(v) => json!(v),
        Value::I8(v) => json!(v),
        Value::I16(v) => json!(v),
        Value::I32(v) => json!(v),
        Value::I64(v) => json!(v),
        Value::F32(v) => float(f64::from(*v)),
        Value::F64(v) => float(*v),
        Value::Utf8(v) => json!(v),
        Value::Octets(v) => {
            let hex: String = v.iter().map(|byte| format!("{byte:02x}")).collect();
            json!({ "octets": hex })
        }
        Value::List(items) => Json::Array(items.iter().map(self::value).collect()),
        Value::Struct(fields) => {
            let fields: Map<String, Json> = fields
                .iter()
                .map(|(tag, field)| (tag.to_string(), self::value(field)))
                .collect();
            json!({ "struct": fields })
        }
    }
}

/// An administrator of a device: one of the fabrics the device is on.
///
/// The fabric id and the administrator's node id are 64-bit numbers that other ecosystems
/// draw at random, so they are their 16 hexadecimal digits, which every JSON reader keeps
/// exact. What the device did not say is null, never a default.
pub(crate) fn admin(fabric: &NodeFabric) -> Json {
    let hex = |bytes: &[u8]| -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() };
    json!({
        "fabric_index": fabric.index.raw(),
        "vendor_id": fabric.vendor_id.map(matter_rs_engine::VendorId::raw),
        "fabric_id": fabric.fabric_id.map(crate::control::protocol::fabric_id_text),
        "node_id": fabric.node_id.map(|node| format!("{:016X}", node.raw())),
        "label": fabric.label,
        "root_public_key": fabric.root_public_key.as_deref().map(hex),
        "ours": fabric.ours,
    })
}

fn float(number: f64) -> Json {
    serde_json::Number::from_f64(number).map_or_else(|| json!(number.to_string()), Json::Number)
}

/// A node as the list of nodes shows it: what the registry knows about it as a whole, and
/// nothing a device reported.
pub(crate) fn node_summary(view: &NodeView<'_>) -> Json {
    json!({
        "node": view.id().raw(),
        "label": view.label(),
        "state": view.state().name(),
        "freshness": freshness_name(view.freshness()),
        "endpoints": view.structure().endpoints.len(),
        "attributes": view.attribute_count(),
    })
}

/// One node with its structure and the last value of every attribute. `subscription` is the
/// handle of its subscription, which stays the same for as long as the node is subscribed
/// to.
pub(crate) fn node_detail(view: &NodeView<'_>, subscription: Option<u64>) -> Json {
    // The values by endpoint and cluster, in the order of their ids.
    let mut values: BTreeMap<(EndpointId, ClusterId), Vec<Json>> = BTreeMap::new();
    for attribute in view.attributes() {
        values
            .entry((attribute.path.endpoint, attribute.path.cluster))
            .or_default()
            .push(json!({
                "attribute": attribute.path.attribute.raw(),
                "value": value(attribute.value),
                "data_version": attribute.data_version,
            }));
    }

    let mut endpoints = Vec::new();
    for (endpoint, structure) in &view.structure().endpoints {
        let mut clusters = Vec::new();
        for (cluster, shape) in &structure.clusters {
            let held = values.remove(&(*endpoint, *cluster)).unwrap_or_default();
            // An attribute the device lists and has not reported a value for is named
            // without one.
            let known: Vec<u64> = held
                .iter()
                .filter_map(|entry| entry["attribute"].as_u64())
                .collect();
            let mut attributes = held;
            attributes.extend(
                shape
                    .attributes
                    .iter()
                    .map(|attribute| u64::from(attribute.raw()))
                    .filter(|attribute| !known.contains(attribute))
                    .map(|attribute| json!({ "attribute": attribute })),
            );
            attributes.sort_by_key(|entry| entry["attribute"].as_u64());
            clusters.push(json!({
                "cluster": cluster.raw(),
                "revision": shape.revision,
                "feature_map": shape.feature_map,
                "accepted_commands": shape.accepted_commands.iter().map(|id| id.raw()).collect::<Vec<_>>(),
                "generated_commands": shape.generated_commands.iter().map(|id| id.raw()).collect::<Vec<_>>(),
                "attributes": attributes,
            }));
        }
        endpoints.push(json!({
            "endpoint": endpoint.raw(),
            "device_types": structure
                .device_types
                .iter()
                .map(|kind| json!({ "id": kind.id.raw(), "revision": kind.revision }))
                .collect::<Vec<_>>(),
            "parts": structure.parts.iter().map(|part| part.raw()).collect::<Vec<_>>(),
            "client_clusters": structure.client_clusters.iter().map(|id| id.raw()).collect::<Vec<_>>(),
            "clusters": clusters,
        }));
    }
    // Values of something the structure does not name yet: the structure of a node is
    // computed when its first reports are complete.
    let unplaced: Vec<Json> = values
        .into_iter()
        .map(|((endpoint, cluster), attributes)| {
            json!({
                "endpoint": endpoint.raw(),
                "cluster": cluster.raw(),
                "attributes": attributes,
            })
        })
        .collect();

    let mut node = node_summary(view);
    if let Json::Object(object) = &mut node {
        object.insert(String::from("subscription"), json!(subscription));
        object.insert(
            String::from("event_watermark"),
            json!(view.event_watermark()),
        );
        object.insert(String::from("endpoints"), Json::Array(endpoints));
        if !unplaced.is_empty() {
            object.insert(String::from("unplaced"), Json::Array(unplaced));
        }
    }
    node
}

/// How many nodes are in each state, for the controller's state.
pub(crate) fn state_counts<'a>(views: impl Iterator<Item = NodeView<'a>>) -> Json {
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut total = 0_usize;
    for view in views {
        *counts.entry(view.state().name()).or_default() += 1;
        total += 1;
    }
    let subscribed = counts
        .get(NodeState::Subscribed.name())
        .copied()
        .unwrap_or(0);
    json!({ "count": total, "subscribed": subscribed, "by_state": counts })
}

/// A commissionable device a discovery found. Everything in it is what the device announces
/// to the whole network.
pub(crate) fn commissionable(device: &Commissionable) -> Json {
    json!({
        "instance_name": device.instance_name,
        "addresses": device.addresses.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "discriminator": device.discriminator,
        "vendor_id": device.vendor_id.map(|id| id.raw()),
        "product_id": device.product_id.map(|id| id.raw()),
        "device_type": device.device_type.map(|id| id.raw()),
        "device_name": device.device_name,
        "medium": device.medium.name(),
        "window": match device.window {
            Window::Basic => "basic",
            Window::Enhanced => "enhanced",
            _ => "other",
        },
    })
}

#[cfg(test)]
mod tests {
    use matter_rs_engine::Value;
    use serde_json::json;

    use super::value;

    #[test]
    fn values_keep_the_shape_of_their_type() {
        assert_eq!(value(&Value::Null), json!(null));
        assert_eq!(value(&Value::Bool(true)), json!(true));
        assert_eq!(value(&Value::U64(u64::MAX)), json!(u64::MAX));
        assert_eq!(value(&Value::I8(-3)), json!(-3));
        assert_eq!(value(&Value::F32(1.5)), json!(1.5));
        assert_eq!(value(&Value::F64(f64::NAN)), json!("NaN"));
        assert_eq!(value(&Value::F64(f64::INFINITY)), json!("inf"));
        assert_eq!(value(&Value::Utf8("hall".into())), json!("hall"));
        // Octets are not text, and a structure is neither a list nor octets.
        assert_eq!(
            value(&Value::Octets(vec![0, 0xAB, 0xFF])),
            json!({ "octets": "00abff" })
        );
        assert_eq!(
            value(&Value::List(vec![Value::U8(1), Value::Null])),
            json!([1, null])
        );
        assert_eq!(
            value(&Value::Struct(vec![
                (0, Value::U16(22)),
                (1, Value::List(vec![Value::Utf8("x".into())])),
            ])),
            json!({ "struct": { "0": 22, "1": ["x"] } })
        );
    }
}
