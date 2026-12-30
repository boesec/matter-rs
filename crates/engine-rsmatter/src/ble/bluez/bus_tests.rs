//! The radio on a bus that misbehaves or goes away.
//!
//! The bus is a thread of the test on a socket in a temporary directory: it lets everybody in
//! and answers just the calls the radio makes, in the place of the bus and of `BlueZ`. A real
//! bus is no help here, because the usual ones filter the message the first test is about.
//! What the device does at each connect is up to the test ([`Device`]), and it does it at the
//! calls of the radio and not after a time.

use std::collections::{HashMap, VecDeque};
use std::future::poll_fn;
use std::io::{Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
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

/// What the device of a bus does when it is connected to.
#[derive(Clone, Copy)]
enum Connect {
    /// The connection holds, and the services are known at once.
    Holds,
    /// There is no connection.
    Refused,
    /// The connection is seen once, without the services, and drops.
    DropsBeforeServices,
    /// The services are seen, and the connection drops before they are looked at.
    DropsWithServices,
    /// The connection holds and the services never show.
    Stays,
}

/// The one Matter device of a bus, and what was asked of it.
struct Device {
    /// What the next connects come to, and what all further ones do.
    next: VecDeque<Connect>,
    then: Connect,
    /// The connection there is.
    connection: Option<Connect>,
    connects: usize,
    disconnects: usize,
}

impl Device {
    fn new(next: &[Connect], then: Connect) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            next: next.iter().copied().collect(),
            then,
            connection: None,
            connects: 0,
            disconnects: 0,
        }))
    }

    /// Whether there is a connection now.
    fn connect(&mut self) -> bool {
        self.connects += 1;
        let connect = self.next.pop_front().unwrap_or(self.then);
        self.connection = (!matches!(connect, Connect::Refused)).then_some(connect);
        self.connection.is_some()
    }

    /// The properties of the device as they are now. A connection that drops does so once
    /// it was looked at.
    fn look(&mut self) -> HashMap<String, OwnedVariant> {
        let connection = self.connection;
        if matches!(
            connection,
            Some(Connect::DropsBeforeServices | Connect::DropsWithServices)
        ) {
            self.connection = None;
        }
        properties([
            ("Connected", Variant::from(connection.is_some())),
            (
                "ServicesResolved",
                Variant::from(matches!(
                    connection,
                    Some(Connect::Holds | Connect::DropsWithServices)
                )),
            ),
        ])
    }
}

/// A bus with a `BlueZ` on it that has one adapter and one Matter device.
struct Bus {
    socket: PathBuf,
    /// The connections that were let in, in their order.
    clients: Arc<Mutex<Vec<UnixStream>>>,
    /// Everything the clients sent, in its order.
    heard: Arc<Mutex<Vec<Message>>>,
    ended: Arc<AtomicBool>,
    listener: Option<JoinHandle<()>>,
}

impl Bus {
    /// A bus whose device can be connected to.
    fn start(socket: &Path) -> Self {
        Self::with(socket, Device::new(&[], Connect::Holds))
    }

    fn with(socket: &Path, device: Arc<Mutex<Device>>) -> Self {
        let listener = UnixListener::bind(socket).expect("the socket of the bus");
        let clients = Arc::new(Mutex::new(Vec::new()));
        let heard = Arc::new(Mutex::new(Vec::new()));
        let ended = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let clients = Arc::clone(&clients);
            let heard = Arc::clone(&heard);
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
                    let device = Arc::clone(&device);
                    let heard = Arc::clone(&heard);
                    serving.push(std::thread::spawn(move || {
                        drop(serve(client, &device, &heard));
                    }));
                }
                for client in serving {
                    client.join().expect("the bus served the client");
                }
            }
        });
        Self {
            socket: socket.to_owned(),
            clients,
            heard,
            ended,
            listener: Some(thread),
        }
    }

    /// Waits for the first thing a client sent for which `find` has an answer.
    fn wait_for<T>(&self, what: &str, find: impl Fn(&Message) -> Option<T>) -> T {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(found) = lock(&self.heard).iter().find_map(&find) {
                return found;
            }
            assert!(Instant::now() < deadline, "never heard: {what}");
            std::thread::sleep(Duration::from_millis(5));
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
fn serve(
    mut client: UnixStream,
    device: &Mutex<Device>,
    heard: &Mutex<Vec<Message>>,
) -> std::io::Result<()> {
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
            let answer = answer(&call, &mut lock(device));
            client.write_all(answer.data())?;
        }
        lock(heard).push(call);
    }
}

fn answer(call: &Message, device: &mut Device) -> Message {
    let header = call.header();
    let of = |interface: &str| {
        let asked: Result<String, _> = call.body().deserialize();
        asked.is_ok_and(|asked| asked == interface)
    };
    let answer = Message::method_return(&header);
    match header.member().expect("a call has a member").as_str() {
        "Hello" => answer.build(&":1.7"),
        "GetNameOwner" => answer.build(&":1.1"),
        "GetManagedObjects" => answer.build(&objects(device.connection.is_some())),
        "GetAll" if of(DEVICE) => answer.build(&device.look()),
        "GetAll" if of(ADAPTER) => answer.build(&properties([("Powered", Variant::from(true))])),
        "GetAll" => answer.build(&properties([])),
        "Connect" if !device.connect() => {
            Message::error(&header, "org.bluez.Error.Failed").build(&"le-connection-abort-by-local")
        }
        "Disconnect" => {
            device.connection = None;
            device.disconnects += 1;
            answer.build(&())
        }
        "Get" if asks_for(call, "UUIDs") => {
            let path = header.path().expect("a call has a path");
            answer.build(&Variant::from(services_of(path.as_str())))
        }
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

/// The device of a commissioner and the services `BlueZ` read from it.
const PHONE_PATH: &str = "/org/bluez/hci0/dev_00_00_00_44_44_44";
const COMPUTER_PATH: &str = "/org/bluez/hci0/dev_00_00_00_55_55_55";
const UNREAD_PATH: &str = "/org/bluez/hci0/dev_00_00_00_66_66_66";
const BATTERY: &str = "0000180f-0000-1000-8000-00805f9b34fb";
const DEVICE_INFORMATION: &str = "0000180a-0000-1000-8000-00805f9b34fb";

fn services_of(path: &str) -> Vec<String> {
    let services: &[&str] = match path {
        PHONE_PATH => &[DEVICE_INFORMATION, BATTERY],
        COMPUTER_PATH => &[DEVICE_INFORMATION],
        // A BlueZ with the setting that keeps it from reading lists nothing.
        _ => &[],
    };
    services.iter().map(ToString::to_string).collect()
}

type Objects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedVariant>>>;

/// The objects of `BlueZ`: the characteristics of the device are there while it is connected.
fn objects(connected: bool) -> Objects {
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
    let (path, mut adapter) = object(String::from("/org/bluez/hci0"), ADAPTER, properties([]));
    for interface in ["org.bluez.GattManager1", "org.bluez.LEAdvertisingManager1"] {
        adapter.insert(String::from(interface), properties([]));
    }
    let mut objects = HashMap::from([(path, adapter)]);
    if connected {
        objects.extend([
            characteristic("char0001", C1_UUID),
            characteristic("char0002", C2_UUID),
        ]);
    }
    objects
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

/// On a weak link a connection is there for a moment only, or does not come about: the
/// device is connected to again until one holds, and the services are not waited for on a
/// connection that is gone.
#[test]
fn a_connection_that_drops_before_the_services_are_known_is_made_again() {
    let directory = Directory::new();
    let device = Device::new(
        &[
            Connect::DropsBeforeServices,
            Connect::Refused,
            Connect::DropsWithServices,
            Connect::DropsBeforeServices,
        ],
        Connect::Holds,
    );
    let _bus = Bus::with(&directory.socket(), Arc::clone(&device));
    let radio = directory.radio();
    let link = block_on(radio.connect(DEVICE_PATH)).expect("the fifth connection holds");
    assert_eq!(link.mtu(), Some(247));
    assert_eq!(lock(&device).connects, 5);

    assert_eq!(block_on(link.disconnect()), Ok(()));
    assert_eq!(lock(&device).disconnects, 1);
}

/// A device whose connections all drop is given up when the time is over, and let go of.
#[test]
fn a_device_whose_connections_keep_dropping_is_given_up_in_time() {
    let directory = Directory::new();
    let device = Device::new(&[], Connect::DropsBeforeServices);
    let bus = Bus::with(&directory.socket(), Arc::clone(&device));
    let radio = directory.radio().with_connect_time(Duration::from_secs(3));
    let began = Instant::now();
    let Err(error) = block_on(radio.connect(DEVICE_PATH)) else {
        panic!("a link over a connection that dropped");
    };
    assert!(matches!(error, RadioError::NotConnected(_)), "{error}");
    assert!(began.elapsed() < WAIT, "it took longer");
    assert!(lock(&device).connects > 1, "it was tried once");
    // Letting go is the last thing asked: nothing connects behind it.
    bus.wait_for("the end of the connection", |call| {
        is_call(call, "Disconnect").then_some(())
    });
}

/// An answer that comes at once is not a device out of reach: `BlueZ` did not even try, and
/// trying for a minute would only hide what it says.
#[test]
fn a_connect_that_is_refused_at_once_is_not_tried_for_long() {
    let directory = Directory::new();
    let device = Device::new(&[], Connect::Refused);
    let _bus = Bus::with(&directory.socket(), Arc::clone(&device));
    let began = Instant::now();
    let Err(error) = block_on(directory.radio().connect(DEVICE_PATH)) else {
        panic!("a link to a device that refuses");
    };
    assert!(
        matches!(&error, RadioError::NotConnected(why) if why.contains("abort-by-local")),
        "{error}"
    );
    assert!(lock(&device).connects >= 4, "it was given up too early");
    assert!(
        began.elapsed() < Duration::from_secs(30),
        "it was tried for long"
    );
}

/// A connect that is cancelled is dropped: the device is let go of, whether the connection
/// drops again and again or holds without its services, and is not connected to any more.
#[test]
fn a_connect_that_is_dropped_lets_go_of_the_device() {
    for then in [Connect::DropsBeforeServices, Connect::Stays] {
        let directory = Directory::new();
        let device = Device::new(&[Connect::DropsBeforeServices], then);
        let bus = Bus::with(&directory.socket(), Arc::clone(&device));
        let radio = directory.radio();
        let mut connecting = radio.connect(DEVICE_PATH);
        let deadline = Instant::now() + WAIT;
        block_on(poll_fn(|cx| {
            assert!(connecting.as_mut().poll(cx).is_pending(), "it is over");
            // The second one is under way: it is connecting again.
            if lock(&device).connects >= 2 {
                return Poll::Ready(());
            }
            assert!(Instant::now() < deadline, "it is not connected to again");
            cx.waker().wake_by_ref();
            Poll::Pending
        }));
        drop(connecting);
        bus.wait_for("the end of the connection", |call| {
            is_call(call, "Disconnect").then_some(())
        });
        // The answer to a call that comes after shows that nothing followed it.
        assert_eq!(block_on(radio.probe()), Ok(()));
        let heard = lock(&bus.heard);
        let position = |member| heard.iter().rposition(|call| is_call(call, member));
        assert!(position("Connect") < position("Disconnect"));
    }
}

/// Whether `call` reads the property `name`.
fn asks_for(call: &Message, name: &str) -> bool {
    let asked: Result<(String, String), _> = call.body().deserialize();
    asked.is_ok_and(|(_, asked)| asked == name)
}

fn is_call(message: &Message, member: &str) -> bool {
    message.message_type() == Type::MethodCall
        && message
            .header()
            .member()
            .is_some_and(|name| name.as_str() == member)
}

/// `BlueZ` lists the services of a commissioner where it has read them, and reads the battery
/// level where it finds one. A device of another adapter is not asked about.
#[cfg(feature = "ble-advertise")]
#[test]
fn a_commissioner_whose_battery_bluez_read_is_told_from_others() {
    use crate::ble::{Advertisement, Beacon};

    let directory = Directory::new();
    let _bus = Bus::start(&directory.socket());
    let radio = directory.radio();
    let on_air = block_on(radio.advertise(Advertisement {
        discriminator: 3840,
        vendor_id: 0xFFF1,
        product_id: 0x8001,
    }))
    .expect("on the air");
    assert_eq!(block_on(on_air.read_battery_of(PHONE_PATH)), Ok(true));
    assert_eq!(block_on(on_air.read_battery_of(COMPUTER_PATH)), Ok(false));
    assert_eq!(block_on(on_air.read_battery_of(UNREAD_PATH)), Ok(false));
    assert_eq!(
        block_on(on_air.read_battery_of("/org/bluez/hci1/dev_00_00_00_44_44_44")),
        Err(RadioError::Disconnected)
    );
    assert_eq!(block_on(on_air.stop()), Ok(()));
}

/// The node says how often it is to be advertised: at the interval the Matter specification
/// has for the first half minute, and after that at the one for the long run. `BlueZ` reads
/// the properties when the advertisement is registered and hears of a change.
#[cfg(feature = "ble-advertise")]
#[test]
fn the_node_is_advertised_often_at_first_and_less_often_later() {
    use crate::ble::{Advertisement, Beacon};

    const ADVERTISEMENT: &str = "org.bluez.LEAdvertisement1";
    let announced = Advertisement {
        discriminator: 3840,
        vendor_id: 0xFFF1,
        product_id: 0x8001,
    };
    let interval = |properties: &HashMap<String, OwnedVariant>, name: &str| {
        properties
            .get(name)
            .and_then(|value| u32::try_from(value).ok())
    };
    // What `BlueZ` reads from the advertisement that was registered last.
    let read = |bus: &Bus| {
        let path = bus.wait_for("the advertisement", |call| {
            if !is_call(call, "RegisterAdvertisement") {
                return None;
            }
            let (path, _): (OwnedObjectPath, HashMap<String, OwnedVariant>) =
                call.body().deserialize().ok()?;
            Some(path)
        });
        let call = Message::method_call(path.as_str(), "GetAll")
            .sender(":1.1")
            .interface("org.freedesktop.DBus.Properties")
            .build(&ADVERTISEMENT)
            .expect("a call");
        let serial = call.primary_header().serial_num();
        bus.send(call.data());
        bus.wait_for("the properties", |message| {
            if message.header().reply_serial() != Some(serial) {
                return None;
            }
            let properties: HashMap<String, OwnedVariant> = message.body().deserialize().ok()?;
            Some((
                interval(&properties, "MinInterval"),
                interval(&properties, "MaxInterval"),
            ))
        })
    };

    let directory = Directory::new();
    let bus = Bus::start(&directory.socket());
    let radio = directory.radio();
    let on_air = block_on(radio.advertise(announced)).expect("on the air");
    assert_eq!(read(&bus), (Some(20), Some(60)));
    assert_eq!(block_on(on_air.stop()), Ok(()));
    drop(bus);

    let directory = Directory::new();
    let bus = Bus::start(&directory.socket());
    let radio = directory.radio().with_eager_time(Duration::ZERO);
    let on_air = block_on(radio.advertise(announced)).expect("on the air");
    let change = |name: &'static str| {
        bus.wait_for(name, |message| {
            if message.message_type() != Type::Signal {
                return None;
            }
            let (interface, changed, _): (String, HashMap<String, OwnedVariant>, Vec<String>) =
                message.body().deserialize().ok()?;
            (interface == ADVERTISEMENT)
                .then(|| interval(&changed, name))
                .flatten()
        })
    };
    assert_eq!(change("MinInterval"), 150);
    // `BlueZ` never sees a least interval above the most.
    let signals: Vec<String> = lock(&bus.heard)
        .iter()
        .filter(|message| message.message_type() == Type::Signal)
        .filter_map(|message| {
            let (_, changed, _): (String, HashMap<String, OwnedVariant>, Vec<String>) =
                message.body().deserialize().ok()?;
            changed.into_keys().next()
        })
        .collect();
    assert_eq!(signals, ["MaxInterval", "MinInterval"]);
    assert_eq!(change("MaxInterval"), 210);
    assert_eq!(read(&bus), (Some(150), Some(210)));
    // The advertisement was registered once: a change does not take it off the air.
    let registered = lock(&bus.heard)
        .iter()
        .filter(|call| is_call(call, "RegisterAdvertisement"))
        .count();
    assert_eq!(registered, 1);
    assert_eq!(block_on(on_air.stop()), Ok(()));
}
