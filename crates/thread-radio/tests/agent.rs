//! The client of the agent against a bus that says what the test tells it to: the states of
//! the radio, the failures, and what the three changing calls send.

#![cfg(target_os = "linux")]

use std::time::Duration;

use matter_rs_engine::Secret;
use matter_rs_thread_radio::testing::{FakeAgent, FakeBus, FakeUnit, dataset, formed_key};
use matter_rs_thread_radio::{
    Agent, AgentError, Beacon, DbusAgent, Down, Neighbour, RadioNetwork, RadioState, Reason, Role,
    Running, exit,
};

fn agent(bus: &FakeBus) -> DbusAgent {
    DbusAgent::new("wpan0").on_bus(bus.address())
}

async fn reason(agent: &DbusAgent) -> Reason {
    match agent.state().await {
        RadioState::Down(down) => down.reason,
        RadioState::Running(running) => panic!("the agent runs: {running:?}"),
    }
}

async fn running(agent: &DbusAgent) -> Running {
    match agent.state().await {
        RadioState::Running(running) => running,
        RadioState::Down(down) => panic!("the agent is down: {down:?}"),
    }
}

#[tokio::test]
async fn an_idle_agent_says_its_role_and_no_network() {
    let bus = FakeBus::start("wpan0");
    let agent = agent(&bus);
    let state = running(&agent).await;
    assert_eq!(state.role, Role::Disabled);
    // The agent answers a name and a channel also without a network: they are of none.
    assert_eq!(state.network, None);
    assert_eq!(state.neighbours, Some(Vec::new()));
    assert_eq!(
        state.radio_version.as_deref(),
        Some("OPENTHREAD/test; SIMULATION")
    );
    assert_eq!(state.agent_version.as_deref(), Some("test-1"));
    assert_eq!(agent.dataset().await.map(|d| d.is_some()), Ok(false));
}

#[tokio::test]
async fn a_network_is_formed_read_left_and_joined_again() {
    let bus = FakeBus::start("wpan0");
    let neighbour = Neighbour {
        extended_address: 0x1122_3344_5566_7788,
        rloc16: 0x2c01,
        age_s: 7,
        average_rssi: -61,
        last_rssi: -58,
        link_quality_in: 3,
        child: true,
        full_thread_device: false,
        rx_on_when_idle: false,
    };
    bus.world().agent.as_mut().expect("an agent").neighbours = vec![neighbour];
    let agent = agent(&bus);

    assert_eq!(agent.form("home", Some(15)).await, Ok(()));
    let state = running(&agent).await;
    assert_eq!(state.role, Role::Leader);
    assert_eq!(
        state.network,
        Some(RadioNetwork {
            network_name: Some(String::from("home")),
            channel: Some(15),
            pan_id: Some(0x1201),
            extended_pan_id: Some([0xfa, 0x4e, 0, 0, 0, 0, 0, 1]),
        })
    );
    assert_eq!(state.neighbours, Some(vec![neighbour]));
    let formed = agent
        .dataset()
        .await
        .expect("an answer")
        .expect("a dataset");
    assert_eq!(formed.expose(), &dataset(1, "home", 15));
    assert_eq!(bus.world().changes, ["Attach"]);

    assert_eq!(agent.leave().await, Ok(()));
    assert_eq!(running(&agent).await.role, Role::Disabled);
    assert_eq!(agent.dataset().await.map(|d| d.is_some()), Ok(false));

    assert_eq!(agent.join(&formed).await, Ok(()));
    let state = running(&agent).await;
    assert_eq!(state.role, Role::Router);
    assert_eq!(
        state.network.and_then(|network| network.extended_pan_id),
        Some([0xfa, 0x4e, 0, 0, 0, 0, 0, 1])
    );
    assert_eq!(
        bus.world().changes,
        ["Attach", "LeaveNetwork", "Set:ActiveDatasetTlvs", "Join"]
    );
}

#[tokio::test]
async fn a_channel_outside_the_band_is_not_sent() {
    let bus = FakeBus::start("wpan0");
    let agent = agent(&bus);
    for channel in [0, 10, 27, 255] {
        assert_eq!(
            agent.form("home", Some(channel)).await,
            Err(AgentError::Refused(String::from("InvalidArgs")))
        );
    }
    assert!(bus.world().changes.is_empty());
    // Without a channel the agent chooses among all of them.
    assert_eq!(agent.form("home", None).await, Ok(()));
    assert_eq!(
        running(&agent).await.network.and_then(|n| n.channel),
        Some(11)
    );
}

#[tokio::test]
async fn a_scan_gives_what_was_heard() {
    let bus = FakeBus::start("wpan0");
    let heard = vec![
        Beacon {
            extended_address: 0xaabb_ccdd_eeff_0011,
            pan_id: 0xface,
            channel: 20,
            rssi: -70,
            lqi: 140,
        },
        Beacon {
            extended_address: 1,
            pan_id: 2,
            channel: 11,
            rssi: -95,
            lqi: 3,
        },
    ];
    bus.world().agent.as_mut().expect("an agent").beacons = heard.clone();
    let agent = agent(&bus);
    assert_eq!(agent.scan().await, Ok(heard));
    assert!(bus.world().changes.is_empty());
}

#[tokio::test]
async fn an_agent_that_is_not_there_is_named_by_the_state_of_its_unit() {
    let bus = FakeBus::start("wpan0");
    let agent = agent(&bus);
    bus.world().agent = None;
    for (unit, expected, status) in [
        (FakeUnit::not_found(), Reason::AgentNotInstalled, None),
        (FakeUnit::stopped(), Reason::AgentStopped, None),
        (FakeUnit::running(), Reason::AgentStarting, None),
        (
            FakeUnit::restarting_after_exit(exit::RADIO_MISSING),
            Reason::RadioMissing,
            Some(exit::RADIO_MISSING),
        ),
        (
            FakeUnit::restarting_after_exit(exit::NOT_CONFIGURED),
            Reason::AgentNotConfigured,
            Some(exit::NOT_CONFIGURED),
        ),
        (
            FakeUnit::restarting_after_exit(6),
            Reason::RadioSilent,
            Some(6),
        ),
        (
            FakeUnit::restarting_after_exit(3),
            Reason::RadioIncompatible,
            Some(3),
        ),
        (
            FakeUnit::restarting_after_exit(1),
            Reason::AgentFailed,
            Some(1),
        ),
        (
            FakeUnit::restarting_after_signal(11),
            Reason::AgentFailed,
            None,
        ),
    ] {
        bus.world().unit = unit.clone();
        assert_eq!(
            agent.state().await,
            RadioState::Down(Down {
                reason: expected,
                exit_status: status
            }),
            "{unit:?}"
        );
    }
    // Every call says the same instead of waiting.
    assert_eq!(agent.scan().await, Err(AgentError::Down(Reason::NotKnown)));
    assert!(agent.form("home", None).await.is_err());
    assert!(agent.leave().await.is_err());
    assert!(agent.dataset().await.is_err());
}

#[tokio::test]
async fn what_cannot_be_found_out_is_not_known() {
    let bus = FakeBus::start("wpan0");
    let agent = agent(&bus);
    {
        let mut world = bus.world();
        world.agent = None;
        // No service manager to ask: another init system, or a container.
        world.manager = false;
    }
    assert_eq!(reason(&agent).await, Reason::NotKnown);
}

#[tokio::test]
async fn a_bus_that_refuses_is_named() {
    let bus = FakeBus::start("wpan0");
    let agent = agent(&bus);
    bus.world().denied = true;
    assert_eq!(reason(&agent).await, Reason::AccessDenied);
    assert_eq!(
        agent.form("home", None).await,
        Err(AgentError::Down(Reason::AccessDenied))
    );
    assert_eq!(
        agent.dataset().await.map(|d| d.is_some()),
        Err(AgentError::Down(Reason::AccessDenied))
    );
    assert!(bus.world().changes.is_empty());
}

#[tokio::test]
async fn no_bus_is_named_and_a_bus_that_comes_back_is_used_again() {
    let agent = DbusAgent::new("wpan0").on_bus("unix:path=/nonexistent/matter-rs-test-bus");
    assert_eq!(reason(&agent).await, Reason::BusUnreachable);
    assert_eq!(
        agent.scan().await,
        Err(AgentError::Down(Reason::BusUnreachable))
    );

    let bus = FakeBus::start("wpan0");
    let agent = self::agent(&bus);
    assert_eq!(running(&agent).await.role, Role::Disabled);
    bus.disconnect_clients();
    // A call may still meet the connection as it closes; the next one has a new one.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let RadioState::Running(running) = agent.state().await {
            assert_eq!(running.role, Role::Disabled);
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "no new connection");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn an_agent_that_refuses_or_goes_away_is_an_error_without_a_dataset_in_it() {
    let bus = FakeBus::start("wpan0");
    let agent = agent(&bus);
    bus.world().agent.as_mut().expect("an agent").refuses =
        Some((String::from("Attach"), String::from("Busy")));
    assert_eq!(
        agent.form("home", None).await,
        Err(AgentError::Refused(String::from("Busy")))
    );
    let secret = Secret::new(dataset(9, "elsewhere", 12));
    let refused = agent.join(&secret).await.expect_err("refused");
    assert_eq!(refused, AgentError::Refused(String::from("Busy")));

    // An agent that crashes while it is asked.
    {
        let mut world = bus.world();
        let agent = world.agent.as_mut().expect("an agent");
        agent.refuses = None;
        agent.vanishes_on = Some(String::from("Set:ActiveDatasetTlvs"));
        world.unit = FakeUnit::restarting_after_signal(6);
    }
    let gone = agent.join(&secret).await.expect_err("gone");
    assert_eq!(gone, AgentError::Down(Reason::NotKnown));
    assert_eq!(reason(&agent).await, Reason::AgentFailed);

    // Neither error, nor the agent, shows an octet of the dataset or of a key.
    let shown = format!("{refused:?} {refused} {gone:?} {gone} {agent:?} {secret:?}");
    for octets in [formed_key(9).as_slice(), secret.expose().as_slice()] {
        let hex: String = octets.iter().map(|octet| format!("{octet:02x}")).collect();
        assert!(!shown.contains(&hex), "{shown}");
        assert!(!shown.contains(&format!("{octets:?}")), "{shown}");
    }
}

#[tokio::test]
async fn an_error_name_from_the_agent_is_cut_to_letters_and_digits() {
    let bus = FakeBus::start("wpan0");
    let agent = agent(&bus);
    bus.world().agent.as_mut().expect("an agent").refuses = Some((
        String::from("Scan"),
        // A name is letters, digits and `_` between dots; the rest of it is dropped anyway.
        format!("Odd_Name.{}", "x".repeat(100)),
    ));
    let Err(AgentError::Refused(name)) = agent.scan().await else {
        panic!("not refused");
    };
    assert!(name.starts_with("OddNamexxx"), "{name}");
    assert_eq!(name.len(), 48);
}

#[tokio::test]
async fn an_agent_of_another_interface_is_another_agent() {
    let bus = FakeBus::start("wpan0");
    let other = DbusAgent::new("wpan1").on_bus(bus.address());
    bus.world().unit = FakeUnit::stopped();
    assert_eq!(reason(&other).await, Reason::AgentStopped);
    bus.world().agent = Some(FakeAgent::idle());
    assert_eq!(reason(&other).await, Reason::AgentStopped);
}
