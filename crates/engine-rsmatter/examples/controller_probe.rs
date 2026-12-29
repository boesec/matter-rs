//! A controller driven line by line, through the engine facade only.
//!
//! This is the probe of the interop harness (`tests/interop/`): it starts a node of this engine
//! with the controller on it and takes orders on standard input, so that the harness can
//! commission real devices, talk to them and restart the controller on the same state
//! directory. It is a test tool and no product: it has no configuration, keeps no list of its
//! devices. It attests devices as the engine does, against the roots it is given.
//!
//! # Usage
//!
//! ```text
//! controller_probe [--state-dir DIR] [--interface NAME] [--port N] [--discriminator N]
//!                  [--passcode N] [--fabric-id N] [--node-id N] [--paa-dir DIR]
//! ```
//!
//! `--paa-dir` names a directory whose `.der` files are the root certificates the controller
//! trusts when it attests a device; without it the controller trusts none, and every device
//! has the finding `unknown-root`.
//!
//! The node is a bridge without bridged devices; port, discriminator and passcode are its own
//! as a commissionable device. Fabric id and node id are the controller's. The state directory
//! keeps the controller's fabric and its certificate authority, so a second start on the same
//! directory is the same controller. The line `controller_probe: ready ...` marks the
//! controller as started.
//!
//! # Line protocol on standard input
//!
//! One command per line, each with a tag of the caller's choice as its first word. Every
//! command is answered with one line on standard output that starts with the same tag:
//! `<tag> ok [<result>]` or `<tag> err <kind> <reason>`. Commands run at the same time, so a
//! commissioning can be cancelled while it is in progress; the tag tells the answers apart.
//!
//! | Command | Effect and result |
//! |---|---|
//! | `fabric` | `fabric=<compressed fabric id, hex> node=<node id>` |
//! | `discover <seconds>` | The commissionable devices seen: `count=<n> discriminators=<d>,<d>...` |
//! | `commission <node> accept\|strict <code>` | Commissions the device with the manual pairing code or QR text as `<node>`. `accept` lets test devices through: it accepts the findings `unknown-root` and `test-declaration-signer`; `strict` is the default policy, which accepts no finding. Result: `vendor=<id> product=<id>` |
//! | `cancel <node>` | Cancels the commissioning of `<node>` |
//! | `read <node> <endpoint> <cluster> <attribute>` | `value=<value>` or `status=<code>` |
//! | `write <node> <endpoint> <cluster> <attribute> <value>` | `status=<code>` |
//! | `invoke <node> <endpoint> <cluster> <command> [timed=<ms>] [<value>]` | `status=<code>` or `response=<command> fields=<value>` |
//! | `subscribe <node> <endpoint> <cluster> <attribute> <max interval, seconds>` | Subscribes to the attribute, once and without a retry, asking the device to keep the controller's other subscriptions. Result: `subscription=<id>`. Reports, the establishment and the loss of the subscription are printed as events |
//! | `unsubscribe <id>` | Ends the subscription |
//! | `decommission <node>` | Removes the controller's fabric from the device |
//! | `forget <node>` | Drops what the controller holds for the node |
//! | `update <node> <version> <path>` | Gives the device the firmware image in the file at `<path>`, which is to make it run `<version>`, and follows the update to its end. Result: `end=<name> <end>`, with the name of the end (`updated`, `image-refused`, `no-answer`, ...) and its debug form; the steps and the progress are printed as events |
//! | `cancel-update <node>` | Cancels the update of `<node>` |
//! | `quit` | Stops the controller and the node; the process exits |
//!
//! Ids are decimal or `0x` hex. A value is `null`, `true`, `false`, an integer with its kind
//! (`u8:1`, `u16:300`, `u32:`, `u64:`, `i8:`, `i16:`, `i32:`, `i64:`) or a string (`str:` and
//! the rest of the line); results show values in Rust's debug form (`Bool(true)`). The kinds
//! of errors are `invalid-pairing-code`, `cancelled`, `failed`, `attestation-rejected`,
//! `unreachable`, `refused`, `usage` and `error`.
//!
//! The pairing code is a secret: the probe reads it and hands it to the engine, and prints it
//! nowhere. Every event of the controller is printed as a line `event <event>`. The log goes
//! to standard error.

use std::io::BufRead as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

// The loops of this program wait for events for as long as nothing happens.
use matter_rs_engine::testing::block_on_unbounded as block_on;
use matter_rs_engine::{
    Attestation, AttestationFindingKind, AttestationPolicy, AttestationTrust, AttributeId,
    AttributeOutcome, AttributeWrite, ClusterId, CommandId, CommandPath, CommissionableFilter,
    ConcreteAttributePath, ControllerEvent, ControllerIdentity, ControllerRunning,
    DirectoryStorage, EndpointId, Engine, Error, FileImage, ImageFault, InvokeResult,
    NetworkConfig, NodeId, NodeIdentity, NodeRole, PairingTarget, ProductId, Secret, Storage,
    SubscribeRequest, SubscriptionId, UpdateEnd, UpdateRequest, Value, VendorId,
};
use matter_rs_engine_rsmatter::RsMatterEngine;

const AGGREGATOR: EndpointId = EndpointId::new(1);

struct Options {
    state_dir: PathBuf,
    interface: Option<String>,
    port: u16,
    discriminator: u16,
    passcode: u32,
    fabric_id: u64,
    node_id: u64,
    /// The directory of the trusted attestation roots, when one is given.
    paa_dir: Option<PathBuf>,
}

/// The root certificates in `dir`: the content of every `.der` file, in the order of the
/// file names. What is no root certificate is the engine's to refuse.
fn attestation_roots(dir: &std::path::Path) -> Result<Vec<Vec<u8>>, String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("--paa-dir: {e}"))?;
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "der"))
        .collect();
    files.sort();
    files
        .iter()
        .map(|file| std::fs::read(file).map_err(|e| format!("--paa-dir: {e}")))
        .collect()
}

fn parse_number<T: TryFrom<u64>>(text: &str, what: &str) -> Result<T, String> {
    let parsed = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => text.parse(),
    };
    parsed
        .ok()
        .and_then(|number| T::try_from(number).ok())
        .ok_or_else(|| format!("{what} is no number in range"))
}

fn parse_options(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        state_dir: std::env::temp_dir().join("matter-rs-controller-probe"),
        interface: None,
        port: 5560,
        discriminator: 3860,
        passcode: 20_202_021,
        fabric_id: 0xC0,
        node_id: 0xC1,
        paa_dir: None,
    };
    let mut args = args;
    while let Some(arg) = args.next() {
        let value = args.next().ok_or_else(|| format!("{arg} needs a value"))?;
        match arg.as_str() {
            "--state-dir" => options.state_dir = PathBuf::from(value),
            "--interface" => options.interface = Some(value),
            "--port" => options.port = parse_number(&value, "--port")?,
            "--discriminator" => options.discriminator = parse_number(&value, "--discriminator")?,
            "--passcode" => options.passcode = parse_number(&value, "--passcode")?,
            "--fabric-id" => options.fabric_id = parse_number(&value, "--fabric-id")?,
            "--node-id" => options.node_id = parse_number(&value, "--node-id")?,
            "--paa-dir" => options.paa_dir = Some(PathBuf::from(value)),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(options)
}

/// One command of the line protocol. The pairing code is a secret, so the command has no
/// `Debug` output that shows it.
#[derive(Debug, PartialEq)]
enum Command {
    Fabric,
    Discover(Duration),
    Commission {
        node: NodeId,
        accept: bool,
        code: Secret<String>,
    },
    Cancel(NodeId),
    Read(NodeId, ConcreteAttributePath),
    Write(NodeId, ConcreteAttributePath, Value),
    Invoke {
        node: NodeId,
        command: CommandPath,
        timed: Option<Duration>,
        fields: Value,
    },
    Subscribe {
        node: NodeId,
        path: ConcreteAttributePath,
        max_interval: Duration,
    },
    Unsubscribe(SubscriptionId),
    Update {
        node: NodeId,
        version: u32,
        path: PathBuf,
    },
    CancelUpdate(NodeId),
    Decommission(NodeId),
    Forget(NodeId),
    Quit,
}

fn parse_value(text: &str) -> Result<Value, String> {
    match text {
        "null" => return Ok(Value::Null),
        "true" => return Ok(Value::Bool(true)),
        "false" => return Ok(Value::Bool(false)),
        _ => {}
    }
    let (kind, rest) = text
        .split_once(':')
        .ok_or_else(|| String::from("a value is null, true, false or <kind>:<value>"))?;
    let signed = |what: &str| {
        rest.parse::<i64>()
            .map_err(|_| format!("{what}: no integer"))
    };
    Ok(match kind {
        "u8" => Value::U8(parse_number(rest, "u8")?),
        "u16" => Value::U16(parse_number(rest, "u16")?),
        "u32" => Value::U32(parse_number(rest, "u32")?),
        "u64" => Value::U64(parse_number(rest, "u64")?),
        "i8" => Value::I8(i8::try_from(signed("i8")?).map_err(|_| "i8: out of range")?),
        "i16" => Value::I16(i16::try_from(signed("i16")?).map_err(|_| "i16: out of range")?),
        "i32" => Value::I32(i32::try_from(signed("i32")?).map_err(|_| "i32: out of range")?),
        "i64" => Value::I64(signed("i64")?),
        "str" => Value::Utf8(String::from(rest)),
        other => return Err(format!("unknown value kind {other}")),
    })
}

fn parse_node(text: Option<&str>) -> Result<NodeId, String> {
    parse_number(text.ok_or("the node id is missing")?, "the node id").map(NodeId::new)
}

/// Splits the next word off `text`; the rest keeps its inner spaces.
fn word(text: &str) -> (Option<&str>, &str) {
    let text = text.trim_start();
    if text.is_empty() {
        return (None, "");
    }
    match text.split_once(char::is_whitespace) {
        Some((word, rest)) => (Some(word), rest.trim_start()),
        None => (Some(text), ""),
    }
}

fn parse_path(text: &str) -> Result<(NodeId, u16, u32, u32, &str), String> {
    let (node, rest) = word(text);
    let node = parse_node(node)?;
    let (endpoint, rest) = word(rest);
    let (cluster, rest) = word(rest);
    let (item, rest) = word(rest);
    Ok((
        node,
        parse_number(endpoint.ok_or("the endpoint is missing")?, "the endpoint")?,
        parse_number(cluster.ok_or("the cluster is missing")?, "the cluster")?,
        parse_number(item.ok_or("the attribute or command is missing")?, "the id")?,
        rest,
    ))
}

/// Parses the part of a line after its tag.
fn parse_command(text: &str) -> Result<Command, String> {
    let (verb, rest) = word(text);
    let attribute = |rest| {
        parse_path(rest).map(|(node, endpoint, cluster, attribute, rest)| {
            (
                node,
                ConcreteAttributePath::new(
                    EndpointId::new(endpoint),
                    ClusterId::new(cluster),
                    AttributeId::new(attribute),
                ),
                rest,
            )
        })
    };
    match verb.ok_or("the command is missing")? {
        "fabric" => Ok(Command::Fabric),
        "discover" => {
            let seconds: u64 = parse_number(word(rest).0.ok_or("seconds missing")?, "seconds")?;
            Ok(Command::Discover(Duration::from_secs(seconds.min(60))))
        }
        "commission" => {
            let (node, rest) = word(rest);
            let (policy, code) = word(rest);
            let accept = match policy {
                Some("accept") => true,
                Some("strict") => false,
                _ => return Err(String::from("the policy is accept or strict")),
            };
            if code.is_empty() {
                return Err(String::from("the pairing code is missing"));
            }
            Ok(Command::Commission {
                node: parse_node(node)?,
                accept,
                code: Secret::new(String::from(code.trim_end())),
            })
        }
        "cancel" => Ok(Command::Cancel(parse_node(word(rest).0)?)),
        "decommission" => Ok(Command::Decommission(parse_node(word(rest).0)?)),
        "forget" => Ok(Command::Forget(parse_node(word(rest).0)?)),
        "read" => attribute(rest).map(|(node, path, _)| Command::Read(node, path)),
        "write" => {
            let (node, path, value) = attribute(rest)?;
            Ok(Command::Write(node, path, parse_value(value.trim_end())?))
        }
        "invoke" => {
            let (node, endpoint, cluster, command, mut rest) = parse_path(rest)?;
            let mut timed = None;
            if let (Some(first), after) = word(rest)
                && let Some(ms) = first.strip_prefix("timed=")
            {
                timed = Some(Duration::from_millis(parse_number(ms, "timed")?));
                rest = after;
            }
            let fields = match rest.trim_end() {
                "" => Value::Null,
                value => parse_value(value)?,
            };
            Ok(Command::Invoke {
                node,
                command: CommandPath::new(
                    EndpointId::new(endpoint),
                    ClusterId::new(cluster),
                    CommandId::new(command),
                ),
                timed,
                fields,
            })
        }
        "subscribe" => {
            let (node, path, rest) = attribute(rest)?;
            let seconds: u64 = parse_number(
                word(rest).0.ok_or("the maximum interval is missing")?,
                "the maximum interval",
            )?;
            Ok(Command::Subscribe {
                node,
                path,
                max_interval: Duration::from_secs(seconds),
            })
        }
        "unsubscribe" => {
            let id = word(rest).0.ok_or("the subscription id is missing")?;
            parse_number(id, "the subscription id")
                .map(|id| Command::Unsubscribe(SubscriptionId::new(id)))
        }
        "update" => {
            let (node, rest) = word(rest);
            let (version, path) = word(rest);
            let version = parse_number(version.ok_or("the version is missing")?, "the version")?;
            if path.trim_end().is_empty() {
                return Err(String::from("the path of the image is missing"));
            }
            Ok(Command::Update {
                node: parse_node(node)?,
                version,
                path: PathBuf::from(path.trim_end()),
            })
        }
        "cancel-update" => Ok(Command::CancelUpdate(parse_node(word(rest).0)?)),
        "quit" => Ok(Command::Quit),
        other => Err(format!("unknown command {other}")),
    }
}

/// The kind of an error as the protocol names it.
fn error_kind(error: &Error) -> &'static str {
    match error {
        Error::InvalidPairingCode => "invalid-pairing-code",
        Error::CommissioningCancelled(_) => "cancelled",
        Error::CommissioningFailed { .. } => "failed",
        Error::AttestationRejected { .. } => "attestation-rejected",
        Error::NodeUnreachable(_) => "unreachable",
        Error::InteractionRefused { .. } => "refused",
        _ => "error",
    }
}

/// Runs one command against the controller and returns the result part of its answer.
fn execute(controller: &dyn ControllerRunning, command: Command) -> Result<String, Error> {
    match command {
        Command::Fabric => {
            let fabric = block_on(controller.fabric())?;
            Ok(format!(
                "fabric={:016X} node={}",
                fabric.compressed_fabric_id, fabric.node_id
            ))
        }
        Command::Discover(window) => {
            let devices = block_on(controller.discover(CommissionableFilter::default(), window))?;
            let discriminators: Vec<String> = devices
                .iter()
                .map(|device| device.discriminator.to_string())
                .collect();
            Ok(format!(
                "count={} discriminators={}",
                devices.len(),
                discriminators.join(",")
            ))
        }
        Command::Commission { node, accept, code } => {
            let policy = if accept {
                AttestationPolicy::accepting([
                    AttestationFindingKind::UnknownRoot,
                    AttestationFindingKind::TestDeclarationSigner,
                ])
            } else {
                AttestationPolicy::strict()
            };
            let commissioned =
                block_on(controller.commission(PairingTarget::Code(code), node, policy))?;
            let id = |id: Option<u16>| id.map_or_else(|| String::from("none"), |id| id.to_string());
            Ok(format!(
                "vendor={} product={}",
                id(commissioned.vendor_id.map(VendorId::raw)),
                id(commissioned.product_id.map(ProductId::raw))
            ))
        }
        Command::Cancel(node) => {
            block_on(controller.cancel_commissioning(node)).map(|()| String::new())
        }
        Command::Decommission(node) => {
            block_on(controller.decommission(node)).map(|()| String::new())
        }
        Command::Forget(node) => block_on(controller.forget(node)).map(|()| String::new()),
        Command::Subscribe {
            node,
            path,
            max_interval,
        } => {
            let request = SubscribeRequest {
                attributes: vec![path.into()],
                events: Vec::new(),
                min_interval: Duration::ZERO,
                max_interval,
                event_min: None,
                keep_subscriptions: true,
            };
            let id = block_on(controller.subscribe(node, request))?;
            Ok(format!("subscription={id}"))
        }
        Command::Unsubscribe(id) => block_on(controller.unsubscribe(id)).map(|()| String::new()),
        Command::Update {
            node,
            version,
            path,
        } => {
            let end = match FileImage::open(&path) {
                Ok(image) => {
                    block_on(controller.update(node, UpdateRequest::new(version, Arc::new(image))))?
                }
                // A file that cannot be opened is an image that cannot be read.
                Err(error) => UpdateEnd::ImageRefused(ImageFault::Unreadable {
                    reason: error.to_string(),
                }),
            };
            Ok(format!("end={} {end:?}", end.name()))
        }
        Command::CancelUpdate(node) => {
            block_on(controller.cancel_update(node)).map(|()| String::new())
        }
        Command::Read(node, path) => {
            let reports = block_on(controller.read(node, vec![path.into()]))?;
            let report = reports
                .iter()
                .find(|report| report.path == path)
                .ok_or_else(|| Error::Engine(String::from("the device reported nothing")))?;
            Ok(match &report.outcome {
                AttributeOutcome::Value { value, .. } => format!("value={value:?}"),
                AttributeOutcome::Status(status) => format!("status=0x{:02X}", status.code),
            })
        }
        Command::Write(node, path, value) => {
            let results = block_on(controller.write(
                node,
                vec![AttributeWrite {
                    path,
                    value,
                    data_version: None,
                }],
                None,
            ))?;
            let status = results
                .first()
                .ok_or_else(|| Error::Engine(String::from("the device reported nothing")))?
                .status;
            Ok(format!("status=0x{:02X}", status.code))
        }
        Command::Invoke {
            node,
            command,
            timed,
            fields,
        } => Ok(
            match block_on(controller.invoke(node, command, fields, timed))? {
                InvokeResult::Status(status) => format!("status=0x{:02X}", status.code),
                InvokeResult::Response { command, fields } => {
                    format!("response={command} fields={fields:?}")
                }
            },
        ),
        // Handled by the caller: it ends the process.
        Command::Quit => Ok(String::new()),
    }
}

fn answer(tag: &str, outcome: Result<String, (&str, String)>) {
    match outcome {
        Ok(result) if result.is_empty() => println!("{tag} ok"),
        Ok(result) => println!("{tag} ok {result}"),
        Err((kind, reason)) => println!("{tag} err {kind} {reason}"),
    }
}

fn main() {
    env_logger::init_from_env(
        env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
    );
    let options = match parse_options(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("controller_probe: {message}");
            std::process::exit(2);
        }
    };
    if let Err(message) = run(&options) {
        eprintln!("controller_probe: {message}");
        std::process::exit(1);
    }
}

fn run(options: &Options) -> Result<(), String> {
    let identity = NodeIdentity {
        vendor_id: VendorId::new(0xFFF1),
        product_id: ProductId::new(0x8001),
        vendor_name: "matter-rs".into(),
        product_name: "Controller probe".into(),
        node_label: "Controller probe".into(),
        serial_number: None,
        product: Default::default(),
        software_version: 1,
        software_version_string: env!("CARGO_PKG_VERSION").into(),
        unique_id: "controller-probe".into(),
        setup: Secret::new(options.passcode).into(),
        discriminator: options.discriminator,
    };
    let network = NetworkConfig {
        interface: options.interface.clone(),
        ipv4: true,
        ipv6: true,
        port: options.port,
    };
    let storage: Arc<dyn Storage> = Arc::new(
        DirectoryStorage::open(&options.state_dir).map_err(|e| format!("state directory: {e}"))?,
    );
    let engine = RsMatterEngine::new();
    let node = block_on(engine.start(
        identity,
        network,
        Attestation::Test,
        NodeRole::Bridge {
            aggregator: AGGREGATOR,
        },
        storage,
    ))
    .map_err(|e| format!("start: {e}"))?;
    // The probe bridges nothing.
    block_on(node.endpoints_ready()).map_err(|e| format!("endpoints ready: {e}"))?;
    let controller = engine.controller().ok_or("the engine has no controller")?;
    let controller = block_on(controller.start_controller(
        ControllerIdentity {
            fabric_id: options.fabric_id,
            node_id: NodeId::new(options.node_id),
            vendor_id: VendorId::new(0xFFF1),
            fabric_label: String::from("probe"),
        },
        AttestationTrust {
            built_in_roots: false,
            additional_roots: match &options.paa_dir {
                Some(dir) => attestation_roots(dir)?,
                None => Vec::new(),
            },
        },
    ))
    .map_err(|e| format!("controller: {e}"))?;
    let controller: Arc<dyn ControllerRunning> = Arc::from(controller);
    let fabric = block_on(controller.fabric()).map_err(|e| format!("fabric: {e}"))?;
    println!(
        "controller_probe: ready fabric={:016X} node={} port={}",
        fabric.compressed_fabric_id,
        fabric.node_id,
        engine.local_port().unwrap_or(0)
    );

    let events = {
        let controller = Arc::clone(&controller);
        thread::spawn(move || {
            loop {
                match block_on(controller.next_event()) {
                    Ok(ControllerEvent::Stopped(reason)) => {
                        println!("event Stopped({reason:?})");
                        return;
                    }
                    Ok(event) => println!("event {event:?}"),
                    Err(_) => return,
                }
            }
        })
    };

    // End of file on standard input does not stop the probe, so that it can run detached.
    let mut quit = false;
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let (Some(tag), rest) = word(&line) else {
            continue;
        };
        let tag = String::from(tag);
        match parse_command(rest) {
            Err(reason) => answer(&tag, Err(("usage", reason))),
            Ok(Command::Quit) => {
                let stopped = block_on(controller.stop())
                    .and_then(|()| block_on(node.stop()))
                    .map(|()| String::new())
                    .map_err(|error| (error_kind(&error), error.to_string()));
                answer(&tag, stopped);
                quit = true;
                break;
            }
            Ok(command) => {
                let controller = Arc::clone(&controller);
                thread::spawn(move || {
                    let outcome = execute(&*controller, command)
                        .map_err(|error| (error_kind(&error), error.to_string()));
                    answer(&tag, outcome);
                });
            }
        }
    }
    if !quit {
        // Detached: run until killed.
        loop {
            thread::park();
        }
    }
    let _ = events.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use matter_rs_engine::{
        AttributeId, ClusterId, CommandId, CommandPath, ConcreteAttributePath, EndpointId, Error,
        NodeId, Secret, SubscriptionId, Value,
    };

    use super::{Command, error_kind, parse_command, parse_options, parse_value, word};

    fn args(words: &[&str]) -> impl Iterator<Item = String> {
        words
            .iter()
            .map(|word| String::from(*word))
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn options_have_defaults_and_take_hex() {
        let options = parse_options(args(&[])).unwrap();
        assert_eq!((options.port, options.discriminator), (5560, 3860));
        let options = parse_options(args(&[
            "--port",
            "5570",
            "--node-id",
            "0x1B669",
            "--interface",
            "eth0",
        ]))
        .unwrap();
        assert_eq!(options.port, 5570);
        assert_eq!(options.node_id, 0x1_B669);
        assert_eq!(options.interface.as_deref(), Some("eth0"));
        assert_eq!(options.paa_dir, None);
        let options = parse_options(args(&["--paa-dir", "/etc/paa"])).unwrap();
        assert_eq!(options.paa_dir, Some(std::path::PathBuf::from("/etc/paa")));
        assert!(parse_options(args(&["--port"])).is_err());
        assert!(parse_options(args(&["--port", "70000"])).is_err());
        assert!(parse_options(args(&["--verbose", "1"])).is_err());
    }

    #[test]
    fn words_keep_the_rest_of_the_line() {
        assert_eq!(word("  a  b c "), (Some("a"), "b c "));
        assert_eq!(word("a"), (Some("a"), ""));
        assert_eq!(word("   "), (None, ""));
    }

    #[test]
    fn commands_parse() {
        assert_eq!(parse_command("fabric"), Ok(Command::Fabric));
        assert_eq!(
            parse_command("discover 3"),
            Ok(Command::Discover(Duration::from_secs(3)))
        );
        assert_eq!(
            parse_command("commission 0x11 accept 3497-011-2332"),
            Ok(Command::Commission {
                node: NodeId::new(0x11),
                accept: true,
                code: Secret::new(String::from("3497-011-2332")),
            })
        );
        assert_eq!(
            parse_command("cancel 17"),
            Ok(Command::Cancel(NodeId::new(17)))
        );
        let on_off =
            ConcreteAttributePath::new(EndpointId::new(1), ClusterId::new(6), AttributeId::new(0));
        assert_eq!(
            parse_command("read 17 1 0x0006 0"),
            Ok(Command::Read(NodeId::new(17), on_off))
        );
        assert_eq!(
            parse_command("write 17 0 0x28 5 str:two words"),
            Ok(Command::Write(
                NodeId::new(17),
                ConcreteAttributePath::new(
                    EndpointId::new(0),
                    ClusterId::new(0x28),
                    AttributeId::new(5),
                ),
                Value::Utf8(String::from("two words")),
            ))
        );
        assert_eq!(
            parse_command("invoke 17 1 6 2"),
            Ok(Command::Invoke {
                node: NodeId::new(17),
                command: CommandPath::new(EndpointId::new(1), ClusterId::new(6), CommandId::new(2)),
                timed: None,
                fields: Value::Null,
            })
        );
        assert_eq!(
            parse_command("invoke 17 1 6 2 timed=500 u8:3"),
            Ok(Command::Invoke {
                node: NodeId::new(17),
                command: CommandPath::new(EndpointId::new(1), ClusterId::new(6), CommandId::new(2)),
                timed: Some(Duration::from_millis(500)),
                fields: Value::U8(3),
            })
        );
        assert_eq!(
            parse_command("subscribe 17 1 0x0006 0 30"),
            Ok(Command::Subscribe {
                node: NodeId::new(17),
                path: on_off,
                max_interval: Duration::from_secs(30),
            })
        );
        assert_eq!(
            parse_command("unsubscribe 4"),
            Ok(Command::Unsubscribe(SubscriptionId::new(4)))
        );
        assert_eq!(
            parse_command("update 17 2 /tmp/an image.ota"),
            Ok(Command::Update {
                node: NodeId::new(17),
                version: 2,
                path: PathBuf::from("/tmp/an image.ota"),
            })
        );
        assert_eq!(
            parse_command("cancel-update 0x11"),
            Ok(Command::CancelUpdate(NodeId::new(17)))
        );
        assert_eq!(parse_command("quit"), Ok(Command::Quit));
    }

    #[test]
    fn broken_lines_are_refused_without_a_panic() {
        for line in [
            "",
            "dance",
            "discover",
            "discover soon",
            "commission",
            "commission 17",
            "commission 17 maybe 1234",
            "commission 17 accept",
            "commission x accept 1234",
            "cancel",
            "read 17 1 6",
            "read 17 1 6 x",
            "read 17 70000 6 0",
            "write 17 1 6 0",
            "write 17 1 6 0 maybe",
            "write 17 1 6 0 u8:300",
            "invoke 17 1 6",
            "invoke 17 1 6 2 timed=soon",
            "invoke 17 1 6 2 what:ever",
            "subscribe 17 1 6 0",
            "subscribe 17 1 6 0 soon",
            "subscribe 17 1 6",
            "unsubscribe",
            "unsubscribe one",
            "update",
            "update 17",
            "update 17 2",
            "update 17 two /tmp/image.ota",
            "update 17 0x100000000 /tmp/image.ota",
            "cancel-update",
        ] {
            assert!(parse_command(line).is_err(), "{line:?}");
        }
    }

    #[test]
    fn values_parse() {
        assert_eq!(parse_value("null"), Ok(Value::Null));
        assert_eq!(parse_value("true"), Ok(Value::Bool(true)));
        assert_eq!(parse_value("u16:0x12C"), Ok(Value::U16(300)));
        assert_eq!(parse_value("i8:-3"), Ok(Value::I8(-3)));
        assert_eq!(parse_value("str:"), Ok(Value::Utf8(String::new())));
        assert!(parse_value("i8:200").is_err());
        assert!(parse_value("7").is_err());
    }

    #[test]
    fn a_command_does_not_show_its_pairing_code() {
        let command = parse_command("commission 17 strict 3497-011-2332").unwrap();
        assert!(!format!("{command:?}").contains("3497"));
    }

    #[test]
    fn errors_have_kinds() {
        assert_eq!(
            error_kind(&Error::InvalidPairingCode),
            "invalid-pairing-code"
        );
        assert_eq!(
            error_kind(&Error::CommissioningCancelled(NodeId::new(1))),
            "cancelled"
        );
        assert_eq!(
            error_kind(&Error::NodeUnreachable(NodeId::new(1))),
            "unreachable"
        );
        assert_eq!(error_kind(&Error::NotRunning), "error");
    }
}
