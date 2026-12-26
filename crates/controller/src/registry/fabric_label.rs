//! The name of the controller's own fabric on a node: what the node says it is.
//!
//! A node keeps one label per fabric, which its other administrators show. The registry
//! reads it from the subscription of the node, like every other value: the `Fabrics`
//! attribute of the Operational Credentials cluster, which a fabric-filtered subscription
//! answers with the entry of the asking fabric, and `CurrentFabricIndex`, which says which
//! index that is.

use matter_rs_engine::{AttributeId, ClusterId, ConcreteAttributePath, EndpointId, Value};

/// The field of a fabric descriptor that holds its label.
const FIELD_LABEL: u64 = 5;
/// The field of a fabric descriptor that holds its index.
const FIELD_FABRIC_INDEX: u64 = 0xFE;

const fn credentials(attribute: u32) -> ConcreteAttributePath {
    ConcreteAttributePath::new(
        EndpointId::new(0),
        ClusterId::new(0x003E),
        AttributeId::new(attribute),
    )
}

/// The `Fabrics` attribute of a node.
pub(super) const FABRICS: ConcreteAttributePath = credentials(0x0001);
/// The `CurrentFabricIndex` attribute of a node.
pub(super) const CURRENT_FABRIC_INDEX: ConcreteAttributePath = credentials(0x0005);

/// An unsigned integer of any width.
fn unsigned(value: &Value) -> Option<u64> {
    match value {
        Value::U8(number) => Some(u64::from(*number)),
        Value::U16(number) => Some(u64::from(*number)),
        Value::U32(number) => Some(u64::from(*number)),
        Value::U64(number) => Some(*number),
        _ => None,
    }
}

/// The label of the entry of `fabrics` with the index `current`; `None` when the node does
/// not say it: no list, no index, no such entry or no label in it. Nothing is guessed.
pub(super) fn own_label<'a>(fabrics: &'a Value, current: &Value) -> Option<&'a str> {
    let current = unsigned(current)?;
    let Value::List(entries) = fabrics else {
        return None;
    };
    entries.iter().find_map(|entry| {
        let Value::Struct(fields) = entry else {
            return None;
        };
        let field = |wanted: u64| {
            fields
                .iter()
                .find(|(tag, _)| *tag == wanted)
                .map(|(_, value)| value)
        };
        if field(FIELD_FABRIC_INDEX).and_then(unsigned) != Some(current) {
            return None;
        }
        match field(FIELD_LABEL) {
            Some(Value::Utf8(label)) => Some(label.as_str()),
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use alloc::string::String;
    use alloc::vec;

    use matter_rs_engine::Value;

    use super::own_label;

    fn entry(index: u8, label: &str) -> Value {
        Value::Struct(vec![
            (5, Value::Utf8(String::from(label))),
            (0xFE, Value::U8(index)),
        ])
    }

    #[test]
    fn the_label_is_that_of_the_current_index_only() {
        let fabrics = Value::List(vec![entry(1, "theirs"), entry(2, "ours")]);
        assert_eq!(own_label(&fabrics, &Value::U8(2)), Some("ours"));
        assert_eq!(own_label(&fabrics, &Value::U16(1)), Some("theirs"));
        assert_eq!(own_label(&fabrics, &Value::U8(3)), None);
        assert_eq!(own_label(&fabrics, &Value::Null), None);
    }

    #[test]
    fn what_a_node_does_not_say_is_not_guessed() {
        assert_eq!(own_label(&Value::Null, &Value::U8(1)), None);
        let unnamed = Value::List(vec![Value::Null, Value::Struct(vec![(0xFE, Value::U8(1))])]);
        assert_eq!(own_label(&unnamed, &Value::U8(1)), None);
        let empty = Value::List(vec![entry(1, "")]);
        assert_eq!(own_label(&empty, &Value::U8(1)), Some(""));
    }
}
