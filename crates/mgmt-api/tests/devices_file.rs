//! The schema endpoint and the devices file over the management API: reading, checking and
//! writing the file a configuration names with `devices_file`.

mod common;

use std::fs;
use std::path::PathBuf;

use axum::Router;
use axum::http::{Method, StatusCode};
use common::{FakeSource, app, app_over, assert_no_secret, call, config_text, get, scratch};
use serde_json::json;

const SCHEMA: &str = "/api/v1/config/schema";
const DEVICES_FILE: &str = "/api/v1/config/devices-file";
const VALIDATE: &str = "/api/v1/config/devices-file/validate";

const DEVICES: &str = "# kept by hand
[devices.lamp]
kind = \"dimmable-light\"
adapter = \"home\"
mapping = { source = \"hue/lamp\" } # the desk lamp
";

fn put(path: &str) -> common::Call {
    call(Method::PUT, path)
}

fn post(path: &str) -> common::Call {
    call(Method::POST, path)
}

/// A router over a configuration that names `devices.toml` next to it, and the paths of the
/// configuration and the devices file. The devices file exists when `devices` is given.
fn app_with_devices(name: &str, devices: Option<&str>) -> (Router, PathBuf, PathBuf) {
    let directory = scratch(name);
    let source = FakeSource::new(&directory);
    let config = source.path.clone();
    common::write_private(
        &config,
        &format!("devices_file = \"devices.toml\"\n{}", config_text()),
    );
    let path = directory.join("devices.toml");
    if let Some(devices) = devices {
        common::write_private(&path, devices);
    }
    (app_over(source, true), config, path)
}

async fn current_etag(app: &Router) -> String {
    let answer = get(DEVICES_FILE).authorized().send(app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    answer.header("etag").expect("an entity tag").to_owned()
}

#[tokio::test]
async fn the_schema_describes_the_file_and_the_mappings() {
    let (app, _) = app("schema", false);
    let answer = get(SCHEMA).send(&app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    let body = answer.json();
    assert_eq!(body["config"], matter_rs_config::config_schema());
    assert_eq!(body["config"]["properties"]["adapters"]["type"], "object");
    assert_eq!(
        body["mappings"]["mqtt"]["properties"]["source"]["type"],
        "string"
    );
    assert_eq!(
        body["mappings"].as_object().map(serde_json::Map::len),
        Some(matter_rs_config::mapping_schemas().len())
    );
}

#[tokio::test]
async fn a_configuration_without_a_devices_file_has_none() {
    let (app, _) = app("none", true);
    for answer in [
        get(DEVICES_FILE).authorized().send(&app).await,
        post(VALIDATE).authorized().body(DEVICES).send(&app).await,
        put(DEVICES_FILE)
            .authorized()
            .if_match("\"0\"")
            .body(DEVICES)
            .send(&app)
            .await,
    ] {
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{}", answer.text);
        assert_eq!(answer.json()["error"], "no_devices_file");
    }
}

#[tokio::test]
async fn the_devices_file_is_shown_with_its_entity_tag() {
    let (app, _, path) = app_with_devices("shown", Some(DEVICES));
    let answer = get(DEVICES_FILE).authorized().send(&app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    let body = answer.json();
    assert_eq!(body["path"], path.display().to_string());
    assert_eq!(body["exists"], true);
    assert_eq!(body["toml"], DEVICES);
    assert_eq!(body["devices"]["lamp"]["mapping"]["source"], "hue/lamp");
    assert_eq!(body["redacted"], "<redacted>");
    assert_eq!(answer.header("etag"), body["etag"].as_str());
    assert_no_secret(&answer.text, "the devices file");

    // Without the token there is no answer when one is configured.
    let answer = get(DEVICES_FILE).send(&app).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_devices_file_that_does_not_exist_yet_is_empty_and_the_first_write_creates_it() {
    let (app, _, path) = app_with_devices("created", None);
    let answer = get(DEVICES_FILE).authorized().send(&app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    let body = answer.json();
    assert_eq!(body["exists"], false);
    assert_eq!(body["toml"], "");
    assert_eq!(body["devices"], json!({}));
    let etag = body["etag"].as_str().unwrap().to_owned();

    let answer = put(DEVICES_FILE)
        .authorized()
        .if_match(&etag)
        .body(DEVICES)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    let body = answer.json();
    assert_eq!(body["path"], path.display().to_string());
    assert!(body.get("backup").is_none(), "{body}");
    assert_eq!(fs::read_to_string(&path).unwrap(), DEVICES);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    assert_eq!(current_etag(&app).await, body["etag"].as_str().unwrap());
}

#[tokio::test]
async fn validate_checks_the_file_as_a_part_of_the_configuration() {
    let (app, config, path) = app_with_devices("validate", Some(DEVICES));
    let answer = post(VALIDATE).authorized().body(DEVICES).send(&app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json()["valid"], true, "{}", answer.text);

    // An adapter the configuration does not have, and a key that does not belong in the file:
    // both are reported at their place in the devices file.
    let wrong = DEVICES.replace("adapter = \"home\"", "adapter = \"nowhere\"") + "[node]\n";
    let answer = post(VALIDATE).authorized().body(wrong).send(&app).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    let body = answer.json();
    assert_eq!(body["valid"], false);
    let diagnostics = body["diagnostics"].as_array().unwrap();
    assert!(diagnostics.len() >= 2, "{body}");
    for diagnostic in diagnostics {
        assert_eq!(diagnostic["file"], path.display().to_string(), "{body}");
        assert_eq!(diagnostic["severity"], "error");
    }
    assert!(
        diagnostics.iter().any(|diagnostic| diagnostic["line"] == 4
            && diagnostic["message"]
                .as_str()
                .unwrap()
                .contains("devices.lamp.adapter")),
        "{body}"
    );

    // A device both files define is reported in both, each under its own name.
    let mut main = fs::read_to_string(&config).unwrap();
    main.push_str("\n[devices.lamp]\nkind = \"on-off-light\"\nadapter = \"home\"\nmapping = { source = \"hue/other\" }\n");
    common::write_private(&config, &main);
    let answer = post(VALIDATE).authorized().body(DEVICES).send(&app).await;
    let body = answer.json();
    assert_eq!(body["valid"], false, "{body}");
    let files: Vec<&str> = body["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|diagnostic| diagnostic["file"].as_str().unwrap())
        .collect();
    assert!(
        files.contains(&config.display().to_string().as_str()),
        "{body}"
    );
    assert!(
        files.contains(&path.display().to_string().as_str()),
        "{body}"
    );
    assert_no_secret(&answer.text, "the diagnostics");

    // Nothing was written by any of this.
    assert_eq!(fs::read_to_string(&path).unwrap(), DEVICES);
}

#[tokio::test]
async fn put_writes_the_file_keeps_a_backup_and_needs_the_current_entity_tag() {
    let (app, config, path) = app_with_devices("put", Some(DEVICES));
    let main = fs::read_to_string(&config).unwrap();
    let etag = current_etag(&app).await;
    let changed = DEVICES.replace("hue/lamp", "hue/desk");

    // No entity tag, a stale one.
    let answer = put(DEVICES_FILE)
        .authorized()
        .body(changed.clone())
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::PRECONDITION_REQUIRED);
    assert_eq!(answer.json()["error"], "if_match_required");
    for stale in ["\"0000000000000000\"", "*"] {
        let answer = put(DEVICES_FILE)
            .authorized()
            .if_match(stale)
            .body(changed.clone())
            .send(&app)
            .await;
        assert_eq!(answer.status, StatusCode::PRECONDITION_FAILED, "{stale}");
        assert_eq!(answer.json()["error"], "devices_file_changed");
        assert_eq!(answer.header("etag"), Some(etag.as_str()));
    }

    // An invalid file is not written.
    let answer = put(DEVICES_FILE)
        .authorized()
        .if_match(&etag)
        .body(DEVICES.replace("\"home\"", "\"nowhere\""))
        .send(&app)
        .await;
    assert_eq!(
        answer.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        answer.text
    );
    let body = answer.json();
    assert_eq!(body["error"], "invalid_devices_file");
    assert!(!body["diagnostics"].as_array().unwrap().is_empty());
    assert_eq!(fs::read_to_string(&path).unwrap(), DEVICES);

    // The write: the file, its backup, the new tag; the configuration file is untouched.
    let answer = put(DEVICES_FILE)
        .authorized()
        .if_match(&etag)
        .body(changed.clone())
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    let body = answer.json();
    let backup = path.with_file_name("devices.toml.bak");
    assert_eq!(body["backup"], backup.display().to_string());
    assert_eq!(body["restart_required"], true);
    assert_eq!(fs::read_to_string(&path).unwrap(), changed);
    assert_eq!(fs::read_to_string(&backup).unwrap(), DEVICES);
    assert_eq!(fs::read_to_string(&config).unwrap(), main);
    let new_etag = answer.header("etag").unwrap().to_owned();
    assert_ne!(new_etag, etag);
    assert_eq!(current_etag(&app).await, new_etag);

    // The old tag is stale now.
    let answer = put(DEVICES_FILE)
        .authorized()
        .if_match(&etag)
        .body(DEVICES)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(fs::read_to_string(&path).unwrap(), changed);
}

#[tokio::test]
async fn writing_the_devices_file_always_needs_the_token() {
    // With a token configured: not without presenting it.
    let (app, _, path) = app_with_devices("token", Some(DEVICES));
    let etag = current_etag(&app).await;
    let answer = put(DEVICES_FILE)
        .if_match(&etag)
        .body(DEVICES)
        .send(&app)
        .await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);

    // Without a token configured: reading and checking are open locally, writing is not.
    let directory = scratch("no-token");
    let source = FakeSource::new(&directory);
    common::write_private(
        &source.path,
        &format!("devices_file = \"devices.toml\"\n{}", config_text()),
    );
    common::write_private(&directory.join("devices.toml"), DEVICES);
    let open = app_over(source, false);
    let shown = get(DEVICES_FILE).send(&open).await;
    assert_eq!(shown.status, StatusCode::OK, "{}", shown.text);
    let checked = post(VALIDATE).body(DEVICES).send(&open).await;
    assert_eq!(checked.status, StatusCode::OK, "{}", checked.text);
    let answer = put(DEVICES_FILE)
        .if_match(shown.header("etag").unwrap())
        .body(DEVICES.replace("lamp", "desk"))
        .send(&open)
        .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(answer.json()["error"], "token_required");
    assert_eq!(fs::read_to_string(&path).unwrap(), DEVICES);
    assert_eq!(
        fs::read_to_string(directory.join("devices.toml")).unwrap(),
        DEVICES
    );
}

#[tokio::test]
async fn a_devices_file_that_is_not_toml_is_not_shown() {
    let (app, _, _) = app_with_devices("broken", Some("[devices.lamp\n"));
    let answer = get(DEVICES_FILE).authorized().send(&app).await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    let body = answer.json();
    assert_eq!(body["error"], "devices_file_not_shown");
    assert!(!body["diagnostics"].as_array().unwrap().is_empty());
}
