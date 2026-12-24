//! The values the bridge remembers from the sources across restarts.
//!
//! An adapter that does not know a value when it adds a device says so
//! ([`InitialValues::unknown`](crate::InitialValues::unknown)). Where the attribute may be null
//! the bridge serves null until the first report. Where it may not, the bridge serves the value
//! the adapter reported last, in this run or in an earlier one, and the adapter keeps the device
//! unreachable for as long as there is none: nothing is ever made up.
//!
//! Only those attributes are remembered: required from the adapter, not nullable, added as
//! unknown. Their last reported values live in one record under [`REMEMBERED_KEY`], apart from
//! the values controllers wrote (`bridge/attributes/`). The record is a cache of what the
//! sources said, so it is written rarely: when the bridge stops, and while it runs at most once
//! per [`REMEMBER_INTERVAL`] and only when a value changed. A report itself never writes. A
//! bridge that is killed loses what changed since the last write and starts with older values,
//! which the sources correct with their next report.
//!
//! Every device's values are kept with its key and its layout (the kind and the features of
//! every part). A device that comes back with another layout starts without remembered values,
//! as does one that was forgotten and one whose key is new. A record that cannot be read is
//! dropped as a whole: the devices then wait for their sources like on a first start.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use matter_rs_engine::{AttributeId, ClusterId, Value};

use crate::bridge::{decode_persisted, encode_persisted};
use crate::model::{DeviceKey, DeviceSpec, Features};

/// The storage key of the record with the remembered values of every device.
pub const REMEMBERED_KEY: &str = "bridge/remembered";

/// The least time between two writes of the remembered values while the bridge runs. Values
/// that changed are written when it has passed since the first change, and when the bridge
/// stops.
pub const REMEMBER_INTERVAL: Duration = Duration::from_secs(300);

/// The version byte of the record.
const VERSION: u8 = 1;

/// A remembered value's place in its device: the slot part, the cluster, the attribute.
pub(crate) type Path = (u16, ClusterId, AttributeId);

/// The remembered values of one device.
#[derive(Debug, Clone, Default, PartialEq)]
struct Entry {
    /// The layout the values were reported under, see [`layout`].
    layout: Vec<u8>,
    values: BTreeMap<Path, Value>,
}

/// The remembered values of every device and whether the storage has them.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Remembered {
    devices: BTreeMap<DeviceKey, Entry>,
    /// Whether something changed since the record was written.
    unsaved: bool,
}

impl Remembered {
    /// Reads the record. One that cannot be read counts as empty and is replaced by the next
    /// write.
    pub(crate) fn decode(bytes: Option<&[u8]>) -> Self {
        let Some(bytes) = bytes else {
            return Self::default();
        };
        match decode(bytes) {
            Some(devices) => Self {
                devices,
                unsaved: false,
            },
            None => Self {
                devices: BTreeMap::new(),
                unsaved: true,
            },
        }
    }

    /// The record: a version byte `1`, then per device the length of its key (`u8`) and the
    /// key, the length of its layout (`u8`) and the layout, the length of its values (`u32`)
    /// and the values in the form of a persisted attribute entry; all big-endian.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = alloc::vec![VERSION];
        for (key, entry) in &self.devices {
            let values = encode_persisted(&entry.values);
            let (Ok(key_length), Ok(layout_length), Ok(values_length)) = (
                u8::try_from(key.as_str().len()),
                u8::try_from(entry.layout.len()),
                u32::try_from(values.len()),
            ) else {
                // Longer than a key, a layout or an entry can be: left out, not written wrong.
                continue;
            };
            out.push(key_length);
            out.extend(key.as_str().bytes());
            out.push(layout_length);
            out.extend(&entry.layout);
            out.extend(values_length.to_be_bytes());
            out.extend(values);
        }
        out
    }

    /// The values remembered for a device that is added with `layout`. Values remembered
    /// under another layout are dropped.
    pub(crate) fn of(&mut self, key: &DeviceKey, layout: &[u8]) -> BTreeMap<Path, Value> {
        match self.devices.get(key) {
            Some(entry) if entry.layout == layout => entry.values.clone(),
            Some(_) => {
                self.forget(key);
                BTreeMap::new()
            }
            None => BTreeMap::new(),
        }
    }

    /// Remembers a reported value. Returns whether that changed anything.
    pub(crate) fn record(
        &mut self,
        key: &DeviceKey,
        layout: &[u8],
        path: Path,
        value: &Value,
    ) -> bool {
        let entry = self.devices.entry(key.clone()).or_default();
        if entry.layout != layout {
            entry.layout = layout.to_vec();
            entry.values.clear();
        }
        if entry.values.get(&path) == Some(value) {
            return false;
        }
        entry.values.insert(path, value.clone());
        self.unsaved = true;
        true
    }

    /// Drops the values of a device.
    pub(crate) fn forget(&mut self, key: &DeviceKey) {
        if self.devices.remove(key).is_some() {
            self.unsaved = true;
        }
    }

    /// Drops the values of every device that is not in `live`.
    pub(crate) fn retain(&mut self, live: &[DeviceKey]) {
        let before = self.devices.len();
        self.devices.retain(|key, _| live.contains(key));
        self.unsaved |= self.devices.len() != before;
    }

    /// Whether something changed since the record was written.
    pub(crate) const fn is_unsaved(&self) -> bool {
        self.unsaved
    }

    /// Says that the storage has the record as it is now.
    pub(crate) const fn saved(&mut self) {
        self.unsaved = false;
    }
}

/// The layout of a device: per part the device type of its kind (`u32`) and its features
/// (`u16`), big-endian. Two specifications with the same layout have the same attributes in
/// the same places.
pub(crate) fn layout(spec: &DeviceSpec) -> Vec<u8> {
    let mut out = Vec::with_capacity(spec.parts.len() * 6);
    for part in &spec.parts {
        out.extend(part.kind.device_type().id.raw().to_be_bytes());
        out.extend(Features::of(&part.features).bits().to_be_bytes());
    }
    out
}

/// Takes `length` bytes off the front of `rest`.
fn take<'b>(rest: &mut &'b [u8], length: usize) -> Option<&'b [u8]> {
    if rest.len() < length {
        return None;
    }
    let (head, tail) = rest.split_at(length);
    *rest = tail;
    Some(head)
}

fn decode(bytes: &[u8]) -> Option<BTreeMap<DeviceKey, Entry>> {
    let (&version, mut rest) = bytes.split_first()?;
    if version != VERSION {
        return None;
    }
    let mut devices = BTreeMap::new();
    while !rest.is_empty() {
        let key_length = usize::from(take(&mut rest, 1)?[0]);
        let key = String::from_utf8(take(&mut rest, key_length)?.to_vec()).ok()?;
        let key = DeviceKey::new(key).ok()?;
        let layout_length = usize::from(take(&mut rest, 1)?[0]);
        let layout = take(&mut rest, layout_length)?.to_vec();
        let values_length = take(&mut rest, 4)?;
        let values_length = u32::from_be_bytes([
            values_length[0],
            values_length[1],
            values_length[2],
            values_length[3],
        ]);
        let values = take(&mut rest, usize::try_from(values_length).ok()?)?;
        let values = decode_persisted(values).ok()?;
        devices.insert(key, Entry { layout, values });
    }
    Some(devices)
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;

    use matter_rs_engine::{AttributeId, ClusterId, Value};
    use proptest::prelude::*;

    use super::{Path, Remembered, layout};
    use crate::kinds::DeviceKind;
    use crate::model::{DeviceKey, DeviceSpec, PartFeature, PartSpec};

    const ON_OFF: Path = (0, ClusterId::new(0x0006), AttributeId::new(0));

    fn key(name: &str) -> DeviceKey {
        DeviceKey::new(name).unwrap()
    }

    fn plug() -> Vec<u8> {
        layout(&DeviceSpec::single(
            key("plug"),
            "Plug",
            DeviceKind::OnOffPlugInUnit,
        ))
    }

    #[test]
    fn a_recorded_value_round_trips_and_marks_the_record_unsaved_once() {
        let mut remembered = Remembered::decode(None);
        assert!(!remembered.is_unsaved());
        assert!(remembered.record(&key("plug"), &plug(), ON_OFF, &Value::Bool(true)));
        assert!(remembered.is_unsaved());
        remembered.saved();
        // The same value again changes nothing: nothing to write.
        assert!(!remembered.record(&key("plug"), &plug(), ON_OFF, &Value::Bool(true)));
        assert!(!remembered.is_unsaved());

        let mut read = Remembered::decode(Some(&remembered.encode()));
        assert_eq!(read, remembered);
        assert_eq!(
            read.of(&key("plug"), &plug()).get(&ON_OFF),
            Some(&Value::Bool(true))
        );
        assert!(!read.is_unsaved());
    }

    #[test]
    fn another_layout_drops_the_values() {
        let mut remembered = Remembered::default();
        remembered.record(&key("plug"), &plug(), ON_OFF, &Value::Bool(true));
        remembered.saved();
        let light = layout(&DeviceSpec::single(
            key("plug"),
            "Plug",
            DeviceKind::OnOffLight,
        ));
        assert!(remembered.of(&key("plug"), &light).is_empty());
        // Gone for good, and that is to be written.
        assert!(remembered.is_unsaved());
        assert!(remembered.of(&key("plug"), &plug()).is_empty());
    }

    #[test]
    fn the_layout_tells_kinds_features_and_the_order_of_parts_apart() {
        let spec = |parts: Vec<PartSpec>| DeviceSpec {
            layout: crate::Layout::Composed,
            key: key("device"),
            name: "Device".into(),
            parts,
        };
        let plug = || PartSpec::new(DeviceKind::OnOffPlugInUnit);
        let light = || PartSpec::new(DeviceKind::OnOffLight);
        let heating = || {
            let mut part = PartSpec::new(DeviceKind::Thermostat);
            part.features = vec![PartFeature::Heating];
            part
        };
        let both = || {
            let mut part = PartSpec::new(DeviceKind::Thermostat);
            part.features = vec![PartFeature::Heating, PartFeature::Cooling];
            part
        };
        let layouts = [
            layout(&spec(vec![plug()])),
            layout(&spec(vec![light()])),
            layout(&spec(vec![plug(), light()])),
            layout(&spec(vec![light(), plug()])),
            layout(&spec(vec![heating()])),
            layout(&spec(vec![both()])),
        ];
        for (index, one) in layouts.iter().enumerate() {
            for other in &layouts[index + 1..] {
                assert_ne!(one, other);
            }
        }
        // A label is not part of the layout.
        assert_eq!(
            layout(&spec(vec![plug().with_label("Left")])),
            layout(&spec(vec![plug()]))
        );
    }

    #[test]
    fn forgetting_and_retaining_drop_devices() {
        let mut remembered = Remembered::default();
        for name in ["a", "b", "c"] {
            remembered.record(&key(name), &plug(), ON_OFF, &Value::Bool(true));
        }
        remembered.saved();
        remembered.forget(&key("a"));
        assert!(remembered.is_unsaved());
        remembered.saved();
        remembered.forget(&key("a"));
        assert!(!remembered.is_unsaved(), "nothing was there to forget");
        remembered.retain(&[key("b")]);
        assert!(remembered.is_unsaved());
        assert!(remembered.of(&key("c"), &plug()).is_empty());
        assert_eq!(remembered.of(&key("b"), &plug()).len(), 1);
    }

    #[test]
    fn an_unreadable_record_counts_as_empty_and_is_replaced() {
        let mut remembered = Remembered::default();
        remembered.record(&key("plug"), &plug(), ON_OFF, &Value::Bool(true));
        let good = remembered.encode();
        let mut wrong_version = good.clone();
        wrong_version[0] = 9;
        for bad in [&[][..], &wrong_version, &good[..good.len() - 1], &[1, 200]] {
            let mut read = Remembered::decode(Some(bad));
            assert!(read.of(&key("plug"), &plug()).is_empty());
            assert!(read.is_unsaved(), "the unreadable record is to be replaced");
        }
    }

    proptest! {
        /// Whatever the storage holds, reading it does not panic.
        #[test]
        fn decoding_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = Remembered::decode(Some(&bytes));
        }

        /// A record with a valid frame around arbitrary content does not panic either.
        #[test]
        fn decoding_a_framed_record_never_panics(
            name in "[a-z0-9-]{1,12}",
            layout in proptest::collection::vec(any::<u8>(), 0..12),
            values in proptest::collection::vec(any::<u8>(), 0..64),
        ) {
            let mut bytes = vec![1, u8::try_from(name.len()).unwrap()];
            bytes.extend(name.bytes());
            bytes.push(u8::try_from(layout.len()).unwrap());
            bytes.extend(&layout);
            bytes.extend(u32::try_from(values.len()).unwrap().to_be_bytes());
            bytes.extend(&values);
            let _ = Remembered::decode(Some(&bytes));
        }
    }
}
