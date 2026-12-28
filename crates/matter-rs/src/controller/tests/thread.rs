//! Thread networks in the controller of the service, on the fake engine and a local network
//! the test describes: how networks are imported, listed, made the default and forgotten,
//! which one a device is given, that a dataset is never shown, and what is said about a
//! device that joined and is not reached.

use std::net::Ipv6Addr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use matter_rs_controller::thread::{BorderRouter, Dataset, NETWORKS_KEY, Prefix, Route};
use matter_rs_engine::testing::{FakeDevice, FakeDeviceConfig, FakeReach};
use matter_rs_engine::{
    AttestationPolicy, CommissioningStep, Error as EngineError, NetworkCredentials, NetworkKind,
    NodeId, Secret, Storage,
};
use serde_json::{Value, json};

use super::{Lines, World, ended, settings};
use crate::control::protocol::{ErrorCode, ExposureArgs, Failure, Over, Request, request_from};
use crate::controller::thread::testing::FakeLan;
use crate::controller::thread::{Lan, Part};
use crate::controller::{ControllerService, Radio, Settings, Threads};

/// The dataset of the chip-tool guide of the Matter SDK
/// (<https://github.com/project-chip/connectedhomeip/blob/master/docs/development_controllers/chip-tool/chip_tool_guide.md>);
/// its keys are public.
const HOME: &str = "0e080000000000010000000300001335060004001fffe002084fe76e9a8b5edaf50708fde46f999f0698e20510d47f5027a414ffeebaefa92285cc84fa030f4f70656e5468726561642d653439630102e49c0410b92f8c7fbb4f9f3e08492ee3915fbd2f0c0402a0fff8";
const HOME_KEY: &str = "d47f5027a414ffeebaefa92285cc84fa";
const HOME_PSKC: &str = "b92f8c7fbb4f9f3e08492ee3915fbd2f";
const HOME_ID: [u8; 8] = [0x4f, 0xe7, 0x6e, 0x9a, 0x8b, 0x5e, 0xda, 0xf5];
const HOME_NAME: &str = "OpenThread-e49c";

/// An active dataset of the command line reference of `OpenThread`
/// (<https://github.com/openthread/openthread/blob/main/src/cli/README_DATASET.md>).
const GARDEN: &str = "0e08000000000001000000030000164a0300001735060004001fffe00208b182e6a17996cecc0708fd3f363fa8f1b0bc0510ebb6f6a447c96e1542176df3a834ac0e030f4f70656e5468726561642d3663393901026c99041096e9cdfe1eb1363a3676e2b94df0271b0c0402a0f7f8";
const GARDEN_KEY: &str = "ebb6f6a447c96e1542176df3a834ac0e";
const GARDEN_ID: [u8; 8] = [0xb1, 0x82, 0xe6, 0xa1, 0x79, 0x96, 0xce, 0xcc];

/// [`HOME`] without its network key: channel, PAN id, extended PAN id and network name.
const KEYLESS: &str = "00030000130102e49c02084fe76e9a8b5edaf5030f4f70656e5468726561642d65343963";

/// What a network is to the engine.
fn credentials(dataset: &str) -> NetworkCredentials {
    let dataset = Dataset::from_hex(dataset).expect("a dataset");
    NetworkCredentials::thread(dataset.expose_tlvs().to_vec())
}

/// Settings with Bluetooth and the Thread networks of the world's storage switched on.
fn with_thread(world: &World, lan: &Arc<FakeLan>) -> Settings {
    let storage: Arc<dyn Storage> = world.storage.clone();
    let lan: Arc<dyn Lan> = lan.clone();
    Settings {
        radio: Radio::Enabled { adapter: None },
        threads: Threads::Enabled(Arc::new(Part::load(storage, lan))),
        ..settings(8, AttestationPolicy::strict())
    }
}

impl World {
    /// A world whose Thread network is [`HOME`].
    fn with_home() -> Self {
        let world = Self::new();
        world.fake.accept_network(credentials(HOME));
        world
    }

    /// A light that is in radio range only and joins a Thread network.
    fn thread_light(&self, discriminator: u16) -> FakeDevice {
        self.fake.add_device(
            FakeDeviceConfig::light(discriminator).reached(FakeReach::Bluetooth {
                network: Some(NetworkKind::Thread),
            }),
        )
    }
}

fn import(dataset: &str, name: Option<&str>, default: bool) -> Request {
    Request::ThreadImport {
        name: name.map(String::from),
        dataset: Secret::new(String::from(dataset)),
        default,
    }
}

fn forget(name: String) -> Request {
    Request::ThreadForget {
        name,
        confirm: false,
    }
}

fn commission(device: &FakeDevice, thread: Option<&str>) -> Request {
    Request::Commission {
        code: device.manual_code(),
        label: None,
        exposure: ExposureArgs::default(),
        over: Some(Over::Bluetooth),
        thread: thread.map(String::from),
        wifi: None,
    }
}

/// The commissioning of a device that is on the network already and is given none.
fn on_network(device: &FakeDevice) -> Request {
    Request::Commission {
        code: device.manual_code(),
        label: None,
        exposure: ExposureArgs::default(),
        over: None,
        thread: None,
        wifi: None,
    }
}

/// Runs the commissioning to its end; the commissioning as answers carry it.
async fn run(service: &ControllerService, request: Request) -> Value {
    let started = service
        .call(request)
        .await
        .expect("the commissioning starts");
    ended(service, started["id"].as_u64().expect("an id")).await
}

async fn state(service: &ControllerService) -> Value {
    service.call(Request::State).await.expect("the state")["thread"].clone()
}

/// What the state says about Thread without a failure. A build with the radio part adds that no
/// radio is configured; one without it says nothing about a radio.
fn expected_state(networks: usize, default: Option<&str>) -> Value {
    let mut expected = json!({
        "enabled": true, "networks": networks, "default": default, "error": null,
    });
    if cfg!(feature = "thread-radio") {
        expected["radio"] = json!({"configured": false});
    }
    expected
}

fn names(list: &Value) -> Vec<&str> {
    list["networks"]
        .as_array()
        .expect("networks")
        .iter()
        .map(|network| network["name"].as_str().expect("a name"))
        .collect()
}

/// A border router of the network `id` that says the prefix `fd11:22::/64`.
fn router(instance: &str, id: [u8; 8]) -> BorderRouter {
    BorderRouter {
        instance: String::from(instance),
        host: Some(String::from("router")),
        network_name: Some(String::from(HOME_NAME)),
        extended_pan_id: Some(id),
        vendor: Some(String::from("Example")),
        model: Some(String::from("Border Router")),
        thread_version: Some(String::from("1.3.0")),
        thread_active: Some(true),
        omr_prefix: Some(prefix()),
        ..BorderRouter::default()
    }
}

fn prefix() -> Prefix {
    Prefix::new(Ipv6Addr::new(0xfd11, 0x22, 0, 0, 0, 0, 0, 0), 64).expect("a prefix")
}

fn route(prefix: Prefix, device: &str) -> Route {
    Route {
        prefix,
        device: String::from(device),
    }
}

#[tokio::test(start_paused = true)]
async fn networks_are_imported_listed_made_the_default_and_forgotten() {
    let world = World::new();
    let lan = Arc::new(FakeLan::default());
    let host = world.start_with(with_thread(&world, &lan)).await;
    let service = host.service();

    assert_eq!(state(&service).await, expected_state(0, None));
    let empty = service.call(Request::ThreadNetworks).await.expect("a list");
    assert_eq!(empty, json!({"networks": [], "default": null}));

    // The first network is the default, under the name its dataset has.
    let home = service
        .call(import(HOME, None, false))
        .await
        .expect("imported");
    assert_eq!(
        home,
        json!({
            "name": HOME_NAME,
            "default": true,
            "network_name": HOME_NAME,
            "channel": 19,
            "channel_page": 0,
            "pan_id": "e49c",
            "extended_pan_id": "4fe76e9a8b5edaf5",
            "mesh_local_prefix": "fde4:6f99:9f06:98e2::/64",
            "active_timestamp": home["active_timestamp"],
            "has_network_key": true,
            "has_pskc": true,
            "replaced": false,
        })
    );
    // A second one has the name it is given and is not the default.
    let garden = service
        .call(import(GARDEN, Some("garden"), false))
        .await
        .expect("imported");
    assert_eq!(garden["name"], "garden");
    assert_eq!(garden["default"], false);
    assert_eq!(garden["channel"], 22);

    let list = service.call(Request::ThreadNetworks).await.expect("a list");
    assert_eq!(names(&list), [HOME_NAME, "garden"]);
    assert_eq!(list["default"], HOME_NAME);
    assert_eq!(state(&service).await, expected_state(2, Some(HOME_NAME)));

    // The same network again replaces its dataset and keeps its name; a name another
    // network has is refused.
    let again = service
        .call(import(HOME, None, false))
        .await
        .expect("imported");
    assert_eq!(again["name"], HOME_NAME);
    assert_eq!(again["replaced"], true);
    let taken = service
        .call(import(HOME, Some("garden"), false))
        .await
        .expect_err("the name is taken");
    assert_eq!(taken.code, ErrorCode::ThreadNameTaken);

    let shown = service
        .call(Request::ThreadNetwork(String::from("garden")))
        .await
        .expect("the network");
    assert_eq!(shown["extended_pan_id"], "b182e6a17996cecc");
    assert_eq!(shown["default"], false);

    let default = service
        .call(Request::ThreadDefault(String::from("garden")))
        .await
        .expect("the default");
    assert_eq!(default, json!({"default": "garden"}));
    assert_eq!(state(&service).await["default"], "garden");

    for request in [
        Request::ThreadNetwork(String::from("attic")),
        Request::ThreadDefault(String::from("attic")),
        forget(String::from("attic")),
    ] {
        let unknown = service.call(request).await.expect_err("no such network");
        assert_eq!(unknown.code, ErrorCode::UnknownThreadNetwork);
    }

    // Forgetting the default leaves the first one that remains as the default.
    let forgotten = service
        .call(forget(String::from("garden")))
        .await
        .expect("forgotten");
    assert_eq!(
        forgotten,
        json!({"name": "garden", "forgotten": true, "default": HOME_NAME})
    );
    host.stop().await;

    // What is known is in the state directory: a start later knows it.
    let host = world.start_with(with_thread(&world, &lan)).await;
    let service = host.service();
    let list = service.call(Request::ThreadNetworks).await.expect("a list");
    assert_eq!(names(&list), [HOME_NAME]);
    assert_eq!(list["default"], HOME_NAME);
    let last = service
        .call(forget(String::from(HOME_NAME)))
        .await
        .expect("forgotten");
    assert_eq!(last["default"], Value::Null);
    assert_eq!(state(&service).await["networks"], 0);
    host.stop().await;
}

/// Extended PAN id and network name of a network, and a channel.
fn named(id: u8, network_name: &str) -> String {
    use std::fmt::Write as _;
    let mut hex = format!(
        "000300000f0208d0000000000000{id:02x}03{:02x}",
        network_name.len()
    );
    for byte in network_name.bytes() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[tokio::test(start_paused = true)]
async fn a_network_cannot_get_the_name_of_a_directory_and_one_that_has_it_stays_usable() {
    let world = World::new();
    let lan = Arc::new(FakeLan::default());
    // Two networks an earlier build took in under such names.
    {
        let storage: Arc<dyn Storage> = world.storage.clone();
        let mut stored =
            matter_rs_controller::thread::ThreadNetworks::load(storage).expect("no networks yet");
        for (id, name) in [(1, "."), (2, "..")] {
            let dataset = Dataset::from_hex(&named(id, name)).expect("a dataset");
            stored.import(None, dataset, false).expect("stored");
        }
    }
    let host = world.start_with(with_thread(&world, &lan)).await;
    let service = host.service();
    assert_eq!(
        names(&service.call(Request::ThreadNetworks).await.expect("a list")),
        [".", ".."]
    );
    for name in [".", ".."] {
        // Neither the name of a request, as either interface makes one of its arguments ...
        for arguments in [
            json!({"dataset": HOME, "name": name}),
            json!({"dataset": named(9, "attic"), "name": name}),
        ] {
            let Value::Object(arguments) = arguments else {
                panic!("an object");
            };
            let refused = request_from("thread_import", &arguments).expect_err("no name");
            assert_eq!(refused.code, ErrorCode::InvalidRequest);
        }
        // ... nor the one a dataset brings along names a network anew.
        let refused = service
            .call(import(&named(9, name), None, false))
            .await
            .expect_err("no name");
        assert_eq!(refused.code, ErrorCode::InvalidRequest, "{refused:?}");
        assert!(refused.message.contains("another name"), "{refused:?}");
    }
    // With a name of its own the same dataset is taken.
    let taken = service
        .call(import(&named(9, "."), Some("attic"), false))
        .await
        .expect("imported");
    assert_eq!(taken["name"], "attic");
    // The ones that are there are shown, updated and chosen as before ...
    let shown = service
        .call(Request::ThreadNetwork(String::from(".")))
        .await
        .expect("shown");
    assert_eq!(shown["extended_pan_id"], "d000000000000001");
    let updated = service
        .call(import(&named(1, "."), None, false))
        .await
        .expect("the dataset of a network that is known");
    assert_eq!(updated["replaced"], true);
    assert_eq!(updated["name"], ".");
    service
        .call(Request::ThreadDefault(String::from("..")))
        .await
        .expect("the default");
    // ... get another name with their dataset, and are forgotten.
    let renamed = service
        .call(import(&named(1, "."), Some("cellar"), false))
        .await
        .expect("renamed");
    assert_eq!(renamed["name"], "cellar");
    service
        .call(forget(String::from("..")))
        .await
        .expect("forgotten");
    assert_eq!(
        names(&service.call(Request::ThreadNetworks).await.expect("a list")),
        ["cellar", "attic"]
    );
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn what_is_no_dataset_is_refused_by_name_and_changes_nothing() {
    let world = World::new();
    let lan = Arc::new(FakeLan::default());
    let host = world.start_with(with_thread(&world, &lan)).await;
    let service = host.service();
    // A pending dataset of the same reference as `GARDEN`: it says what a network becomes.
    const PENDING: &str = "0e0800000000000100003308000000000002000034040000b512000300001a35060004001fffe00208a74182f4d3f4de410708fd46c1b9e15955740510ed916e454d96fd00184f10a6f5c9e1d3030f4f70656e5468726561642d626666380102bff80410264f78414adc683191863d968f72d1b70c0402a0f7f8";
    for (dataset, what) in [
        ("zz", "hexadecimal"),
        ("0e08", "ends"),
        // Channel and PAN id alone: nothing says which network it is.
        ("00030000130102e49c", "extended PAN id"),
        (PENDING, "pending"),
    ] {
        let refused = service
            .call(import(dataset, None, false))
            .await
            .expect_err("no dataset to import");
        assert_eq!(refused.code, ErrorCode::InvalidDataset, "{dataset}");
        assert!(refused.message.contains(what), "{}", refused.message);
    }
    // The record could not be written: nothing is known afterwards, and the dataset is
    // not in what is said.
    world.storage.refuse.store(true, Ordering::SeqCst);
    let refused = service
        .call(import(HOME, None, false))
        .await
        .expect_err("the disk is full");
    assert_eq!(refused.code, ErrorCode::Storage);
    assert!(refused.message.contains("the disk is full"), "{refused:?}");
    assert!(!format!("{refused:?}").contains(HOME_KEY));
    world.storage.refuse.store(false, Ordering::SeqCst);
    let list = service.call(Request::ThreadNetworks).await.expect("a list");
    assert_eq!(list["networks"], json!([]));
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_device_is_given_the_default_network_or_the_one_that_is_named() {
    let world = World::with_home();
    let lan = Arc::new(FakeLan::default());
    let host = world.start_with(with_thread(&world, &lan)).await;
    let service = host.service();

    // No network is known: a device that asks for one is refused, by name.
    let first = world.thread_light(1);
    let missing = run(&service, commission(&first, None)).await;
    assert_eq!(missing["state"], "failed", "{missing}");
    assert_eq!(
        missing["error"]["code"], "network_credentials_missing",
        "{missing}"
    );
    assert_eq!(missing["error"]["kind"], "thread", "{missing}");

    // The first network is the default, the world's network is not.
    service
        .call(import(GARDEN, Some("garden"), false))
        .await
        .expect("imported");
    service
        .call(import(HOME, Some("home"), false))
        .await
        .expect("imported");

    // Without a name the device is given the default, which the world does not have.
    let elsewhere = run(&service, commission(&first, None)).await;
    assert_eq!(elsewhere["state"], "failed", "{elsewhere}");
    assert_eq!(elsewhere["error"]["code"], "network_refused", "{elsewhere}");
    assert_eq!(elsewhere["error"]["kind"], "thread", "{elsewhere}");
    assert!(!first.is_on_network());

    // The network that is named is the one the device gets.
    let named = run(&service, commission(&first, Some("home"))).await;
    assert_eq!(named["state"], "succeeded", "{named}");
    assert!(first.is_on_network());

    // And the default is what a device gets without a name.
    service
        .call(Request::ThreadDefault(String::from("home")))
        .await
        .expect("the default");
    let second = world.thread_light(2);
    let default = run(&service, commission(&second, None)).await;
    assert_eq!(default["state"], "succeeded", "{default}");
    assert!(second.is_on_network());

    // A name no network has is said at once: no commissioning starts.
    let third = world.thread_light(3);
    let unknown = service
        .call(commission(&third, Some("attic")))
        .await
        .expect_err("no such network");
    assert_eq!(unknown.code, ErrorCode::UnknownThreadNetwork);
    assert!(unknown.message.contains("attic"), "{}", unknown.message);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_dataset_without_its_key_is_kept_and_given_to_no_device() {
    let world = World::with_home();
    let lan = Arc::new(FakeLan::default());
    let host = world.start_with(with_thread(&world, &lan)).await;
    let service = host.service();
    let imported = service
        .call(import(KEYLESS, Some("home"), false))
        .await
        .expect("imported");
    assert_eq!(imported["has_network_key"], false, "{imported}");
    assert_eq!(imported["default"], true, "{imported}");

    // Named, it is refused before any device hears of it.
    let light = world.thread_light(1);
    let refused = service
        .call(commission(&light, Some("home")))
        .await
        .expect_err("no key to join with");
    assert_eq!(refused.code, ErrorCode::InvalidDataset);
    assert!(
        refused.message.contains("no network key"),
        "{}",
        refused.message
    );
    // As the default it is not offered: the device is told that it is given no network.
    let missing = run(&service, commission(&light, None)).await;
    assert_eq!(
        missing["error"]["code"], "network_credentials_missing",
        "{missing}"
    );
    // And a device that needs no network is commissioned as ever.
    let plain = world.light(2);
    let done = run(&service, on_network(&plain)).await;
    assert_eq!(done["state"], "succeeded", "{done}");
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_service_without_thread_networks_says_what_is_missing() {
    let world = World::new();
    for (threads, missing) in [
        (Threads::NotBuilt, "Cargo feature `thread`"),
        (Threads::Disabled, "`[thread]` section"),
    ] {
        let host = world
            .start_with(Settings {
                radio: Radio::Enabled { adapter: None },
                threads,
                ..settings(8, AttestationPolicy::strict())
            })
            .await;
        let service = host.service();
        let light = world.thread_light(1);
        for request in [
            Request::ThreadNetworks,
            Request::ThreadNetwork(String::from("home")),
            import(HOME, None, false),
            forget(String::from("home")),
            Request::ThreadDefault(String::from("home")),
            Request::ThreadRouters {
                window: std::time::Duration::from_secs(1),
            },
            commission(&light, Some("home")),
        ] {
            let refused = service.call(request).await.expect_err("no Thread networks");
            assert_eq!(refused.code, ErrorCode::ThreadNotEnabled);
            assert!(refused.message.contains(missing), "{}", refused.message);
            assert!(!refused.message.contains(HOME_KEY));
        }
        assert_eq!(state(&service).await["enabled"], false);
        // A commissioning that names no network is what it was.
        let plain = world.light(2);
        let done = run(&service, on_network(&plain)).await;
        assert_eq!(done["state"], "succeeded", "{done}");
        host.stop().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_record_that_cannot_be_read_is_said_and_left_alone() {
    let world = World::new();
    world
        .storage
        .store(NETWORKS_KEY, &[9, 0, 1, 2, 3])
        .expect("stored");
    let lan = Arc::new(FakeLan::default());
    let host = world.start_with(with_thread(&world, &lan)).await;
    let service = host.service();
    let said = state(&service).await;
    assert_eq!(said["enabled"], true, "{said}");
    assert_eq!(said["networks"], Value::Null, "{said}");
    assert!(said["error"].is_string(), "{said}");
    for request in [Request::ThreadNetworks, import(HOME, None, false)] {
        let refused = service.call(request).await.expect_err("not available");
        assert_eq!(refused.code, ErrorCode::Storage);
        assert!(!refused.message.contains(HOME_KEY));
    }
    // The record is as it was, and the controller goes on commissioning.
    assert_eq!(
        world.storage.load(NETWORKS_KEY).expect("read"),
        Some(vec![9, 0, 1, 2, 3])
    );
    let plain = world.light(1);
    let done = run(&service, on_network(&plain)).await;
    assert_eq!(done["state"], "succeeded", "{done}");
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn border_routers_are_listed_with_the_known_network_they_are_on() {
    let world = World::new();
    let lan = Arc::new(FakeLan::default());
    let host = world.start_with(with_thread(&world, &lan)).await;
    let service = host.service();
    service
        .call(import(HOME, Some("home"), false))
        .await
        .expect("imported");
    let search = || Request::ThreadRouters {
        window: std::time::Duration::from_secs(4),
    };

    // A search that could not be made is not one that found nobody.
    let failed = service.call(search()).await.expect_err("no search");
    assert_eq!(failed.code, ErrorCode::Internal);

    *lan.routers.lock().expect("the routers") = Some(Vec::new());
    let nobody = service.call(search()).await.expect("a search");
    assert_eq!(nobody, json!({"window_s": 4, "border_routers": []}));

    *lan.routers.lock().expect("the routers") = Some(vec![
        router("ours", HOME_ID),
        router("theirs", GARDEN_ID),
        // One that says nothing about itself: nothing is said for it.
        BorderRouter {
            instance: String::from("quiet\u{1b}[2J"),
            ..BorderRouter::default()
        },
    ]);
    let found = service.call(search()).await.expect("a search");
    let routers = found["border_routers"].as_array().expect("routers");
    assert_eq!(
        routers[0],
        json!({
            "instance": "ours",
            "host": "router",
            "addresses": [],
            "vendor": "Example",
            "model": "Border Router",
            "network_name": HOME_NAME,
            "extended_pan_id": "4fe76e9a8b5edaf5",
            "thread_version": "1.3.0",
            "thread_active": true,
            "omr_prefix": "fd11:22::/64",
            "known_as": "home",
        })
    );
    assert_eq!(routers[1]["known_as"], Value::Null);
    assert_eq!(routers[1]["extended_pan_id"], "b182e6a17996cecc");
    for member in [
        "host",
        "vendor",
        "model",
        "network_name",
        "extended_pan_id",
        "thread_version",
        "thread_active",
        "omr_prefix",
        "known_as",
    ] {
        assert_eq!(routers[2][member], Value::Null, "{member}");
    }
    host.stop().await;
}

/// The end of a commissioning of a Thread light that joined and was not found afterwards.
async fn unreached(world: &World, service: &ControllerService, discriminator: u16) -> Value {
    let light = world.thread_light(discriminator);
    light.fail_commissioning_at(Some((
        CommissioningStep::FindingOperational,
        "the device did not announce itself",
    )));
    let ended = run(service, commission(&light, None)).await;
    assert_eq!(ended["state"], "failed", "{ended}");
    ended
}

#[tokio::test(start_paused = true)]
async fn a_device_that_joined_and_no_border_router_of_its_network_answered_is_said_so() {
    let world = World::with_home();
    let lan = Arc::new(FakeLan::default());
    // Only the border router of another network answers.
    *lan.routers.lock().expect("the routers") = Some(vec![router("theirs", GARDEN_ID)]);
    let host = world.start_with(with_thread(&world, &lan)).await;
    let service = host.service();
    service
        .call(import(HOME, Some("home"), false))
        .await
        .expect("imported");

    let ended = unreached(&world, &service, 1).await;
    let error = &ended["error"];
    assert_eq!(error["hint"], "no-border-router", "{ended}");
    assert_eq!(error["thread_network"], "home", "{ended}");
    assert_eq!(error["border_routers_seen"], 1, "{ended}");
    let message = error["message"].as_str().expect("a message");
    assert!(
        message.contains("the device did not announce itself"),
        "{message}"
    );
    assert!(
        message.contains("no border router of that network answered a search"),
        "{message}"
    );
    assert_eq!(lan.searches.load(Ordering::SeqCst), 1);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_device_that_joined_and_this_host_has_no_route_to_its_network_is_said_so() {
    let world = World::with_home();
    let lan = Arc::new(FakeLan::default());
    *lan.routers.lock().expect("the routers") = Some(vec![router("ours", HOME_ID)]);
    // The routes of a host that took no route from the border router.
    *lan.routes.lock().expect("the routes") = Some(vec![route(
        Prefix::new(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 64).expect("a prefix"),
        "eth0",
    )]);
    let host = world.start_with(with_thread(&world, &lan)).await;
    let service = host.service();
    service
        .call(import(HOME, Some("home"), false))
        .await
        .expect("imported");

    let ended = unreached(&world, &service, 1).await;
    let error = &ended["error"];
    assert_eq!(error["hint"], "no-route", "{ended}");
    assert_eq!(error["thread_network"], "home", "{ended}");
    assert_eq!(error["prefix"], "fd11:22::/64", "{ended}");
    assert_eq!(error["border_router"], "ours", "{ended}");
    let message = error["message"].as_str().expect("a message");
    assert!(
        message.contains("no route to the prefix fd11:22::/64"),
        "{message}"
    );
    assert!(message.contains("accept_ra_rt_info_max_plen"), "{message}");

    // With the route nothing is said: the reason is another one.
    lan.routes
        .lock()
        .expect("the routes")
        .as_mut()
        .expect("routes")
        .push(route(prefix(), "eth0"));
    let ended = unreached(&world, &service, 2).await;
    assert!(ended["error"].get("hint").is_none(), "{ended}");
    assert!(ended["error"].get("thread_network").is_none(), "{ended}");
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn nothing_is_said_about_what_was_not_found_out() {
    let world = World::with_home();
    world
        .fake
        .accept_network(NetworkCredentials::wifi("house", "wifi-password"));
    let lan = Arc::new(FakeLan::default());
    let host = world.start_with(with_thread(&world, &lan)).await;
    let service = host.service();
    service
        .call(import(HOME, Some("home"), false))
        .await
        .expect("imported");

    // The search could not be made.
    let ended = unreached(&world, &service, 1).await;
    assert!(ended["error"].get("hint").is_none(), "{ended}");
    assert_eq!(lan.searches.load(Ordering::SeqCst), 1);

    // A border router that does not say its network may be the one of the device.
    *lan.routers.lock().expect("the routers") = Some(vec![BorderRouter {
        instance: String::from("quiet"),
        ..BorderRouter::default()
    }]);
    let ended = unreached(&world, &service, 2).await;
    assert!(ended["error"].get("hint").is_none(), "{ended}");

    // The border router of the network answered, and the routes cannot be read.
    *lan.routers.lock().expect("the routers") = Some(vec![router("ours", HOME_ID)]);
    let ended = unreached(&world, &service, 3).await;
    assert!(ended["error"].get("hint").is_none(), "{ended}");

    // It does not say its prefix.
    *lan.routers.lock().expect("the routers") = Some(vec![BorderRouter {
        omr_prefix: None,
        ..router("ours", HOME_ID)
    }]);
    *lan.routes.lock().expect("the routes") = Some(Vec::new());
    let ended = unreached(&world, &service, 4).await;
    assert!(ended["error"].get("hint").is_none(), "{ended}");

    // A failure before the device joined is none of this: nobody is searched for.
    *lan.routers.lock().expect("the routers") = Some(Vec::new());
    let searches = lan.searches.load(Ordering::SeqCst);
    let early = world.thread_light(5);
    early.fail_commissioning_at(Some((
        CommissioningStep::VerifyingAttestation,
        "the device stopped answering",
    )));
    let ended = run(&service, commission(&early, None)).await;
    assert_eq!(ended["state"], "failed", "{ended}");
    assert!(ended["error"].get("hint").is_none(), "{ended}");
    let refused = world.thread_light(6);
    let ended = run(&service, commission(&refused, None)).await;
    assert_eq!(ended["state"], "succeeded", "{ended}");
    assert_eq!(lan.searches.load(Ordering::SeqCst), searches);
    host.stop().await;
}

/// What looks into a failure says something only when the device was given a Thread
/// network and joined: the engine says the kind of network, or there was no other one.
#[tokio::test(start_paused = true)]
async fn a_hint_needs_a_device_that_joined_a_thread_network() {
    let lan = Arc::new(FakeLan::default());
    *lan.routers.lock().expect("the routers") = Some(Vec::new());
    let storage: Arc<dyn Storage> = Arc::new(matter_rs_engine::MemoryStorage::new());
    let fake: Arc<dyn Lan> = lan.clone();
    let part = Arc::new(Part::load(storage, fake));
    part.import(Some("home"), &Secret::new(String::from(HOME)), false)
        .expect("imported");
    let offer = part.offer(None).expect("no failure").expect("the default");
    assert_eq!(offer.name, "home");
    assert_eq!(offer.id, HOME_ID);
    assert_eq!(offer.credentials, credentials(HOME));

    let node = NodeId::new(0x11);
    let failed = || EngineError::CommissioningFailed {
        node,
        step: CommissioningStep::FindingOperational,
        reason: String::from("not found"),
    };
    let refused = |kind| EngineError::NetworkRefused {
        node,
        kind,
        reason: String::from("the device was not found on the network"),
    };
    let joined = [
        CommissioningStep::ConfiguringNetwork,
        CommissioningStep::JoiningNetwork,
        CommissioningStep::FindingOperational,
    ];
    let not_looked_for = [
        CommissioningStep::ConfiguringNetwork,
        CommissioningStep::JoiningNetwork,
    ];
    for (error, steps, only, said) in [
        // Thread was the only network the device could have joined.
        (failed(), &joined[..], true, true),
        // It was offered a Wi-Fi network too, and nothing says which one it took.
        (failed(), &joined[..], false, false),
        // The engine says which one.
        (refused(NetworkKind::Thread), &joined[..], false, true),
        (refused(NetworkKind::Wifi), &joined[..], false, false),
        (refused(NetworkKind::Wifi), &joined[..], true, false),
        // It was never looked for on the network: it did not get that far.
        (
            refused(NetworkKind::Thread),
            &not_looked_for[..],
            true,
            false,
        ),
        (failed(), &[][..], true, false),
        // Another failure altogether.
        (EngineError::DeviceNotFound(node), &joined[..], true, false),
    ] {
        let found = part.diagnosis(&offer, only)(&error, steps).await;
        assert_eq!(
            found.as_ref().map(|found| found.hint),
            said.then_some("no-border-router"),
            "{error} after {steps:?}, only: {only}"
        );
    }
}

/// With a Wi-Fi network offered next to the default Thread network, a failure after the
/// join does not say which one the device took, and nothing is said. Naming the Thread
/// network leaves the Wi-Fi network out, and the hint is there.
#[tokio::test(start_paused = true)]
async fn the_default_wifi_network_is_not_offered_next_to_a_thread_network_that_is_named() {
    let world = World::with_home();
    let lan = Arc::new(FakeLan::default());
    *lan.routers.lock().expect("the routers") = Some(Vec::new());
    let host = world
        .start_with(Settings {
            wifi: Some(NetworkCredentials::wifi("house", "wifi-password")),
            ..with_thread(&world, &lan)
        })
        .await;
    let service = host.service();
    service
        .call(import(HOME, Some("home"), false))
        .await
        .expect("imported");

    let ended = unreached(&world, &service, 1).await;
    assert!(ended["error"].get("hint").is_none(), "{ended}");

    let light = world.thread_light(2);
    light.fail_commissioning_at(Some((
        CommissioningStep::FindingOperational,
        "the device did not announce itself",
    )));
    let ended = run(&service, commission(&light, Some("home"))).await;
    assert_eq!(ended["error"]["hint"], "no-border-router", "{ended}");
    assert_eq!(ended["error"]["border_routers_seen"], 0, "{ended}");
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_dataset_is_in_no_log_line_answer_state_failure_or_debug_output() {
    if !super::runs_alone(
        "thread::a_dataset_is_in_no_log_line_answer_state_failure_or_debug_output",
    ) {
        return;
    }
    let lines = Lines::default();
    let subscriber = {
        let lines = lines.clone();
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || lines.clone())
            .finish()
    };
    let _guard = tracing::subscriber::set_default(subscriber);
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

    let world = World::with_home();
    let lan = Arc::new(FakeLan::default());
    *lan.routers.lock().expect("the routers") = Some(vec![router("ours", HOME_ID)]);
    *lan.routes.lock().expect("the routes") = Some(Vec::new());
    let settings = with_thread(&world, &lan);
    let mut shown = format!("{settings:?}");
    let host = world.start_with(settings).await;
    let service = host.service();

    let mut say = |result: Result<Value, Failure>| match result {
        Ok(answer) => shown.push_str(&answer.to_string()),
        Err(failure) => {
            shown.push_str(&format!("{failure:?}{}", failure.to_json()));
        }
    };
    for request in [
        import(HOME, Some("home"), false),
        import(GARDEN, Some("garden"), true),
        // A dataset that ends in the middle and one with something that is no digit: what
        // is wrong is said without repeating it.
        import(&HOME[..HOME.len() - 2], None, false),
        import(&format!("{HOME}zz"), None, false),
        import(HOME, Some("garden"), false),
    ] {
        say(Ok(json!(format!("{request:?}"))));
        say(service.call(request).await);
    }
    for request in [
        Request::ThreadNetworks,
        Request::ThreadNetwork(String::from("home")),
        Request::ThreadDefault(String::from("home")),
        Request::ThreadRouters {
            window: std::time::Duration::from_secs(1),
        },
        Request::State,
    ] {
        say(service.call(request).await);
    }
    // A commissioning that works, one whose network the device does not find, and one
    // that ends with a hint.
    let first = world.thread_light(1);
    say(Ok(run(&service, commission(&first, None)).await));
    let second = world.thread_light(2);
    say(Ok(run(&service, commission(&second, Some("garden"))).await));
    say(Ok(unreached(&world, &service, 3).await));
    say(service.call(Request::Nodes).await);
    say(service.call(forget(String::from("garden"))).await);
    host.stop().await;

    let log = String::from_utf8(lines.0.lock().unwrap().clone()).expect("the log is text");
    assert!(log.contains("Thread network imported"), "{log}");
    assert!(log.contains("Thread network forgotten"), "{log}");
    assert!(shown.contains("no-route"), "{shown}");
    let upper = |text: &str| text.to_ascii_uppercase();
    for secret in [HOME_KEY, HOME_PSKC, GARDEN_KEY, HOME, GARDEN] {
        for (name, text) in [("the log", &log), ("an answer", &shown)] {
            assert!(
                !text.contains(secret) && !text.contains(&upper(secret)),
                "{name} holds {secret}: {text}"
            );
        }
    }
    // Sixteen octets of a key as decimal numbers would be a dataset shown as a list.
    assert!(!shown.contains("212, 127, 80, 39"), "{shown}");
    assert!(!log.contains("212, 127, 80, 39"), "{log}");
}
