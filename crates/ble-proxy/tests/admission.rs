//! Who may connect: the route is opened for a time, under a secret that is worth nothing
//! afterwards.

mod common;

use std::time::Duration;

use common::{FakeClient, open_hub};
use matter_rs_ble_proxy::{Close, Frame, Hub, Limits, Refusal};
use serde_json::json;

#[tokio::test(start_paused = true)]
async fn nobody_connects_to_a_hub_that_was_not_opened() {
    let hub = Hub::new(Limits::default());
    assert_eq!(hub.admit("").unwrap_err(), Refusal::Unknown);
    assert_eq!(hub.admit("anything").unwrap_err(), Refusal::Unknown);
    assert_eq!(hub.status().open_for, None);
}

#[tokio::test(start_paused = true)]
async fn only_the_secret_of_the_open_route_lets_a_client_in() {
    let (hub, secret) = open_hub(Limits::default());
    assert_eq!(secret.len(), 43, "256 bits in the URL alphabet");
    assert!(
        secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "the secret is one path segment"
    );
    for wrong in [
        String::new(),
        secret[..42].to_owned(),
        format!("{secret}x"),
        secret.to_uppercase(),
        "x".repeat(43),
    ] {
        assert_eq!(hub.admit(&wrong).unwrap_err(), Refusal::Unknown);
    }
    assert!(hub.admit(&secret).is_ok());
    assert_eq!(hub.status().open_for, Some(Duration::from_secs(900)));
}

#[tokio::test(start_paused = true)]
async fn after_its_time_the_secret_is_worth_nothing_and_a_client_that_is_in_stays() {
    let hub = Hub::new(Limits::default());
    let secret = hub.open(Duration::from_secs(60)).expect("the hub opens");
    let secret = secret.expose().clone();
    let mut client = FakeClient::join(&hub, &secret).await;

    // The clock is the test's: sleeping moves it, and lets the connection's timers run.
    tokio::time::sleep(Duration::from_secs(59)).await;
    assert!(hub.admit(&secret).is_ok());
    client.frame(Frame::Pong).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(hub.admit(&secret).unwrap_err(), Refusal::Unknown);
    assert_eq!(hub.status().open_for, None);

    // The client that was let in is still served.
    assert_eq!(hub.status().clients, 1);
    client.frame(Frame::Pong).await;
    assert!(hub.ready().is_ok());
}

#[tokio::test(start_paused = true)]
async fn opening_again_gives_a_new_secret_and_ends_the_old_one() {
    let (hub, first) = open_hub(Limits::default());
    let second = hub.open(Duration::from_secs(60)).expect("the hub opens");
    assert_ne!(&first, second.expose());
    assert_eq!(hub.admit(&first).unwrap_err(), Refusal::Unknown);
    assert!(hub.admit(second.expose()).is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_secret_does_not_outlive_its_hub() {
    // A restart of the service is a new hub: it knows nothing of what an old one gave out.
    let (_, secret) = open_hub(Limits::default());
    let restarted = Hub::new(Limits::default());
    assert_eq!(restarted.admit(&secret).unwrap_err(), Refusal::Unknown);
    let (reopened, _) = open_hub(Limits::default());
    assert_eq!(reopened.admit(&secret).unwrap_err(), Refusal::Unknown);
}

#[tokio::test(start_paused = true)]
async fn closing_ends_the_admission_and_every_connection() {
    let (hub, secret) = open_hub(Limits::default());
    let first = FakeClient::join(&hub, &secret).await;
    let second = FakeClient::connect(&hub, &secret);
    assert!(hub.close(), "the route was open");
    assert!(!hub.close(), "and is not any more");
    assert_eq!(hub.admit(&secret).unwrap_err(), Refusal::Unknown);
    for client in [first, second] {
        assert_eq!(
            client.closed().await.last(),
            Some(&Frame::Close(Close::GoingAway))
        );
    }
    assert_eq!(hub.status().clients, 0);
    // The route can be opened again.
    let again = hub.open(Duration::from_secs(60)).expect("the hub opens");
    assert!(hub.admit(again.expose()).is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_hub_that_is_shut_down_stays_shut() {
    let (hub, secret) = open_hub(Limits::default());
    let client = FakeClient::join(&hub, &secret).await;
    hub.shut_down();
    client.closed().await;
    assert_eq!(hub.admit(&secret).unwrap_err(), Refusal::Unknown);
    assert_eq!(
        hub.open(Duration::from_secs(60)).unwrap_err(),
        matter_rs_ble_proxy::Error::Stopped
    );
}

#[tokio::test(start_paused = true)]
async fn no_more_clients_than_the_limit_are_let_in() {
    let limits = Limits {
        max_clients: 2,
        ..Limits::default()
    };
    let (hub, secret) = open_hub(limits);
    let first = FakeClient::join(&hub, &secret).await;
    // A ticket holds a place before its client is connected.
    let ticket = hub.admit(&secret).expect("the second place");
    assert_eq!(hub.admit(&secret).unwrap_err(), Refusal::Full);
    // Without the secret the answer stays the one for a route that is not there.
    assert_eq!(hub.admit("wrong").unwrap_err(), Refusal::Unknown);
    drop(ticket);
    let second = FakeClient::join(&hub, &secret).await;
    assert_eq!(hub.admit(&secret).unwrap_err(), Refusal::Full);
    first.vanish().await;
    assert!(hub.admit(&secret).is_ok());
    drop(second);
}

#[tokio::test(start_paused = true)]
async fn nothing_shows_the_secret() {
    let hub = Hub::new(Limits::default());
    let secret = hub.open(Duration::from_secs(60)).expect("the hub opens");
    let ticket = hub.admit(secret.expose()).expect("let in");
    let mut shown = format!("{hub:?} {secret:?} {secret} {ticket:?} {:?}", hub.status());
    shown.push_str(&format!("{:?}", hub.admit("wrong").unwrap_err()));
    drop(ticket);
    // A client that is connected, one that is refused, and what each is sent.
    let mut client = FakeClient::join(&hub, secret.expose()).await;
    client
        .send(json!({ "type": "hello", "version": 1, "secret": secret.expose() }))
        .await;
    for frame in client.closed().await {
        shown.push_str(&format!("{frame:?}"));
    }
    assert!(!shown.contains(secret.expose().as_str()), "{shown}");
    assert!(shown.contains("[REDACTED]"));
}
