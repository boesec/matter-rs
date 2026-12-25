//! The permissions of what a save over the management API leaves behind, under the umask of a
//! hardened service.
//!
//! The umask belongs to the whole process, and the tests of a process run side by side, so the
//! test starts its own binary again under `umask 077` and does its work in that child.

#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;

use axum::Router;
use axum::http::{Method, StatusCode};
use common::{FakeSource, app_over, call, config_text, get, scratch};

const CONFIG: &str = "/api/v1/config";
const DEVICES_FILE: &str = "/api/v1/config/devices-file";

const DEVICES: &str = "[devices.lamp]
kind = \"dimmable-light\"
adapter = \"home\"
mapping = { source = \"hue/lamp\" }
";

/// The name of the test, for the child to run it and nothing else.
const TEST: &str = "a_save_keeps_the_permissions_under_a_restrictive_umask";
/// Set in the child.
const CHILD: &str = "MATTER_RS_FILE_MODE_CHILD";

fn mode(path: &Path) -> u32 {
    fs::metadata(path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        .permissions()
        .mode()
        & 0o777
}

fn set_mode(path: &Path, bits: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(bits)).unwrap();
}

/// Reads what `route` shows and writes it back with a comment added.
async fn save(app: &Router, route: &str) {
    let shown = get(route).authorized().send(app).await;
    assert_eq!(shown.status, StatusCode::OK, "{}", shown.text);
    let text = shown.json()["toml"].as_str().unwrap().to_owned();
    let answer = call(Method::PUT, route)
        .authorized()
        .if_match(shown.header("etag").unwrap())
        .body(format!("{text}# saved\n"))
        .send(app)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
}

async fn saves_under_the_umask() {
    let directory = scratch("file-mode");
    let source = FakeSource::new(&directory);
    let config = source.path.clone();
    fs::write(
        &config,
        format!("devices_file = \"devices.toml\"\n{}", config_text()),
    )
    .unwrap();
    let devices = directory.join("devices.toml");
    let app = app_over(source, true);

    // The umask of the child is in effect.
    let probe = directory.join("probe");
    fs::write(&probe, "x").unwrap();
    assert_eq!(mode(&probe), 0o600, "the umask is not 077");

    // A devices file that the first save creates is readable by its owner only.
    let shown = get(DEVICES_FILE).authorized().send(&app).await;
    let created = call(Method::PUT, DEVICES_FILE)
        .authorized()
        .if_match(shown.header("etag").unwrap())
        .body(DEVICES)
        .send(&app)
        .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text);
    assert_eq!(mode(&devices), 0o600);

    // Whatever bits a file has, the file and its backup have them after a save. The second
    // round also replaces an existing backup.
    for (config_bits, devices_bits) in [(0o640, 0o660), (0o604, 0o640), (0o400, 0o600)] {
        set_mode(&config, config_bits);
        set_mode(&devices, devices_bits);
        for (route, path, bits) in [
            (CONFIG, &config, config_bits),
            (DEVICES_FILE, &devices, devices_bits),
        ] {
            save(&app, route).await;
            let mut backup = path.clone().into_os_string();
            backup.push(".bak");
            for file in [path.as_path(), Path::new(&backup)] {
                assert_eq!(mode(file), bits, "{}: {:o} expected", file.display(), bits);
            }
        }
    }
    let _ = fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn a_save_keeps_the_permissions_under_a_restrictive_umask() {
    if std::env::var_os(CHILD).is_some() {
        saves_under_the_umask().await;
        return;
    }
    let output = Command::new("sh")
        .args(["-c", "umask 077; exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", TEST, "--nocapture"])
        .env(CHILD, "1")
        .output()
        .expect("start the test binary again");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // The count guards against a child that ran nothing, which would succeed as well.
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "the child failed:\n{stdout}\n{stderr}"
    );
}
