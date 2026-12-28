//! The Thread radio of this machine in the controller of the service, on the fake engine and
//! a bus of the test's own with an agent that says what the test tells it to: that nothing
//! is formed or left without a confirmation, that a radio on a network is left alone, that
//! the network it formed is kept and handed to the next device, also after a restart, that a
//! radio which cannot be asked is named and stops nothing else, and that no key is shown.
//!
//! The bus is a real socket, so these tests run on real time: on a paused clock every bound
//! on an answer of the agent would pass at once.

use std::sync::Arc;
use std::time::Duration;

use matter_rs_controller::thread::Dataset;
use matter_rs_engine::testing::{FakeDevice, FakeDeviceConfig, FakeReach};
use matter_rs_engine::{AttestationPolicy, NetworkCredentials, NetworkKind, Secret, Storage};
use matter_rs_thread_radio::testing::{FakeAgent, FakeBus, FakeUnit, dataset, formed_key};
use matter_rs_thread_radio::{Agent, Beacon, DbusAgent, RadioSettings};
use serde_json::{Value, json};

use super::{Lines, World, ended, settings};
use crate::control::protocol::{ErrorCode, ExposureArgs, Failure, Over, Request};
use crate::controller::thread::radio::Radio as ThreadRadio;
use crate::controller::thread::testing::FakeLan;
use crate::controller::thread::{Lan, Part};
use crate::controller::{ControllerService, Radio, Settings, Threads};

/// A dataset of the command line reference of `OpenThread`
/// (<https://github.com/openthread/openthread/blob/main/src/cli/README_DATASET.md>); its
/// keys are public.
const GARDEN: &str = "0e08000000000001000000030000164a0300001735060004001fffe00208b182e6a17996cecc0708fd3f363fa8f1b0bc0510ebb6f6a447c96e1542176df3a834ac0e030f4f70656e5468726561642d3663393901026c99041096e9cdfe1eb1363a3676e2b94df0271b0c0402a0f7f8";
const GARDEN_KEY: &str = "ebb6f6a447c96e1542176df3a834ac0e";

/// Channel, PAN id, extended PAN id and network name of a network, without its key.
const KEYLESS: &str = "00030000130102e49c02084fe76e9a8b5edaf5030f4f70656e5468726561642d65343963";

fn radio_settings() -> RadioSettings {
    RadioSettings {
        device: String::from("/dev/ttyACM0"),
        baudrate: 460_800,
        flow_control: false,
        interface: String::from("wpan0"),
        backbone: None,
        forwarding: true,
    }
}

/// The part of the Thread networks with the radio behind the agent on `bus`.
fn part(world: &World, lan: &Arc<FakeLan>, bus: &FakeBus) -> Arc<Part> {
    let storage: Arc<dyn Storage> = world.storage.clone();
    let lan: Arc<dyn Lan> = lan.clone();
    let agent: Arc<dyn Agent> = Arc::new(DbusAgent::new("wpan0").on_bus(bus.address()));
    Arc::new(Part::load(storage, lan).with_radio(ThreadRadio::new(radio_settings(), agent)))
}

/// Settings with Bluetooth, the Thread networks of the world's storage and the radio behind
/// the agent on `bus`.
fn with_radio(world: &World, lan: &Arc<FakeLan>, bus: &FakeBus) -> Settings {
    Settings {
        radio: Radio::Enabled { adapter: None },
        threads: Threads::Enabled(part(world, lan, bus)),
        ..settings(8, AttestationPolicy::strict())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn form(name: Option<&str>, confirm: bool) -> Request {
    Request::ThreadForm {
        name: name.map(String::from),
        network_name: Some(String::from("home")),
        channel: Some(15),
        confirm,
    }
}

fn import(dataset: &str, name: &str) -> Request {
    Request::ThreadImport {
        name: Some(String::from(name)),
        dataset: Secret::new(String::from(dataset)),
        default: false,
    }
}

fn join(name: Option<&str>) -> Request {
    Request::ThreadJoin {
        name: name.map(String::from),
    }
}

/// A light that is in radio range only and joins a Thread network.
fn thread_light(world: &World, discriminator: u16) -> FakeDevice {
    world.fake.add_device(
        FakeDeviceConfig::light(discriminator).reached(FakeReach::Bluetooth {
            network: Some(NetworkKind::Thread),
        }),
    )
}

fn commission(device: &FakeDevice, over: Option<Over>) -> Request {
    Request::Commission {
        code: device.manual_code(),
        label: None,
        exposure: ExposureArgs::default(),
        over,
        thread: None,
        wifi: None,
    }
}

async fn run(service: &ControllerService, request: Request) -> Value {
    let started = service
        .call(request)
        .await
        .expect("the commissioning starts");
    ended(service, started["id"].as_u64().expect("an id")).await
}

async fn radio_of_state(service: &ControllerService) -> Value {
    service.call(Request::State).await.expect("the state")["thread"]["radio"].clone()
}

fn changes(bus: &FakeBus) -> Vec<String> {
    bus.world().changes.clone()
}

/// What the agent on the bus holds as its dataset.
fn agent_dataset(bus: &FakeBus) -> Vec<u8> {
    bus.world()
        .agent
        .as_ref()
        .expect("an agent")
        .dataset
        .clone()
}

async fn refused(service: &ControllerService, request: Request) -> Failure {
    match service.call(request).await {
        Err(failure) => failure,
        Ok(answer) => panic!("not refused: {answer}"),
    }
}

async fn known(service: &ControllerService) -> Value {
    service.call(Request::ThreadNetworks).await.expect("a list")
}

#[tokio::test]
async fn nothing_is_formed_or_left_without_a_confirmation() {
    let world = World::new();
    let lan = Arc::new(FakeLan::default());
    let bus = FakeBus::start("wpan0");
    let host = world.start_with(with_radio(&world, &lan, &bus)).await;
    let service = host.service();

    let failure = refused(&service, form(None, false)).await;
    assert_eq!(failure.code, ErrorCode::ConfirmationMissing);
    assert!(
        failure.message.contains("nothing was changed"),
        "{failure:?}"
    );
    assert_eq!(changes(&bus), Vec::<String>::new());
    assert_eq!(agent_dataset(&bus), Vec::<u8>::new());
    assert_eq!(
        known(&service).await,
        json!({"networks": [], "default": null})
    );

    // The same for a radio that is on a network and is asked to leave it.
    service.call(form(None, true)).await.expect("formed");
    let before = agent_dataset(&bus);
    let failure = refused(&service, Request::ThreadLeave { confirm: false }).await;
    assert_eq!(failure.code, ErrorCode::ConfirmationMissing);
    assert!(
        failure.message.contains("nothing was changed"),
        "{failure:?}"
    );
    assert_eq!(changes(&bus), ["Attach"]);
    assert_eq!(agent_dataset(&bus), before);
    host.stop().await;
}

#[tokio::test]
async fn a_formed_network_is_the_default_and_is_there_again_after_a_restart() {
    let world = World::new();
    let lan = Arc::new(FakeLan::default());
    let bus = FakeBus::start("wpan0");
    let host = world.start_with(with_radio(&world, &lan, &bus)).await;
    let service = host.service();

    let idle = service.call(Request::ThreadRadio).await.expect("a state");
    assert_eq!(idle["state"], "running");
    assert_eq!(idle["role"], "disabled");
    assert_eq!(idle["network"], Value::Null);
    assert_eq!(
        idle["settings"],
        json!({"device": "/dev/ttyACM0", "interface": "wpan0"})
    );

    let formed = service
        .call(form(Some("house"), true))
        .await
        .expect("formed");
    assert_eq!(formed["name"], "house");
    assert_eq!(formed["default"], true);
    assert_eq!(formed["formed"], true);
    assert_eq!(formed["network_name"], "home");
    assert_eq!(formed["channel"], 15);
    assert_eq!(formed["has_network_key"], true);
    assert_eq!(formed["radio"]["role"], "leader");
    assert_eq!(formed["radio"]["network"]["known_as"], "house");
    assert_eq!(changes(&bus), ["Attach"]);
    // The agent made the key, and the store has the dataset the agent has.
    let of_agent = agent_dataset(&bus);
    assert!(!of_agent.is_empty());
    assert_eq!(
        known(&service).await["networks"][0]["extended_pan_id"],
        formed["extended_pan_id"]
    );
    assert_eq!(known(&service).await["default"], "house");
    host.stop().await;

    // The service starts again: the agent kept its network, the store kept the dataset, and
    // the two are known to be the same network. Nothing is formed a second time.
    let host = world.start_with(with_radio(&world, &lan, &bus)).await;
    let service = host.service();
    let radio = radio_of_state(&service).await;
    assert_eq!(radio["configured"], true);
    assert_eq!(radio["state"], "running");
    assert_eq!(radio["role"], "leader");
    assert_eq!(radio["network"]["known_as"], "house");
    assert_eq!(radio["network"]["channel"], 15);
    assert_eq!(known(&service).await["default"], "house");
    assert_eq!(changes(&bus), ["Attach"]);
    assert_eq!(agent_dataset(&bus), of_agent);

    // A Thread device is commissioned without a network being named: it is given the
    // dataset of the network the radio formed, and no other.
    world
        .fake
        .accept_network(NetworkCredentials::thread(of_agent.clone()));
    let light = thread_light(&world, 1);
    let commissioned = run(&service, commission(&light, Some(Over::Bluetooth))).await;
    assert_eq!(commissioned["state"], "succeeded", "{commissioned}");
    host.stop().await;
}

#[tokio::test]
async fn a_radio_that_is_on_a_network_forms_and_joins_no_other() {
    let world = World::new();
    let lan = Arc::new(FakeLan::default());
    let bus = FakeBus::start("wpan0");
    let theirs = dataset(7, "theirs", 20);
    {
        let mut said = bus.world();
        let agent = said.agent.as_mut().expect("an agent");
        agent.role = String::from("router");
        agent.dataset.clone_from(&theirs);
    }
    let host = world.start_with(with_radio(&world, &lan, &bus)).await;
    let service = host.service();
    service
        .call(import(GARDEN, "garden"))
        .await
        .expect("imported");

    let failure = refused(&service, form(None, true)).await;
    assert_eq!(failure.code, ErrorCode::ThreadRadioInUse);
    assert!(
        failure.message.contains("nothing was changed"),
        "{failure:?}"
    );
    assert!(
        failure
            .message
            .contains("a network the controller does not know"),
        "{failure:?}"
    );
    let failure = refused(&service, join(Some("garden"))).await;
    assert_eq!(failure.code, ErrorCode::ThreadRadioInUse);

    // A radio that is switched off and still has a dataset is on that network when it is
    // switched on: the dataset is in use as well.
    bus.world().agent.as_mut().expect("an agent").role = String::from("disabled");
    let failure = refused(&service, form(None, true)).await;
    assert_eq!(failure.code, ErrorCode::ThreadRadioInUse);

    assert_eq!(changes(&bus), Vec::<String>::new());
    assert_eq!(agent_dataset(&bus), theirs);
    // Only the imported network is known: the one of the radio was not taken in.
    assert_eq!(
        known(&service).await["networks"].as_array().map(Vec::len),
        Some(1)
    );
    host.stop().await;
}

#[tokio::test]
async fn what_the_store_would_refuse_is_said_before_the_radio_is_touched() {
    let world = World::new();
    let lan = Arc::new(FakeLan::default());
    let bus = FakeBus::start("wpan0");
    let host = world.start_with(with_radio(&world, &lan, &bus)).await;
    let service = host.service();
    service
        .call(import(GARDEN, "garden"))
        .await
        .expect("imported");

    let failure = refused(&service, form(Some("garden"), true)).await;
    assert_eq!(failure.code, ErrorCode::ThreadNameTaken);
    assert_eq!(changes(&bus), Vec::<String>::new());
    assert_eq!(agent_dataset(&bus), Vec::<u8>::new());
    host.stop().await;
}

#[tokio::test]
async fn a_network_that_cannot_be_kept_is_left_again() {
    let world = World::new();
    let lan = Arc::new(FakeLan::default());
    let bus = FakeBus::start("wpan0");
    let host = world.start_with(with_radio(&world, &lan, &bus)).await;
    let service = host.service();

    world
        .storage
        .refuse
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let failure = refused(&service, form(None, true)).await;
    world
        .storage
        .refuse
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(failure.code, ErrorCode::Storage, "{failure:?}");
    assert!(failure.message.contains("left it again"), "{failure:?}");
    assert_eq!(changes(&bus), ["Attach", "LeaveNetwork"]);
    assert_eq!(
        known(&service).await,
        json!({"networks": [], "default": null})
    );
    host.stop().await;
}

#[tokio::test]
async fn the_radio_joins_a_known_network_once_and_leaves_it_on_request() {
    let world = World::new();
    let lan = Arc::new(FakeLan::default());
    let bus = FakeBus::start("wpan0");
    let host = world.start_with(with_radio(&world, &lan, &bus)).await;
    let service = host.service();

    // No network is known, a network without its key, a name no network has.
    let failure = refused(&service, join(None)).await;
    assert_eq!(failure.code, ErrorCode::UnknownThreadNetwork);
    service
        .call(import(KEYLESS, "keyless"))
        .await
        .expect("imported");
    let failure = refused(&service, join(Some("keyless"))).await;
    assert_eq!(failure.code, ErrorCode::InvalidDataset);
    let failure = refused(&service, join(Some("cellar"))).await;
    assert_eq!(failure.code, ErrorCode::UnknownThreadNetwork);
    // Nothing to leave either.
    let failure = refused(&service, Request::ThreadLeave { confirm: true }).await;
    assert_eq!(failure.code, ErrorCode::ThreadRadioIdle);
    assert_eq!(changes(&bus), Vec::<String>::new());

    service
        .call(import(GARDEN, "garden"))
        .await
        .expect("imported");
    let joined = service.call(join(Some("garden"))).await.expect("joined");
    assert_eq!(joined["name"], "garden");
    assert_eq!(joined["joined"], true);
    assert_eq!(joined["radio"]["network"]["known_as"], "garden");
    assert_eq!(changes(&bus), ["Set:ActiveDatasetTlvs", "Join"]);
    // The agent was given the dataset as the store has it.
    let garden = Dataset::from_hex(GARDEN).expect("a dataset");
    assert_eq!(agent_dataset(&bus), garden.expose_tlvs());

    // It is on that network: asked again, nothing is sent.
    let again = service.call(join(Some("garden"))).await.expect("answered");
    assert_eq!(again["joined"], false);
    assert_eq!(changes(&bus), ["Set:ActiveDatasetTlvs", "Join"]);

    let left = service
        .call(Request::ThreadLeave { confirm: true })
        .await
        .expect("left");
    assert_eq!(left, json!({"left": true, "name": "garden"}));
    assert_eq!(
        changes(&bus),
        ["Set:ActiveDatasetTlvs", "Join", "LeaveNetwork"]
    );
    assert_eq!(agent_dataset(&bus), Vec::<u8>::new());
    // The controller still knows the network; the radio can join it again.
    assert_eq!(
        known(&service).await["networks"].as_array().map(Vec::len),
        Some(2)
    );
    host.stop().await;
}

#[tokio::test]
async fn what_is_around_is_shown_before_a_network_is_formed() {
    let world = World::new();
    let lan = Arc::new(FakeLan::default());
    *lan.routers.lock().expect("the routers") = Some(Vec::new());
    let bus = FakeBus::start("wpan0");
    bus.world().agent.as_mut().expect("an agent").beacons = vec![Beacon {
        extended_address: 0x0011_2233_4455_6677,
        pan_id: 0xbeef,
        channel: 25,
        rssi: -70,
        lqi: 120,
    }];
    let host = world.start_with(with_radio(&world, &lan, &bus)).await;
    let service = host.service();

    let around = service
        .call(Request::ThreadSurvey {
            window: Duration::from_secs(1),
        })
        .await
        .expect("a survey");
    assert_eq!(
        around["heard"],
        json!([{
            "pan_id": "beef", "channel": 25, "rssi": -70, "lqi": 120,
            "extended_address": "0011223344556677",
        }])
    );
    assert_eq!(around["border_routers"], json!([]));
    assert_eq!(around["radio"]["role"], "disabled");
    // Looking changes nothing.
    assert_eq!(changes(&bus), Vec::<String>::new());

    // A local network that cannot be searched is not one without border routers.
    *lan.routers.lock().expect("the routers") = None;
    let around = service
        .call(Request::ThreadSurvey {
            window: Duration::from_secs(1),
        })
        .await
        .expect("a survey");
    assert_eq!(around["border_routers"], Value::Null);
    host.stop().await;
}

#[tokio::test]
async fn a_radio_that_cannot_be_asked_is_named_and_stops_nothing_else() {
    let world = World::new();
    let lan = Arc::new(FakeLan::default());
    let bus = FakeBus::start("wpan0");
    let host = world.start_with(with_radio(&world, &lan, &bus)).await;
    let service = host.service();
    let mut discriminator = 10;

    let cases: [(FakeUnit, &str, Option<i64>); 6] = [
        // The package is not installed.
        (FakeUnit::not_found(), "agent-not-installed", None),
        // Installed and not started.
        (FakeUnit::stopped(), "agent-stopped", None),
        // The stick is not plugged in: the command of the unit says so with its exit code.
        (
            FakeUnit::restarting_after_exit(66),
            "radio-missing",
            Some(66),
        ),
        // The radio does not answer, as with a wrong speed of the serial line.
        (FakeUnit::restarting_after_exit(6), "radio-silent", Some(6)),
        // The configuration names no radio for the agent.
        (
            FakeUnit::restarting_after_exit(78),
            "agent-not-configured",
            Some(78),
        ),
        // The agent crashed.
        (FakeUnit::restarting_after_signal(11), "agent-failed", None),
    ];
    for (unit, reason, exit_status) in cases {
        {
            let mut said = bus.world();
            said.agent = None;
            said.unit = unit;
        }
        let radio = radio_of_state(&service).await;
        assert_eq!(radio["state"], "down", "{reason}: {radio}");
        assert_eq!(radio["reason"], reason, "{radio}");
        assert!(radio["message"].is_string(), "{radio}");
        assert_eq!(
            radio["exit_status"],
            json!(exit_status),
            "{reason}: {radio}"
        );
        // Nothing is invented about a radio that cannot be asked.
        assert_eq!(radio["role"], Value::Null);
        assert_eq!(radio["network"], Value::Null);
        assert_eq!(radio["neighbours"], Value::Null);

        for request in [
            form(None, true),
            join(None),
            Request::ThreadLeave { confirm: true },
            Request::ThreadSurvey {
                window: Duration::from_secs(1),
            },
        ] {
            // `join` without a known network is refused for that; with one it names the
            // radio. The other three name the radio.
            if matches!(request, Request::ThreadJoin { .. }) {
                continue;
            }
            let failure = refused(&service, request).await;
            assert_eq!(failure.code, ErrorCode::ThreadRadioUnavailable, "{reason}");
            assert_eq!(failure.details.get("reason"), Some(&json!(reason)));
        }

        // The controller goes on: a device on the local network is commissioned and the
        // known networks are kept as before.
        discriminator += 1;
        let light = world.light(discriminator);
        let commissioned = run(&service, commission(&light, None)).await;
        assert_eq!(commissioned["state"], "succeeded", "{reason}");
        assert_eq!(known(&service).await["networks"], json!([]));
    }

    // The bus does not let the service talk to the agent.
    {
        let mut said = bus.world();
        said.agent = Some(FakeAgent::idle());
        said.unit = FakeUnit::running();
        said.denied = true;
    }
    assert_eq!(radio_of_state(&service).await["reason"], "access-denied");

    // The agent is back: so is the radio, without a restart of the service.
    bus.world().denied = false;
    let radio = radio_of_state(&service).await;
    assert_eq!(radio["state"], "running", "{radio}");
    assert_eq!(radio["role"], "disabled");
    host.stop().await;
}

#[tokio::test]
async fn an_agent_that_crashes_or_refuses_while_forming_leaves_nothing_behind() {
    let world = World::new();
    let lan = Arc::new(FakeLan::default());
    let bus = FakeBus::start("wpan0");
    let host = world.start_with(with_radio(&world, &lan, &bus)).await;
    let service = host.service();

    bus.world().agent.as_mut().expect("an agent").refuses =
        Some((String::from("Attach"), String::from("Busy")));
    let failure = refused(&service, form(None, true)).await;
    assert_eq!(failure.code, ErrorCode::ThreadRadioUnavailable);
    assert_eq!(failure.details.get("reason"), Some(&json!("agent-refused")));
    assert_eq!(known(&service).await["networks"], json!([]));

    {
        let mut said = bus.world();
        let agent = said.agent.as_mut().expect("an agent");
        agent.refuses = None;
        agent.vanishes_on = Some(String::from("Attach"));
        said.unit = FakeUnit::restarting_after_signal(6);
    }
    let failure = refused(&service, form(None, true)).await;
    assert_eq!(
        failure.code,
        ErrorCode::ThreadRadioUnavailable,
        "{failure:?}"
    );
    assert_eq!(known(&service).await["networks"], json!([]));
    // The state names the crash, and the rest of the controller answers.
    assert_eq!(radio_of_state(&service).await["reason"], "agent-failed");
    let light = world.light(40);
    let commissioned = run(&service, commission(&light, None)).await;
    assert_eq!(commissioned["state"], "succeeded");
    host.stop().await;
}

#[tokio::test]
async fn a_build_or_a_configuration_without_the_radio_says_so() {
    let world = World::new();
    let lan = Arc::new(FakeLan::default());
    let storage: Arc<dyn Storage> = world.storage.clone();
    let of_lan: Arc<dyn Lan> = lan.clone();
    let host = world
        .start_with(Settings {
            threads: Threads::Enabled(Arc::new(Part::load(storage, of_lan))),
            ..settings(8, AttestationPolicy::strict())
        })
        .await;
    let service = host.service();
    assert_eq!(radio_of_state(&service).await, json!({"configured": false}));
    for request in [
        Request::ThreadRadio,
        form(None, true),
        join(None),
        Request::ThreadLeave { confirm: true },
        Request::ThreadSurvey {
            window: Duration::from_secs(1),
        },
    ] {
        let failure = refused(&service, request).await;
        assert_eq!(
            failure.code,
            ErrorCode::ThreadRadioNotEnabled,
            "{failure:?}"
        );
    }
    host.stop().await;
}

#[tokio::test]
async fn a_key_of_the_radio_is_in_no_log_line_answer_state_failure_or_debug_output() {
    if !super::runs_alone(
        "thread_radio::a_key_of_the_radio_is_in_no_log_line_answer_state_failure_or_debug_output",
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

    let world = World::new();
    let lan = Arc::new(FakeLan::default());
    *lan.routers.lock().expect("the routers") = Some(Vec::new());
    let bus = FakeBus::start("wpan0");
    let settings = with_radio(&world, &lan, &bus);
    let Threads::Enabled(part) = &settings.threads else {
        panic!("Thread networks are on");
    };
    // The line of the log about the radio, as the service writes it.
    part.watch_radio();
    let mut shown = format!("{settings:?}");
    let host = world.start_with(settings).await;
    let service = host.service();

    let mut say = |result: Result<Value, Failure>| match result {
        Ok(answer) => shown.push_str(&answer.to_string()),
        Err(failure) => shown.push_str(&format!("{failure:?}{}", failure.to_json())),
    };
    let survey = || Request::ThreadSurvey {
        window: Duration::from_secs(1),
    };
    for request in [
        Request::ThreadRadio,
        survey(),
        form(None, false),
        form(Some("house"), true),
        // On a network: refused, with the network named.
        form(Some("second"), true),
        Request::ThreadRadio,
        Request::State,
        Request::ThreadNetworks,
        Request::ThreadNetwork(String::from("house")),
        join(Some("house")),
        Request::ThreadLeave { confirm: true },
        import(GARDEN, "garden"),
        join(Some("garden")),
        survey(),
        Request::ThreadLeave { confirm: true },
    ] {
        say(Ok(json!(format!("{request:?}"))));
        say(service.call(request).await);
    }
    // A network that cannot be kept, and an agent that goes away.
    world
        .storage
        .refuse
        .store(true, std::sync::atomic::Ordering::SeqCst);
    say(service.call(form(Some("third"), true)).await);
    world
        .storage
        .refuse
        .store(false, std::sync::atomic::Ordering::SeqCst);
    bus.world().agent.as_mut().expect("an agent").vanishes_on = Some(String::from("Attach"));
    say(service.call(form(Some("fourth"), true)).await);
    say(service.call(Request::State).await);
    host.stop().await;

    let log = String::from_utf8(lines.0.lock().unwrap().clone()).expect("the log is text");
    assert!(log.contains("Thread network formed"), "{log}");
    assert!(log.contains("Thread radio: role"), "{log}");
    assert!(shown.contains("thread_radio_in_use"), "{shown}");
    // The keys of the networks the fake agent formed, the PSKc it made beside them, and the
    // key of the imported network.
    let mut secrets = vec![String::from(GARDEN_KEY), String::from(GARDEN)];
    for number in 1..=4_u8 {
        secrets.push(hex(&formed_key(number)));
        secrets.push(hex(&formed_key(number.wrapping_add(100))));
    }
    for secret in &secrets {
        for (name, text) in [("the log", &log), ("an answer", &shown)] {
            assert!(
                !text.contains(secret.as_str()) && !text.contains(&secret.to_ascii_uppercase()),
                "{name} holds {secret}: {text}"
            );
        }
    }
    // Sixteen octets of a key as decimal numbers would be a dataset shown as a list.
    let as_list = formed_key(1)
        .iter()
        .take(4)
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    assert!(
        !shown.contains(&as_list) && !log.contains(&as_list),
        "{shown}"
    );
}
