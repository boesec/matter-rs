//! The server over a real socket: binding, serving with connection information, the body
//! limit on the wire and the stop.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use common::{FakeSource, TOKEN, scratch};
use matter_rs_engine::Secret;
use matter_rs_mgmt_api::{Error, MAX_BODY_BYTES, Server};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::oneshot;

const TIMEOUT: Duration = Duration::from_secs(30);

fn loopback() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

/// Sends one HTTP/1.1 request and returns the status line and the body. The answer is read
/// by its `Content-Length`, as a client does, not until the server closes the connection.
async fn exchange(address: SocketAddr, request: &[u8]) -> (String, String) {
    let exchange = async {
        let mut stream = TcpStream::connect(address).await.expect("connect");
        stream.write_all(request).await.expect("send the request");
        let mut answer = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            let text = String::from_utf8_lossy(&answer).into_owned();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let length: usize = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().expect("a length"))
                    })
                    .expect("the answer declares its length");
                if body.len() >= length {
                    let status = head.lines().next().unwrap_or_default().to_owned();
                    return (status, body.to_owned());
                }
            }
            let read = stream.read(&mut buffer).await.expect("read the answer");
            assert_ne!(read, 0, "the connection closed inside the answer: {text:?}");
            answer.extend_from_slice(&buffer[..read]);
        }
    };
    tokio::time::timeout(TIMEOUT, exchange)
        .await
        .expect("the server answers in time")
}

fn get(path: &str, extra: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{extra}\r\n")
        .into_bytes()
}

/// A running server and the handle that stops it.
struct Running {
    address: SocketAddr,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<(), Error>>,
}

async fn start(name: &str, with_token: bool) -> Running {
    let token = with_token.then(|| Secret::new(String::from(TOKEN)));
    let server = Server::bind(loopback(), token).await.expect("bind");
    assert_eq!(server.has_token(), with_token);
    let address = server.local_addr();
    assert_ne!(address.port(), 0);
    assert!(address.ip().is_loopback());
    let (stop, stopped) = oneshot::channel::<()>();
    let source = Arc::new(FakeSource::new(&scratch(name)));
    let task = tokio::spawn(server.serve(source, async move {
        let _ = stopped.await;
    }));
    Running {
        address,
        stop,
        task,
    }
}

impl Running {
    async fn stop(self) {
        self.stop.send(()).expect("the server still runs");
        tokio::time::timeout(TIMEOUT, self.task)
            .await
            .expect("the server stops in time")
            .expect("the server task")
            .expect("the server stops cleanly");
    }
}

#[tokio::test]
async fn server_serves_local_clients_and_stops() {
    let running = start("server-open", false).await;
    let (status, body) = exchange(running.address, &get("/api/v1/status", "")).await;
    assert_eq!(status, "HTTP/1.1 200 OK", "{body}");
    let status: serde_json::Value = serde_json::from_str(&body).expect("JSON");
    assert_eq!(status["version"], "1.2.3");

    // The pairing codes stay closed without a token, also for a local client.
    let (status, body) = exchange(running.address, &get("/api/v1/pairing/code", "")).await;
    assert_eq!(status, "HTTP/1.1 403 Forbidden", "{body}");

    let address = running.address;
    running.stop().await;
    assert!(
        TcpStream::connect(address).await.is_err(),
        "the listener is closed after the stop"
    );
}

#[tokio::test]
async fn server_checks_the_token_and_the_body_limit_on_the_wire() {
    let running = start("server-token", true).await;
    let authorization = format!("Authorization: Bearer {TOKEN}\r\n");

    let (status, _) = exchange(running.address, &get("/api/v1/status", "")).await;
    assert_eq!(status, "HTTP/1.1 401 Unauthorized");
    let (status, body) = exchange(
        running.address,
        &get("/api/v1/pairing/code", &authorization),
    )
    .await;
    assert_eq!(status, "HTTP/1.1 200 OK", "{body}");

    // A body one byte over the limit is refused; the server answers once it has read past the
    // limit, so the whole body is sent.
    let length = MAX_BODY_BYTES + 1;
    let mut request = format!(
        "POST /api/v1/config/validate HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         {authorization}Content-Length: {length}\r\n\r\n"
    )
    .into_bytes();
    request.extend(std::iter::repeat_n(b'#', length));
    let (status, body) = exchange(running.address, &request).await;
    assert_eq!(status, "HTTP/1.1 413 Payload Too Large", "{body}");
    assert!(body.contains("body_too_large"), "{body}");

    running.stop().await;
}

#[tokio::test]
async fn server_refuses_to_listen_openly_without_a_token() {
    for address in ["0.0.0.0:0", "[::]:0", "192.0.2.1:0"] {
        let address: SocketAddr = address.parse().unwrap();
        let error = Server::bind(address, None).await.unwrap_err();
        assert!(matches!(error, Error::TokenRequired { .. }), "{error:?}");
        assert!(error.to_string().contains("needs a token"), "{error}");
    }
    // With a token the same address is bound.
    let token = Some(Secret::new(String::from(TOKEN)));
    let server = Server::bind("0.0.0.0:0".parse().unwrap(), token)
        .await
        .expect("bind with a token");
    let debug = format!("{server:?}");
    assert!(!debug.contains(TOKEN), "{debug}");
}

#[tokio::test]
async fn an_address_in_use_is_a_bind_error() {
    let first = Server::bind(loopback(), None).await.expect("bind");
    let error = Server::bind(first.local_addr(), None).await.unwrap_err();
    assert!(matches!(error, Error::Bind { .. }), "{error:?}");
    assert_eq!(
        error.to_string(),
        format!("cannot listen on {}", first.local_addr())
    );
}
