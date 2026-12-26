//! The MQTT client of the tests that talk to the in-process broker ([`super::broker`]), and a
//! TCP front that loses connections, to test it.
//!
//! The client is driven on a thread of its own and survives a lost connection: it connects
//! again, publishes its retained messages again and subscribes again. It keeps the last
//! connection error, and every wait that fails names it.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rumqttc::{Client, Connection, Event, Incoming, MqttOptions, QoS};

/// The pause after a lost connection to the test broker.
pub const RETRY: Duration = Duration::from_millis(50);

/// What a client says on every connection it makes: first the retained messages, in order,
/// then the subscriptions. At least one of them must be answered by the broker (a message
/// with a `QoS` above 0, or a subscription), so that the client can tell when it is ready.
#[derive(Default)]
pub struct Session {
    retained: Vec<(String, QoS, Vec<u8>)>,
    subscriptions: Vec<String>,
}

impl Session {
    pub fn retain(mut self, topic: &str, qos: QoS, payload: impl Into<Vec<u8>>) -> Self {
        self.retained.push((topic.to_owned(), qos, payload.into()));
        self
    }

    pub fn subscribe(mut self, filter: &str) -> Self {
        self.subscriptions.push(filter.to_owned());
        self
    }

    /// The acknowledgements the broker sends for one connection.
    fn answers(&self) -> usize {
        let published = self
            .retained
            .iter()
            .filter(|(_, qos, _)| *qos != QoS::AtMostOnce)
            .count();
        published + self.subscriptions.len()
    }

    /// Queues everything; the error says what could not be queued.
    fn queue(&self, client: &Client) -> Result<(), String> {
        for (topic, qos, payload) in &self.retained {
            client
                .try_publish(topic.as_str(), *qos, true, payload.clone())
                .map_err(|error| format!("cannot queue the message for {topic}: {error}"))?;
        }
        for filter in &self.subscriptions {
            client
                .try_subscribe(filter.as_str(), QoS::AtMostOnce)
                .map_err(|error| format!("cannot queue the subscription {filter}: {error}"))?;
        }
        Ok(())
    }
}

type LastError = Arc<Mutex<Option<String>>>;

/// A connected client; see the module documentation. Dropping it closes the connection
/// without a `DISCONNECT`: rumqttd takes both as ends of the connection and can apply the
/// second one to the next client.
pub struct TestClient {
    client: Client,
    messages: Receiver<(String, String)>,
    last_error: LastError,
    stop: Arc<AtomicBool>,
    driver: Option<JoinHandle<()>>,
}

impl TestClient {
    /// Connects the client `id` to the broker at `port` and returns once the broker has
    /// answered everything of `session` on one connection. A lost connection does not end the
    /// wait; after `limit` the error names the last one. The client keeps running after it
    /// has returned, for as long as it lives.
    pub fn connect(id: &str, port: u16, session: Session, limit: Duration) -> Result<Self, String> {
        assert!(session.answers() > 0, "nothing of the session is answered");
        let deadline = Instant::now() + limit;
        let mut options = MqttOptions::new(id, "127.0.0.1", port);
        options.set_keep_alive(Duration::from_secs(5));
        options.set_max_packet_size(1024 * 1024, 1024 * 1024);
        let (client, connection) = Client::new(options, 64);
        let (messages_tx, messages) = mpsc::channel();
        let (ready_tx, ready) = mpsc::channel();
        let last_error = LastError::default();
        let stop = Arc::new(AtomicBool::new(false));
        let driver = Driver {
            client: client.clone(),
            session,
            deadline,
            messages: messages_tx,
            ready: ready_tx,
            last_error: Arc::clone(&last_error),
            stop: Arc::clone(&stop),
        };
        let driver = thread::spawn(move || driver.run(connection));
        let client = Self {
            client,
            messages,
            last_error,
            stop,
            driver: Some(driver),
        };
        // An error here means that the deadline has passed.
        match ready.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(()) => Ok(client),
            Err(_) => Err(client.failure(&format!(
                "the broker did not answer the client {id} within {limit:?}"
            ))),
        }
    }

    /// Publishes once, at `QoS` 0: the message is not sent again after a lost connection, so
    /// that a test can count what it did. The error names the last connection error.
    pub fn publish(&self, topic: &str, retain: bool, payload: &str) -> Result<(), String> {
        self.client
            .try_publish(topic, QoS::AtMostOnce, retain, payload)
            .map_err(|error| self.failure(&format!("cannot queue for {topic}: {error}")))
    }

    /// The next message of the subscriptions as topic and payload, waiting until `deadline`.
    /// A retained message arrives again after every reconnect.
    pub fn receive(&self, deadline: Instant) -> Result<(String, String), String> {
        self.messages
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| self.failure("no message arrived in time"))
    }

    /// `what`, followed by the last connection error.
    pub fn failure(&self, what: &str) -> String {
        let last_error = self
            .last_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        format!(
            "{what}; last connection error: {}",
            last_error.as_deref().unwrap_or("none")
        )
    }
}

impl Drop for TestClient {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Any request wakes the driver, which would else sleep until the next ping.
        let _ = self.client.try_unsubscribe("harness/stop");
        if let Some(driver) = self.driver.take() {
            let _ = driver.join();
        }
    }
}

/// The thread of a [`TestClient`].
struct Driver {
    client: Client,
    session: Session,
    /// Until when the first complete session is waited for.
    deadline: Instant,
    messages: Sender<(String, String)>,
    ready: Sender<()>,
    last_error: LastError,
    stop: Arc<AtomicBool>,
}

impl Driver {
    fn run(self, mut connection: Connection) {
        let mut is_ready = false;
        let mut unanswered = 0;
        while !self.stop.load(Ordering::SeqCst) {
            let event = if is_ready {
                connection.recv().ok()
            } else {
                let remaining = self.deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return;
                }
                connection.recv_timeout(remaining).ok()
            };
            match event {
                Some(Ok(Event::Incoming(Incoming::ConnAck(_)))) => {
                    unanswered = self.session.answers();
                    if let Err(error) = self.session.queue(&self.client) {
                        self.record(error);
                    }
                }
                Some(Ok(Event::Incoming(Incoming::PubAck(_) | Incoming::SubAck(_)))) => {
                    unanswered = unanswered.saturating_sub(1);
                    if unanswered == 0 && !is_ready {
                        is_ready = true;
                        let _ = self.ready.send(());
                    }
                }
                Some(Ok(Event::Incoming(Incoming::Publish(publish)))) => {
                    let payload = String::from_utf8_lossy(&publish.payload).into_owned();
                    // The receiver lives as long as the client.
                    let _ = self.messages.send((publish.topic, payload));
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    self.record(error.to_string());
                    // The next call connects again at once; do not spin while that keeps
                    // failing.
                    thread::sleep(if is_ready {
                        RETRY
                    } else {
                        RETRY.min(self.deadline.saturating_duration_since(Instant::now()))
                    });
                }
                None => return,
            }
        }
    }

    /// Keeps `error` as the last one and prints it when it is new, so that the output of a
    /// failing test shows it whatever the test was waiting for.
    fn record(&self, error: String) {
        let mut last_error = self
            .last_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if last_error.as_deref() != Some(error.as_str()) {
            eprintln!("test MQTT client: {error}");
            *last_error = Some(error);
        }
    }
}

/// Reads the `CONNECT` packet of a client and answers it with `CONNACK` and `code`.
pub fn answer_connect(stream: &mut TcpStream, code: u8) -> io::Result<()> {
    let mut header = [0_u8; 2];
    stream.read_exact(&mut header)?;
    // The test clients send less than 128 bytes, so the length is the one byte.
    stream.read_exact(&mut vec![0_u8; usize::from(header[1])])?;
    stream.write_all(&[0x20, 2, 0, code])
}

/// Listens on a free loopback port and hands every connection, numbered from 0, to `serve`.
pub fn front(mut serve: impl FnMut(usize, TcpStream) + Send + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the front");
    let port = listener.local_addr().expect("local address").port();
    thread::spawn(move || {
        for (number, stream) in listener.incoming().enumerate() {
            serve(number, stream.expect("accept a connection"));
        }
    });
    port
}

/// Passes the bytes of `client` to the broker at `port` and back, until either side closes.
pub fn forward(client: TcpStream, port: u16) {
    let broker = TcpStream::connect(("127.0.0.1", port)).expect("connect to the broker");
    for (from, to) in [(&client, &broker), (&broker, &client)] {
        let mut from = from.try_clone().expect("clone the stream");
        let mut to = to.try_clone().expect("clone the stream");
        thread::spawn(move || {
            let _ = io::copy(&mut from, &mut to);
            let _ = to.shutdown(Shutdown::Both);
        });
    }
}
