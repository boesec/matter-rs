//! The radio on a bus that misbehaves or goes away.
//!
//! The bus is a thread of the test on a socket in a temporary directory: it lets everybody in
//! and answers just the calls the radio makes, in the place of the bus and of `BlueZ`. A real
//! bus is no help here, because the usual ones filter the message the first test is about.

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use matter_rs_engine::BluetoothFault;
use rs_matter::utils::zbus::message::{Message, PrimaryHeader, Type};
use rs_matter::utils::zbus::{OwnedObjectPath, OwnedVariant, Variant};

use super::{ADAPTER, BluezRadio, CHARACTERISTIC, DEVICE, lock};
use crate::ble::{C1_UUID, C2_UUID, MATTER_SERVICE_UUID, Radio, RadioError, RadioScan, Sighting};
use crate::node::block_on;

const DEVICE_PATH: &str = "/org/bluez/hci0/dev_00_00_00_11_11_11";
const WAIT: Duration = Duration::from_secs(20);

static DIRECTORIES: AtomicU32 = AtomicU32::new(0);

/// A directory for the socket of a bus, gone when the test is.
struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let number = DIRECTORIES.fetch_add(1, Ordering::SeqCst);
        // Short: the path of a Unix socket has little room.
        let path = std::env::temp_dir().join(format!("mrs-bus-{}-{number}", std::process::id()));
        std::fs::create_dir_all(&path).expect("a temporary directory");
        Self(path)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("bus")
    }

    fn radio(&self) -> BluezRadio {
        BluezRadio::new().on_bus(format!("unix:path={}", self.socket().display()))
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A bus with a `BlueZ` on it that has one adapter and one Matter device.
struct Bus {
    socket: PathBuf,
    /// The connections that were let in, in their order.
    clients: Arc<Mutex<Vec<UnixStream>>>,
    ended: Arc<AtomicBool>,
    listener: Option<JoinHandle<()>>,
}

impl Bus {
    fn start(socket: &Path) -> Self {
        let listener = UnixListener::bind(socket).expect("the socket of the bus");
        let clients = Arc::new(Mutex::new(Vec::new()));
        let ended = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let clients = Arc::clone(&clients);
            let ended = Arc::clone(&ended);
            move || {
                let mut serving = Vec::new();
                for client in listener.incoming() {
                    if ended.load(Ordering::SeqCst) {
                        break;
                    }
                    let client = client.expect("a client");
                    lock(&clients).push(client.try_clone().expect("a second handle"));
                    // The end of the connection is the end of the thread.
                    serving.push(std::thread::spawn(move || drop(serve(client))));
                }
                for client in serving {
                    client.join().expect("the bus served the client");
                }
            }
        });
        Self {
            socket: socket.to_owned(),
            clients,
            ended,
            listener: Some(thread),
        }
    }

    fn connections(&self) -> usize {
        lock(&self.clients).len()
    }

    /// Sends `bytes` to the client that came last.
    fn send(&self, bytes: &[u8]) {
        lock(&self.clients)
            .last_mut()
            .expect("a client")
            .write_all(bytes)
            .expect("the client reads");
    }
}

impl Drop for Bus {
    /// The bus goes: it closes its connections and its socket.
    fn drop(&mut self) {
        self.ended.store(true, Ordering::SeqCst);
        // Wakes the listener, which then sees that it is over.
        let _ = UnixStream::connect(&self.socket);
        let _ = std::fs::remove_file(&self.socket);
        for client in lock(&self.clients).iter() {
            let _ = client.shutdown(Shutdown::Both);
        }
        if let Some(listener) = self.listener.take() {
            let served = listener.join();
            if !std::thread::panicking() {
                served.expect("the bus ran to its end");
            }
        }
    }
}

/// Lets a client in and answers its calls until the connection ends, which is the error.
fn serve(mut client: UnixStream) -> std::io::Result<()> {
    let mut line = Vec::new();
    loop {
        let mut byte = [0];
        client.read_exact(&mut byte)?;
        line.push(byte[0]);
        if !line.ends_with(b"\r\n") {
            continue;
        }
        // The first line begins with the zero byte every client sends.
        let command = String::from_utf8_lossy(&line)
            .trim_matches(['\0', '\r', '\n'])
            .to_owned();
        line.clear();
        if command.starts_with("AUTH") {
            client.write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")?;
        } else if command == "NEGOTIATE_UNIX_FD" {
            client.write_all(b"AGREE_UNIX_FD\r\n")?;
        } else if command == "BEGIN" {
            break;
        }
    }
    loop {
        let mut message = vec![0; 16];
        client.read_exact(&mut message)?;
        let (_, length) = PrimaryHeader::parse_with_len(&message).expect("the head of a message");
        message.resize(length, 0);
        client.read_exact(&mut message[16..])?;
        let call = Message::from_parts(message, &mut Vec::new()).expect("a message");
        if call.message_type() == Type::MethodCall {
            client.write_all(answer(&call).data())?;
        }
    }
}

fn answer(call: &Message) -> Message {
    let header = call.header();
    let answer = Message::method_return(&header);
    match header.member().expect("a call has a member").as_str() {
        "Hello" => answer.build(&":1.7"),
        "GetNameOwner" => answer.build(&":1.1"),
        "GetManagedObjects" => answer.build(&objects()),
        // The properties of the device: connected, its services known.
        "GetAll" => answer.build(&properties([
            ("Connected", Variant::from(true)),
            ("ServicesResolved", Variant::from(true)),
        ])),
        "Get" => answer.build(&Variant::from(247_u16)),
        _ => answer.build(&()),
    }
    .expect("an answer")
}

fn properties<const N: usize>(
    entries: [(&str, Variant<'static>); N],
) -> HashMap<String, OwnedVariant> {
    entries
        .into_iter()
        .map(|(name, value)| {
            let value = OwnedVariant::try_from(value).expect("an owned value");
            (name.to_owned(), value)
        })
        .collect()
}

type Objects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedVariant>>>;

fn objects() -> Objects {
    let object = |path: String, interface: &str, properties| {
        (
            OwnedObjectPath::try_from(path).expect("a path"),
            HashMap::from([(interface.to_owned(), properties)]),
        )
    };
    let characteristic = |name: &str, uuid: &'static str| {
        object(
            format!("{DEVICE_PATH}/service0001/{name}"),
            CHARACTERISTIC,
            properties([("UUID", Variant::from(uuid))]),
        )
    };
    HashMap::from([
        object(String::from("/org/bluez/hci0"), ADAPTER, properties([])),
        characteristic("char0001", C1_UUID),
        characteristic("char0002", C2_UUID),
    ])
}

/// A signal nobody waits for whose header has a field no specification knows yet, with the
/// code 200 and the value 1. A client has to ignore the field.
fn signal_with_an_unknown_header_field() -> Vec<u8> {
    let mut fields = Vec::new();
    let mut field = |code: u8, signature: u8, value: &[u8]| {
        // Every field begins at a multiple of eight; the fields themselves begin at 16.
        fields.resize(fields.len().next_multiple_of(8), 0);
        fields.extend([code, 1, signature, 0]);
        fields.extend(value);
    };
    let text = |text: &str| {
        let length = u32::try_from(text.len()).expect("a short text");
        [&length.to_le_bytes(), text.as_bytes(), &[0]].concat()
    };
    field(1, b'o', &text("/org/example"));
    field(2, b's', &text("org.example.Interface"));
    field(3, b's', &text("Signal"));
    field(200, b'u', &1_u32.to_le_bytes());

    // Little endian, a signal, no flags, version 1; no body; serial 4711.
    let mut message = vec![b'l', 4, 0, 1];
    message.extend(0_u32.to_le_bytes());
    message.extend(4711_u32.to_le_bytes());
    let length = u32::try_from(fields.len()).expect("a short header");
    message.extend(length.to_le_bytes());
    message.extend(fields);
    message.resize(message.len().next_multiple_of(8), 0);
    message
}

/// Any program that may send to this one could cut it off from the bus that way
/// (<https://rustsec.org/advisories/RUSTSEC-2026-0724>).
#[test]
fn a_message_with_an_unknown_header_field_does_not_end_the_connection() {
    let directory = Directory::new();
    let bus = Bus::start(&directory.socket());
    let radio = directory.radio();
    assert_eq!(block_on(radio.probe()), Ok(()));

    bus.send(&signal_with_an_unknown_header_field());

    // The answers come after the signal, so they are only heard by a client that reads on.
    assert_eq!(block_on(radio.probe()), Ok(()));
    assert_eq!(block_on(radio.probe()), Ok(()));
    assert_eq!(bus.connections(), 1, "the radio connected anew");
}

#[test]
fn a_bus_that_was_restarted_is_used_again() {
    let directory = Directory::new();
    let bus = Bus::start(&directory.socket());
    let radio = directory.radio();
    assert_eq!(block_on(radio.probe()), Ok(()));

    drop(bus);
    // A call may still meet the connection as it closes; then the bus is named as missing.
    let deadline = Instant::now() + WAIT;
    let missing = Err(RadioError::Unavailable(BluetoothFault::ServiceUnreachable));
    loop {
        let probed = block_on(radio.probe());
        if probed == missing {
            break;
        }
        assert!(probed.is_err(), "there is no bus");
        assert!(Instant::now() < deadline, "still {probed:?}");
        std::thread::sleep(Duration::from_millis(10));
    }

    let bus = Bus::start(&directory.socket());
    assert_eq!(block_on(radio.probe()), Ok(()));
    assert_eq!(bus.connections(), 1);
}

/// Without the end of the link a commissioning would wait for the device until its own
/// timeout.
#[test]
fn a_link_ends_with_the_bus() {
    let directory = Directory::new();
    let bus = Bus::start(&directory.socket());
    let radio = directory.radio();
    let link = block_on(radio.connect(DEVICE_PATH)).expect("a link");
    assert_eq!(link.mtu(), Some(247));

    drop(bus);
    assert_eq!(block_on(link.indication()), Err(RadioError::Disconnected));
}

/// The service data of a commissionable Matter device with `discriminator`.
fn service_data(discriminator: u8) -> Vec<u8> {
    vec![0, discriminator, 0x0c, 0xf1, 0xff, 0x01, 0x80, 0x00]
}

fn advertising(uuid: &str, data: Vec<u8>) -> HashMap<String, OwnedVariant> {
    let advertised = HashMap::from([(uuid.to_owned(), Variant::from(data))]);
    properties([("ServiceData", Variant::from(advertised))])
}

/// `BlueZ` announces a device it did not know.
fn device_added(path: &str, properties: HashMap<String, OwnedVariant>) -> Vec<u8> {
    let path = OwnedObjectPath::try_from(path.to_owned()).expect("a path");
    let interfaces = HashMap::from([(DEVICE.to_owned(), properties)]);
    Message::signal("/", "org.freedesktop.DBus.ObjectManager", "InterfacesAdded")
        .sender(":1.1")
        .build(&(path, interfaces))
        .expect("a signal")
        .data()
        .to_vec()
}

/// `BlueZ` announces that something about an object it has changed.
fn changed(path: &str, interface: &str, properties: HashMap<String, OwnedVariant>) -> Vec<u8> {
    Message::signal(path, "org.freedesktop.DBus.Properties", "PropertiesChanged")
        .sender(":1.1")
        .build(&(interface, properties, Vec::<String>::new()))
        .expect("a signal")
        .data()
        .to_vec()
}

fn next_sighting(scan: &mut dyn RadioScan) -> Sighting {
    block_on(futures_lite::future::or(
        async { Some(scan.next().await.expect("the scan goes on")) },
        async {
            async_io::Timer::after(WAIT).await;
            None
        },
    ))
    .expect("the device was announced and not reported")
}

/// A device that is heard just before a search ends must not wait for the next time the
/// devices are read, which comes too late. The bus never lists the device, so only a scan
/// that takes the announcement itself finds it.
#[test]
fn a_device_is_reported_when_bluez_announces_it() {
    let directory = Directory::new();
    let bus = Bus::start(&directory.socket());
    let radio = directory.radio();
    let mut scan = block_on(radio.scan()).expect("a scan");

    // Not a Matter device, and a device of another adapter.
    let other = "0000180f-0000-1000-8000-00805f9b34fb";
    bus.send(&device_added(
        "/org/bluez/hci0/dev_00_00_00_22_22_22",
        advertising(other, vec![0x64]),
    ));
    bus.send(&device_added(
        "/org/bluez/hci1/dev_00_00_00_33_33_33",
        advertising(MATTER_SERVICE_UUID, service_data(1)),
    ));
    // The Matter device, twice.
    let added = device_added(
        DEVICE_PATH,
        advertising(MATTER_SERVICE_UUID, service_data(2)),
    );
    bus.send(&added);
    bus.send(&added);
    let sighting = next_sighting(scan.as_mut());
    assert_eq!(sighting.peripheral, DEVICE_PATH);
    assert_eq!(sighting.service_data, service_data(2));

    // A device BlueZ knows already gets no new object, only a changed property.
    bus.send(&changed(
        DEVICE_PATH,
        DEVICE,
        properties([("RSSI", Variant::from(-60_i16))]),
    ));
    bus.send(&changed(
        DEVICE_PATH,
        DEVICE,
        advertising(MATTER_SERVICE_UUID, service_data(3)),
    ));
    let sighting = next_sighting(scan.as_mut());
    assert_eq!(sighting.peripheral, DEVICE_PATH);
    assert_eq!(sighting.service_data, service_data(3));
    assert_eq!(block_on(scan.stop()), Ok(()));
}

/// The announcements stop without a word when the bus goes; the scan has to say so.
#[test]
fn a_scan_ends_with_the_bus() {
    let directory = Directory::new();
    let bus = Bus::start(&directory.socket());
    let radio = directory.radio();
    let mut scan = block_on(radio.scan()).expect("a scan");

    drop(bus);
    assert!(block_on(scan.next()).is_err());
}
