//! The forms for adapters, devices and mappings against the real management API and the real
//! schemas of the configuration.
//!
//! The forms are driven the way the browser application drives them: the schemas and the
//! files come from the API, every step is an edit of `matter-rs-ui-core`'s form module on the
//! text, and the result is written through the API, which validates it with the loader of the
//! service. What is on disk afterwards is compared with a fixture file, byte for byte, so
//! that comments, order and layout of everything the edits did not touch are pinned.

#[path = "../../mgmt-api/tests/common/mod.rs"]
mod common;

use std::fs;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request as HttpRequest;
use common::{FakeSource, TOKEN, scratch, write_private};
use matter_rs_engine::Secret;
use matter_rs_mgmt_api::router;
use matter_rs_ui_core::api::{
    Document, Failure, File, Request, Response, Token, Validation, Written, parse,
};
use matter_rs_ui_core::document::Path;
use matter_rs_ui_core::form::{Context, Control, Edit, Field, Section, apply, entries, target};
use matter_rs_ui_core::schema::{Additional, Node, Schemas, Shape};
use serde::de::DeserializeOwned;
use tower::ServiceExt as _;

fn fixture(name: &str) -> String {
    let path = FsPath::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/forms")
        .join(name);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()))
        .replace("\r\n", "\n")
}

/// The service the forms talk to, over a configuration file from a fixture.
struct Service {
    app: Router,
    config: PathBuf,
    devices: PathBuf,
}

/// A service whose configuration is the fixture `config-before.toml`; with `devices_file`, the
/// configuration names `devices.toml` next to it, filled from `devices-before.toml`, and has
/// no devices of its own.
fn service(name: &str, devices_file: bool) -> Service {
    let directory = scratch(name);
    let source = FakeSource::new(&directory);
    let config = source.path.clone();
    let devices = directory.join("devices.toml");
    let mut text = fixture("config-before.toml");
    if devices_file {
        let end = text.find("# The lamp on the desk").expect("the devices");
        text.truncate(end);
        text = format!("devices_file = \"devices.toml\"\n{text}");
        write_private(&devices, &fixture("devices-before.toml"));
    }
    write_private(&config, &text);
    Service {
        app: router(Arc::new(source), Some(Secret::new(String::from(TOKEN)))),
        config,
        devices,
    }
}

impl Service {
    async fn send(&self, request: &Request) -> Response {
        let mut builder = HttpRequest::builder()
            .method(request.method.name())
            .uri(&request.path)
            .header("host", "localhost:8080");
        for (name, value) in request.headers() {
            builder = builder.header(name, value);
        }
        let body = request.body.clone().map_or_else(Body::empty, Body::from);
        let mut outgoing = builder.body(body).expect("build the request");
        let peer: std::net::SocketAddr = "127.0.0.1:50000".parse().unwrap();
        outgoing.extensions_mut().insert(ConnectInfo(peer));
        let answer = self.app.clone().oneshot(outgoing).await.expect("an answer");
        let status = answer.status().as_u16();
        let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .expect("read the body");
        Response {
            status,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    async fn call<T: DeserializeOwned>(&self, request: Request) -> Result<T, Failure> {
        let token = Token::new(TOKEN).expect("a token");
        parse(&self.send(&request.with_token(Some(&token))).await)
    }

    /// What a form page loads: the schemas, the configuration file, and the file the section
    /// is edited in.
    async fn open(&self, section: Section) -> Form {
        let schemas: Schemas = self.call(Request::schema()).await.expect("the schemas");
        let configuration: Document = self
            .call(Request::read(File::Config))
            .await
            .expect("the configuration");
        let context = Context::new(schemas, &configuration.toml);
        let devices = match section {
            Section::Adapters => Err(Failure::unreachable("not asked")),
            Section::Devices => self.call(Request::read(File::Devices)).await,
        };
        let (file, document) = target(section, configuration, devices).expect("a file");
        Form {
            context,
            file,
            etag: document.etag,
            text: document.toml,
        }
    }

    /// Checks and writes the text of a form, as the page's buttons do.
    async fn save(&self, form: &Form) {
        let checked: Validation = self
            .call(Request::validate(form.file, &form.text))
            .await
            .expect("an answer to the validation");
        assert!(
            checked.valid,
            "the service refuses the text of the form: {:?}\n{}",
            checked.diagnostics, form.text
        );
        let written: Result<Written, Failure> = self
            .call(Request::write(form.file, &form.text, &form.etag))
            .await;
        written.unwrap_or_else(|failure| panic!("not written: {failure:?}"));
    }
}

/// A form page: the file it edits and the text as it stands.
struct Form {
    context: Context,
    file: File,
    etag: String,
    text: String,
}

fn keys(path: &[&str]) -> Path {
    Path::keys(path)
}

impl Form {
    fn edit(&mut self, edit: &Edit) {
        self.text = apply(&self.context, &self.text, edit)
            .unwrap_or_else(|error| panic!("{edit:?}: {error}"));
        if self.file == File::Config {
            self.context.set_configuration(&self.text);
        }
    }

    fn set(&mut self, path: &[&str], text: &str) {
        self.edit(&Edit::Set {
            path: keys(path),
            text: text.to_owned(),
        });
    }

    fn add(&mut self, path: &[&str], key: &str) {
        self.edit(&Edit::AddEntry {
            path: keys(path),
            key: key.to_owned(),
        });
    }

    fn create(&mut self, path: &[&str]) {
        self.edit(&Edit::Create { path: keys(path) });
    }

    fn remove(&mut self, path: &[&str]) {
        self.edit(&Edit::Remove { path: keys(path) });
    }
}

/// Compares what is on disk with a fixture.
#[track_caller]
fn assert_file_is(path: &FsPath, expected: &str) {
    let written = fs::read_to_string(path).expect("the written file");
    let expected = fixture(expected);
    assert!(
        written == expected,
        "{} is not what the fixture expects.\n--- written ---\n{written}\n--- expected ---\n{expected}",
        path.display()
    );
}

#[tokio::test]
async fn adapters_devices_and_mappings_are_added_changed_and_removed_in_the_configuration_file() {
    let service = service("forms-config", false);

    // The devices first: the adapter that goes away must have none left.
    let mut devices = service.open(Section::Devices).await;
    assert_eq!(
        devices.file,
        File::Config,
        "no devices file: the configuration file"
    );
    // A device is added, with the mapping its adapter's kind takes.
    devices.add(&["devices"], "desk");
    devices.set(&["devices", "desk", "kind"], "on-off-light");
    devices.set(&["devices", "desk", "adapter"], "home");
    devices.set(&["devices", "desk", "mapping", "source"], "hue/desk");
    // A device is changed.
    devices.set(&["devices", "lamp", "name"], "Desk lamp");
    // A device is removed.
    devices.remove(&["devices", "heater"]);
    // A mapping is added: an item of a device written inline, and a table of a device
    // written with headers.
    devices.add(&["devices", "lamp", "mapping", "items"], "level");
    devices.set(
        &["devices", "lamp", "mapping", "items", "level", "item"],
        "brightness",
    );
    devices.create(&["devices", "plug", "mapping", "availability"]);
    devices.set(
        &["devices", "plug", "mapping", "availability", "topic"],
        "zigbee2mqtt/plug/availability",
    );
    devices.add(
        &["devices", "plug", "mapping", "availability", "map"],
        "online",
    );
    devices.set(
        &[
            "devices",
            "plug",
            "mapping",
            "availability",
            "map",
            "online",
        ],
        "true",
    );
    // A mapping is changed.
    devices.set(
        &["devices", "plug", "mapping", "items", "on-off", "path"],
        "/power",
    );
    // A mapping is removed.
    devices.remove(&["devices", "plug", "mapping", "query"]);
    service.save(&devices).await;

    let mut adapters = service.open(Section::Adapters).await;
    assert_eq!(adapters.file, File::Config);
    // An adapter is added.
    adapters.add(&["adapters"], "garden");
    adapters.set(&["adapters", "garden", "url"], "mqtt://garden.local");
    adapters.set(&["adapters", "garden", "name"], "garden");
    // An adapter is changed.
    adapters.set(&["adapters", "home", "url"], "mqtt://broker.local:1884");
    adapters.set(&["adapters", "home", "keep_alive"], "60");
    // An adapter is removed.
    adapters.remove(&["adapters", "old"]);
    service.save(&adapters).await;

    assert_file_is(&service.config, "config-after.toml");
    // The written file is one the service loads: its secrets are back in place.
    let loaded = matter_rs_config::load(&service.config, &matter_rs_config::SystemEnvironment)
        .expect("the written configuration loads");
    assert!(!loaded.report.has_errors());
}

#[tokio::test]
async fn devices_are_edited_in_the_devices_file_and_the_configuration_file_stays() {
    let service = service("forms-devices-file", true);
    let configuration = fs::read_to_string(&service.config).unwrap();

    let mut devices = service.open(Section::Devices).await;
    assert_eq!(devices.file, File::Devices);
    devices.add(&["devices"], "desk");
    devices.set(&["devices", "desk", "kind"], "on-off-light");
    devices.set(&["devices", "desk", "adapter"], "home");
    devices.set(&["devices", "desk", "mapping", "source"], "hue/desk");
    devices.set(&["devices", "lamp", "name"], "Desk lamp");
    devices.set(&["devices", "lamp", "mapping", "online"], "reachable");
    devices.remove(&["devices", "fan"]);
    service.save(&devices).await;

    assert_file_is(&service.devices, "devices-after.toml");
    assert_eq!(fs::read_to_string(&service.config).unwrap(), configuration);
    matter_rs_config::load(&service.config, &matter_rs_config::SystemEnvironment)
        .expect("the configuration loads with the written devices file");

    // An edit the service refuses is not written: the form shows the diagnostics instead.
    let mut devices = service.open(Section::Devices).await;
    devices.set(&["devices", "lamp", "adapter"], "nowhere");
    let checked: Validation = service
        .call(Request::validate(devices.file, &devices.text))
        .await
        .unwrap();
    assert!(!checked.valid);
    assert!(
        checked
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("devices.lamp.adapter")),
        "{:?}",
        checked.diagnostics
    );
    let refused: Result<Written, Failure> = service
        .call(Request::write(devices.file, &devices.text, &devices.etag))
        .await;
    assert!(refused.unwrap_err().is_invalid());
    assert_file_is(&service.devices, "devices-after.toml");
}

/// Every key a schema node has, by its path below the node: `url`, `reconnect.initial`.
fn schema_keys(node: Node<'_>, prefix: &str, out: &mut Vec<String>, depth: usize) {
    if depth > 6 {
        return;
    }
    let nodes = match node.shape() {
        Shape::Choice { variants } => variants,
        _ => vec![node],
    };
    for node in nodes {
        let Shape::Object { properties, .. } = node.shape() else {
            continue;
        };
        for property in properties {
            let path = format!("{prefix}{}", property.name);
            schema_keys(property.node, &format!("{path}."), out, depth + 1);
            out.push(path);
        }
    }
}

/// Every key a form shows, by its path below the form's entry.
fn form_keys(field: &Field, prefix: &str, out: &mut Vec<String>) {
    match &field.control {
        Control::Group { fields, .. } => {
            for field in fields {
                let path = format!("{prefix}{}", field.label);
                form_keys(field, &format!("{path}."), out);
                out.push(path);
            }
        }
        Control::Choice {
            inner: Some(inner), ..
        } => form_keys(inner, prefix, out),
        _ => {}
    }
}

#[tokio::test]
async fn the_forms_show_exactly_the_keys_of_the_schemas_the_service_hands_out() {
    let service = service("forms-schema", false);
    let schemas: Schemas = service.call(Request::schema()).await.unwrap();
    let form = service.open(Section::Devices).await;

    // An adapter: the keys of the `mqtt` alternative of the file's schema.
    let adapter_schema = schemas
        .config()
        .property("adapters")
        .and_then(|adapters| adapters.property("any"))
        .expect("the schema of an adapter");
    // A build with several adapter kinds has one alternative for each; `home` is of kind `mqtt`.
    let adapter_schema = match adapter_schema.shape() {
        Shape::Choice { variants } => variants
            .into_iter()
            .find(|variant| variant.property("url").is_some())
            .expect("the alternative of the `mqtt` kind"),
        _ => adapter_schema,
    };
    let mut expected = Vec::new();
    schema_keys(adapter_schema, "", &mut expected, 0);
    assert!(
        expected.contains(&String::from("keep_alive")),
        "{expected:?}"
    );
    assert!(
        expected.contains(&String::from("reconnect.max")),
        "{expected:?}"
    );
    expected.retain(|key| !key.contains('.'));
    let adapters = entries(&form.context, &form.text, Section::Adapters).unwrap();
    let home = adapters.iter().find(|field| field.label == "home").unwrap();
    let mut shown = Vec::new();
    form_keys(home, "", &mut shown);
    shown.retain(|key| !key.contains('.'));
    assert_eq!(
        shown, expected,
        "the top-level keys of an adapter, in the schema's order"
    );

    // A device: the keys of the device's schema, and for `mapping` those of the schema of
    // its adapter's kind, which the file's schema does not contain.
    let device_schema = schemas
        .config()
        .property("devices")
        .and_then(|devices| devices.property("any"))
        .expect("the schema of a device");
    let Shape::Object { properties, .. } = device_schema.shape() else {
        panic!("a device is a table");
    };
    let device_keys: Vec<&str> = properties.iter().map(|property| property.name).collect();
    let mapping_schema = schemas.mapping("mqtt").expect("the mapping schema of mqtt");
    let Shape::Object {
        properties,
        additional,
    } = mapping_schema.shape()
    else {
        panic!("a mapping is a table");
    };
    assert_eq!(additional, Additional::None);
    let mapping_keys: Vec<&str> = properties.iter().map(|property| property.name).collect();
    assert!(mapping_keys.contains(&"source") && mapping_keys.contains(&"items"));

    let devices = entries(&form.context, &form.text, Section::Devices).unwrap();
    assert_eq!(devices.len(), 3);
    for device in &devices {
        let Control::Group { fields, .. } = &device.control else {
            panic!("{}: a table", device.label);
        };
        let labels: Vec<&str> = fields.iter().map(|field| field.label.as_str()).collect();
        assert_eq!(labels, device_keys, "{}", device.label);
        let mapping = fields
            .iter()
            .find(|field| field.label == "mapping")
            .unwrap();
        let Control::Group { fields, open } = &mapping.control else {
            panic!("{}: the mapping is a table", device.label);
        };
        assert!(!open, "the mapping takes the keys of its schema only");
        let labels: Vec<&str> = fields.iter().map(|field| field.label.as_str()).collect();
        assert_eq!(labels, mapping_keys, "{}", device.label);
        // Every field says what the schema says about it.
        for field in fields {
            let described = mapping_schema.property(&field.label).unwrap().description();
            assert_eq!(field.description, described, "{}", field.label);
            assert!(!field.description.is_empty(), "{}", field.label);
        }
    }
}

/// The device form has the layout of a device and the name of a part, from the service's
/// schema, and what is chosen there is written and accepted.
#[tokio::test]
async fn the_device_form_offers_the_layout_and_the_name_of_a_part() {
    let service = service("forms-split", true);
    let mut form = service.open(Section::Devices).await;
    form.add(&["devices"], "strip");
    form.set(&["devices", "strip", "adapter"], "home");
    form.set(&["devices", "strip", "mapping", "source"], "hue/strip");
    form.create(&["devices", "strip", "parts"]);
    for _ in 0..2 {
        form.edit(&Edit::AddItem {
            path: keys(&["devices", "strip", "parts"]),
        });
    }
    let parts = keys(&["devices", "strip", "parts"]);
    let devices = entries(&form.context, &form.text, Section::Devices).unwrap();
    let strip = devices.iter().find(|field| field.label == "strip").unwrap();
    let member = |field: &Field, label: &str| -> Field {
        let Control::Group { fields, .. } = &field.control else {
            panic!("{}: a table", field.label);
        };
        fields
            .iter()
            .find(|field| field.label == label)
            .unwrap_or_else(|| panic!("{}: no field `{label}`", field.label))
            .clone()
    };
    let Control::Select { options, .. } = member(strip, "layout").control else {
        panic!("the layout is a choice of its values");
    };
    assert_eq!(options, ["composed", "split"]);
    let Control::List { items } = member(strip, "parts").control else {
        panic!("the parts are a list");
    };
    assert_eq!(items.len(), 2);
    for item in &items {
        assert!(matches!(
            member(item, "name").control,
            Control::Input { .. }
        ));
    }

    form.set(&["devices", "strip", "layout"], "split");
    for (index, name) in [(0, "Strip left"), (1, "Strip right")] {
        for (key, text) in [("kind", "on-off-light"), ("name", name)] {
            form.edit(&Edit::Set {
                path: parts.index(index).key(key),
                text: text.to_owned(),
            });
        }
    }
    service.save(&form).await;

    let written = fs::read_to_string(&service.devices).unwrap();
    assert!(written.contains("layout = \"split\""), "{written}");
    assert!(written.contains("name = \"Strip right\""), "{written}");
}
