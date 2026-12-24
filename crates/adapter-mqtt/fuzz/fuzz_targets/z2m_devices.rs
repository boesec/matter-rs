//! Feeds arbitrary input to the Zigbee2MQTT import: as the device list a broker delivers, as
//! changes to a well-formed device list (lights, sensors, buttons, window coverings,
//! thermostats), and as the devices file an import appends to, in both layouts. None of it may
//! panic, and whatever the import writes must be a valid devices file.
//!
//! Run with `cargo fuzz run z2m_devices` from `crates/adapter-mqtt` (nightly toolchain, Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use std::collections::BTreeSet;
use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use matter_rs_adapter_mqtt::Mapping;
use matter_rs_adapter_mqtt::mapping::{DeviceDefinition, PartDefinition, resolve};
use matter_rs_adapter_mqtt::z2m::{AvailabilitySetting, Device, ImportOptions, parse_device_list, plan_import};
use matter_rs_bridge::{DeviceKey, DeviceKind, Layout};
use serde_json::Value as Json;

/// A well-formed device list with every supported kind: the fixture of the crate's tests. The
/// fuzzer changes its values, which reaches the mapping rules from the first input on.
const LIST: &str = include_str!("../../tests/fixtures/z2m/devices.json");

const OPTIONS: ImportOptions<'static> = ImportOptions {
    base_topic: "zigbee2mqtt",
    adapter: "home",
    availability: AvailabilitySetting::Unknown,
    layout: matter_rs_bridge::Layout::Composed,
};

/// A well-formed list of window coverings: with and without a position, with a tilt, with
/// the options that decide which way a position counts.
const COVERS: &str = include_str!("../../tests/fixtures/z2m/covers.json");

/// A well-formed list of thermostats: one that heats, some that heat and cool, with and
/// without an auto mode and a dead band, and some no thermostat can be made from.
const CLIMATES: &str = include_str!("../../tests/fixtures/z2m/climates.json");

/// The lists as one.
fn list() -> &'static Json {
    static PARSED: OnceLock<Json> = OnceLock::new();
    PARSED.get_or_init(|| {
        let mut entries = Vec::new();
        for text in [LIST, COVERS, CLIMATES] {
            let Json::Array(list) = serde_json::from_str(text).expect("the device list is JSON")
            else {
                panic!("the device list is an array");
            };
            entries.extend(list);
        }
        Json::Array(entries)
    })
}

/// The first devices of the list: a single one, a light with every feature, a composed one.
fn some_devices() -> &'static [Device] {
    static PARSED: OnceLock<Vec<Device>> = OnceLock::new();
    let devices =
        PARSED.get_or_init(|| parse_device_list(LIST.as_bytes()).expect("the device list parses"));
    &devices[..9]
}

/// The input as a stream of bytes that runs dry with zeros.
struct Bytes<'a>(&'a [u8]);

impl Bytes<'_> {
    fn next(&mut self) -> u8 {
        match self.0.split_first() {
            Some((first, rest)) => {
                self.0 = rest;
                *first
            }
            None => 0,
        }
    }

    fn text(&mut self) -> String {
        let length = usize::from(self.next() % 24).min(self.0.len());
        let (text, rest) = self.0.split_at(length);
        self.0 = rest;
        String::from_utf8_lossy(text).into_owned()
    }

    fn value(&mut self) -> Json {
        match self.next() % 12 {
            0 => Json::Null,
            1 => Json::Bool(true),
            2 => Json::Bool(false),
            3 => Json::from(i64::from(self.next()) - 100),
            4 => Json::from(f64::from(self.next()) * 1.0e37 * f64::from(self.next())),
            5 => Json::from(f64::from(self.next()) / 255.0),
            6 => Json::Array(Vec::new()),
            7 => Json::Object(serde_json::Map::new()),
            8 => Json::from(u64::from(self.next()) << (self.next() % 56)),
            _ => Json::String(self.text()),
        }
    }
}

/// Replaces some values of a JSON document, as the input says.
fn mutate(json: &mut Json, bytes: &mut Bytes<'_>) {
    if bytes.0.is_empty() {
        return;
    }
    match json {
        Json::Array(items) => {
            if bytes.next() % 16 == 0 {
                *json = bytes.value();
                return;
            }
            for item in items {
                mutate(item, bytes);
            }
        }
        Json::Object(object) => {
            match bytes.next() % 16 {
                0 => {
                    *json = bytes.value();
                    return;
                }
                1 => {
                    let key = bytes.text();
                    object.remove(&key);
                }
                2 => {
                    let key = bytes.text();
                    let value = bytes.value();
                    object.insert(key, value);
                }
                _ => {}
            }
            for value in object.values_mut() {
                mutate(value, bytes);
            }
        }
        leaf => {
            if bytes.next() % 4 == 0 {
                *leaf = bytes.value();
            }
        }
    }
}

/// The import options with a layout.
fn options(layout: Layout) -> ImportOptions<'static> {
    ImportOptions { layout, ..OPTIONS }
}

/// Imports a device list into a new file with the layout `layout` and checks what comes out.
fn import(devices: &[Device], layout: Layout) {
    let options = options(layout);
    let plan = plan_import(devices, None, &BTreeSet::new(), &options)
        .expect("a new file and valid options always plan");
    for entry in plan
        .report
        .not_imported
        .iter()
        .chain(&plan.report.differing)
    {
        assert!(
            !entry.detail.contains("internal error"),
            "the import built a mapping its own rules refuse: {}",
            entry.detail
        );
    }
    let _ = plan.report.to_string();
    if plan.report.added.is_empty() {
        assert!(plan.append.is_empty());
        return;
    }

    // What is written is a devices file: TOML with `[devices.<id>]` tables only, each with a
    // mapping the adapter resolves for its kinds.
    let file: toml::Table = plan
        .append
        .parse()
        .unwrap_or_else(|error| panic!("the import wrote invalid TOML: {error}\n{}", plan.append));
    assert_eq!(file.len(), 1);
    let tables = file["devices"].as_table().expect("`devices` is a table");
    assert_eq!(tables.len(), plan.report.added.len());
    for (id, table) in tables {
        let kinds: Vec<&str> = match table.get("kind") {
            Some(kind) => vec![kind.as_str().expect("`kind` is a string")],
            None => table["parts"]
                .as_array()
                .expect("`parts` is an array")
                .iter()
                .map(|part| part["kind"].as_str().expect("a part has a kind"))
                .collect(),
        };
        let parts = table.get("parts").and_then(toml::Value::as_array);
        // The layout is written for a device with several parts in the split layout only.
        let written_layout = table.get("layout").map(|layout| {
            layout
                .as_str()
                .and_then(Layout::from_name)
                .expect("the layout is one of the layouts")
        });
        let expected_layout = (kinds.len() > 1 && layout == Layout::Split).then_some(Layout::Split);
        assert_eq!(written_layout, expected_layout, "the layout of {id}");
        let mapping: Mapping = table["mapping"]
            .clone()
            .try_into()
            .expect("the mapping has the adapter's form");
        let definition = DeviceDefinition {
            layout: written_layout.unwrap_or_default(),
            key: DeviceKey::new(id.as_str()).expect("the id is a device key"),
            name: table["name"]
                .as_str()
                .expect("`name` is a string")
                .to_owned(),
            parts: kinds
                .iter()
                .enumerate()
                .map(|(index, kind)| PartDefinition {
                    kind: DeviceKind::from_name(kind).expect("a known kind"),
                    label: parts
                        .and_then(|parts| parts[index].get("label"))
                        .and_then(toml::Value::as_str)
                        .map(str::to_owned),
                    name: None,
                })
                .collect(),
            mapping: std::sync::Arc::new(mapping),
        };
        if let Err(errors) = resolve(&definition) {
            panic!("the written mapping of {id} does not resolve: {errors:?}");
        }
    }

    // The same list against the file it produced adds nothing and finds nothing changed.
    let again = plan_import(devices, Some(&plan.append), &BTreeSet::new(), &options)
        .expect("the import reads its own file");
    assert!(again.append.is_empty(), "a second import appended tables");
    assert!(again.report.added.is_empty());
    assert!(
        again.report.differing.is_empty(),
        "a second import finds its own tables changed: {}",
        again.report
    );
    assert!(again.report.gone.is_empty());
    assert!(
        again.report.without_availability.is_empty(),
        "a second import misses the availability topics it wrote: {}",
        again.report
    );
}

fuzz_target!(|data: &[u8]| {
    // 1. The bytes as the payload of `<base>/bridge/devices`.
    if let Ok(devices) = parse_device_list(data) {
        import(&devices, Layout::Composed);
        import(&devices, Layout::Split);
    }

    // 2. The bytes as changes to one device of a well-formed device list; the first byte picks
    //    the device.
    if let (Some((pick, changes)), Json::Array(entries)) = (data.split_first(), list()) {
        let mut entry = entries[usize::from(*pick) % entries.len()].clone();
        mutate(&mut entry, &mut Bytes(changes));
        if let Ok(mut devices) = parse_device_list(Json::Array(vec![entry]).to_string().as_bytes())
        {
            // What the bridge information said about the direction of a cover: nothing, not
            // inverted, inverted.
            let direction = match changes.first().map(|byte| byte % 3) {
                Some(1) => Some(false),
                Some(2) => Some(true),
                _ => None,
            };
            for device in &mut devices {
                device.invert_cover = direction;
            }
            let layout = match changes.get(1).map(|byte| byte % 2) {
                Some(1) => Layout::Split,
                _ => Layout::Composed,
            };
            import(&devices, layout);
        }
    }

    // 3. The bytes as the devices file an import appends to: whatever is in it, the import
    //    either refuses the file or leaves a valid one behind, with the old text in front.
    if let Ok(existing) = std::str::from_utf8(data)
        && let Ok(plan) = plan_import(some_devices(), Some(existing), &BTreeSet::new(), &OPTIONS)
    {
        let file: toml::Table = format!("{existing}{}", plan.append)
            .parse()
            .expect("appending leaves a valid file behind");
        for entry in &plan.report.added {
            assert!(
                file["devices"].get(&entry.id).is_some(),
                "an added device is not in the file"
            );
        }
        let _ = plan.report.to_string();
    }
});
