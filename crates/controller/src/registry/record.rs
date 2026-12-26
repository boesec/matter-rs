//! The stored form of the registry: what is written under which key, and how it is read.
//!
//! Every record starts with a version byte. All integers are big-endian.
//!
//! | Key | Content |
//! |---|---|
//! | [`INDEX_KEY`] | The node ids of the registry: a count (`u32`), then each id (`u64`), ascending. |
//! | `controller/nodes/<id>/label` | The label of a node as UTF-8; no record for a node without one. |
//! | `controller/nodes/<id>/structure` | The attributes a node's structure is read from: a count (`u32`), then per attribute the endpoint (`u16`), the cluster (`u32`), the attribute (`u32`) and the value. |
//! | `controller/nodes/<id>/exposure` | How the node is shown to the outside ([`Exposure`]): a flag byte (bit 0: mirrored, bit 1: `set` allowed, bit 2: every endpoint is bridged on), the topic name (a `u32` length and its UTF-8), a count (`u32`) and the endpoints that are bridged on (`u16` each, ascending; none with bit 2). |
//! | `controller/nodes/<id>/values` | The last values: a flag byte (bit 0: an event watermark follows), the watermark (`u64`), a cluster count (`u32`), then per cluster the endpoint (`u16`), the cluster (`u32`), a flag byte (bit 0: a data version follows), the data version (`u32`), an attribute count (`u32`) and per attribute its id (`u32`) and the value. |
//!
//! `<id>` is the node id as sixteen lower-case hex digits. A value is a tag byte and its
//! content: `0` null, `1` false, `2` true, `3`–`6` unsigned integers of 1, 2, 4 and 8 octets,
//! `7`–`10` signed integers of the same widths, `11` and `12` floats of 4 and 8 octets (their
//! bits), `13` a string and `14` octets (a `u32` length and the bytes), `15` a list (a `u32`
//! count and the values), `16` a structure (a `u32` count and per field its tag as `u64` and
//! the value).
//!
//! Reading is strict and never panics: a record that is cut short, carries bytes after its
//! end, names a tag or a flag this version does not know or nests deeper than
//! [`MAX_DEPTH`] is [`RecordError::Damaged`]; a record with a higher version byte is
//! [`RecordError::Newer`]. Neither is repaired or overwritten by the reader.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use matter_rs_engine::{AttributeId, ClusterId, EndpointId, NodeId, Value};

use super::exposure::{Bridged, Exposure, check_topic};

/// The storage key of the registry's index: the ids of its nodes.
pub const INDEX_KEY: &str = "controller/nodes/index";

/// The version byte of every record this build writes.
pub const RECORD_VERSION: u8 = 1;

/// How deep a stored value may nest. Deeper values are not written, and a record that
/// claims one is damaged.
pub const MAX_DEPTH: usize = 32;

/// The per-node records of the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RecordKind {
    /// The label of the node.
    Label,
    /// The attributes the node's structure is read from.
    Structure,
    /// The last values of the node.
    Values,
    /// How the node is shown to the outside.
    Exposure,
}

impl RecordKind {
    /// Every kind.
    pub const ALL: [RecordKind; 4] = [Self::Label, Self::Structure, Self::Values, Self::Exposure];

    /// The last part of the record's storage key.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Label => "label",
            Self::Structure => "structure",
            Self::Values => "values",
            Self::Exposure => "exposure",
        }
    }

    /// The storage key of this record of `node`.
    #[must_use]
    pub fn key(self, node: NodeId) -> String {
        format!("controller/nodes/{:016x}/{}", node.raw(), self.name())
    }
}

/// Why a record cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    /// The record is not what this build writes: cut short, changed, or something else.
    #[error("the record is damaged")]
    Damaged,
    /// The record was written by a newer build.
    #[error("the record has version {0}, which this build does not know")]
    Newer(u8),
}

/// A cluster instance of a node.
pub(crate) type ClusterKey = (EndpointId, ClusterId);

/// One attribute with its value, as the structure record keeps it.
pub(crate) type StructureEntry = (EndpointId, ClusterId, AttributeId, Value);

/// The values of one cluster instance as the values record keeps them.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct StoredCluster {
    pub(crate) data_version: Option<u32>,
    pub(crate) attributes: Vec<(AttributeId, Value)>,
}

/// The content of a values record.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct StoredValues {
    pub(crate) watermark: Option<u64>,
    pub(crate) clusters: BTreeMap<ClusterKey, StoredCluster>,
}

/// Reads a record front to back.
struct Reader<'b> {
    rest: &'b [u8],
}

impl<'b> Reader<'b> {
    /// Checks the version byte and returns a reader of what follows it.
    fn open(bytes: &'b [u8]) -> Result<Self, RecordError> {
        let (&version, rest) = bytes.split_first().ok_or(RecordError::Damaged)?;
        match version {
            RECORD_VERSION => Ok(Self { rest }),
            0 => Err(RecordError::Damaged),
            newer => Err(RecordError::Newer(newer)),
        }
    }

    fn take(&mut self, length: usize) -> Result<&'b [u8], RecordError> {
        if self.rest.len() < length {
            return Err(RecordError::Damaged);
        }
        let (head, tail) = self.rest.split_at(length);
        self.rest = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], RecordError> {
        self.take(N)?.try_into().map_err(|_| RecordError::Damaged)
    }

    fn u8(&mut self) -> Result<u8, RecordError> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, RecordError> {
        self.array().map(u16::from_be_bytes)
    }

    fn u32(&mut self) -> Result<u32, RecordError> {
        self.array().map(u32::from_be_bytes)
    }

    fn u64(&mut self) -> Result<u64, RecordError> {
        self.array().map(u64::from_be_bytes)
    }

    /// A count of items that take at least `least` bytes each; a count the rest of the
    /// record cannot hold is refused before anything is allocated for it.
    fn count(&mut self, least: usize) -> Result<usize, RecordError> {
        let count = usize::try_from(self.u32()?).map_err(|_| RecordError::Damaged)?;
        if count > self.rest.len() / least.max(1) {
            return Err(RecordError::Damaged);
        }
        Ok(count)
    }

    /// A flag byte of which only bit 0 may be set.
    fn flag(&mut self) -> Result<bool, RecordError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(RecordError::Damaged),
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value, RecordError> {
        if depth > MAX_DEPTH {
            return Err(RecordError::Damaged);
        }
        Ok(match self.u8()? {
            0 => Value::Null,
            1 => Value::Bool(false),
            2 => Value::Bool(true),
            3 => Value::U8(self.u8()?),
            4 => Value::U16(self.u16()?),
            5 => Value::U32(self.u32()?),
            6 => Value::U64(self.u64()?),
            7 => Value::I8(i8::from_be_bytes(self.array()?)),
            8 => Value::I16(i16::from_be_bytes(self.array()?)),
            9 => Value::I32(i32::from_be_bytes(self.array()?)),
            10 => Value::I64(i64::from_be_bytes(self.array()?)),
            11 => Value::F32(f32::from_bits(self.u32()?)),
            12 => Value::F64(f64::from_bits(self.u64()?)),
            13 => {
                let length = self.count(1)?;
                let text =
                    core::str::from_utf8(self.take(length)?).map_err(|_| RecordError::Damaged)?;
                Value::Utf8(String::from(text))
            }
            14 => {
                let length = self.count(1)?;
                Value::Octets(self.take(length)?.to_vec())
            }
            15 => {
                let count = self.count(1)?;
                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    items.push(self.value(depth + 1)?);
                }
                Value::List(items)
            }
            16 => {
                let count = self.count(9)?;
                let mut fields = Vec::with_capacity(count);
                for _ in 0..count {
                    let tag = self.u64()?;
                    fields.push((tag, self.value(depth + 1)?));
                }
                Value::Struct(fields)
            }
            _ => return Err(RecordError::Damaged),
        })
    }

    /// The record must end here.
    fn close(self) -> Result<(), RecordError> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(RecordError::Damaged)
        }
    }
}

/// How deep `value` nests: 0 for a scalar.
fn depth(value: &Value) -> usize {
    match value {
        Value::List(items) => 1 + items.iter().map(depth).max().unwrap_or(0),
        Value::Struct(fields) => 1 + fields.iter().map(|(_, v)| depth(v)).max().unwrap_or(0),
        _ => 0,
    }
}

/// Whether the value can be written: it nests no deeper than a reader accepts and none of
/// its lengths exceeds what a record can say.
pub(crate) fn is_storable(value: &Value) -> bool {
    fn lengths_fit(value: &Value) -> bool {
        match value {
            Value::Utf8(text) => u32::try_from(text.len()).is_ok(),
            Value::Octets(bytes) => u32::try_from(bytes.len()).is_ok(),
            Value::List(items) => {
                u32::try_from(items.len()).is_ok() && items.iter().all(lengths_fit)
            }
            Value::Struct(fields) => {
                u32::try_from(fields.len()).is_ok() && fields.iter().all(|(_, v)| lengths_fit(v))
            }
            _ => true,
        }
    }
    depth(value) <= MAX_DEPTH && lengths_fit(value)
}

/// A length as a record states it. Callers have checked that it fits ([`is_storable`]) or
/// leave the item out; a length that does not fit anyway is written as the largest one,
/// which makes the record unreadable instead of wrong.
fn length(length: usize) -> [u8; 4] {
    u32::try_from(length).unwrap_or(u32::MAX).to_be_bytes()
}

fn put_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.push(0),
        Value::Bool(false) => out.push(1),
        Value::Bool(true) => out.push(2),
        Value::U8(v) => {
            out.push(3);
            out.push(*v);
        }
        Value::U16(v) => {
            out.push(4);
            out.extend(v.to_be_bytes());
        }
        Value::U32(v) => {
            out.push(5);
            out.extend(v.to_be_bytes());
        }
        Value::U64(v) => {
            out.push(6);
            out.extend(v.to_be_bytes());
        }
        Value::I8(v) => {
            out.push(7);
            out.extend(v.to_be_bytes());
        }
        Value::I16(v) => {
            out.push(8);
            out.extend(v.to_be_bytes());
        }
        Value::I32(v) => {
            out.push(9);
            out.extend(v.to_be_bytes());
        }
        Value::I64(v) => {
            out.push(10);
            out.extend(v.to_be_bytes());
        }
        Value::F32(v) => {
            out.push(11);
            out.extend(v.to_bits().to_be_bytes());
        }
        Value::F64(v) => {
            out.push(12);
            out.extend(v.to_bits().to_be_bytes());
        }
        Value::Utf8(text) => {
            out.push(13);
            out.extend(length(text.len()));
            out.extend(text.as_bytes());
        }
        Value::Octets(bytes) => {
            out.push(14);
            out.extend(length(bytes.len()));
            out.extend(bytes);
        }
        Value::List(items) => {
            out.push(15);
            out.extend(length(items.len()));
            for item in items {
                put_value(out, item);
            }
        }
        Value::Struct(fields) => {
            out.push(16);
            out.extend(length(fields.len()));
            for (tag, field) in fields {
                out.extend(tag.to_be_bytes());
                put_value(out, field);
            }
        }
    }
}

/// The index record for `nodes`.
pub(crate) fn encode_index(nodes: impl ExactSizeIterator<Item = NodeId>) -> Vec<u8> {
    let mut out = alloc::vec![RECORD_VERSION];
    out.extend(length(nodes.len()));
    for node in nodes {
        out.extend(node.raw().to_be_bytes());
    }
    out
}

/// Reads an index record: operational node ids in ascending order, each once.
pub(crate) fn decode_index(bytes: &[u8]) -> Result<Vec<NodeId>, RecordError> {
    let mut reader = Reader::open(bytes)?;
    let count = reader.count(8)?;
    let mut nodes: Vec<NodeId> = Vec::with_capacity(count);
    for _ in 0..count {
        let node = NodeId::new(reader.u64()?);
        if !node.is_operational() || nodes.last().is_some_and(|last| *last >= node) {
            return Err(RecordError::Damaged);
        }
        nodes.push(node);
    }
    reader.close()?;
    Ok(nodes)
}

/// The label record for `label`.
pub(crate) fn encode_label(label: &str) -> Vec<u8> {
    let mut out = alloc::vec![RECORD_VERSION];
    out.extend(label.as_bytes());
    out
}

/// Reads a label record.
pub(crate) fn decode_label(bytes: &[u8]) -> Result<String, RecordError> {
    let reader = Reader::open(bytes)?;
    core::str::from_utf8(reader.rest)
        .map(String::from)
        .map_err(|_| RecordError::Damaged)
}

/// The structure record for `entries`. Values that cannot be stored are left out.
pub(crate) fn encode_structure<'v>(
    entries: impl Iterator<Item = (EndpointId, ClusterId, AttributeId, &'v Value)>,
) -> Vec<u8> {
    let mut out = alloc::vec![RECORD_VERSION, 0, 0, 0, 0];
    let mut count = 0_u32;
    for (endpoint, cluster, attribute, value) in entries {
        if !is_storable(value) || count == u32::MAX {
            continue;
        }
        count += 1;
        out.extend(endpoint.raw().to_be_bytes());
        out.extend(cluster.raw().to_be_bytes());
        out.extend(attribute.raw().to_be_bytes());
        put_value(&mut out, value);
    }
    out[1..5].copy_from_slice(&count.to_be_bytes());
    out
}

/// Reads a structure record.
pub(crate) fn decode_structure(bytes: &[u8]) -> Result<Vec<StructureEntry>, RecordError> {
    let mut reader = Reader::open(bytes)?;
    let count = reader.count(11)?;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let endpoint = EndpointId::new(reader.u16()?);
        let cluster = ClusterId::new(reader.u32()?);
        let attribute = AttributeId::new(reader.u32()?);
        entries.push((endpoint, cluster, attribute, reader.value(0)?));
    }
    reader.close()?;
    Ok(entries)
}

/// The values record for `values`. Values that cannot be stored are left out.
pub(crate) fn encode_values(values: &StoredValues) -> Vec<u8> {
    let mut out = alloc::vec![RECORD_VERSION];
    match values.watermark {
        Some(watermark) => {
            out.push(1);
            out.extend(watermark.to_be_bytes());
        }
        None => out.push(0),
    }
    out.extend(length(values.clusters.len()));
    for ((endpoint, cluster), content) in &values.clusters {
        out.extend(endpoint.raw().to_be_bytes());
        out.extend(cluster.raw().to_be_bytes());
        match content.data_version {
            Some(version) => {
                out.push(1);
                out.extend(version.to_be_bytes());
            }
            None => out.push(0),
        }
        let at = out.len();
        out.extend([0; 4]);
        let mut count = 0_u32;
        for (attribute, value) in &content.attributes {
            if !is_storable(value) || count == u32::MAX {
                continue;
            }
            count += 1;
            out.extend(attribute.raw().to_be_bytes());
            put_value(&mut out, value);
        }
        out[at..at + 4].copy_from_slice(&count.to_be_bytes());
    }
    out
}

/// Reads a values record. Of a cluster or an attribute the record names twice, the last
/// one counts.
pub(crate) fn decode_values(bytes: &[u8]) -> Result<StoredValues, RecordError> {
    let mut reader = Reader::open(bytes)?;
    let watermark = if reader.flag()? {
        Some(reader.u64()?)
    } else {
        None
    };
    let count = reader.count(11)?;
    let mut clusters = BTreeMap::new();
    for _ in 0..count {
        let endpoint = EndpointId::new(reader.u16()?);
        let cluster = ClusterId::new(reader.u32()?);
        let data_version = if reader.flag()? {
            Some(reader.u32()?)
        } else {
            None
        };
        let attribute_count = reader.count(5)?;
        let mut attributes = Vec::with_capacity(attribute_count);
        for _ in 0..attribute_count {
            let attribute = AttributeId::new(reader.u32()?);
            attributes.push((attribute, reader.value(0)?));
        }
        clusters.insert(
            (endpoint, cluster),
            StoredCluster {
                data_version,
                attributes,
            },
        );
    }
    reader.close()?;
    Ok(StoredValues {
        watermark,
        clusters,
    })
}

/// The flag of an exposure record for a mirrored node.
const EXPOSURE_MIRRORED: u8 = 1 << 0;
/// The flag of an exposure record for a node the adapters may control.
const EXPOSURE_SET_ALLOWED: u8 = 1 << 1;
/// The flag of an exposure record for a node whose every endpoint is bridged on.
const EXPOSURE_BRIDGED_ALL: u8 = 1 << 2;

/// The exposure record for `exposure`.
pub(crate) fn encode_exposure(exposure: &Exposure) -> Vec<u8> {
    let mut flags = 0;
    if exposure.mirrored {
        flags |= EXPOSURE_MIRRORED;
    }
    if exposure.set_allowed {
        flags |= EXPOSURE_SET_ALLOWED;
    }
    let endpoints: &[EndpointId] = match &exposure.bridged {
        Bridged::All => {
            flags |= EXPOSURE_BRIDGED_ALL;
            &[]
        }
        Bridged::Endpoints(endpoints) => endpoints,
    };
    let mut out = alloc::vec![RECORD_VERSION, flags];
    out.extend(length(exposure.topic.len()));
    out.extend(exposure.topic.as_bytes());
    out.extend(length(endpoints.len()));
    for endpoint in endpoints {
        out.extend(endpoint.raw().to_be_bytes());
    }
    out
}

/// Reads an exposure record. A topic that is no topic name and endpoints that are not in
/// ascending order make the record damaged.
pub(crate) fn decode_exposure(bytes: &[u8]) -> Result<Exposure, RecordError> {
    let mut reader = Reader::open(bytes)?;
    let flags = reader.u8()?;
    if flags & !(EXPOSURE_MIRRORED | EXPOSURE_SET_ALLOWED | EXPOSURE_BRIDGED_ALL) != 0 {
        return Err(RecordError::Damaged);
    }
    let length = reader.count(1)?;
    let topic = core::str::from_utf8(reader.take(length)?).map_err(|_| RecordError::Damaged)?;
    check_topic(topic).map_err(|_| RecordError::Damaged)?;
    let count = reader.count(2)?;
    let mut endpoints: Vec<EndpointId> = Vec::with_capacity(count);
    for _ in 0..count {
        let endpoint = EndpointId::new(reader.u16()?);
        if endpoints.last().is_some_and(|last| *last >= endpoint) {
            return Err(RecordError::Damaged);
        }
        endpoints.push(endpoint);
    }
    reader.close()?;
    let bridged = if flags & EXPOSURE_BRIDGED_ALL == 0 {
        Bridged::Endpoints(endpoints)
    } else if endpoints.is_empty() {
        Bridged::All
    } else {
        return Err(RecordError::Damaged);
    };
    Ok(Exposure {
        topic: String::from(topic),
        mirrored: flags & EXPOSURE_MIRRORED != 0,
        set_allowed: flags & EXPOSURE_SET_ALLOWED != 0,
        bridged,
    })
}

/// Reads `data` as every record of the registry and writes what could be read again. For the
/// fuzz target and the property tests: it must return for every input, and what a reader
/// accepted must survive being written and read again.
///
/// # Panics
///
/// When a record that was read is not read back the same after it was written: that is the
/// defect the fuzz target looks for.
#[doc(hidden)]
pub fn fuzz_records(data: &[u8]) {
    if let Ok(nodes) = decode_index(data) {
        let again = encode_index(nodes.iter().copied());
        assert_eq!(decode_index(&again).as_ref(), Ok(&nodes));
    }
    if let Ok(label) = decode_label(data) {
        assert_eq!(decode_label(&encode_label(&label)), Ok(label));
    }
    if let Ok(entries) = decode_structure(data) {
        let written = encode_structure(entries.iter().map(|(e, c, a, v)| (*e, *c, *a, v)));
        // Compared in their written form: a float that is no number differs from itself.
        let again = decode_structure(&written)
            .map(|entries| encode_structure(entries.iter().map(|(e, c, a, v)| (*e, *c, *a, v))));
        assert_eq!(again, Ok(written));
    }
    if let Ok(values) = decode_values(data) {
        let written = encode_values(&values);
        let again = decode_values(&written).map(|values| encode_values(&values));
        assert_eq!(again, Ok(written));
    }
    if let Ok(exposure) = decode_exposure(data) {
        assert_eq!(decode_exposure(&encode_exposure(&exposure)), Ok(exposure));
    }
}

/// A node as a fuzz target gets it: its structure and the values it was derived from.
#[doc(hidden)]
pub type FuzzNode = (
    super::structure::NodeStructure,
    BTreeMap<(EndpointId, ClusterId, AttributeId), Value>,
);

/// Reads `data` as a structure record and derives the structure of a node from it, with
/// every attribute of the record as a value of the node. For fuzz targets of what is
/// computed from a node's structure: the input is any structure a device could report.
#[doc(hidden)]
#[must_use]
pub fn fuzz_node(data: &[u8]) -> Option<FuzzNode> {
    let entries = decode_structure(data).ok()?;
    let mut values = BTreeMap::new();
    let mut clusters: BTreeMap<ClusterKey, Vec<AttributeId>> = BTreeMap::new();
    for (endpoint, cluster, attribute, value) in entries {
        if values
            .insert((endpoint, cluster, attribute), value)
            .is_none()
        {
            clusters
                .entry((endpoint, cluster))
                .or_default()
                .push(attribute);
        }
    }
    let structure = super::structure::derive(|e, c, a| values.get(&(e, c, a)), &clusters);
    Some((structure, values))
}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeMap;
    use alloc::string::String;
    use alloc::vec;
    use alloc::vec::Vec;

    use matter_rs_engine::{AttributeId, ClusterId, EndpointId, NodeId, Value};
    use proptest::prelude::*;

    use super::{
        INDEX_KEY, MAX_DEPTH, RECORD_VERSION, RecordError, RecordKind, StoredCluster, StoredValues,
        decode_exposure, decode_index, decode_label, decode_structure, decode_values,
        encode_exposure, encode_index, encode_label, encode_structure, encode_values, fuzz_node,
        fuzz_records, is_storable,
    };
    use crate::registry::exposure::{Bridged, Exposure};

    fn any_exposure() -> impl Strategy<Value = Exposure> {
        (
            "[^/+#\\p{Cc}]{1,16}",
            any::<bool>(),
            any::<bool>(),
            proptest::option::of(proptest::collection::btree_set(any::<u16>(), 0..6)),
        )
            .prop_map(|(topic, mirrored, set_allowed, endpoints)| Exposure {
                topic,
                mirrored,
                set_allowed,
                bridged: endpoints.map_or(Bridged::All, |endpoints| {
                    Bridged::endpoints(endpoints.into_iter().map(EndpointId::new))
                }),
            })
    }

    proptest! {
        #[test]
        fn exposure_survives_writing_and_reading(exposure in any_exposure()) {
            let written = encode_exposure(&exposure);
            prop_assert_eq!(decode_exposure(&written), Ok(exposure));
            // Cut anywhere it is damaged, never something else.
            for end in 0..written.len() {
                prop_assert_eq!(decode_exposure(&written[..end]), Err(RecordError::Damaged));
            }
        }

        #[test]
        fn any_bytes_are_a_node_or_none(bytes in proptest::collection::vec(any::<u8>(), 0..96)) {
            let _ = fuzz_node(&bytes);
        }
    }

    #[test]
    fn an_exposure_record_says_what_is_wrong_with_it() {
        let exposure = Exposure {
            topic: String::from("lamp"),
            mirrored: true,
            set_allowed: false,
            bridged: Bridged::endpoints([EndpointId::new(1), EndpointId::new(4)]),
        };
        let written = encode_exposure(&exposure);
        assert_eq!(
            written,
            [
                1, 0b001, 0, 0, 0, 4, b'l', b'a', b'm', b'p', 0, 0, 0, 2, 0, 1, 0, 4
            ]
        );
        let all = Exposure {
            bridged: Bridged::All,
            ..exposure
        };
        assert_eq!(encode_exposure(&all)[1], 0b101);
        assert_eq!(decode_exposure(&encode_exposure(&all)), Ok(all));

        let with = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut bytes = written.clone();
            change(&mut bytes);
            decode_exposure(&bytes)
        };
        assert_eq!(with(&|b| b[0] = 2), Err(RecordError::Newer(2)));
        assert_eq!(with(&|b| b[0] = 0), Err(RecordError::Damaged));
        // An unknown flag, a topic that is none, endpoints out of order or twice, endpoints
        // next to "all", bytes after the end.
        assert_eq!(with(&|b| b[1] = 0b1000), Err(RecordError::Damaged));
        assert_eq!(with(&|b| b[6] = b'/'), Err(RecordError::Damaged));
        assert_eq!(with(&|b| b[6] = 0xFF), Err(RecordError::Damaged));
        assert_eq!(with(&|b| b[17] = 1), Err(RecordError::Damaged));
        assert_eq!(with(&|b| b[17] = 0), Err(RecordError::Damaged));
        assert_eq!(with(&|b| b[1] |= 0b100), Err(RecordError::Damaged));
        assert_eq!(with(&|b| b.push(0)), Err(RecordError::Damaged));
        assert_eq!(
            RecordKind::Exposure.key(NodeId::new(0x1F)),
            "controller/nodes/000000000000001f/exposure"
        );
    }

    /// Any value, floats that are no number included, nested up to four deep.
    fn any_value() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            any::<u8>().prop_map(Value::U8),
            any::<u16>().prop_map(Value::U16),
            any::<u32>().prop_map(Value::U32),
            any::<u64>().prop_map(Value::U64),
            any::<i8>().prop_map(Value::I8),
            any::<i16>().prop_map(Value::I16),
            any::<i32>().prop_map(Value::I32),
            any::<i64>().prop_map(Value::I64),
            any::<u32>().prop_map(|bits| Value::F32(f32::from_bits(bits))),
            any::<u64>().prop_map(|bits| Value::F64(f64::from_bits(bits))),
            ".{0,12}".prop_map(Value::Utf8),
            proptest::collection::vec(any::<u8>(), 0..12).prop_map(Value::Octets),
        ];
        leaf.prop_recursive(4, 24, 4, |inner| {
            prop_oneof![
                proptest::collection::vec(inner.clone(), 0..4).prop_map(Value::List),
                proptest::collection::vec((any::<u64>(), inner), 0..4).prop_map(Value::Struct),
            ]
        })
    }

    fn any_values() -> impl Strategy<Value = StoredValues> {
        let cluster = (
            proptest::option::of(any::<u32>()),
            proptest::collection::btree_map(any::<u32>(), any_value(), 0..4),
        )
            .prop_map(|(data_version, attributes)| StoredCluster {
                data_version,
                attributes: attributes
                    .into_iter()
                    .map(|(id, value)| (AttributeId::new(id), value))
                    .collect(),
            });
        (
            proptest::option::of(any::<u64>()),
            proptest::collection::btree_map((any::<u16>(), any::<u32>()), cluster, 0..4),
        )
            .prop_map(|(watermark, clusters)| StoredValues {
                watermark,
                clusters: clusters
                    .into_iter()
                    .map(|((e, c), content)| ((EndpointId::new(e), ClusterId::new(c)), content))
                    .collect(),
            })
    }

    proptest! {
        /// What is written is read back the same. Compared in the written form, because a
        /// float that is no number differs from itself.
        #[test]
        fn values_survive_writing_and_reading(values in any_values()) {
            let written = encode_values(&values);
            let read = decode_values(&written).expect("a written record is readable");
            prop_assert_eq!(encode_values(&read), written);
            prop_assert_eq!(read.watermark, values.watermark);
            prop_assert_eq!(read.clusters.len(), values.clusters.len());
        }

        #[test]
        fn structure_survives_writing_and_reading(
            entries in proptest::collection::vec(
                (any::<u16>(), any::<u32>(), any::<u32>(), any_value()), 0..8)
        ) {
            let written = encode_structure(entries.iter().map(|(e, c, a, v)| {
                (EndpointId::new(*e), ClusterId::new(*c), AttributeId::new(*a), v)
            }));
            let read = decode_structure(&written).expect("a written record is readable");
            prop_assert_eq!(read.len(), entries.len());
            let again = encode_structure(read.iter().map(|(e, c, a, v)| (*e, *c, *a, v)));
            prop_assert_eq!(again, written);
        }

        #[test]
        fn index_and_label_survive_writing_and_reading(
            ids in proptest::collection::btree_set(1_u64..0xFFFF_FFEF_FFFF_FFFF, 0..20),
            label in ".{0,40}",
        ) {
            let nodes: Vec<NodeId> = ids.into_iter().map(NodeId::new).collect();
            prop_assert_eq!(decode_index(&encode_index(nodes.iter().copied())), Ok(nodes));
            prop_assert_eq!(decode_label(&encode_label(&label)), Ok(label));
        }

        /// No input makes a reader panic, and every cut of a good record is refused or
        /// read, never a panic.
        #[test]
        fn readers_return_for_any_input(data in proptest::collection::vec(any::<u8>(), 0..200)) {
            fuzz_records(&data);
        }

        #[test]
        fn a_cut_record_is_damaged(values in any_values(), cut in any::<prop::sample::Index>()) {
            let written = encode_values(&values);
            let at = cut.index(written.len());
            prop_assert_eq!(decode_values(&written[..at]), Err(RecordError::Damaged));
        }

        #[test]
        fn a_changed_record_never_panics(
            values in any_values(),
            at in any::<prop::sample::Index>(),
            byte in any::<u8>(),
        ) {
            let mut written = encode_values(&values);
            let at = at.index(written.len());
            written[at] = byte;
            fuzz_records(&written);
        }
    }

    #[test]
    fn keys_are_per_node_and_start_with_the_controller_prefix() {
        let node = NodeId::new(0x2A);
        assert_eq!(INDEX_KEY, "controller/nodes/index");
        assert_eq!(
            RecordKind::Values.key(node),
            "controller/nodes/000000000000002a/values"
        );
        assert_eq!(
            RecordKind::Structure.key(node),
            "controller/nodes/000000000000002a/structure"
        );
        assert_eq!(
            RecordKind::Label.key(node),
            "controller/nodes/000000000000002a/label"
        );
    }

    #[test]
    fn a_newer_record_is_named_not_read() {
        let mut written = encode_values(&StoredValues::default());
        written[0] = RECORD_VERSION + 1;
        assert_eq!(
            decode_values(&written),
            Err(RecordError::Newer(RECORD_VERSION + 1))
        );
        assert_eq!(decode_index(&[9, 0, 0, 0, 0]), Err(RecordError::Newer(9)));
        assert_eq!(decode_label(&[2, b'a']), Err(RecordError::Newer(2)));
        assert_eq!(
            decode_structure(&[7, 0, 0, 0, 0]),
            Err(RecordError::Newer(7))
        );
    }

    #[test]
    fn empty_and_zero_version_records_are_damaged() {
        for decode in [
            |bytes: &[u8]| decode_values(bytes).map(|_| ()),
            |bytes: &[u8]| decode_index(bytes).map(|_| ()),
            |bytes: &[u8]| decode_label(bytes).map(|_| ()),
            |bytes: &[u8]| decode_structure(bytes).map(|_| ()),
        ] {
            assert_eq!(decode(&[]), Err(RecordError::Damaged));
            assert_eq!(decode(&[0]), Err(RecordError::Damaged));
        }
    }

    #[test]
    fn trailing_bytes_and_unknown_tags_are_damaged() {
        let mut written = encode_values(&StoredValues::default());
        written.push(0);
        assert_eq!(decode_values(&written), Err(RecordError::Damaged));

        let one = [(
            EndpointId::new(0),
            ClusterId::new(1),
            AttributeId::new(2),
            Value::Null,
        )];
        let mut written = encode_structure(one.iter().map(|(e, c, a, v)| (*e, *c, *a, v)));
        *written.last_mut().unwrap() = 17;
        assert_eq!(decode_structure(&written), Err(RecordError::Damaged));
        // A flag with an unknown bit.
        assert_eq!(
            decode_values(&[RECORD_VERSION, 2, 0, 0, 0, 0]),
            Err(RecordError::Damaged)
        );
    }

    #[test]
    fn a_count_the_record_cannot_hold_is_refused_before_allocating() {
        // A list that claims four thousand million items in a record of a few bytes.
        let record = [
            RECORD_VERSION,
            0,
            0,
            0,
            1,
            0,
            0,
            0,
            0,
            0,
            1,
            0,
            0,
            0,
            2,
            15,
            0xFF,
            0xFF,
            0xFF,
            0xFF,
        ];
        assert_eq!(decode_structure(&record), Err(RecordError::Damaged));
        assert_eq!(
            decode_index(&[RECORD_VERSION, 0xFF, 0xFF, 0xFF, 0xFF]),
            Err(RecordError::Damaged)
        );
    }

    #[test]
    fn the_index_refuses_ids_that_are_no_nodes_or_out_of_order() {
        let record = |ids: &[u64]| {
            let mut out = vec![RECORD_VERSION];
            out.extend(u32::try_from(ids.len()).unwrap().to_be_bytes());
            for id in ids {
                out.extend(id.to_be_bytes());
            }
            out
        };
        assert_eq!(
            decode_index(&record(&[1, 5])),
            Ok(vec![NodeId::new(1), NodeId::new(5)])
        );
        assert_eq!(decode_index(&record(&[0])), Err(RecordError::Damaged));
        assert_eq!(decode_index(&record(&[5, 1])), Err(RecordError::Damaged));
        assert_eq!(decode_index(&record(&[5, 5])), Err(RecordError::Damaged));
        assert_eq!(
            decode_index(&record(&[u64::MAX])),
            Err(RecordError::Damaged)
        );
    }

    #[test]
    fn a_value_nested_too_deep_is_left_out_and_refused() {
        let mut deep = Value::Null;
        for _ in 0..=MAX_DEPTH {
            deep = Value::List(vec![deep]);
        }
        assert!(!is_storable(&deep));
        let mut values = StoredValues::default();
        values.clusters.insert(
            (EndpointId::new(1), ClusterId::new(6)),
            StoredCluster {
                data_version: Some(3),
                attributes: vec![
                    (AttributeId::new(0), deep),
                    (AttributeId::new(1), Value::Bool(true)),
                ],
            },
        );
        let read = decode_values(&encode_values(&values)).unwrap();
        assert_eq!(
            read.clusters[&(EndpointId::new(1), ClusterId::new(6))].attributes,
            vec![(AttributeId::new(1), Value::Bool(true))]
        );

        // The same nesting written by hand is refused by the reader.
        let mut record = vec![RECORD_VERSION, 0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 2];
        for _ in 0..=MAX_DEPTH {
            record.extend([15, 0, 0, 0, 1]);
        }
        record.push(0);
        assert_eq!(decode_structure(&record), Err(RecordError::Damaged));
    }

    #[test]
    fn a_label_must_be_text() {
        assert_eq!(decode_label(&encode_label("")), Ok(String::new()));
        assert_eq!(
            decode_label(&[RECORD_VERSION, 0xFF, 0xFE]),
            Err(RecordError::Damaged)
        );
    }

    #[test]
    fn a_values_record_keeps_versions_and_the_watermark() {
        let mut clusters = BTreeMap::new();
        clusters.insert(
            (EndpointId::new(1), ClusterId::new(6)),
            StoredCluster {
                data_version: Some(0xDEAD_BEEF),
                attributes: vec![(AttributeId::new(0), Value::Bool(true))],
            },
        );
        clusters.insert(
            (EndpointId::new(2), ClusterId::new(8)),
            StoredCluster {
                data_version: None,
                attributes: Vec::new(),
            },
        );
        let values = StoredValues {
            watermark: Some(77),
            clusters,
        };
        assert_eq!(decode_values(&encode_values(&values)), Ok(values));
    }
}
