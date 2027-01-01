//! Keeps the hand-written `OpenAPI` document `doc/mgmt-api.openapi.yaml` true: its paths and
//! methods are the routes the router serves, in both directions, and the operations that are
//! open on loopback are exactly the routes that do not always need the token.
//!
//! The document is read with a small reader for the plain block style it is written in
//! (two spaces per level, one key per line), which is all this comparison needs.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use matter_rs_mgmt_api::{Access, routes};

const METHODS: [&str; 8] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];

/// Whether the document's operation is one this build serves: the routes of the controller
/// exist with the Cargo feature `controller` only.
fn served_by_this_build(path: &str) -> bool {
    if path.starts_with("/api/v1/controller/bluetooth/proxy") {
        return cfg!(feature = "ble-proxy");
    }
    if path.starts_with("/api/v1/controller/thread/radio") {
        return cfg!(feature = "thread-radio");
    }
    if path.starts_with("/api/v1/controller/thread") {
        return cfg!(feature = "thread");
    }
    if path.starts_with("/api/v1/controller/groups") {
        return cfg!(feature = "groups");
    }
    if path.starts_with("/api/v1/self-update") {
        return cfg!(feature = "self-update");
    }
    cfg!(feature = "controller") || !path.starts_with("/api/v1/controller")
}

fn document() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../doc/mgmt-api.openapi.yaml");
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()))
        .replace("\r\n", "\n")
}

/// One operation of the document.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Operation {
    method: String,
    path: String,
    /// Whether the operation lists the empty security requirement `{}`: it is served without
    /// a token when none is configured.
    open: bool,
    /// The status codes of the documented answers.
    responses: BTreeSet<String>,
}

/// The operations under the top-level `paths:` key.
fn operations(document: &str) -> Vec<Operation> {
    let mut operations: Vec<Operation> = Vec::new();
    let mut in_paths = false;
    let mut path: Option<String> = None;
    let mut section = "";
    for line in document.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let content = line.trim();
        if indent == 0 {
            in_paths = content == "paths:";
            path = None;
            continue;
        }
        if !in_paths {
            continue;
        }
        match indent {
            2 => {
                let key = content.strip_suffix(':').unwrap_or_else(|| {
                    panic!("a path item is a key on its own line, found {content:?}")
                });
                assert!(key.starts_with('/'), "not a path: {key:?}");
                path = Some(key.to_owned());
            }
            4 => {
                let key = content.strip_suffix(':').unwrap_or(content);
                assert!(
                    METHODS.contains(&key),
                    "{key:?} under {path:?} is not an HTTP method"
                );
                operations.push(Operation {
                    method: key.to_uppercase(),
                    path: path.clone().expect("a method belongs to a path"),
                    open: false,
                    responses: BTreeSet::new(),
                });
                section = "";
            }
            6 => section = content,
            8 if section == "security:" && content == "- {}" => {
                operations.last_mut().expect("an operation").open = true;
            }
            8 if section == "responses:" => {
                let status = content.trim_end_matches(':').trim_matches('"');
                operations
                    .last_mut()
                    .expect("an operation")
                    .responses
                    .insert(status.to_owned());
            }
            _ => {}
        }
    }
    operations.retain(|operation| served_by_this_build(&operation.path));
    operations
}

#[test]
fn openapi_matches_routes() {
    let document = document();
    assert!(
        document.starts_with("openapi: 3.1."),
        "the document is OpenAPI 3.1"
    );

    let documented: BTreeSet<(String, String)> = operations(&document)
        .into_iter()
        .map(|operation| (operation.method, operation.path))
        .collect();
    let served: BTreeSet<(String, String)> = routes()
        .into_iter()
        .map(|route| (route.method.to_string(), route.path))
        .collect();
    assert!(!served.is_empty());

    let undocumented: Vec<_> = served.difference(&documented).collect();
    assert!(
        undocumented.is_empty(),
        "served but missing from doc/mgmt-api.openapi.yaml: {undocumented:?}"
    );
    let unserved: Vec<_> = documented.difference(&served).collect();
    assert!(
        unserved.is_empty(),
        "in doc/mgmt-api.openapi.yaml but not served: {unserved:?}"
    );
}

#[test]
fn openapi_marks_exactly_the_open_routes_as_open() {
    let operations = operations(&document());
    for route in routes() {
        let operation = operations
            .iter()
            .find(|operation| {
                operation.method == route.method.as_str() && operation.path == route.path
            })
            .unwrap_or_else(|| panic!("{} {} is not documented", route.method, route.path));
        assert_eq!(
            operation.open,
            route.access == Access::Read,
            "{} {}: the document and the router disagree on whether it needs the token",
            route.method,
            route.path
        );
    }
}

#[test]
fn every_operation_documents_the_authentication_failures() {
    let operations = operations(&document());
    assert_eq!(operations.len(), routes().len());
    for operation in operations {
        // An operation that only starts something answers 202 and never 200, and one that
        // becomes a WebSocket answers 101.
        assert!(
            ["200", "202", "101"]
                .iter()
                .any(|status| operation.responses.contains(*status)),
            "{} {} documents no successful answer",
            operation.method,
            operation.path
        );
        for status in ["401", "403"] {
            assert!(
                operation.responses.contains(status),
                "{} {} does not document the answer {status}",
                operation.method,
                operation.path
            );
        }
    }
}

#[test]
fn the_reader_finds_operations_in_a_sample() {
    let sample = "openapi: 3.1.0
paths:
  /a:
    get:
      security:
        - token: []
        - {}
      responses:
        \"200\":
          description: fine
        \"401\":
          description: no
    put:
      responses: {}
  /a/b:
    post:
      security:
        - token: []
components:
  schemas:
    get:
      type: object
";
    let found: Vec<(String, String, bool, Vec<String>)> = operations(sample)
        .into_iter()
        .map(|operation| {
            (
                operation.method,
                operation.path,
                operation.open,
                operation.responses.into_iter().collect(),
            )
        })
        .collect();
    let expected = [
        ("GET", "/a", true, vec!["200", "401"]),
        ("PUT", "/a", false, vec![]),
        ("POST", "/a/b", false, vec![]),
    ];
    assert_eq!(found.len(), expected.len(), "{found:?}");
    for (found, expected) in found.iter().zip(expected) {
        assert_eq!(
            (found.0.as_str(), found.1.as_str(), found.2),
            (expected.0, expected.1, expected.2)
        );
        assert_eq!(found.3, expected.3);
    }
}

/// The members of a device that controllers' views depend on are in the `Device` schema.
#[test]
fn openapi_documents_the_layout_and_the_part_names_of_a_device() {
    let document = document();
    let schema = document
        .split_once("\n    Device:\n")
        .and_then(|(_, rest)| rest.split_once("\n    Pairing:\n"))
        .expect("the schema of a device")
        .0;
    assert!(
        schema.contains(
            "\n        layout:\n          type: string\n          enum: [composed, split]\n"
        ),
        "{schema}"
    );
    assert!(
        schema.contains("\n              name:\n                type: string\n"),
        "{schema}"
    );
    assert!(
        schema.contains("required: [key, name, parts, layout, adapter, reachable]"),
        "{schema}"
    );
    // A part's name is absent unless the device is split.
    assert!(schema.contains("required: [kind, label]\n"), "{schema}");
}

#[test]
fn openapi_documents_the_room_a_node_exposure_asks_for() {
    let document = document();
    let schema = document
        .split_once("\n    ControllerNodeExposure:\n")
        .expect("the schema of an exposure")
        .1;
    assert!(
        schema.contains("\n        max_endpoints_needed:\n"),
        "{schema}"
    );
    // It is absent unless a part has no room.
    assert!(
        schema.contains(
            "required: [node, name, topic, mirrored, set, bridged, parts, not_exposed, etag]\n"
        ),
        "{schema}"
    );
}
