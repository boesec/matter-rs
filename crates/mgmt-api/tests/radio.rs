//! The routes of a lent Bluetooth radio: who is let in where the lending machine connects,
//! that the route cannot be told from one that does not exist without its secret, that what
//! a client sends ends at most its own connection, that the secret is in no log line, and
//! the two routes that open and close the way in.

#![cfg(feature = "ble-proxy")]

mod common;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use common::{FakeSource, TOKEN, call, capture_log, get, log_records, scratch};
use futures_util::{SinkExt as _, StreamExt as _};
use matter_rs_ble_proxy::{Hub, Limits};
use matter_rs_engine::{BoxFuture, Secret};
use matter_rs_mgmt_api::{
    Access, ControllerFailure, Device, Error, LENT_RADIO_PATH, ManagementSource, Pairing,
    PairingCode, Server, Status, Unavailable, router, routes,
};
use serde_json::{Map, Value, json};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as SocketError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const TIMEOUT: Duration = Duration::from_secs(30);

/// The operations the fake controller was asked for, with their arguments.
type Asked = Arc<Mutex<Vec<(String, Value)>>>;

/// The secret the fake controller gives out when it is asked to open the way in.
const GIVEN_OUT: &str = "given-out-SECRET-by-the-fake";

/// The fake source of the other tests with lent radios, or without.
struct RadioSource {
    service: FakeSource,
    radios: Option<Hub>,
    asked: Asked,
}

impl ManagementSource for RadioSource {
    fn status(&self) -> BoxFuture<'_, Status> {
        self.service.status()
    }

    fn devices(&self) -> BoxFuture<'_, Vec<Device>> {
        self.service.devices()
    }

    fn pairing(&self) -> BoxFuture<'_, Pairing> {
        self.service.pairing()
    }

    fn pairing_code(&self) -> BoxFuture<'_, Result<PairingCode, Unavailable>> {
        self.service.pairing_code()
    }

    fn config_path(&self) -> &Path {
        self.service.config_path()
    }

    fn controller(
        &self,
        op: &'static str,
        arguments: Map<String, Value>,
    ) -> BoxFuture<'_, Result<Value, ControllerFailure>> {
        Box::pin(async move {
            self.asked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((String::from(op), Value::Object(arguments.clone())));
            match op {
                "radio_open" if arguments.get("minutes") == Some(&json!(99)) => {
                    Err(ControllerFailure {
                        code: String::from("radio_not_enabled"),
                        message: String::from("the fake accepts no lent radios"),
                        details: Map::new(),
                    })
                }
                "radio_open" => Ok(json!({
                    "path": format!("{LENT_RADIO_PATH}/{GIVEN_OUT}"),
                    "valid_s": 900,
                })),
                "radio_close" => Ok(json!({ "closed": true })),
                other => panic!("the routes of the radio do not ask for {other}"),
            }
        })
    }

    fn lent_radios(&self) -> Option<Hub> {
        self.radios.clone()
    }
}

fn source(name: &str, radios: Option<Hub>) -> (Arc<RadioSource>, Asked) {
    let asked: Asked = Arc::default();
    let source = Arc::new(RadioSource {
        service: FakeSource::new(&scratch(name)),
        radios,
        asked: Arc::clone(&asked),
    });
    (source, asked)
}

/// A hub that lets clients in, and its secret.
fn open_hub(limits: Limits) -> (Hub, String) {
    let hub = Hub::new(limits);
    let secret = hub
        .open(Duration::from_secs(900))
        .expect("the hub opens")
        .expose()
        .clone();
    (hub, secret)
}

/// A running server and the handle that stops it.
struct Running {
    address: SocketAddr,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<(), Error>>,
}

async fn start(name: &str, with_token: bool, radios: Option<Hub>) -> Running {
    let token = with_token.then(|| Secret::new(String::from(TOKEN)));
    let server = Server::bind("127.0.0.1:0".parse().unwrap(), token)
        .await
        .expect("bind");
    let address = server.local_addr();
    let (stop, stopped) = oneshot::channel::<()>();
    let (source, _) = source(name, radios);
    let task = tokio::spawn(server.serve(source, async move {
        let _ = stopped.await;
    }));
    Running {
        address,
        stop,
        task,
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// What a WebSocket request to `path` came to: the connection, or the status and the body
/// of the answer that refused it.
async fn dial(
    address: SocketAddr,
    path: &str,
    headers: &[(&'static str, &str)],
) -> Result<Socket, (StatusCode, String)> {
    let mut request = format!("ws://{address}{path}")
        .into_client_request()
        .expect("a request");
    for (name, value) in headers {
        request
            .headers_mut()
            .insert(*name, value.parse().expect("a header value"));
    }
    let dialled = tokio::time::timeout(TIMEOUT, tokio_tungstenite::connect_async(request))
        .await
        .expect("the server answers in time");
    match dialled {
        Ok((socket, _)) => Ok(socket),
        Err(SocketError::Http(response)) => Err((
            response.status(),
            String::from_utf8_lossy(response.body().as_deref().unwrap_or_default()).into_owned(),
        )),
        Err(other) => panic!("the request failed without an answer: {other}"),
    }
}

fn radio_path(secret: &str) -> String {
    format!("{LENT_RADIO_PATH}/{secret}")
}

/// The next message that is no ping, in time.
async fn next(socket: &mut Socket) -> Option<Message> {
    loop {
        let message = tokio::time::timeout(TIMEOUT, socket.next())
            .await
            .expect("the server sends in time");
        match message {
            Some(Ok(Message::Ping(_))) => {}
            Some(Ok(message)) => return Some(message),
            Some(Err(_)) | None => return None,
        }
    }
}

/// Says hello and reads the answer.
async fn hello(socket: &mut Socket) {
    socket
        .send(Message::text(
            json!({ "type": "hello", "version": 1 }).to_string(),
        ))
        .await
        .expect("send the hello");
    match next(socket).await {
        Some(Message::Text(text)) => assert_eq!(
            serde_json::from_str::<Value>(text.as_str()).expect("JSON"),
            json!({ "type": "hello_response", "version": 1 })
        ),
        other => panic!("expected the answer to the hello, got {other:?}"),
    }
}

/// Waits until the hub counts `clients` clients.
async fn clients(hub: &Hub, clients: usize) {
    tokio::time::timeout(TIMEOUT, async {
        while hub.status().clients != clients {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the hub never counted {clients} clients"));
}

#[test]
fn the_routes_of_the_radio_are_listed_with_their_demands() {
    let radio: Vec<(String, Access)> = routes()
        .into_iter()
        .filter(|route| route.path.starts_with(LENT_RADIO_PATH))
        .map(|route| (format!("{} {}", route.method, route.path), route.access))
        .collect();
    assert_eq!(
        radio,
        [
            (
                String::from("POST /api/v1/controller/bluetooth/proxy"),
                Access::Token
            ),
            (
                String::from("DELETE /api/v1/controller/bluetooth/proxy"),
                Access::Token
            ),
            (
                String::from("GET /api/v1/controller/bluetooth/proxy/{secret}"),
                Access::Secret
            ),
        ]
    );
}

#[tokio::test]
async fn a_machine_with_the_secret_connects_without_a_token_from_any_name() {
    let (hub, secret) = open_hub(Limits::default());
    let server = start("radio-connect", true, Some(hub.clone())).await;
    // No token, and the name a reverse proxy passes on instead of a local one.
    let mut socket = dial(
        server.address,
        &radio_path(&secret),
        &[("host", "matter.example")],
    )
    .await
    .expect("the machine is let in");
    hello(&mut socket).await;
    clients(&hub, 1).await;

    // Closing the way in ends the connection, and says that nothing went wrong.
    assert!(hub.close());
    match next(&mut socket).await {
        Some(Message::Close(Some(frame))) => assert_eq!(frame.code, CloseCode::Away),
        other => panic!("expected the close frame, got {other:?}"),
    }
    clients(&hub, 0).await;
    let _ = server.stop.send(());
    tokio::time::timeout(TIMEOUT, server.task)
        .await
        .expect("the server stops in time")
        .expect("the task ends")
        .expect("the server stops cleanly");
}

/// Everything that is not the secret of the moment, presented as a WebSocket request, is
/// answered like a request for a path the API does not have: with and without a token on
/// the server, with and without one presented.
#[tokio::test]
async fn without_the_secret_of_the_moment_the_route_is_one_that_does_not_exist() {
    const UNKNOWN: &str = "/api/v1/controller/bluetooth/elsewhere/x";

    // A hub that was never opened, one that was closed, one whose time is over, and one
    // that is open under another secret: the hub of a service that was started again.
    let never = Hub::new(Limits::default());
    let (closed, closed_secret) = open_hub(Limits::default());
    closed.close();
    let over = Hub::new(Limits::default());
    let over_secret = over
        .open(Duration::from_millis(1))
        .expect("the hub opens")
        .expose()
        .clone();
    tokio::time::timeout(TIMEOUT, async {
        while over.status().open_for.is_some() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the time of the secret ends");
    let (restarted, restarted_secret) = open_hub(Limits::default());
    let (before_restart, old_secret) = open_hub(Limits::default());
    drop(before_restart);
    assert_ne!(old_secret, restarted_secret);
    let short = &restarted_secret[..restarted_secret.len() - 1];

    let cases: Vec<(&str, Option<Hub>, String)> = vec![
        ("no lent radios", None, closed_secret.clone()),
        ("never opened", Some(never), String::from("anything")),
        ("closed", Some(closed), closed_secret),
        ("its time is over", Some(over), over_secret),
        ("the secret of before", Some(restarted.clone()), old_secret),
        (
            "a part of the secret",
            Some(restarted.clone()),
            short.to_owned(),
        ),
        (
            "the secret and more",
            Some(restarted),
            format!("{restarted_secret}A"),
        ),
    ];
    for (index, (name, hub, presented)) in cases.into_iter().enumerate() {
        for with_token in [false, true] {
            let server = start(
                &format!("radio-unknown-{index}-{with_token}"),
                with_token,
                hub.clone(),
            )
            .await;
            let bearer = format!("Bearer {TOKEN}");
            let headers: Vec<Vec<(&'static str, &str)>> = vec![
                vec![],
                vec![("authorization", bearer.as_str())],
                vec![("host", "matter.example")],
            ];
            for headers in headers {
                let path = radio_path(&presented);
                let refused = dial(server.address, &path, &headers)
                    .await
                    .err()
                    .unwrap_or_else(|| panic!("{name}: the request was let in"));
                let unknown = dial(server.address, UNKNOWN, &headers)
                    .await
                    .expect_err("an unknown path is no WebSocket");
                assert_eq!(refused, unknown, "{name}, token {with_token}, {headers:?}");
                assert!(
                    matches!(
                        refused.0,
                        StatusCode::NOT_FOUND | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                    ),
                    "{name}: {refused:?}"
                );
            }
            let _ = server.stop.send(());
            server.task.await.expect("the task ends").expect("stopped");
        }
    }
}

/// The right secret does not help a request that is no WebSocket request or uses another
/// method: it is answered like any unknown path, and no place of a client is taken.
#[tokio::test]
async fn the_secret_alone_opens_nothing_but_a_websocket() {
    let limits = Limits {
        max_clients: 1,
        ..Limits::default()
    };
    let (hub, secret) = open_hub(limits);
    let (source, _) = source("radio-no-websocket", Some(hub.clone()));
    let app = router(source, Some(Secret::new(String::from(TOKEN))));
    let path = radio_path(&secret);
    for method in [Method::GET, Method::POST, Method::PUT, Method::DELETE] {
        let unknown = call(method.clone(), "/api/v1/unknown").send(&app).await;
        let answer = call(method.clone(), &path).send(&app).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{method}");
        assert_eq!(answer.text, unknown.text, "{method}");
        let unknown = call(method.clone(), "/api/v1/unknown")
            .authorized()
            .send(&app)
            .await;
        let answer = call(method.clone(), &path).authorized().send(&app).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{method}");
        assert_eq!(answer.text, unknown.text, "{method}");
    }
    // The one place is still free.
    drop(hub.admit(&secret).expect("no place was taken"));
}

#[tokio::test]
async fn more_machines_than_may_connect_are_told_so() {
    let limits = Limits {
        max_clients: 1,
        ..Limits::default()
    };
    let (hub, secret) = open_hub(limits);
    let server = start("radio-full", false, Some(hub.clone())).await;
    let mut first = dial(server.address, &radio_path(&secret), &[])
        .await
        .expect("the first machine is let in");
    hello(&mut first).await;
    let (status, body) = dial(server.address, &radio_path(&secret), &[])
        .await
        .expect_err("the second machine finds no place");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    if !body.is_empty() {
        let body: Value = serde_json::from_str(&body).expect("JSON");
        assert_eq!(body["error"], "too_many_radios");
        assert!(!body.to_string().contains(&secret));
    }
    // The place is free again when the first one goes.
    drop(first);
    clients(&hub, 0).await;
    let mut second = dial(server.address, &radio_path(&secret), &[])
        .await
        .expect("a place is free again");
    hello(&mut second).await;
}

/// What a client sends that is no message of the protocol, or is larger than a message may
/// be, ends that client's connection. The other client and the API go on.
#[tokio::test]
async fn what_a_client_sends_ends_at_most_its_own_connection() {
    let (hub, secret) = open_hub(Limits::default());
    let server = start("radio-malformed", false, Some(hub.clone())).await;
    let path = radio_path(&secret);
    let mut good = dial(server.address, &path, &[]).await.expect("let in");
    hello(&mut good).await;

    let huge = "x".repeat(Limits::default().max_text_bytes + 1);
    let bad: Vec<(&str, Vec<Message>)> = vec![
        (
            "no hello",
            vec![Message::text("{\"id\":1,\"success\":true}")],
        ),
        ("no JSON", vec![Message::text("hello")]),
        ("a binary hello", vec![Message::binary(vec![1_u8, 2, 3])]),
        (
            "nonsense after the hello",
            vec![
                Message::text(json!({ "type": "hello", "version": 1 }).to_string()),
                Message::text("[[[["),
            ],
        ),
        (
            "an unknown frame after the hello",
            vec![
                Message::text(json!({ "type": "hello", "version": 1 }).to_string()),
                Message::binary(vec![0xFF_u8; 16]),
            ],
        ),
        (
            "a version from the future",
            vec![Message::text(
                json!({ "type": "hello", "version": 99 }).to_string(),
            )],
        ),
        ("a message that is too large", vec![Message::text(huge)]),
    ];
    for (name, messages) in bad {
        let mut socket = dial(server.address, &path, &[]).await.expect("let in");
        for message in messages {
            // A server that has closed already takes nothing more; that is an answer too.
            let _ = socket.send(message).await;
        }
        // The connection ends: a close frame or the end of the stream, and nothing else
        // but the answer to a hello before it.
        tokio::time::timeout(TIMEOUT, async {
            loop {
                match socket.next().await {
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{name}: the connection did not end"));
        clients(&hub, 1).await;
    }

    // The client that kept to the protocol is still served, and so is the API.
    good.send(Message::Pong(Vec::new().into()))
        .await
        .expect("the good client still sends");
    assert_eq!(hub.status().clients, 1);
    let mut stream = dial(server.address, &path, &[]).await.expect("let in");
    hello(&mut stream).await;
    clients(&hub, 2).await;
}

#[tokio::test]
async fn a_stopping_service_ends_the_connections_of_lent_radios() {
    let (hub, secret) = open_hub(Limits::default());
    let server = start("radio-stop", false, Some(hub.clone())).await;
    let mut socket = dial(server.address, &radio_path(&secret), &[])
        .await
        .expect("let in");
    hello(&mut socket).await;
    clients(&hub, 1).await;

    hub.shut_down();
    let _ = server.stop.send(());
    tokio::time::timeout(TIMEOUT, server.task)
        .await
        .expect("the server does not wait for the client")
        .expect("the task ends")
        .expect("the server stops cleanly");
    assert!(matches!(
        next(&mut socket).await,
        Some(Message::Close(_)) | None
    ));
    // Nobody is let in after that, with the secret that was right a moment ago.
    assert!(hub.admit(&secret).is_err());
}

#[tokio::test]
async fn no_log_line_names_the_secret() {
    capture_log();
    let (hub, secret) = open_hub(Limits::default());
    let server = start("radio-log", true, Some(hub.clone())).await;
    let wrong = "a-wrong-GUESS-at-the-secret";

    // Refused attempts are logged with who asked and without what was presented.
    dial(server.address, &radio_path(wrong), &[])
        .await
        .expect_err("the guess is refused");
    dial(
        server.address,
        &format!("{}/and/more", radio_path(wrong)),
        &[],
    )
    .await
    .expect_err("the guess is refused");
    // A connection from its beginning to its end.
    let mut socket = dial(server.address, &radio_path(&secret), &[])
        .await
        .expect("let in");
    hello(&mut socket).await;
    clients(&hub, 1).await;
    socket.close(None).await.expect("the client closes");
    clients(&hub, 0).await;
    // And the secret presented where it opens nothing.
    let (source, _) = source("radio-log-router", Some(hub.clone()));
    let app = router(source, Some(Secret::new(String::from(TOKEN))));
    let answer = call(Method::POST, &radio_path(&secret)).send(&app).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert!(!answer.text.contains(&secret));
    tokio::time::timeout(TIMEOUT, async {
        while !log_records()
            .iter()
            .any(|record| record.contains("lent by") && record.contains("is gone"))
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the end of the connection is logged");

    // The client of this test logs its own request at the lowest level, as the program on the
    // other machine may on its side; what counts is what the service writes, at every level.
    let records: Vec<String> = log_records()
        .into_iter()
        .filter(|record| !record.contains("tungstenite::handshake::client"))
        .collect();
    for record in &records {
        assert!(!record.contains(&secret), "the secret is logged: {record}");
        assert!(!record.contains(wrong), "a guess is logged: {record}");
    }
    assert!(
        records.iter().any(|record| record
            .contains("/api/v1/controller/bluetooth/proxy/<not shown>")
            && record.contains("refused")),
        "{records:#?}"
    );
    assert!(
        records
            .iter()
            .any(|record| record.contains("lends its Bluetooth radio")),
        "{records:#?}"
    );
}

#[tokio::test]
async fn the_way_in_is_opened_and_closed_by_whoever_has_the_token() {
    capture_log();
    let (source, asked) = source("radio-open", None);
    let with_token = router(
        Arc::<RadioSource>::clone(&source),
        Some(Secret::new(String::from(TOKEN))),
    );
    let last = || {
        asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .cloned()
    };

    for method in [Method::POST, Method::DELETE] {
        let answer = call(method.clone(), LENT_RADIO_PATH)
            .send(&with_token)
            .await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{method}");
    }
    assert_eq!(last(), None);

    let answer = call(Method::POST, LENT_RADIO_PATH)
        .authorized()
        .body(r#"{"minutes": 5}"#)
        .send(&with_token)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        answer.json(),
        json!({ "path": format!("{LENT_RADIO_PATH}/{GIVEN_OUT}"), "valid_s": 900 })
    );
    assert_eq!(answer.header("cache-control"), Some("no-store"));
    assert_eq!(
        last(),
        Some((String::from("radio_open"), json!({ "minutes": 5 })))
    );
    // Without a body the source decides for how long.
    let answer = call(Method::POST, LENT_RADIO_PATH)
        .authorized()
        .send(&with_token)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(last(), Some((String::from("radio_open"), json!({}))));
    // A service that accepts no lent radios says so.
    let answer = call(Method::POST, LENT_RADIO_PATH)
        .authorized()
        .body(r#"{"minutes": 99}"#)
        .send(&with_token)
        .await;
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.text);
    assert_eq!(answer.json()["error"], "radio_not_enabled");
    let answer = call(Method::POST, LENT_RADIO_PATH)
        .authorized()
        .body("[1]")
        .send(&with_token)
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.text);

    let answer = call(Method::DELETE, LENT_RADIO_PATH)
        .authorized()
        .send(&with_token)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(answer.json(), json!({ "closed": true }));
    assert_eq!(last(), Some((String::from("radio_close"), json!({}))));

    // A server without a token cannot give the secret to anybody.
    let without_token = router(source, None);
    for method in [Method::POST, Method::DELETE] {
        let answer = call(method.clone(), LENT_RADIO_PATH)
            .send(&without_token)
            .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method}");
        assert_eq!(answer.json()["error"], "token_required", "{method}");
    }
    // The other methods of the path are refused as on every route.
    let answer = get(LENT_RADIO_PATH).authorized().send(&with_token).await;
    assert_eq!(answer.status, StatusCode::METHOD_NOT_ALLOWED);

    // That somebody asked is logged; the answer never is.
    let records = log_records();
    assert!(
        records
            .iter()
            .any(|record| record.contains("a way in for lent Bluetooth radios requested by")),
        "{records:#?}"
    );
    for record in &records {
        assert!(
            !record.contains(GIVEN_OUT),
            "the answer is logged: {record}"
        );
    }
}
