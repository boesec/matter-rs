//! Firmware updates through the one interface the control socket and the management API
//! call, on simulated devices: found in a folder and in a ledger that a local HTTP server
//! stands in for, installed on request, cancelled, and kept across a restart.
//!
//! These tests run on the real clock: the HTTP client's timeouts would fire at once on a
//! paused one. Nothing here waits for a time to pass; every wait is for a condition.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use matter_rs_adapter_api::controlled::{
    ControlledDevices, ControlledHub, ControlledState, SetError, UpdateAvailability, UpdateSource,
};
use matter_rs_engine::testing::update::{TestImage, sha256};
use matter_rs_engine::testing::{FakeDevice, FakeDeviceConfig, FakeEndpoint, FakeUpdateBehaviour};
use matter_rs_engine::{
    AttestationPolicy, ClusterId, EndpointId, NodeId, ProductId, Storage as _, VendorId,
};
use matter_rs_paa::Ledger;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use super::{World, code_of, node_of, settings, subscribed, until};
use crate::control::protocol::{ErrorCode, Request};
use crate::controller::updates::{self, CACHE_DIR, UPDATES_KEY};
use crate::controller::{ControllerService, Settings};

const VENDOR: u16 = 0xFFF1;
const PRODUCT: u16 = 0x8001;

/// A folder of this test alone, empty.
fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("matter-rs-updates-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a folder");
    dir
}

fn image(version: u32) -> TestImage {
    TestImage::new(VendorId::new(VENDOR), ProductId::new(PRODUCT), version)
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let group = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let sextets = [
            group[0] >> 2,
            ((group[0] & 0x03) << 4) | (group[1] >> 4),
            ((group[1] & 0x0F) << 2) | (group[2] >> 6),
            group[2] & 0x3F,
        ];
        for (index, sextet) in sextets.iter().enumerate() {
            if index <= chunk.len() {
                text.push(char::from(ALPHABET[usize::from(*sextet)]));
            } else {
                text.push('=');
            }
        }
    }
    text
}

type Routes = Arc<Mutex<HashMap<String, (u16, Vec<u8>)>>>;

/// A local HTTP/1.1 server that stands in for the ledger and for a vendor's file server.
/// What it has no answer for is not found.
struct Server {
    url: String,
    routes: Routes,
    hits: Arc<Mutex<Vec<String>>>,
    /// The paths whose answer stops after its first half and never ends.
    stalled: Arc<Mutex<HashSet<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let url = format!("http://{}", listener.local_addr().expect("an address"));
        let routes: Routes = Arc::default();
        let hits: Arc<Mutex<Vec<String>>> = Arc::default();
        let stalled: Arc<Mutex<HashSet<String>>> = Arc::default();
        let (task_routes, task_hits, task_stalled) =
            (routes.clone(), hits.clone(), stalled.clone());
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (routes, hits, stalled) =
                    (task_routes.clone(), task_hits.clone(), task_stalled.clone());
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&buffer[..n]),
                        }
                    }
                    let request = String::from_utf8_lossy(&request);
                    let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
                    hits.lock().unwrap().push(path.clone());
                    let (status, body) = routes
                        .lock()
                        .unwrap()
                        .get(&path)
                        .cloned()
                        .unwrap_or((404, b"{}".to_vec()));
                    let head = format!(
                        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    if stalled.lock().unwrap().contains(&path) {
                        let _ = stream.write_all(&body[..body.len() / 2]).await;
                        let _ = stream.flush().await;
                        // The connection stays open until the client gives up.
                        let mut rest = Vec::new();
                        let _ = stream.read_to_end(&mut rest).await;
                        return;
                    }
                    let _ = stream.write_all(&body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self {
            url,
            routes,
            hits,
            stalled,
            task,
        }
    }

    fn answer(&self, path: &str, status: u16, body: Vec<u8>) {
        self.routes
            .lock()
            .unwrap()
            .insert(path.to_owned(), (status, body));
    }

    /// The list of the versions of the test product.
    fn versions(&self, versions: &[u32]) {
        self.answer(
            &format!("/dcl/model/versions/{VENDOR}/{PRODUCT}"),
            200,
            json!({ "modelVersions": {
                "vid": VENDOR, "pid": PRODUCT, "softwareVersions": versions,
            }})
            .to_string()
            .into_bytes(),
        );
    }

    /// The record of a version, with `more` on top of what every record has.
    fn record(&self, version: u32, more: Value) {
        let mut record = json!({
            "vid": VENDOR,
            "pid": PRODUCT,
            "softwareVersion": version,
            "softwareVersionString": format!("{version}.0"),
            "softwareVersionValid": true,
            "minApplicableSoftwareVersion": 0,
            "maxApplicableSoftwareVersion": version - 1,
            "releaseNotesUrl": "https://example.org/notes",
        });
        if let (Value::Object(record), Value::Object(more)) = (&mut record, more) {
            record.extend(more);
        }
        self.answer(
            &format!("/dcl/model/versions/{VENDOR}/{PRODUCT}/{version}"),
            200,
            json!({ "modelVersion": record }).to_string().into_bytes(),
        );
    }

    /// The record of a version with a file of this server: what a vendor enters.
    fn record_with_file(&self, version: u32, file: &[u8]) {
        let path = format!("/files/{version}.ota");
        self.answer(&path, 200, file.to_vec());
        self.record(version, self.file_members(&path, file));
    }

    fn file_members(&self, path: &str, file: &[u8]) -> Value {
        json!({
            "otaUrl": format!("{}{path}", self.url),
            "otaFileSize": file.len().to_string(),
            "otaChecksum": base64(&sha256(file)),
            "otaChecksumType": 1,
        })
    }

    /// From now on the answer for `path` stops after its first half.
    fn stall(&self, path: &str) {
        self.stalled.lock().unwrap().insert(path.to_owned());
    }

    fn hits(&self) -> Vec<String> {
        self.hits.lock().unwrap().clone()
    }

    fn file_hits(&self) -> usize {
        self.hits()
            .iter()
            .filter(|path| path.starts_with("/files/"))
            .count()
    }

    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Settings with the updates of a test: its own folder of copies, a quick look around.
fn with_updates(name: &str, change: impl FnOnce(&mut updates::Settings)) -> Settings {
    let mut settings = settings(8, AttestationPolicy::strict());
    settings.updates.cache_dir = folder(&format!("{name}-state")).join(CACHE_DIR);
    settings.updates.tick = Duration::from_millis(20);
    change(&mut settings.updates);
    settings
}

fn asks(settings: &mut updates::Settings, server: &Server) {
    settings.check = true;
    settings.ledgers = vec![Ledger::at("stand-in", &server.url)];
}

fn updatable(world: &World, discriminator: u16) -> FakeDevice {
    world
        .fake
        .add_device(FakeDeviceConfig::updatable(discriminator))
}

/// Waits until the update of `node` has ended, and returns the node.
async fn ended(service: &ControllerService, node: u64) -> Value {
    until(
        service,
        || Request::UpdateStatus(node),
        |status| status["update"].is_null() && !status["last"].is_null(),
    )
    .await
}

fn install(node: u64, version: u32) -> Request {
    Request::UpdateInstall { node, version }
}

/// The files of a folder with their contents, sorted.
fn contents(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
        .expect("the folder")
        .map(|entry| {
            let entry = entry.expect("an entry");
            (
                entry.file_name().to_string_lossy().into_owned(),
                std::fs::read(entry.path()).expect("a file"),
            )
        })
        .collect();
    files.sort();
    files
}

/// Whether the service's folder of copies holds nothing.
fn cache_is_empty(settings: &Settings) -> bool {
    match std::fs::read_dir(&settings.updates.cache_dir) {
        Ok(entries) => entries.count() == 0,
        Err(_) => true,
    }
}

#[tokio::test]
async fn an_update_from_the_folder_is_installed_on_request_and_nothing_else() {
    let dir = folder("folder-install");
    std::fs::write(dir.join("light-2.ota"), image(2).build()).unwrap();
    std::fs::write(dir.join("broken.ota"), b"this is no image").unwrap();
    std::fs::write(dir.join("notes.txt"), b"not looked at").unwrap();
    let before = contents(&dir);
    let settings = with_updates("folder-install", |updates| updates.dir = Some(dir.clone()));
    let world = World::new();
    let host = world.start_with(settings.clone()).await;
    let service = host.service();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;

    let all = service.call(Request::Updates).await.expect("the updates");
    let listed = &all["nodes"][0];
    assert_eq!(listed["node"], node);
    assert_eq!(listed["installed"]["version"], 1);
    assert_eq!(listed["updatable"], true);
    assert_eq!(listed["availability"], "available");
    assert_eq!(listed["found"]["version"], 2);
    assert_eq!(listed["found"]["source"], "folder");
    assert_eq!(listed["found"]["file"], "light-2.ota");
    assert_eq!(all["folder"]["images"], 1);
    // The broken file is named and left out; the other file is none of ours.
    let problems = all["folder"]["problems"].as_array().expect("problems");
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0]["file"], "broken.ota");
    assert_eq!(all["ledger"]["check"], false);
    assert!(all["in_progress"].is_null());

    // Only the version that was found is installed.
    let refused = service.call(install(node, 3)).await;
    assert_eq!(code_of(refused), ErrorCode::UpdateNotFound);
    assert_eq!(device.software_version(), Some(1));
    assert_eq!(
        code_of(service.call(install(99, 2)).await),
        ErrorCode::UnknownNode
    );

    let begun = service.call(install(node, 2)).await.expect("it begins");
    assert_eq!(begun["update"]["version"], 2);
    assert_eq!(begun["update"]["source"], "folder");
    let after = ended(&service, node).await;
    assert_eq!(after["last"]["end"], "updated");
    assert_eq!(after["last"]["version"], 2);
    assert_eq!(after["last"]["from_version"], 1);
    assert_eq!(after["last"]["source"], "folder");
    assert_eq!(device.software_version(), Some(2));

    // What the device runs now is what is shown, and nothing says "up to date" without a
    // source that could know.
    let now = until(
        &service,
        || Request::UpdateStatus(node),
        |status| status["installed"]["version"] == 2,
    )
    .await;
    assert_eq!(now["availability"], "no-information");
    assert!(now["found"].is_null());

    // The owner's files are as they were, and the service's copy is gone.
    assert_eq!(contents(&dir), before);
    assert!(cache_is_empty(&settings));
    host.stop().await;
}

#[tokio::test]
async fn a_new_file_in_the_folder_is_noticed_without_a_restart() {
    let dir = folder("folder-new");
    let settings = with_updates("folder-new", |updates| updates.dir = Some(dir.clone()));
    let world = World::new();
    let host = world.start_with(settings).await;
    let service = host.service();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;

    let nothing = service.call(Request::UpdateStatus(node)).await.unwrap();
    assert_eq!(nothing["availability"], "no-information");

    // One for another product, one that does not apply to what the device runs, and the
    // one that fits.
    let other = TestImage::new(VendorId::new(VENDOR), ProductId::new(0x1234), 9).build();
    std::fs::write(dir.join("other-product.ota"), other).unwrap();
    std::fs::write(
        dir.join("from-5.ota"),
        image(7).applicable_to(Some(5), None).build(),
    )
    .unwrap();
    std::fs::write(dir.join("fits.OTA"), image(3).build()).unwrap();
    let found = service.call(Request::UpdateStatus(node)).await.unwrap();
    assert_eq!(found["availability"], "available");
    assert_eq!(found["found"]["version"], 3);
    assert_eq!(found["found"]["file"], "fits.OTA");

    // A plain light has no requestor cluster: nothing is offered to it.
    let plain = world.light(2);
    let plain_node = node_of(&service, &plain).await;
    let status = service
        .call(Request::UpdateStatus(plain_node))
        .await
        .unwrap();
    assert_eq!(status["updatable"], false);
    assert_eq!(status["availability"], "not-supported");
    assert!(status["found"].is_null());
    assert_eq!(
        code_of(service.call(install(plain_node, 3)).await),
        ErrorCode::UpdateNotFound
    );
    host.stop().await;
}

#[tokio::test]
async fn a_requestor_on_an_endpoint_of_its_own_is_updated_as_well() {
    let dir = folder("requestor-endpoint");
    std::fs::write(dir.join("two.ota"), image(2).build()).unwrap();
    let settings = with_updates("requestor-endpoint", |updates| {
        updates.dir = Some(dir.clone());
    });
    let world = World::new();
    let host = world.start_with(settings).await;
    let service = host.service();
    // As matter.js builds a device: the requestor is not on the root endpoint.
    let mut config = FakeDeviceConfig::updatable(1);
    let root = config
        .endpoints
        .iter_mut()
        .find(|endpoint| endpoint.id == EndpointId::new(0))
        .expect("a root endpoint");
    let at = root
        .clusters
        .iter()
        .position(|cluster| cluster.id == ClusterId::new(0x002A))
        .expect("the requestor cluster");
    let requestor = root.clusters.remove(at);
    config.endpoints.push(FakeEndpoint {
        id: EndpointId::new(2),
        clusters: vec![requestor],
    });
    let device = world.fake.add_device(config);
    let node = node_of(&service, &device).await;

    let found = service.call(Request::UpdateStatus(node)).await.unwrap();
    assert_eq!(found["updatable"], true, "{found}");
    assert_eq!(found["availability"], "available");
    service.call(install(node, 2)).await.expect("it begins");
    let after = ended(&service, node).await;
    assert_eq!(after["last"]["end"], "updated", "{after}");
    assert_eq!(device.software_version(), Some(2));
    host.stop().await;
}

#[tokio::test]
async fn the_ledger_is_asked_by_itself_and_its_file_fetched_only_for_an_installation() {
    let server = Server::start().await;
    // The newest version has no file: the one below it is found.
    let file = image(2).build();
    server.versions(&[1, 2, 3]);
    server.record_with_file(2, &file);
    server.record(3, json!({ "maxApplicableSoftwareVersion": 2 }));
    let settings = with_updates("ledger-install", |updates| asks(updates, &server));
    let world = World::new();
    let host = world.start_with(settings.clone()).await;
    let service = host.service();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;

    // Nobody asked for a check: the service looks by itself once it knows the product.
    let found = until(
        &service,
        || Request::UpdateStatus(node),
        |status| status["availability"] == "available",
    )
    .await;
    assert_eq!(found["found"]["version"], 2);
    assert_eq!(found["found"]["version_string"], "2.0");
    assert_eq!(found["found"]["source"], "ledger");
    assert_eq!(found["found"]["ledger"], "stand-in");
    assert_eq!(found["found"]["size"], file.len());
    assert_eq!(found["found"]["release_notes"], "https://example.org/notes");
    assert!(found["checked"]["time"].is_u64());
    assert!(found["checked"]["error"].is_null());
    // No file is fetched before an installation.
    assert_eq!(server.file_hits(), 0);

    service.call(install(node, 2)).await.expect("it begins");
    let after = ended(&service, node).await;
    assert_eq!(after["last"]["end"], "updated", "{after}");
    assert_eq!(after["last"]["source"], "ledger");
    assert_eq!(device.software_version(), Some(2));
    assert_eq!(server.file_hits(), 1);
    assert!(cache_is_empty(&settings));

    // Now on version 2: version 3 applies to it, and has no file.
    until(
        &service,
        || Request::UpdateStatus(node),
        |status| status["installed"]["version"] == 2,
    )
    .await;
    let checked = service
        .call(Request::UpdateCheck(Some(node)))
        .await
        .expect("the check");
    assert_eq!(checked["availability"], "newer-without-file");
    assert_eq!(checked["newer"]["version"], 3);
    assert!(checked["newer"]["reason"].is_string());
    assert!(checked["found"].is_null());
    assert_eq!(
        code_of(service.call(install(node, 3)).await),
        ErrorCode::UpdateNotFound
    );
    host.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn no_record_is_no_information_and_a_ledger_that_fails_keeps_what_was_known() {
    let server = Server::start().await;
    let settings = with_updates("ledger-fails", |updates| {
        asks(updates, &server);
        // Only checks that are asked for, so that the test decides when.
        updates.tick = Duration::from_secs(3600);
    });
    let world = World::new();
    let host = world.start_with(settings).await;
    let service = host.service();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;

    // The ledger has never heard of the product.
    let unknown = service
        .call(Request::UpdateCheck(Some(node)))
        .await
        .unwrap();
    assert_eq!(unknown["availability"], "no-information");
    assert!(unknown["checked"]["error"].is_null());

    // It lists the version the device runs and nothing newer: that is up to date.
    server.versions(&[1]);
    let current = service
        .call(Request::UpdateCheck(Some(node)))
        .await
        .unwrap();
    assert_eq!(current["availability"], "up-to-date");

    server.versions(&[1, 2]);
    server.record_with_file(2, &image(2).build());
    let found = service.call(Request::UpdateCheck(None)).await.unwrap();
    assert_eq!(found["nodes"][0]["availability"], "available");
    assert!(found["ledger"]["last_check"]["error"].is_null());
    let known_since = found["nodes"][0]["known_since"].clone();
    assert!(known_since.is_u64());

    // The ledger fails: the request does not, and what was known stays, with the failure.
    server.answer(
        &format!("/dcl/model/versions/{VENDOR}/{PRODUCT}"),
        500,
        b"down".to_vec(),
    );
    let failed = service
        .call(Request::UpdateCheck(Some(node)))
        .await
        .unwrap();
    assert_eq!(failed["availability"], "available");
    assert_eq!(failed["found"]["version"], 2);
    assert!(failed["checked"]["error"].is_string(), "{failed}");
    assert_eq!(failed["known_since"], known_since);
    let all = service.call(Request::Updates).await.unwrap();
    assert!(all["ledger"]["last_check"]["error"].is_string());

    // An answer about another product is a failure too, not a finding.
    server.answer(
        &format!("/dcl/model/versions/{VENDOR}/{PRODUCT}"),
        200,
        json!({ "modelVersions": { "vid": VENDOR, "pid": 7, "softwareVersions": [9] } })
            .to_string()
            .into_bytes(),
    );
    let foreign = service
        .call(Request::UpdateCheck(Some(node)))
        .await
        .unwrap();
    assert_eq!(foreign["found"]["version"], 2);
    assert!(foreign["checked"]["error"].is_string());

    assert_eq!(
        code_of(service.call(Request::UpdateCheck(Some(99))).await),
        ErrorCode::UnknownNode
    );
    host.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn a_version_the_ledger_lists_without_a_record_is_never_up_to_date() {
    let server = Server::start().await;
    // Version 2 is in the list, and its record is answered 404.
    server.versions(&[1, 2]);
    let settings = with_updates("ledger-no-record", |updates| {
        asks(updates, &server);
        updates.tick = Duration::from_secs(3600);
    });
    let world = World::new();
    let host = world.start_with(settings).await;
    let service = host.service();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;

    let status = service
        .call(Request::UpdateCheck(Some(node)))
        .await
        .unwrap();
    assert_eq!(status["availability"], "newer-without-file", "{status}");
    assert_eq!(status["newer"]["version"], 2);
    assert_eq!(
        status["newer"]["reason"],
        "the ledger lists it and has no details about it"
    );
    assert!(status["found"].is_null());
    // The ledger answered everything it was asked: that is no failure.
    assert!(status["checked"]["error"].is_null());
    assert_eq!(
        code_of(service.call(install(node, 2)).await),
        ErrorCode::UpdateNotFound
    );
    host.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn a_record_that_cannot_be_read_costs_only_itself() {
    let server = Server::start().await;
    let record = format!("/dcl/model/versions/{VENDOR}/{PRODUCT}/3");
    server.versions(&[1, 2, 3]);
    server.answer(&record, 200, b"this is no JSON".to_vec());
    server.record_with_file(2, &image(2).build());
    let settings = with_updates("ledger-bad-record", |updates| {
        asks(updates, &server);
        updates.tick = Duration::from_secs(3600);
    });
    let world = World::new();
    let host = world.start_with(settings).await;
    let service = host.service();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;
    let check = || service.call(Request::UpdateCheck(Some(node)));

    // The version below is found, and the state names the one that could not be read.
    let status = check().await.unwrap();
    assert_eq!(status["found"]["version"], 2, "{status}");
    let error = status["checked"]["error"].as_str().expect("an error");
    assert!(error.contains("ledger stand-in: version 3:"), "{error}");
    let all = service.call(Request::Updates).await.unwrap();
    assert!(all["ledger"]["last_check"]["error"].is_string());

    // With nothing else to install it is shown, and never as up to date.
    server.versions(&[1, 3]);
    let status = check().await.unwrap();
    assert_eq!(status["availability"], "newer-without-file", "{status}");
    assert_eq!(status["newer"]["version"], 3);

    // Once it was read, a failure takes nothing away that is known.
    server.record_with_file(3, &image(3).build());
    let status = check().await.unwrap();
    assert_eq!(status["found"]["version"], 3);
    assert!(status["checked"]["error"].is_null());
    server.answer(&record, 500, b"down".to_vec());
    let status = check().await.unwrap();
    assert_eq!(status["found"]["version"], 3, "{status}");
    assert!(status["checked"]["error"].is_string());
    host.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn a_ledger_that_fails_does_not_hide_what_the_other_has() {
    let (down, up) = (Server::start().await, Server::start().await);
    let list = format!("/dcl/model/versions/{VENDOR}/{PRODUCT}");
    down.answer(&list, 500, b"down".to_vec());
    up.versions(&[1, 2]);
    up.record_with_file(2, &image(2).build());
    let settings = with_updates("ledger-of-two", |updates| {
        updates.check = true;
        updates.ledgers = vec![
            Ledger::at("first", &down.url),
            Ledger::at("second", &up.url),
        ];
        updates.tick = Duration::from_secs(3600);
    });
    let world = World::new();
    let host = world.start_with(settings).await;
    let service = host.service();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;
    let check = || service.call(Request::UpdateCheck(Some(node)));

    let status = check().await.unwrap();
    assert_eq!(status["found"]["version"], 2, "{status}");
    assert_eq!(status["found"]["ledger"], "second");
    let error = status["checked"]["error"].as_str().expect("an error");
    assert!(error.contains("ledger first:"), "{error}");
    assert!(!error.contains("ledger second:"), "{error}");

    // Nothing newer in the ledger that answers: the other one may know something.
    up.versions(&[1]);
    let status = check().await.unwrap();
    assert_eq!(status["availability"], "unknown", "{status}");

    // Both answer: now it is known.
    down.versions(&[1]);
    let status = check().await.unwrap();
    assert_eq!(status["availability"], "up-to-date", "{status}");
    assert!(status["checked"]["error"].is_null());
    host.stop().await;
    down.stop().await;
    up.stop().await;
}

#[tokio::test]
async fn what_could_not_be_read_is_asked_for_again_by_itself() {
    let server = Server::start().await;
    server.versions(&[1, 2]);
    server.answer(
        &format!("/dcl/model/versions/{VENDOR}/{PRODUCT}/2"),
        500,
        b"down".to_vec(),
    );
    let settings = with_updates("ledger-again", |updates| {
        asks(updates, &server);
        updates.retry = Duration::from_millis(50);
    });
    let world = World::new();
    let host = world.start_with(settings).await;
    let service = host.service();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;
    until(
        &service,
        || Request::UpdateStatus(node),
        |status| status["availability"] == "newer-without-file",
    )
    .await;

    // Nobody asks for a check: the service comes back to it, long before the period ends.
    server.record_with_file(2, &image(2).build());
    let status = until(
        &service,
        || Request::UpdateStatus(node),
        |status| status["availability"] == "available",
    )
    .await;
    assert!(status["checked"]["error"].is_null(), "{status}");
    host.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn what_the_ledger_states_wrongly_is_never_installed() {
    let server = Server::start().await;
    let good = image(2).build();
    server.versions(&[1, 2, 3, 4, 5, 6, 7, 8]);
    // 8: withdrawn by the vendor. 7: does not apply to version 1. 6: no size. 5: a file
    // elsewhere over plain HTTP. 4: larger than the limit.
    server.record_with_file(8, &image(8).build());
    server.record(8, {
        let mut members = server.file_members("/files/8.ota", &image(8).build());
        members["softwareVersionValid"] = json!(false);
        members
    });
    server.record(7, {
        let mut members = server.file_members("/files/7.ota", &image(7).build());
        members["minApplicableSoftwareVersion"] = json!(5);
        members
    });
    server.record(6, {
        let mut members = server.file_members("/files/6.ota", &image(6).build());
        members.as_object_mut().unwrap().remove("otaFileSize");
        members
    });
    server.record(5, {
        let mut members = server.file_members("/files/5.ota", &image(5).build());
        members["otaUrl"] = json!("http://files.example.org/5.ota");
        members
    });
    server.record(4, {
        let mut members = server.file_members("/files/4.ota", &image(4).build());
        members["otaFileSize"] = json!("999999999");
        members
    });
    // 3: the file is of another product than the record says.
    let foreign = TestImage::new(VendorId::new(VENDOR), ProductId::new(0x1234), 3).build();
    server.record_with_file(3, &foreign);
    server.record_with_file(2, &good);
    let settings = with_updates("ledger-wrong", |updates| {
        asks(updates, &server);
        updates.tick = Duration::from_secs(3600);
        updates.max_image_size = 1_000_000;
    });
    let world = World::new();
    let host = world.start_with(settings.clone()).await;
    let service = host.service();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;

    // Versions 4 to 8 are not offered; 3 looks fine until its file is read.
    let found = service
        .call(Request::UpdateCheck(Some(node)))
        .await
        .unwrap();
    assert_eq!(found["found"]["version"], 3, "{found}");
    service.call(install(node, 3)).await.expect("it begins");
    let after = ended(&service, node).await;
    assert_eq!(after["last"]["end"], "image-refused", "{after}");
    assert!(after["last"]["message"].is_string());
    assert_eq!(device.software_version(), Some(1));
    assert!(cache_is_empty(&settings));

    // A file that is not the size the ledger states.
    server.versions(&[1, 2]);
    let mut longer = good.clone();
    longer.extend_from_slice(b"more");
    server.answer("/files/2.ota", 200, longer);
    service
        .call(Request::UpdateCheck(Some(node)))
        .await
        .unwrap();
    service.call(install(node, 2)).await.expect("it begins");
    let after = ended(&service, node).await;
    assert_eq!(after["last"]["end"], "download-failed", "{after}");
    assert_eq!(device.software_version(), Some(1));
    assert!(cache_is_empty(&settings));

    // A file of the right size with other content than the digest the ledger states.
    let mut changed = good.clone();
    let last = changed.len() - 1;
    changed[last] ^= 0xFF;
    server.answer("/files/2.ota", 200, changed);
    service.call(install(node, 2)).await.expect("it begins");
    let after = ended(&service, node).await;
    assert_eq!(after["last"]["end"], "image-refused", "{after}");
    assert_eq!(device.software_version(), Some(1));
    assert!(cache_is_empty(&settings));

    // The file is gone at the vendor's.
    server.answer("/files/2.ota", 404, Vec::new());
    service.call(install(node, 2)).await.expect("it begins");
    let after = ended(&service, node).await;
    assert_eq!(after["last"]["end"], "download-failed", "{after}");

    // And the file as stated is installed.
    server.answer("/files/2.ota", 200, good);
    service.call(install(node, 2)).await.expect("it begins");
    let after = ended(&service, node).await;
    assert_eq!(after["last"]["end"], "updated", "{after}");
    assert_eq!(device.software_version(), Some(2));
    host.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn the_folder_wins_over_the_ledger_for_the_same_version() {
    let server = Server::start().await;
    server.versions(&[1, 2]);
    server.record_with_file(2, &image(2).build());
    let dir = folder("both");
    std::fs::write(dir.join("two.ota"), image(2).build()).unwrap();
    let settings = with_updates("both", |updates| {
        asks(updates, &server);
        updates.dir = Some(dir.clone());
    });
    let world = World::new();
    let host = world.start_with(settings).await;
    let service = host.service();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;

    let found = service
        .call(Request::UpdateCheck(Some(node)))
        .await
        .unwrap();
    assert_eq!(found["found"]["version"], 2);
    assert_eq!(found["found"]["source"], "folder");
    service.call(install(node, 2)).await.expect("it begins");
    let after = ended(&service, node).await;
    assert_eq!(after["last"]["end"], "updated");
    assert_eq!(after["last"]["source"], "folder");
    assert_eq!(server.file_hits(), 0, "nothing was downloaded");
    host.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn there_is_one_update_at_a_time_and_it_can_be_cancelled() {
    let dir = folder("one-at-a-time");
    std::fs::write(dir.join("two.ota"), image(2).build()).unwrap();
    let settings = with_updates("one-at-a-time", |updates| updates.dir = Some(dir.clone()));
    let world = World::new();
    let host = world.start_with(settings.clone()).await;
    let service = host.service();
    let slow = updatable(&world, 1);
    let other = updatable(&world, 2);
    let slow_node = node_of(&service, &slow).await;
    let other_node = node_of(&service, &other).await;
    // The fake's clock stands still here, so this device never gets to its next stage.
    slow.set_update_delay(Duration::from_secs(60));

    assert_eq!(
        code_of(service.call(Request::UpdateCancel(slow_node)).await),
        ErrorCode::NoUpdate
    );
    service
        .call(install(slow_node, 2))
        .await
        .expect("it begins");
    let running = until(
        &service,
        || Request::UpdateStatus(slow_node),
        |status| {
            status["update"]["step"]
                .as_str()
                .is_some_and(|step| !matches!(step, "copying" | "starting"))
        },
    )
    .await;
    assert_eq!(running["update"]["cancellable"], true, "{running}");
    assert_eq!(
        service.call(Request::Updates).await.unwrap()["in_progress"],
        slow_node
    );

    // The other node is followed as before.
    let beside = service.call(Request::Node(other_node)).await.unwrap();
    assert!(subscribed(&beside), "{beside}");

    // A second one is refused, not queued: for the other node and for the same one.
    let second = service.call(install(other_node, 2)).await;
    let failure = second.expect_err("refused");
    assert_eq!(failure.code, ErrorCode::UpdateInProgress);
    assert_eq!(
        code_of(service.call(install(slow_node, 2)).await),
        ErrorCode::UpdateInProgress
    );
    assert_eq!(
        code_of(service.call(Request::UpdateCancel(other_node)).await),
        ErrorCode::NoUpdate
    );

    let cancelled = service
        .call(Request::UpdateCancel(slow_node))
        .await
        .expect("cancelled");
    assert!(cancelled["update"].is_null(), "{cancelled}");
    assert_eq!(cancelled["last"]["end"], "cancelled");
    assert_eq!(slow.software_version(), Some(1));
    assert!(cache_is_empty(&settings));
    // Nothing was queued: the other node was not touched, and can be updated now.
    assert_eq!(other.software_version(), Some(1));
    service
        .call(install(other_node, 2))
        .await
        .expect("it begins");
    let after = ended(&service, other_node).await;
    assert_eq!(after["last"]["end"], "updated");
    assert!(
        service
            .call(Request::UpdateStatus(other_node))
            .await
            .unwrap()["last"]["end"]
            == "updated"
    );
    // The result of the first stays readable beside it.
    assert_eq!(
        service
            .call(Request::UpdateStatus(slow_node))
            .await
            .unwrap()["last"]["end"],
        "cancelled"
    );
    host.stop().await;
}

/// One node can give its devices their updates and take one of its own: the two never
/// overlap. No update of a device begins while the service is being replaced, and the
/// service is not replaced while a device is being updated.
#[tokio::test]
async fn no_update_of_a_device_begins_while_the_service_itself_is_being_replaced() {
    let dir = folder("own-turn");
    std::fs::write(dir.join("light-2.ota"), image(2).build()).unwrap();
    let turn = crate::update_turn::Turn::default();
    let settings = with_updates("own-turn", |updates| {
        updates.dir = Some(dir.clone());
        updates.turn = turn.clone();
    });
    let world = World::new();
    let host = world.start_with(settings.clone()).await;
    let service = host.service();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;

    // An image of the service was handed over to be installed.
    assert!(turn.own_begins());
    let refused = service.call(install(node, 2)).await.expect_err("refused");
    assert_eq!(refused.code, ErrorCode::UpdateInProgress);
    assert!(refused.message.contains("update of itself"), "{refused:?}");
    assert_eq!(device.software_version(), Some(1));
    assert!(
        service.call(Request::Updates).await.unwrap()["in_progress"].is_null(),
        "nothing was begun"
    );
    assert!(cache_is_empty(&settings));

    // The service knows how its own update ended: the device gets its update, and the
    // service is not replaced until that has ended.
    turn.own_ended();
    service.call(install(node, 2)).await.expect("it begins");
    assert!(!turn.own_begins(), "a device is being updated");
    let after = ended(&service, node).await;
    assert_eq!(after["last"]["end"], "updated");
    assert_eq!(device.software_version(), Some(2));
    assert!(turn.own_begins(), "the turn is free again");
    host.stop().await;
}

#[tokio::test]
async fn a_download_is_cancelled_before_the_device_hears_of_the_update() {
    let server = Server::start().await;
    server.versions(&[1, 2]);
    server.record_with_file(2, &image(2).build());
    server.stall("/files/2.ota");
    let settings = with_updates("cancel-download", |updates| {
        asks(updates, &server);
        updates.tick = Duration::from_secs(3600);
    });
    let world = World::new();
    let host = world.start_with(settings.clone()).await;
    let service = host.service();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;
    service
        .call(Request::UpdateCheck(Some(node)))
        .await
        .unwrap();

    service.call(install(node, 2)).await.expect("it begins");
    let downloading = until(
        &service,
        || Request::UpdateStatus(node),
        |status| status["update"]["download"]["done"].as_u64() > Some(0),
    )
    .await;
    assert_eq!(downloading["update"]["step"], "downloading");
    assert_eq!(downloading["update"]["cancellable"], true);
    assert!(
        !cache_is_empty(&settings),
        "the part that arrived is on disk"
    );

    let cancelled = service
        .call(Request::UpdateCancel(node))
        .await
        .expect("cancelled");
    assert!(cancelled["update"].is_null(), "{cancelled}");
    assert_eq!(cancelled["last"]["end"], "cancelled");
    assert!(cache_is_empty(&settings));
    assert_eq!(device.software_version(), Some(1));
    // Still found, and nothing is in the way of asking again.
    assert_eq!(cancelled["availability"], "available");
    assert_eq!(
        code_of(service.call(Request::UpdateCancel(node)).await),
        ErrorCode::NoUpdate
    );
    host.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn an_update_a_stopped_service_left_is_shown_as_interrupted_and_its_copy_removed() {
    let dir = folder("restart");
    std::fs::write(dir.join("two.ota"), image(2).build()).unwrap();
    let settings = with_updates("restart", |updates| updates.dir = Some(dir.clone()));
    let world = World::new();
    let host = world.start_with(settings.clone()).await;
    let service = host.service();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;
    host.stop().await;

    // What a service that was killed in the middle of an update leaves: the note that one
    // was in progress, and its copy of the image.
    world
        .storage
        .store(
            UPDATES_KEY,
            json!({
                "v": 1,
                "in_progress": {
                    "node": node, "version": 2, "source": "folder",
                    "from_version": 1, "started": 1_700_000_000_u64,
                },
                "last": {},
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    std::fs::create_dir_all(&settings.updates.cache_dir).unwrap();
    std::fs::write(settings.updates.cache_dir.join("image.part"), b"half").unwrap();
    std::fs::write(settings.updates.cache_dir.join("image.ota"), b"whole").unwrap();

    let host = world.start_with(settings.clone()).await;
    let service = host.service();
    assert!(cache_is_empty(&settings));
    let status = until(
        &service,
        || Request::UpdateStatus(node),
        |status| status["installed"]["version"] == 1,
    )
    .await;
    assert!(status["update"].is_null());
    assert_eq!(status["last"]["end"], "interrupted");
    assert_eq!(status["last"]["version"], 2);
    assert_eq!(status["last"]["from_version"], 1);
    assert_eq!(status["last"]["started"], 1_700_000_000_u64);
    assert!(service.call(Request::Updates).await.unwrap()["in_progress"].is_null());

    // It can be asked for again.
    service.call(install(node, 2)).await.expect("it begins");
    let after = ended(&service, node).await;
    assert_eq!(after["last"]["end"], "updated");
    host.stop().await;

    // The result is there after the next start too, until the node is removed.
    let host = world.start_with(settings).await;
    let service = host.service();
    let kept = service.call(Request::UpdateStatus(node)).await.unwrap();
    assert_eq!(kept["last"]["end"], "updated");
    service
        .call(Request::Remove {
            node,
            wait: Duration::from_secs(30),
        })
        .await
        .expect("the removal ends");
    let stored = world.storage.load(UPDATES_KEY).unwrap().expect("a record");
    let stored: Value = serde_json::from_slice(&stored).unwrap();
    assert_eq!(stored["last"], json!({}));
    host.stop().await;
}

#[tokio::test]
async fn a_device_that_refuses_ends_the_update_with_its_reason() {
    let dir = folder("refuses");
    std::fs::write(dir.join("two.ota"), image(2).build()).unwrap();
    let settings = with_updates("refuses", |updates| updates.dir = Some(dir.clone()));
    let world = World::new();
    let host = world.start_with(settings.clone()).await;
    let service = host.service();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;
    device.set_update_behaviour(FakeUpdateBehaviour::KeepsVersion);

    service.call(install(node, 2)).await.expect("it begins");
    let after = ended(&service, node).await;
    assert_eq!(after["last"]["end"], "not-applied", "{after}");
    assert_eq!(after["last"]["runs"], 1);
    assert_eq!(after["installed"]["version"], 1);
    // Still found: it can be tried again.
    assert_eq!(after["availability"], "available");
    assert!(cache_is_empty(&settings));
    host.stop().await;
}

#[tokio::test]
async fn nothing_is_asked_while_the_check_is_off() {
    let server = Server::start().await;
    server.versions(&[1, 2]);
    server.record_with_file(2, &image(2).build());
    let config = matter_rs_config::UpdatesConfig {
        check: false,
        refresh: Duration::from_secs(3600),
        testnet: false,
        ledger_url: Some(server.url.clone()),
        dir: None,
        max_image_size: 1_000_000,
        max_cache_size: 2_000_000,
    };
    let state_dir = folder("check-off");
    let mut settings = settings(8, AttestationPolicy::strict());
    settings.updates = updates::Settings::configured(&config, &state_dir);
    assert_eq!(settings.updates.cache_dir, state_dir.join(CACHE_DIR));
    assert!(settings.updates.ledgers.is_empty());
    let world = World::new();
    let host = world.start_with(settings).await;
    let service = host.service();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;

    let checked = service.call(Request::UpdateCheck(None)).await.unwrap();
    assert_eq!(checked["nodes"][0]["availability"], "no-information");
    assert_eq!(checked["ledger"]["check"], false);
    assert!(checked["folder"].is_null());
    let status = service.call(Request::UpdateStatus(node)).await.unwrap();
    assert!(status["checked"].is_null());
    assert_eq!(server.hits(), Vec::<String>::new());
    // A service that installs nothing makes no folder.
    assert!(!state_dir.join(CACHE_DIR).exists());
    host.stop().await;
    server.stop().await;
}

#[test]
fn the_configuration_chooses_the_ledgers() {
    let mut config = matter_rs_config::UpdatesConfig {
        check: true,
        refresh: Duration::from_secs(3600),
        testnet: false,
        ledger_url: None,
        dir: Some(PathBuf::from("/srv/updates")),
        max_image_size: 1_000_000,
        max_cache_size: 2_000_000,
    };
    let names = |config: &matter_rs_config::UpdatesConfig| -> Vec<String> {
        updates::Settings::configured(config, Path::new("/var/lib/matter-rs"))
            .ledgers
            .iter()
            .map(|ledger| ledger.name().to_owned())
            .collect()
    };
    assert_eq!(names(&config).len(), 1, "the production ledger alone");
    config.testnet = true;
    assert_eq!(names(&config).len(), 2);
    config.ledger_url = Some(String::from("http://127.0.0.1:9"));
    assert_eq!(names(&config), ["configured"]);
    let settings = updates::Settings::configured(&config, Path::new("/var/lib/matter-rs"));
    assert_eq!(settings.dir, Some(PathBuf::from("/srv/updates")));
    assert_eq!(settings.max_image_size, 1_000_000);
    assert_eq!(settings.max_cache_size, 2_000_000);
    assert_eq!(settings.refresh, Duration::from_secs(3600));
}

/// Waits until the adapters see the node like this, and returns it.
async fn seen(
    devices: &ControlledDevices,
    node: u64,
    check: impl Fn(&ControlledState) -> bool,
) -> ControlledState {
    for _ in 0..100_000 {
        if let Some(state) = devices.device(NodeId::new(node))
            && check(&state)
        {
            return state;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "the adapters never saw the node like that, but {:?}",
        devices.device(NodeId::new(node))
    );
}

fn offers(state: &ControlledState, version: u32) -> bool {
    state
        .update
        .as_ref()
        .and_then(|update| update.availability.found())
        .is_some_and(|found| found.version.number == version)
}

#[tokio::test]
async fn the_adapters_see_an_update_and_start_only_the_version_that_was_found() {
    let dir = folder("adapters");
    let settings = with_updates("adapters", |updates| updates.dir = Some(dir.clone()));
    let world = World::new();
    let hub = ControlledHub::new();
    let host = world.start_on(settings.clone(), Arc::clone(&hub)).await;
    let service = host.service();
    let devices = hub.devices();
    let device = updatable(&world, 1);
    let node = node_of(&service, &device).await;
    let id = NodeId::new(node);

    // Nobody has information, which is not "up to date", and nothing is asked for it.
    let nothing = seen(&devices, node, |state| {
        state
            .update
            .as_ref()
            .is_some_and(|update| update.installed.is_some())
    })
    .await;
    let update = nothing.update.expect("takes updates");
    assert_eq!(update.availability, UpdateAvailability::NoInformation);
    assert_eq!(update.installed.as_ref().map(|v| v.number), Some(1));
    let refused = devices.install_update(id, 2).await;
    assert!(
        matches!(&refused, Err(SetError::Failed(reason)) if reason.contains("no update is found")),
        "{refused:?}"
    );

    // A file appears: the adapters are told without anybody asking.
    std::fs::write(dir.join("light-2.ota"), image(2).build()).unwrap();
    let found = seen(&devices, node, |state| offers(state, 2)).await;
    let update = found.update.expect("takes updates");
    assert_eq!(
        update.availability.found().map(|found| found.source),
        Some(UpdateSource::Folder)
    );

    // Any other version is refused with the reason, and the device hears nothing.
    let refused = devices.install_update(id, 3).await;
    assert!(
        matches!(
            &refused,
            Err(SetError::Failed(reason)) if reason.contains("version 3 is not the update found")
        ),
        "{refused:?}"
    );
    assert_eq!(device.software_version(), Some(1));

    // The one that was found: the answer comes when the device runs it.
    assert_eq!(devices.install_update(id, 2).await, Ok(()));
    assert_eq!(device.software_version(), Some(2));
    let after = seen(&devices, node, |state| {
        state.update.as_ref().is_some_and(|update| {
            update.running.is_none()
                && update.last.is_some()
                && update.installed.as_ref().map(|v| v.number) == Some(2)
        })
    })
    .await;
    let last = after.update.expect("takes updates").last.clone();
    assert_eq!(last.expect("a result").end, "updated");

    // An update that fails says how it ended.
    std::fs::write(dir.join("light-3.ota"), image(3).build()).unwrap();
    seen(&devices, node, |state| offers(state, 3)).await;
    device.set_update_behaviour(FakeUpdateBehaviour::KeepsVersion);
    let failed = devices.install_update(id, 3).await;
    assert!(
        matches!(&failed, Err(SetError::Failed(reason)) if reason.contains("not-applied")),
        "{failed:?}"
    );

    // What a node shows is there before the picture counts as complete after a restart.
    host.stop().await;
    assert_eq!(
        devices.install_update(id, 3).await,
        Err(SetError::NotRunning)
    );
    let hub = ControlledHub::new();
    let (_, mut changes) = hub.devices().watch();
    let host = world.start_on(settings, Arc::clone(&hub)).await;
    let mut shown = false;
    loop {
        use matter_rs_adapter_api::controlled::ControlledChange;
        match changes.next().await.expect("the controller runs") {
            ControlledChange::Update { update, .. } => shown = update.is_some(),
            ControlledChange::Ready => break,
            _ => {}
        }
    }
    assert!(shown, "the firmware came after the picture was complete");
    host.stop().await;
}

#[tokio::test]
async fn the_adapters_see_the_steps_of_an_update_and_no_firmware_of_a_plain_light() {
    let server = Server::start().await;
    server.versions(&[1, 2]);
    server.record_with_file(2, &image(2).build());
    server.stall("/files/2.ota");
    let settings = with_updates("adapters-steps", |updates| asks(updates, &server));
    let world = World::new();
    let hub = ControlledHub::new();
    let host = world.start_on(settings, Arc::clone(&hub)).await;
    let service = host.service();
    let devices = hub.devices();
    let node = node_of(&service, &updatable(&world, 1)).await;
    let plain = node_of(&service, &world.light(2)).await;
    seen(&devices, node, |state| offers(state, 2)).await;
    until(
        &service,
        || Request::UpdateStatus(plain),
        |status| status["updatable"] == false,
    )
    .await;
    let light = seen(&devices, plain, |_| true).await;
    assert_eq!(light.update, None, "a plain light takes no updates");
    assert!(matches!(
        devices.install_update(NodeId::new(plain), 2).await,
        Err(SetError::Unsupported(_))
    ));

    // The download stops half way: the step and its share are shown while it stands.
    let installing = tokio::spawn(devices.install_update(NodeId::new(node), 2));
    let running = |state: &ControlledState| {
        state
            .update
            .as_ref()
            .and_then(|update| update.running.clone())
    };
    let state = seen(&devices, node, |state| {
        running(state).is_some_and(|running| running.percent > Some(0))
    })
    .await;
    let step = running(&state).expect("in progress");
    assert_eq!((step.version, step.step), (2, "downloading"));
    assert!(step.percent <= Some(50), "{step:?}");
    assert_eq!(step.source, UpdateSource::Ledger);
    // A second one is refused with the reason, as over every other interface.
    let second = devices.install_update(NodeId::new(node), 2).await;
    assert!(
        matches!(&second, Err(SetError::Failed(reason)) if reason.contains("in progress")),
        "{second:?}"
    );
    service
        .call(Request::UpdateCancel(node))
        .await
        .expect("cancelled");
    let end = installing.await.expect("an answer");
    assert!(
        matches!(&end, Err(SetError::Failed(reason)) if reason.contains("cancelled")),
        "{end:?}"
    );
    host.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn the_release_notes_of_a_file_are_a_safe_address_or_none() {
    let dir = folder("notes");
    let settings = with_updates("notes", |updates| updates.dir = Some(dir.clone()));
    let world = World::new();
    let host = world.start_with(settings).await;
    let service = host.service();
    let node = node_of(&service, &updatable(&world, 1)).await;
    for (version, address, shown) in [
        (
            2,
            "https://example.org/notes",
            json!("https://example.org/notes"),
        ),
        (3, "javascript:alert(1)", Value::Null),
        (4, "https://name:word@example.org/", Value::Null),
        (5, "https://", Value::Null),
        (6, "https://example.org/a\nb", Value::Null),
    ] {
        let image = image(version);
        let mut header = image.header();
        header.release_notes_url = Some(address.into());
        let mut file = header.to_bytes();
        file.extend_from_slice(&image.payload);
        std::fs::write(dir.join(format!("{version}.ota")), file).unwrap();
        let status = service.call(Request::UpdateStatus(node)).await.unwrap();
        assert_eq!(status["found"]["version"], version);
        assert_eq!(status["found"]["release_notes"], shown, "{address}");
    }
    host.stop().await;
}
