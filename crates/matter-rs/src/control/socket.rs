//! The control socket of the running service.
//!
//! A Unix socket `control.sock` in the state directory, mode `0600`: only the user the
//! service runs as, and root, can connect. The service does not rely on the file mode alone:
//! it asks the kernel who is on the other end of every connection and refuses anybody else,
//! so a socket whose mode was loosened by hand is still not open to other users. There is no
//! token: who can connect is who can read the state directory, which holds the keys anyway.
//!
//! A socket file that a dead process left behind is replaced; one that a living process
//! answers on is not, and the start goes on without a socket of its own, saying so.
//!
//! Every request is a line and gets an answer line ([`protocol`](super::protocol)); a line
//! that is no request gets an error line and the connection stays usable. A `commission`
//! request is answered with an event line per change and then with its end. While it runs,
//! the connection takes `cancel` and nothing else, and a client that goes away cancels the
//! commissioning: the command line that started it is its only audience.
//!
//! # Stopping
//!
//! Every connection is a task the accepting task owns. [`Socket::stop`] tells them all to
//! end: a connection that waits for a request ends at once, one that is answering gets
//! [`STOP_GRACE`] to finish, and what is left then is aborted, so no connection outlives the
//! socket. The service stops the controller before the socket: a command line that follows
//! a commissioning is then answered with how the commissioning ended (cancelled, because
//! the service stops) before its connection is closed.

use std::io;
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt as _;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, warn};

use super::lines::{Line, Lines};
use super::protocol::{
    ErrorCode, Failure, MAX_REQUEST_LINE, Reply, Request, parse_request, reply_line,
};
use crate::controller::{CancelReason, ControllerService, Order, discovery_filter};

/// The name of the socket in the state directory.
pub(crate) const SOCKET_NAME: &str = "control.sock";

/// How many connections are served at the same time; further ones wait to be accepted.
const CONNECTIONS: usize = 16;

/// How long a connection may stay silent between two requests.
const IDLE: Duration = Duration::from_secs(600);

/// How long an answer may take to be taken by the client.
const WRITE: Duration = Duration::from_secs(30);

/// How long the connections that are answering get to finish when the socket stops.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// The path of the socket of a state directory.
pub(crate) fn path_in(state_dir: &Path) -> PathBuf {
    state_dir.join(SOCKET_NAME)
}

/// Whether a peer with the user id `peer` may use the socket of a service that runs as
/// `own`: the same user, and root.
pub(crate) const fn allowed(peer: u32, own: u32) -> bool {
    peer == own || peer == 0
}

/// The listening control socket.
pub(crate) struct Socket {
    path: PathBuf,
    /// Set when the socket stops: no connection is accepted any more and every connection
    /// ends as soon as it has nothing to answer.
    closing: watch::Sender<bool>,
    /// The accepting task, which owns the connections.
    task: JoinHandle<()>,
}

impl Socket {
    /// Creates the socket in `state_dir` and serves it. Must be called inside the runtime.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::AddrInUse`] when a living process answers on the socket that is
    /// there, and whatever creating the socket fails with.
    pub(crate) fn bind(state_dir: &Path, service: ControllerService) -> io::Result<Self> {
        let path = path_in(state_dir);
        clear(&path)?;
        // The socket is made under another name and gets its mode before it gets its name,
        // so it is never reachable with the mode the process's file mask gave it.
        let staging = state_dir.join(format!("{SOCKET_NAME}.{}", std::process::id()));
        match std::fs::remove_file(&staging) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let listener = UnixListener::bind(&staging)?;
        let placed = std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o600))
            .and_then(|()| std::fs::rename(&staging, &path));
        if let Err(error) = placed {
            let _ = std::fs::remove_file(&staging);
            return Err(error);
        }
        let own = rustix::process::geteuid().as_raw();
        let (closing, closed) = watch::channel(false);
        let task = tokio::spawn(accept(listener, service, own, closed));
        Ok(Self {
            path,
            closing,
            task,
        })
    }

    /// Stops serving and removes the socket. No connection outlives it: one that waits for a
    /// request ends at once, one that is answering has [`STOP_GRACE`] to finish and is
    /// aborted after it.
    pub(crate) async fn stop(mut self) {
        let _ = self.closing.send(true);
        if tokio::time::timeout(STOP_GRACE, &mut self.task)
            .await
            .is_err()
        {
            // Aborting the accepting task drops the connections it owns, which aborts them.
            self.task.abort();
            let _ = (&mut self.task).await;
        }
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            warn!(%error, path = %self.path.display(), "the control socket cannot be removed");
        }
    }
}

/// Makes room for the socket: removes what a dead process left at `path`.
fn clear(path: &Path) -> io::Result<()> {
    let kind = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata.file_type(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !kind.is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists and is no socket", path.display()),
        ));
    }
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!(
                "another process answers on {}: a service is running on this state directory",
                path.display()
            ),
        )),
        // Nobody listens: the process that made it is gone.
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
            std::fs::remove_file(path)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Waits for a free slot and then for a connection.
async fn next_connection(
    listener: &UnixListener,
    slots: &Arc<Semaphore>,
) -> Option<io::Result<(UnixStream, OwnedSemaphorePermit)>> {
    let slot = Arc::clone(slots).acquire_owned().await.ok()?;
    Some(listener.accept().await.map(|(stream, _)| (stream, slot)))
}

/// Accepts connections until the socket closes, and owns the task of every connection:
/// when this task ends or is aborted, no connection goes on.
async fn accept(
    listener: UnixListener,
    service: ControllerService,
    own: u32,
    mut closing: watch::Receiver<bool>,
) {
    let slots = Arc::new(Semaphore::new(CONNECTIONS));
    let mut connections = JoinSet::new();
    loop {
        let accepted = tokio::select! {
            // Also when the socket was dropped without being stopped.
            _ = closing.wait_for(|closing| *closing) => break,
            // Connections that ended are forgotten as they end.
            Some(_) = connections.join_next() => continue,
            accepted = next_connection(&listener, &slots) => accepted,
        };
        let (stream, slot) = match accepted {
            Some(Ok(connection)) => connection,
            Some(Err(error)) => {
                // Out of file descriptors, say: wait instead of spinning.
                warn!(%error, "the control socket cannot accept a connection");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            None => break,
        };
        let service = service.clone();
        let closing = closing.clone();
        connections.spawn(async move {
            let _slot = slot;
            if let Err(error) = serve(stream, service, own, closing).await {
                debug!(%error, "a control connection ended with an error");
            }
        });
    }
    // Nobody connects any more; the connections end by themselves or with this task.
    drop(listener);
    while connections.join_next().await.is_some() {}
}

async fn send(writer: &mut OwnedWriteHalf, reply: &Reply) -> io::Result<()> {
    let mut line = reply_line(reply);
    line.push('\n');
    tokio::time::timeout(WRITE, writer.write_all(line.as_bytes()))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the client does not read"))?
}

fn answer(result: Result<serde_json::Value, Failure>) -> Reply {
    match result {
        Ok(value) => Reply::Ok(value),
        Err(failure) => Reply::Error(failure),
    }
}

async fn serve(
    stream: UnixStream,
    service: ControllerService,
    own: u32,
    mut closing: watch::Receiver<bool>,
) -> io::Result<()> {
    let peer = stream.peer_cred()?.uid();
    let (reader, mut writer) = stream.into_split();
    if !allowed(peer, own) {
        warn!(uid = peer, "a connection to the control socket was refused");
        let refused = Failure::new(
            ErrorCode::Forbidden,
            "the control socket is for the user the service runs as, and for root",
        );
        return send(&mut writer, &Reply::Error(refused)).await;
    }
    let mut lines = Lines::new(reader, MAX_REQUEST_LINE);
    loop {
        let line = tokio::select! {
            line = tokio::time::timeout(IDLE, lines.next()) => match line {
                Ok(line) => line?,
                Err(_) => return Ok(()),
            },
            // The socket stops and nothing is being answered: the connection ends.
            _ = closing.wait_for(|closing| *closing) => return Ok(()),
        };
        let request = match line {
            Line::End => return Ok(()),
            Line::TooLong => Err(Failure::new(
                ErrorCode::InvalidRequest,
                format!("the request is longer than {MAX_REQUEST_LINE} bytes"),
            )),
            Line::Text(line) => parse_request(&line),
        };
        match request {
            Err(failure) => send(&mut writer, &Reply::Error(failure)).await?,
            Ok(Request::Commission {
                code,
                label,
                exposure,
                over,
                wifi,
                thread,
            }) => {
                let order = Order {
                    code,
                    label,
                    exposure,
                    over,
                    wifi,
                    thread,
                };
                if !commission(&service, order, &mut lines, &mut writer).await? {
                    return Ok(());
                }
            }
            Ok(Request::Discover {
                window,
                discriminator,
                vendor_id,
                product_id,
                over,
                announce: true,
            }) => {
                let filter = discovery_filter(discriminator, vendor_id, product_id);
                let result = match service.prepare_discovery(filter, window, over).await {
                    Ok(discovery) => {
                        send(&mut writer, &Reply::Event(discovery.announcement())).await?;
                        discovery.run().await
                    }
                    Err(failure) => Err(failure),
                };
                send(&mut writer, &answer(result)).await?;
            }
            Ok(request) => send(&mut writer, &answer(service.call(request).await)).await?,
        }
    }
}

/// Runs a commissioning for the connection: an event line per change, then the answer.
/// `false` when the client went away, which cancels the commissioning.
async fn commission(
    service: &ControllerService,
    order: Order,
    lines: &mut Lines<OwnedReadHalf>,
    writer: &mut OwnedWriteHalf,
) -> io::Result<bool> {
    // Following begins before the commissioning does, so that no change is missed.
    let mut follow = service.follow();
    let started = match service.commission(order).await {
        Ok(started) => started,
        Err(failure) => {
            send(writer, &Reply::Error(failure)).await?;
            return Ok(true);
        }
    };
    let id = started.id;
    let gone = |service: &ControllerService| {
        let service = service.clone();
        async move {
            // Its only audience left: the device stays commissionable for the next try.
            let _ = service.cancel(id, CancelReason::ClientGone).await;
        }
    };
    let mut shown = None;
    loop {
        let current = follow.borrow_and_update().clone();
        if let Some(current) = current.filter(|current| current.id == id) {
            if let Some(outcome) = current.outcome() {
                send(writer, &answer(outcome)).await?;
                return Ok(true);
            }
            if shown.as_ref() != Some(&current) {
                if send(writer, &Reply::Event(current.to_json()))
                    .await
                    .is_err()
                {
                    gone(service).await;
                    return Ok(false);
                }
                shown = Some(current);
            }
        }
        tokio::select! {
            changed = follow.changed() => {
                if changed.is_err() {
                    // The controller ended; the service is stopping.
                    let stopping = Failure::new(ErrorCode::Stopping, "the service is stopping");
                    send(writer, &Reply::Error(stopping)).await?;
                    return Ok(true);
                }
            }
            line = lines.next() => match line {
                Ok(Line::Text(line)) => match parse_request(&line) {
                    Ok(Request::Cancel(None)) => {
                        let _ = service.cancel(id, CancelReason::Requested).await;
                    }
                    Ok(Request::Cancel(Some(other))) if other == id => {
                        let _ = service.cancel(id, CancelReason::Requested).await;
                    }
                    // Its answer could not be told from the commissioning's: nothing else
                    // is taken on this connection until the commissioning has ended.
                    _ => debug!("a line during a commissioning was ignored"),
                },
                Ok(Line::TooLong) => debug!("a line during a commissioning was ignored"),
                Ok(Line::End) | Err(_) => {
                    gone(service).await;
                    return Ok(false);
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Arc;
    use std::time::Duration;

    use matter_rs_engine::testing::{FakeControllerEngine, FakeDevice, FakeDeviceConfig};
    use matter_rs_engine::{
        AttestationPolicy, AttestationTrust, ControllerEngine as _, ControllerIdentity,
        ControllerRunning, MemoryStorage, Storage, VendorId,
    };
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::UnixStream;

    use super::{SOCKET_NAME, Socket, allowed, path_in};
    use crate::control::protocol::{MAX_REQUEST_LINE, Reply, parse_reply};
    use crate::controller::{Host, OWN_NODE, Settings};

    struct World {
        fake: FakeControllerEngine,
        dir: std::path::PathBuf,
        host: Option<Host>,
        socket: Option<Socket>,
    }

    impl World {
        async fn start(name: &str) -> Self {
            Self::start_with(name, crate::controller::Radio::Disabled).await
        }

        async fn start_with(name: &str, radio: crate::controller::Radio) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("matter-rs-socket-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("a directory");
            let fake = FakeControllerEngine::new();
            let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
            fake.start_node(Arc::clone(&storage))
                .expect("the node starts");
            let controller = fake
                .start_controller(
                    ControllerIdentity {
                        fabric_id: 0xFAB,
                        node_id: OWN_NODE,
                        vendor_id: VendorId::new(0xFFF1),
                        fabric_label: String::from("test"),
                    },
                    AttestationTrust::default(),
                )
                .await
                .expect("the controller starts");
            let controller: Arc<dyn ControllerRunning> = Arc::from(controller);
            let host = Host::start(
                controller,
                None,
                storage,
                Settings {
                    max_nodes: 8,
                    report_interval: Duration::from_secs(60),
                    fabric_label: String::from("matter-rs"),
                    policy: AttestationPolicy::strict(),
                    radio,
                    wifi: None,
                    #[cfg(feature = "ble-proxy")]
                    lent: None,
                    updates: crate::controller::updates::Settings::off(),
                    threads: crate::controller::Threads::Disabled,
                },
                None,
            );
            let socket = Socket::bind(&dir, host.service()).expect("the socket binds");
            Self {
                fake,
                dir,
                host: Some(host),
                socket: Some(socket),
            }
        }

        fn light(&self, discriminator: u16) -> FakeDevice {
            self.fake.add_device(FakeDeviceConfig::light(discriminator))
        }

        async fn connect(&self) -> Client {
            let stream = UnixStream::connect(path_in(&self.dir))
                .await
                .expect("the socket answers");
            let (reader, writer) = stream.into_split();
            Client {
                reader: BufReader::new(reader),
                writer,
            }
        }

        async fn stop(mut self) {
            if let Some(socket) = self.socket.take() {
                socket.stop().await;
            }
            if let Some(host) = self.host.take() {
                host.stop().await;
            }
            assert!(!path_in(&self.dir).exists(), "the socket is removed");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    struct Client {
        reader: BufReader<tokio::net::unix::OwnedReadHalf>,
        writer: tokio::net::unix::OwnedWriteHalf,
    }

    impl Client {
        async fn send(&mut self, line: &[u8]) {
            self.writer.write_all(line).await.expect("written");
            self.writer.write_all(b"\n").await.expect("written");
        }

        async fn reply(&mut self) -> Reply {
            let mut line = String::new();
            self.reader.read_line(&mut line).await.expect("a line");
            assert!(line.ends_with('\n'), "the connection ended: {line:?}");
            parse_reply(line.trim_end().as_bytes()).expect("a reply")
        }

        async fn ask(&mut self, request: &Value) -> Reply {
            self.send(request.to_string().as_bytes()).await;
            self.reply().await
        }

        /// The error code of the next line.
        async fn refusal(&mut self) -> String {
            match self.reply().await {
                Reply::Error(failure) => String::from(failure.code.name()),
                other => panic!("no error: {other:?}"),
            }
        }
    }

    #[test]
    fn only_the_services_user_and_root_are_let_in() {
        assert!(allowed(1000, 1000));
        assert!(allowed(0, 1000));
        assert!(!allowed(1001, 1000));
        assert!(!allowed(1000, 0));
        assert!(allowed(0, 0));
    }

    #[tokio::test]
    async fn the_socket_is_for_its_owner_only_and_answers_requests() {
        let world = World::start("mode").await;
        let mode = std::fs::metadata(path_in(&world.dir))
            .expect("the socket is there")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        // Nothing else is left in the directory: the socket was made under another name.
        let names: Vec<_> = std::fs::read_dir(&world.dir)
            .expect("the directory")
            .map(|entry| entry.expect("an entry").file_name())
            .collect();
        assert_eq!(names, [SOCKET_NAME]);

        let mut client = world.connect().await;
        let Reply::Ok(state) = client.ask(&json!({"v": 1, "op": "state"})).await else {
            panic!("no state");
        };
        assert_eq!(state["state"], "running");
        let Reply::Ok(nodes) = client.ask(&json!({"v": 1, "op": "nodes"})).await else {
            panic!("no list");
        };
        assert_eq!(nodes["nodes"], json!([]));
        world.stop().await;
    }

    #[tokio::test]
    async fn malformed_lines_get_an_error_and_the_connection_stays_usable() {
        let world = World::start("malformed").await;
        let mut client = world.connect().await;
        for line in [
            &b""[..],
            b"\xFF\xFE\x00not text",
            b"null",
            b"[1,2,3]",
            b"{",
            b"{\"v\":1}",
            b"{\"v\":1,\"op\":17}",
            b"{\"v\":1,\"op\":\"no-such-operation\"}",
            b"{\"v\":1,\"op\":\"node\"}",
            b"{\"v\":1,\"op\":\"node\",\"node\":-1}",
            b"{\"v\":1,\"op\":\"node\",\"node\":1e400}",
            b"{\"v\":1,\"op\":\"label\",\"node\":1,\"label\":7}",
            b"{\"v\":1,\"op\":\"commission\"}",
            b"{\"v\":1,\"op\":\"cancel\"}",
        ] {
            client.send(line).await;
            assert_eq!(client.refusal().await, "invalid_request", "{line:?}");
        }
        client.send(b"{\"op\":\"state\"}").await;
        assert_eq!(client.refusal().await, "unsupported_version");
        client.send(b"{\"v\":2,\"op\":\"state\"}").await;
        assert_eq!(client.refusal().await, "unsupported_version");
        // A line far beyond what a request may be is skipped, not kept.
        let long = vec![b'x'; 8 * MAX_REQUEST_LINE];
        client.send(&long).await;
        assert_eq!(client.refusal().await, "invalid_request");
        // Deeply nested input does not exhaust the stack.
        let nested = "[".repeat(10_000);
        client.send(nested.as_bytes()).await;
        assert_eq!(client.refusal().await, "invalid_request");

        assert!(matches!(
            client.ask(&json!({"v": 1, "op": "state"})).await,
            Reply::Ok(_)
        ));
        world.stop().await;
    }

    #[tokio::test]
    async fn a_commissioning_shows_its_steps_and_then_its_end() {
        let world = World::start("commission").await;
        let device = world.light(1);
        let mut client = world.connect().await;
        client
            .send(
                json!({"v": 1, "op": "commission", "code": device.manual_code().expose(), "label": "lamp"})
                    .to_string()
                    .as_bytes(),
            )
            .await;
        let mut steps = Vec::new();
        let end = loop {
            match client.reply().await {
                Reply::Event(event) => {
                    assert_eq!(event["state"], "running");
                    steps.push(event["step"].clone());
                }
                Reply::Ok(end) => break end,
                Reply::Error(failure) => panic!("the commissioning failed: {failure:?}"),
            }
        };
        assert!(!steps.is_empty());
        assert_eq!(end["state"], "succeeded");
        assert_eq!(end["label"], "lamp");
        assert!(
            !end.to_string()
                .contains(device.manual_code().expose().as_str())
        );

        // The connection is free again.
        let Reply::Ok(nodes) = client.ask(&json!({"v": 1, "op": "nodes"})).await else {
            panic!("no list");
        };
        assert_eq!(nodes["nodes"][0]["label"], "lamp");
        world.stop().await;
    }

    #[tokio::test]
    async fn a_failed_commissioning_is_answered_with_its_error() {
        let world = World::start("failed").await;
        let device = world.light(1);
        device.set_findings(vec![matter_rs_engine::AttestationFinding {
            kind: matter_rs_engine::AttestationFindingKind::UnknownRoot,
            detail: String::from("no such root"),
        }]);
        let mut client = world.connect().await;
        client
            .send(
                json!({"v": 1, "op": "commission", "code": device.manual_code().expose()})
                    .to_string()
                    .as_bytes(),
            )
            .await;
        let failure = loop {
            match client.reply().await {
                Reply::Event(_) => {}
                Reply::Error(failure) => break failure,
                Reply::Ok(end) => panic!("the commissioning succeeded: {end}"),
            }
        };
        assert_eq!(failure.code.name(), "attestation_rejected");
        assert_eq!(failure.details["findings"], json!(["unknown-root"]));
        assert!(failure.details["commissioning"].is_u64());
        assert!(device.is_commissionable());
        world.stop().await;
    }

    /// Reads events until the commissioning has taken its first step.
    async fn first_step(client: &mut Client) -> u64 {
        loop {
            match client.reply().await {
                Reply::Event(event) if event["step"].is_string() => {
                    return event["id"].as_u64().expect("an id");
                }
                Reply::Event(_) => {}
                other => panic!("the commissioning ended: {other:?}"),
            }
        }
    }

    /// What `matter-rs nodes discover` asks: the service says first for how long it
    /// listens, which is longer where it has Bluetooth, and a window that is given stays.
    #[tokio::test]
    async fn a_discovery_that_asks_for_it_is_told_first_how_long_it_listens() {
        for (name, radio, over, default) in [
            (
                "announced-network",
                crate::controller::Radio::Disabled,
                "network",
                5,
            ),
            (
                "announced-bluetooth",
                crate::controller::Radio::Enabled { adapter: None },
                "both",
                15,
            ),
        ] {
            let world = World::start_with(name, radio).await;
            let mut client = world.connect().await;
            for (window, seconds) in [(json!(null), default), (json!(7), 7)] {
                let request =
                    json!({"v": 1, "op": "discover", "window_s": window, "announce": true});
                let Reply::Event(event) = client.ask(&request).await else {
                    panic!("no announcement");
                };
                assert_eq!(event, json!({"window_s": seconds, "over": over}));
                let Reply::Ok(found) = client.reply().await else {
                    panic!("no answer");
                };
                assert_eq!(found["window_s"], seconds, "{found}");
            }
            // Who does not ask for it gets the answer alone.
            let Reply::Ok(found) = client.ask(&json!({"v": 1, "op": "discover"})).await else {
                panic!("no answer");
            };
            assert_eq!(found["window_s"], default, "{found}");
            world.stop().await;
        }
    }

    /// A discovery that is refused announces no time.
    #[tokio::test]
    async fn a_refused_discovery_announces_nothing() {
        let world = World::start("refused-discovery").await;
        let mut client = world.connect().await;
        client
            .send(br#"{"v":1,"op":"discover","over":"bluetooth","announce":true}"#)
            .await;
        assert_eq!(client.refusal().await, "bluetooth_unavailable");
        world.stop().await;
    }

    #[tokio::test]
    async fn cancel_on_the_connection_ends_its_commissioning() {
        let world = World::start("cancel").await;
        let device = world.light(1);
        device.set_step_delay(Duration::from_secs(1));
        let mut client = world.connect().await;
        client
            .send(
                json!({"v": 1, "op": "commission", "code": device.manual_code().expose()})
                    .to_string()
                    .as_bytes(),
            )
            .await;
        first_step(&mut client).await;
        client.send(b"{\"v\":1,\"op\":\"cancel\"}").await;
        let failure = loop {
            match client.reply().await {
                Reply::Event(_) => {}
                Reply::Error(failure) => break failure,
                Reply::Ok(end) => panic!("the commissioning succeeded: {end}"),
            }
        };
        assert_eq!(failure.code.name(), "cancelled");
        assert_eq!(failure.details["reason"], "requested");
        assert!(device.is_commissionable());
        world.stop().await;
    }

    #[tokio::test]
    async fn a_client_that_goes_away_cancels_its_commissioning() {
        let world = World::start("gone").await;
        let device = world.light(1);
        device.set_step_delay(Duration::from_secs(1));
        let mut client = world.connect().await;
        client
            .send(
                json!({"v": 1, "op": "commission", "code": device.manual_code().expose()})
                    .to_string()
                    .as_bytes(),
            )
            .await;
        let id = first_step(&mut client).await;
        drop(client);

        let service = world.host.as_ref().expect("the host").service();
        let mut follow = service.follow();
        let end = follow
            .wait_for(|commissioning| {
                commissioning
                    .as_ref()
                    .is_some_and(|commissioning| commissioning.id == id && commissioning.is_over())
            })
            .await
            .expect("the controller runs")
            .clone()
            .expect("a commissioning")
            .to_json();
        assert_eq!(end["state"], "cancelled");
        assert_eq!(end["error"]["reason"], "client-gone");
        assert!(device.is_commissionable());
        assert_eq!(device.node_ids(), []);
        world.stop().await;
    }

    /// Whether the connection has ended: the next read finds its end.
    async fn ended(client: &mut Client) -> bool {
        let mut line = String::new();
        let read =
            tokio::time::timeout(Duration::from_secs(10), client.reader.read_line(&mut line))
                .await
                .expect("the connection is still open");
        matches!(read, Ok(0) | Err(_))
    }

    #[tokio::test]
    async fn no_connection_outlives_the_socket() {
        let mut world = World::start("outlive").await;
        // One connection that never asked, one that asked and waits for its next request.
        let mut silent = world.connect().await;
        let mut idle = world.connect().await;
        assert!(matches!(
            idle.ask(&json!({"v": 1, "op": "state"})).await,
            Reply::Ok(_)
        ));

        world.socket.take().expect("the socket").stop().await;

        assert!(ended(&mut silent).await, "a silent connection went on");
        assert!(ended(&mut idle).await, "an idle connection went on");
        // And nothing answers a request that was written into the closing connection.
        let _ = idle.writer.write_all(b"{\"v\":1,\"op\":\"state\"}\n").await;
        assert!(ended(&mut idle).await);
        world.stop().await;
    }

    #[tokio::test]
    async fn a_connection_that_is_answering_is_ended_with_the_socket() {
        let mut world = World::start("abort").await;
        let device = world.light(1);
        device.set_step_delay(Duration::from_secs(3600));
        let mut client = world.connect().await;
        client
            .send(
                json!({"v": 1, "op": "commission", "code": device.manual_code().expose()})
                    .to_string()
                    .as_bytes(),
            )
            .await;
        first_step(&mut client).await;

        // The socket alone stops; the controller goes on, so the commissioning has no end
        // to tell. The connection is given its time and then ended.
        world.socket.take().expect("the socket").stop().await;
        // Events that were written before the end may still be read.
        while !ended(&mut client).await {}
        // Nothing was said to the controller; its own stop cancels the commissioning.
        world.stop().await;
        assert!(device.is_commissionable());
    }

    #[tokio::test]
    async fn a_commissioning_is_answered_when_the_service_stops() {
        let mut world = World::start("stopping").await;
        let device = world.light(1);
        device.set_step_delay(Duration::from_secs(1));
        let mut client = world.connect().await;
        client
            .send(
                json!({"v": 1, "op": "commission", "code": device.manual_code().expose()})
                    .to_string()
                    .as_bytes(),
            )
            .await;
        first_step(&mut client).await;

        // The order of the service: the controller first, then the socket.
        world.host.take().expect("the host").stop().await;
        world.socket.take().expect("the socket").stop().await;

        let failure = loop {
            match client.reply().await {
                Reply::Event(_) => {}
                Reply::Error(failure) => break failure,
                Reply::Ok(end) => panic!("the commissioning succeeded: {end}"),
            }
        };
        assert_eq!(failure.code.name(), "cancelled");
        assert_eq!(failure.details["reason"], "stopping");
        assert!(ended(&mut client).await, "the connection went on");
        assert!(device.is_commissionable());
        world.stop().await;
    }

    #[tokio::test]
    async fn a_socket_of_a_dead_process_is_replaced_and_of_a_living_one_is_not() {
        let world = World::start("stale").await;
        let service = world.host.as_ref().expect("the host").service();
        // A living process answers: the socket is left alone.
        let error = Socket::bind(&world.dir, service.clone())
            .err()
            .expect("the socket is in use");
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        let mut client = world.connect().await;
        assert!(matches!(
            client.ask(&json!({"v": 1, "op": "state"})).await,
            Reply::Ok(_)
        ));
        drop(client);

        // A socket nobody listens on, as a killed process leaves it.
        let dir = world.dir.join("dead");
        std::fs::create_dir_all(&dir).expect("a directory");
        drop(std::os::unix::net::UnixListener::bind(path_in(&dir)).expect("a socket"));
        assert!(path_in(&dir).exists());
        let socket = Socket::bind(&dir, service.clone()).expect("the stale socket is replaced");
        let stream = UnixStream::connect(path_in(&dir))
            .await
            .expect("it answers");
        drop(stream);
        socket.stop().await;

        // Something that is no socket is not removed.
        std::fs::write(path_in(&dir), b"a file").expect("written");
        let error = Socket::bind(&dir, service).err().expect("no socket");
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(path_in(&dir)).expect("still there"),
            b"a file"
        );
        std::fs::remove_dir_all(&dir).expect("removed");
        world.stop().await;
    }
}
