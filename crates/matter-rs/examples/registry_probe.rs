//! The controller's node registry driven line by line, against real devices.
//!
//! This is a probe of the interop harness (`tests/interop/`): it starts a node of the engine
//! with the controller on it, loads the registry of commissioned nodes from its state
//! directory and takes orders on standard input. The harness commissions real devices with
//! it, reads what the registry knows about them, restarts it on the same state directory and
//! removes devices again. The registry keeps every node subscribed through the controller's
//! subscription manager, so the probe also shows that a subscription survives a device that
//! restarts or falls silent. It is a test tool and no product: it has no configuration.
//!
//! # Usage
//!
//! ```text
//! registry_probe [--state-dir DIR] [--interface NAME] [--port N] [--discriminator N]
//!                [--passcode N] [--fabric-id N] [--node-id N] [--max-interval SECONDS]
//! ```
//!
//! The node is a bridge without bridged devices; port, discriminator and passcode are its own
//! as a commissionable device. Fabric id and node id are the controller's. `--max-interval`
//! is the longest time without a report the registry asks its devices for (the registry's
//! default, five minutes, when it is not given). The state directory keeps the controller's fabric and the registry, so a
//! second start on the same directory is the same controller with the same nodes. The line
//! `registry_probe: ready ...` marks the registry as loaded; it is printed before any device
//! was contacted.
//!
//! The probe trusts no attestation root: devices are commissioned with `accept`, which lets
//! test devices through.
//!
//! # Line protocol on standard input
//!
//! One command per line, each with a tag of the caller's choice as its first word. Every
//! command is answered with one line on standard output that starts with the same tag:
//! `<tag> ok [<result>]` or `<tag> err <kind> <reason>`. Commands that talk to a device run
//! at the same time as everything else; the tag tells the answers apart.
//!
//! | Command | Effect and result |
//! |---|---|
//! | `fabric` | `fabric=<compressed fabric id, hex> node=<node id>` |
//! | `commission accept\|strict <code>` | Commissions the device with the manual pairing code or QR text under a node id the registry hands out, and adds it to the registry. Result: `node=<id> vendor=<id> product=<id>` |
//! | `nodes` | `count=<n> nodes=<id>:<state>:<freshness>,...` |
//! | `node <node>` | `state=<state> freshness=<freshness> handle=<subscription handle> endpoints=<e>,<e>... attributes=<count> watermark=<event number> label=<label>` |
//! | `endpoint <node> <endpoint>` | `types=<device type>,... parts=<e>,... clusters=<cluster>,...` |
//! | `get <node> <endpoint> <cluster> <attribute>` | What the registry holds, without asking the device: `value=<value> freshness=<freshness> version=<data version>` |
//! | `label <node> [<text>]` | Sets or clears the label of the node |
//! | `read <node> <endpoint> <cluster> <attribute>` | Asks the device: `value=<value>` or `status=<code>` |
//! | `invoke <node> <endpoint> <cluster> <command>` | Asks the device: `status=<code>` or `response=<command>` |
//! | `remove <node>` | Removes the node. Answered when it is gone: `fabric=removed`, or `fabric=may-remain reason=<error>` when the device could not be told |
//! | `problems` | The records that could not be read at the start: `count=<n> records=<node>:<record>,...` |
//! | `flush` | Writes what is unsaved |
//! | `quit` | Ends every removal in flight (answered `fabric=may-remain` when its device had not answered), writes what is unsaved, stops the controller and the node; the process exits |
//!
//! Ids are decimal or `0x` hex. A state is `subscribing`, `subscribed`, `unreachable`,
//! `over-capacity`, `removing` or `stopped`; a freshness is `current` or `last-known`. A list
//! without members and a value that is not there are `none`. Results show values in Rust's
//! debug form (`Bool(true)`). The kinds of errors are `invalid-pairing-code`, `cancelled`,
//! `failed`, `attestation-rejected`, `unreachable`, `refused`, `unknown-node`, `absent`,
//! `usage` and `error`.
//!
//! # Events
//!
//! Every event of the registry is printed as a line `event <kind> ...`, with paths and
//! without values:
//!
//! ```text
//! event state node=<id> state=<state>
//! event structure node=<id> added=<e>,... removed=<e>,... changed=<e>,...
//! event values node=<id> paths=<endpoint>/<cluster>/<attribute>,...
//! event events node=<id> events=<endpoint>/<cluster>/<event>#<number>,...
//! event removed node=<id> fabric=removed|may-remain
//! event storage-failed node=<id> error=<error>
//! event engine <the engine's event>
//! ```
//!
//! The pairing code is a secret: the probe reads it and hands it to the engine, and prints it
//! nowhere. The log goes to standard error.

use std::collections::BTreeMap;
use std::io::BufRead as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::Duration;

use matter_rs_controller::subscription::Timer;
use matter_rs_controller::{
    FabricRemoval, Freshness, NodeView, Registry, RegistryConfig, RegistryEvent,
};
use matter_rs_engine::{
    Attestation, AttestationFindingKind, AttestationPolicy, AttestationTrust, AttributeId,
    AttributeOutcome, BoxFuture, ClusterId, CommandId, CommandPath, ConcreteAttributePath,
    ControllerEvent, ControllerIdentity, ControllerRunning, DirectoryStorage, EndpointId, Engine,
    Error, EventOutcome, InvokeResult, NetworkConfig, NodeId, NodeIdentity, NodeRole,
    PairingTarget, ProductId, Secret, Storage, Value, VendorId,
};
use matter_rs_engine_rsmatter::RsMatterEngine;
use tokio::sync::mpsc;

const AGGREGATOR: EndpointId = EndpointId::new(1);

#[derive(Debug)]
struct Options {
    state_dir: PathBuf,
    interface: Option<String>,
    port: u16,
    discriminator: u16,
    passcode: u32,
    fabric_id: u64,
    node_id: u64,
    max_interval: Duration,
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
        state_dir: std::env::temp_dir().join("matter-rs-registry-probe"),
        interface: None,
        port: 5560,
        discriminator: 3860,
        passcode: 20_202_021,
        fabric_id: 0xC0,
        node_id: 0xC1,
        max_interval: RegistryConfig::default().max_interval,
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
            "--max-interval" => {
                let seconds: u64 = parse_number(&value, "--max-interval")?;
                if seconds == 0 {
                    return Err(String::from("--max-interval is at least one second"));
                }
                options.max_interval = Duration::from_secs(seconds);
            }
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
    Commission { accept: bool, code: Secret<String> },
    Nodes,
    Node(NodeId),
    Endpoint(NodeId, EndpointId),
    Get(NodeId, ConcreteAttributePath),
    Label(NodeId, Option<String>),
    Read(NodeId, ConcreteAttributePath),
    Invoke(NodeId, CommandPath),
    Remove(NodeId),
    Problems,
    Flush,
    Quit,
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

/// A node, an endpoint, a cluster and the id of an attribute or command in it.
fn parse_path(text: &str) -> Result<(NodeId, EndpointId, ClusterId, u32), String> {
    let (node, rest) = word(text);
    let node = parse_node(node)?;
    let (endpoint, rest) = word(rest);
    let (cluster, rest) = word(rest);
    let (item, _) = word(rest);
    Ok((
        node,
        EndpointId::new(parse_number(
            endpoint.ok_or("the endpoint is missing")?,
            "the endpoint",
        )?),
        ClusterId::new(parse_number(
            cluster.ok_or("the cluster is missing")?,
            "the cluster",
        )?),
        parse_number(item.ok_or("the attribute or command is missing")?, "the id")?,
    ))
}

/// Parses the part of a line after its tag.
fn parse_command(text: &str) -> Result<Command, String> {
    let (verb, rest) = word(text);
    let attribute = |rest| {
        parse_path(rest).map(|(node, endpoint, cluster, attribute)| {
            (
                node,
                ConcreteAttributePath::new(endpoint, cluster, AttributeId::new(attribute)),
            )
        })
    };
    match verb.ok_or("the command is missing")? {
        "fabric" => Ok(Command::Fabric),
        "commission" => {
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
                accept,
                code: Secret::new(String::from(code.trim_end())),
            })
        }
        "nodes" => Ok(Command::Nodes),
        "node" => Ok(Command::Node(parse_node(word(rest).0)?)),
        "endpoint" => {
            let (node, rest) = word(rest);
            let endpoint = word(rest).0.ok_or("the endpoint is missing")?;
            Ok(Command::Endpoint(
                parse_node(node)?,
                EndpointId::new(parse_number(endpoint, "the endpoint")?),
            ))
        }
        "get" => attribute(rest).map(|(node, path)| Command::Get(node, path)),
        "label" => {
            let (node, label) = word(rest);
            let label = label.trim_end();
            Ok(Command::Label(
                parse_node(node)?,
                (!label.is_empty()).then(|| String::from(label)),
            ))
        }
        "read" => attribute(rest).map(|(node, path)| Command::Read(node, path)),
        "invoke" => parse_path(rest).map(|(node, endpoint, cluster, command)| {
            Command::Invoke(
                node,
                CommandPath::new(endpoint, cluster, CommandId::new(command)),
            )
        }),
        "remove" => Ok(Command::Remove(parse_node(word(rest).0)?)),
        "problems" => Ok(Command::Problems),
        "flush" => Ok(Command::Flush),
        "quit" => Ok(Command::Quit),
        other => Err(format!("unknown command {other}")),
    }
}

/// The kind of an engine error as the protocol names it.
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

/// The kind of a registry error as the protocol names it.
fn registry_error_kind(error: &matter_rs_controller::Error) -> &'static str {
    match error {
        matter_rs_controller::Error::UnknownNode(_) => "unknown-node",
        matter_rs_controller::Error::Engine(error) => error_kind(error),
        _ => "error",
    }
}

/// The answer to a command: its result, or the kind of the error and its reason.
type Outcome = Result<String, (&'static str, String)>;

fn engine_outcome(result: Result<String, Error>) -> Outcome {
    result.map_err(|error| (error_kind(&error), error.to_string()))
}

fn registry_outcome(result: Result<String, matter_rs_controller::Error>) -> Outcome {
    result.map_err(|error| (registry_error_kind(&error), error.to_string()))
}

fn answer(tag: &str, outcome: Outcome) {
    match outcome {
        Ok(result) if result.is_empty() => println!("{tag} ok"),
        Ok(result) => println!("{tag} ok {result}"),
        Err((kind, reason)) => println!("{tag} err {kind} {reason}"),
    }
}

/// The members of a list separated by commas; `none` for a list without members.
fn list<T: ToString>(items: impl IntoIterator<Item = T>) -> String {
    let items: Vec<String> = items.into_iter().map(|item| item.to_string()).collect();
    if items.is_empty() {
        String::from("none")
    } else {
        items.join(",")
    }
}

const fn freshness_name(freshness: Freshness) -> &'static str {
    match freshness {
        Freshness::Current => "current",
        Freshness::LastKnown => "last-known",
    }
}

fn optional<T: ToString>(value: Option<T>) -> String {
    value.map_or_else(|| String::from("none"), |value| value.to_string())
}

/// The line for the command `node`.
fn describe_node(view: &NodeView<'_>, handle: Option<u64>) -> String {
    format!(
        "state={} freshness={} handle={} endpoints={} attributes={} watermark={} label={}",
        view.state(),
        freshness_name(view.freshness()),
        optional(handle),
        list(view.structure().endpoints.keys()),
        view.attribute_count(),
        optional(view.event_watermark()),
        view.label().unwrap_or("none"),
    )
}

/// The line for the command `endpoint`; `None` when the node has no such endpoint.
fn describe_endpoint(view: &NodeView<'_>, endpoint: EndpointId) -> Option<String> {
    let endpoint = view.structure().endpoints.get(&endpoint)?;
    Some(format!(
        "types={} parts={} clusters={}",
        list(endpoint.device_types.iter().map(|kind| kind.id)),
        list(&endpoint.parts),
        list(endpoint.clusters.keys()),
    ))
}

/// The line for an event of the registry. It names paths and never a value.
fn describe_event(event: &RegistryEvent) -> String {
    match event {
        RegistryEvent::StateChanged { node, state } => {
            format!("state node={} state={state}", node.raw())
        }
        RegistryEvent::StructureChanged {
            node,
            added,
            removed,
            changed,
        } => format!(
            "structure node={} added={} removed={} changed={}",
            node.raw(),
            list(added),
            list(removed),
            list(changed)
        ),
        RegistryEvent::ValuesChanged { node, paths } => format!(
            "values node={} paths={}",
            node.raw(),
            list(
                paths
                    .iter()
                    .map(|path| format!("{}/{}/{}", path.endpoint, path.cluster, path.attribute))
            )
        ),
        RegistryEvent::Events { node, events } => format!(
            "events node={} events={}",
            node.raw(),
            list(events.iter().map(|report| {
                let number = match &report.outcome {
                    EventOutcome::Event(record) => record.number.to_string(),
                    EventOutcome::Status(status) => format!("status-0x{:02X}", status.code),
                };
                format!(
                    "{}/{}/{}#{number}",
                    report.path.endpoint, report.path.cluster, report.path.event
                )
            }))
        ),
        RegistryEvent::Removed { node, fabric } => format!(
            "removed node={} fabric={}",
            node.raw(),
            match fabric {
                FabricRemoval::Removed => "removed",
                FabricRemoval::MayRemain { .. } => "may-remain",
            }
        ),
        RegistryEvent::StorageFailed { node, error } => format!(
            "storage-failed node={} error={error}",
            optional(node.map(NodeId::raw))
        ),
        // A report the engine made for an attempt that failed carries values.
        RegistryEvent::Engine(ControllerEvent::Report {
            subscription, node, ..
        }) => format!("engine Report {{ subscription: {subscription:?}, node: {node:?} }}"),
        RegistryEvent::Engine(event) => format!("engine {event:?}"),
        other => format!("other {other:?}"),
    }
}

/// The registry's clock on tokio: the time since the probe started.
struct TokioTimer {
    start: tokio::time::Instant,
}

impl Timer for TokioTimer {
    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    fn sleep_until(&self, moment: Duration) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep_until(self.start + moment))
    }
}

/// What wakes the probe besides the registry.
enum Input {
    /// A line of standard input: its tag and what it asks for.
    Line(String, Result<Command, String>),
    /// A commissioning has ended; on success the device is to be added as `node`.
    Commissioned {
        tag: String,
        node: NodeId,
        result: Result<String, Error>,
    },
}

fn main() {
    env_logger::init_from_env(
        env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
    );
    let options = match parse_options(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("registry_probe: {message}");
            std::process::exit(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("registry_probe: runtime: {error}");
            std::process::exit(1);
        }
    };
    match runtime.block_on(run(&options)) {
        Ok(true) => {}
        Ok(false) => {
            // Standard input ended without `quit`: run detached until killed.
            loop {
                thread::park();
            }
        }
        Err(message) => {
            eprintln!("registry_probe: {message}");
            std::process::exit(1);
        }
    }
}

/// Runs the probe; `true` when it was asked to quit.
async fn run(options: &Options) -> Result<bool, String> {
    let identity = NodeIdentity {
        vendor_id: VendorId::new(0xFFF1),
        product_id: ProductId::new(0x8001),
        vendor_name: "matter-rs".into(),
        product_name: "Registry probe".into(),
        node_label: "Registry probe".into(),
        serial_number: None,
        product: Default::default(),
        software_version: 1,
        software_version_string: env!("CARGO_PKG_VERSION").into(),
        unique_id: "registry-probe".into(),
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
    let node = engine
        .start(
            identity,
            network,
            Attestation::Test,
            NodeRole::Bridge {
                aggregator: AGGREGATOR,
            },
            Arc::clone(&storage),
        )
        .await
        .map_err(|e| format!("start: {e}"))?;
    // The probe bridges nothing.
    node.endpoints_ready()
        .await
        .map_err(|e| format!("endpoints ready: {e}"))?;
    let own = NodeId::new(options.node_id);
    let controller = engine
        .controller()
        .ok_or("the engine has no controller")?
        .start_controller(
            ControllerIdentity {
                fabric_id: options.fabric_id,
                node_id: own,
                vendor_id: VendorId::new(0xFFF1),
                fabric_label: String::from("probe"),
            },
            AttestationTrust {
                built_in_roots: false,
                additional_roots: Vec::new(),
            },
        )
        .await
        .map_err(|e| format!("controller: {e}"))?;
    let controller: Arc<dyn ControllerRunning> = Arc::from(controller);
    let fabric = controller
        .fabric()
        .await
        .map_err(|e| format!("fabric: {e}"))?;

    let timer = TokioTimer {
        start: tokio::time::Instant::now(),
    };
    // The resubscription schedule needs spread, not secrecy; without entropy it has none.
    let random = || getrandom::u32().unwrap_or(0);
    let config = RegistryConfig {
        max_interval: options.max_interval,
        ..RegistryConfig::default()
    };
    let mut registry = Registry::load(&*controller, &timer, random, storage, own, config)
        .map_err(|e| format!("registry: {e}"))?;
    println!(
        "registry_probe: ready fabric={:016X} node={} port={} nodes={} problems={}",
        fabric.compressed_fabric_id,
        fabric.node_id,
        engine.local_port().unwrap_or(0),
        registry.nodes().count(),
        registry.load_problems().len()
    );

    let (inputs, mut received) = mpsc::unbounded_channel();
    {
        let inputs = inputs.clone();
        thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                let (Some(tag), rest) = word(&line) else {
                    continue;
                };
                if inputs
                    .send(Input::Line(String::from(tag), parse_command(rest)))
                    .is_err()
                {
                    break;
                }
            }
        });
    }

    // The tags of the removals that wait for their end.
    let mut removals: BTreeMap<NodeId, Vec<String>> = BTreeMap::new();
    loop {
        enum Woke {
            Registry(Result<RegistryEvent, matter_rs_controller::Error>),
            Input(Option<Input>),
        }
        let woke = tokio::select! {
            event = registry.next() => Woke::Registry(event),
            input = received.recv() => Woke::Input(input),
        };
        match woke {
            Woke::Registry(Ok(event)) => report(event, &mut removals),
            Woke::Registry(Err(error)) => return Err(format!("the registry ended: {error}")),
            // The sender lives in this function, so the channel does not close.
            Woke::Input(None) => return Ok(false),
            Woke::Input(Some(Input::Commissioned { tag, node, result })) => {
                let outcome = match result {
                    Ok(result) => registry_outcome(
                        registry
                            .add(node, None)
                            .map(|()| format!("node={} {result}", node.raw())),
                    ),
                    Err(error) => engine_outcome(Err(error)),
                };
                answer(&tag, outcome);
            }
            Woke::Input(Some(Input::Line(tag, Err(reason)))) => {
                answer(&tag, Err(("usage", reason)));
            }
            Woke::Input(Some(Input::Line(tag, Ok(command)))) => match command {
                Command::Quit => {
                    // A removal does not outlive the registry: its node is deleted now.
                    registry.finish_removals();
                    let mut context = Context::from_waker(Waker::noop());
                    while !removals.is_empty()
                        && let Poll::Ready(Ok(event)) = registry.poll_next(&mut context)
                    {
                        report(event, &mut removals);
                    }
                    let flushed = registry.flush();
                    drop(registry);
                    let stopped = match controller.stop().await {
                        Ok(()) => node.stop().await,
                        Err(error) => Err(error),
                    };
                    let outcome = match (flushed, stopped) {
                        (Err(error), _) => registry_outcome(Err(error)),
                        (Ok(()), stopped) => engine_outcome(stopped.map(|()| String::new())),
                    };
                    answer(&tag, outcome);
                    return Ok(true);
                }
                Command::Fabric => answer(
                    &tag,
                    engine_outcome(controller.fabric().await.map(|fabric| {
                        format!(
                            "fabric={:016X} node={}",
                            fabric.compressed_fabric_id, fabric.node_id
                        )
                    })),
                ),
                Command::Commission { accept, code } => match registry.allocate_node_id() {
                    Err(error) => answer(&tag, registry_outcome(Err(error))),
                    Ok(node) => {
                        let controller = Arc::clone(&controller);
                        let inputs = inputs.clone();
                        tokio::spawn(async move {
                            let result = commission(&*controller, node, accept, code).await;
                            let _ = inputs.send(Input::Commissioned { tag, node, result });
                        });
                    }
                },
                Command::Nodes => {
                    let nodes: Vec<String> = registry
                        .nodes()
                        .map(|view| {
                            format!(
                                "{}:{}:{}",
                                view.id().raw(),
                                view.state(),
                                freshness_name(view.freshness())
                            )
                        })
                        .collect();
                    answer(
                        &tag,
                        Ok(format!("count={} nodes={}", nodes.len(), list(nodes))),
                    );
                }
                Command::Node(node) => {
                    let handle = registry.subscription(node).map(|handle| handle.raw());
                    let outcome = registry
                        .node(node)
                        .map(|view| describe_node(&view, handle))
                        .ok_or_else(|| unknown_node(node));
                    answer(&tag, outcome);
                }
                Command::Endpoint(node, endpoint) => {
                    let outcome = match registry.node(node) {
                        None => Err(unknown_node(node)),
                        Some(view) => describe_endpoint(&view, endpoint).ok_or_else(|| {
                            (
                                "absent",
                                format!("node {} has no endpoint {endpoint}", node.raw()),
                            )
                        }),
                    };
                    answer(&tag, outcome);
                }
                Command::Get(node, path) => {
                    let outcome = match registry.node(node) {
                        None => Err(unknown_node(node)),
                        Some(view) => view
                            .attribute(&path)
                            .map(|attribute| {
                                format!(
                                    "value={:?} freshness={} version={}",
                                    attribute.value,
                                    freshness_name(attribute.freshness),
                                    optional(attribute.data_version)
                                )
                            })
                            .ok_or_else(|| {
                                (
                                    "absent",
                                    String::from("the registry has no value for the attribute"),
                                )
                            }),
                    };
                    answer(&tag, outcome);
                }
                Command::Label(node, label) => answer(
                    &tag,
                    registry_outcome(registry.set_label(node, label).map(|()| String::new())),
                ),
                Command::Remove(node) => match registry.remove(node) {
                    Ok(()) => removals.entry(node).or_default().push(tag),
                    Err(error) => answer(&tag, registry_outcome(Err(error))),
                },
                Command::Problems => {
                    let problems = registry.load_problems();
                    answer(
                        &tag,
                        Ok(format!(
                            "count={} records={}",
                            problems.len(),
                            list(problems.iter().map(|problem| format!(
                                "{}:{:?}",
                                problem.node.raw(),
                                problem.record
                            )))
                        )),
                    );
                }
                Command::Flush => answer(
                    &tag,
                    registry_outcome(registry.flush().map(|()| String::new())),
                ),
                Command::Read(node, path) => {
                    let controller = Arc::clone(&controller);
                    tokio::spawn(async move {
                        answer(&tag, engine_outcome(read(&*controller, node, path).await));
                    });
                }
                Command::Invoke(node, command) => {
                    let controller = Arc::clone(&controller);
                    tokio::spawn(async move {
                        let result = controller
                            .invoke(node, command, Value::Null, None)
                            .await
                            .map(|result| match result {
                                InvokeResult::Status(status) => {
                                    format!("status=0x{:02X}", status.code)
                                }
                                InvokeResult::Response { command, .. } => {
                                    format!("response={command}")
                                }
                            });
                        answer(&tag, engine_outcome(result));
                    });
                }
            },
        }
    }
}

/// Prints an event of the registry and answers the removals it ends.
fn report(event: RegistryEvent, removals: &mut BTreeMap<NodeId, Vec<String>>) {
    println!("event {}", describe_event(&event));
    if let RegistryEvent::Removed { node, fabric } = event {
        let result = match fabric {
            FabricRemoval::Removed => String::from("fabric=removed"),
            FabricRemoval::MayRemain { reason } => {
                format!("fabric=may-remain reason={reason}")
            }
        };
        for tag in removals.remove(&node).unwrap_or_default() {
            answer(&tag, Ok(result.clone()));
        }
    }
}

fn unknown_node(node: NodeId) -> (&'static str, String) {
    (
        "unknown-node",
        format!("the registry has no node {}", node.raw()),
    )
}

async fn commission(
    controller: &dyn ControllerRunning,
    node: NodeId,
    accept: bool,
    code: Secret<String>,
) -> Result<String, Error> {
    let policy = if accept {
        AttestationPolicy::accepting([
            AttestationFindingKind::UnknownRoot,
            AttestationFindingKind::TestDeclarationSigner,
        ])
    } else {
        AttestationPolicy::strict()
    };
    let commissioned = controller
        .commission(PairingTarget::Code(code), node, policy)
        .await?;
    Ok(format!(
        "vendor={} product={}",
        optional(commissioned.vendor_id.map(VendorId::raw)),
        optional(commissioned.product_id.map(ProductId::raw))
    ))
}

async fn read(
    controller: &dyn ControllerRunning,
    node: NodeId,
    path: ConcreteAttributePath,
) -> Result<String, Error> {
    let reports = controller.read(node, vec![path.into()]).await?;
    let report = reports
        .iter()
        .find(|report| report.path == path)
        .ok_or_else(|| Error::Engine(String::from("the device reported nothing")))?;
    Ok(match &report.outcome {
        AttributeOutcome::Value { value, .. } => format!("value={value:?}"),
        AttributeOutcome::Status(status) => format!("status=0x{:02X}", status.code),
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use matter_rs_controller::{FabricRemoval, NodeState, RegistryEvent};
    use matter_rs_engine::{
        AttributeId, AttributeOutcome, AttributeReport, ClusterId, CommandId, CommandPath,
        ConcreteAttributePath, ControllerEvent, EndpointId, Error, NodeId, Secret, SubscriptionId,
        Value,
    };

    use super::{
        Command, describe_event, error_kind, list, parse_command, parse_options,
        registry_error_kind, word,
    };

    fn args(words: &[&str]) -> impl Iterator<Item = String> {
        words
            .iter()
            .map(|word| String::from(*word))
            .collect::<Vec<_>>()
            .into_iter()
    }

    fn on_off() -> ConcreteAttributePath {
        ConcreteAttributePath::new(EndpointId::new(1), ClusterId::new(6), AttributeId::new(0))
    }

    #[test]
    fn options_have_defaults_and_take_hex() {
        let options = parse_options(args(&[])).unwrap();
        assert_eq!((options.port, options.discriminator), (5560, 3860));
        assert_eq!(options.max_interval, Duration::from_secs(300));
        let options = parse_options(args(&[
            "--port",
            "5570",
            "--node-id",
            "0x1B669",
            "--interface",
            "eth0",
            "--max-interval",
            "5",
        ]))
        .unwrap();
        assert_eq!(options.port, 5570);
        assert_eq!(options.node_id, 0x1_B669);
        assert_eq!(options.interface.as_deref(), Some("eth0"));
        assert_eq!(options.max_interval, Duration::from_secs(5));
        assert!(parse_options(args(&["--port"])).is_err());
        assert!(parse_options(args(&["--port", "70000"])).is_err());
        assert!(parse_options(args(&["--max-interval", "0"])).is_err());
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
            parse_command("commission accept 3497-011-2332"),
            Ok(Command::Commission {
                accept: true,
                code: Secret::new(String::from("3497-011-2332")),
            })
        );
        assert_eq!(parse_command("nodes"), Ok(Command::Nodes));
        assert_eq!(
            parse_command("node 0x11"),
            Ok(Command::Node(NodeId::new(17)))
        );
        assert_eq!(
            parse_command("endpoint 17 2"),
            Ok(Command::Endpoint(NodeId::new(17), EndpointId::new(2)))
        );
        assert_eq!(
            parse_command("get 17 1 0x0006 0"),
            Ok(Command::Get(NodeId::new(17), on_off()))
        );
        assert_eq!(
            parse_command("read 17 1 6 0"),
            Ok(Command::Read(NodeId::new(17), on_off()))
        );
        assert_eq!(
            parse_command("label 17 the hall light "),
            Ok(Command::Label(
                NodeId::new(17),
                Some(String::from("the hall light"))
            ))
        );
        assert_eq!(
            parse_command("label 17"),
            Ok(Command::Label(NodeId::new(17), None))
        );
        assert_eq!(
            parse_command("invoke 17 1 6 2"),
            Ok(Command::Invoke(
                NodeId::new(17),
                CommandPath::new(EndpointId::new(1), ClusterId::new(6), CommandId::new(2)),
            ))
        );
        assert_eq!(
            parse_command("remove 17"),
            Ok(Command::Remove(NodeId::new(17)))
        );
        assert_eq!(parse_command("problems"), Ok(Command::Problems));
        assert_eq!(parse_command("flush"), Ok(Command::Flush));
        assert_eq!(parse_command("quit"), Ok(Command::Quit));
    }

    #[test]
    fn broken_lines_are_refused_without_a_panic() {
        for line in [
            "",
            "dance",
            "commission",
            "commission maybe 1234",
            "commission accept",
            "node",
            "node x",
            "endpoint 17",
            "endpoint 17 70000",
            "get 17 1 6",
            "get 17 1 6 x",
            "read 17 70000 6 0",
            "label",
            "invoke 17 1 6",
            "remove",
            "remove soon",
        ] {
            assert!(parse_command(line).is_err(), "{line:?}");
        }
    }

    #[test]
    fn a_command_does_not_show_its_pairing_code() {
        let command = parse_command("commission strict 3497-011-2332").unwrap();
        assert!(!format!("{command:?}").contains("3497"));
    }

    #[test]
    fn errors_have_kinds() {
        assert_eq!(
            error_kind(&Error::InvalidPairingCode),
            "invalid-pairing-code"
        );
        assert_eq!(
            error_kind(&Error::NodeUnreachable(NodeId::new(1))),
            "unreachable"
        );
        assert_eq!(error_kind(&Error::NotRunning), "error");
        assert_eq!(
            registry_error_kind(&matter_rs_controller::Error::UnknownNode(NodeId::new(1))),
            "unknown-node"
        );
        assert_eq!(
            registry_error_kind(&matter_rs_controller::Error::Engine(
                Error::NodeUnreachable(NodeId::new(1))
            )),
            "unreachable"
        );
    }

    #[test]
    fn lists_name_their_members_or_none() {
        assert_eq!(list([1, 2, 3]), "1,2,3");
        assert_eq!(list(Vec::<u8>::new()), "none");
    }

    #[test]
    fn events_are_lines_with_paths() {
        let node = NodeId::new(17);
        assert_eq!(
            describe_event(&RegistryEvent::StateChanged {
                node,
                state: NodeState::Subscribed
            }),
            "state node=17 state=subscribed"
        );
        assert_eq!(
            describe_event(&RegistryEvent::StructureChanged {
                node,
                added: vec![EndpointId::new(3), EndpointId::new(4)],
                removed: Vec::new(),
                changed: vec![EndpointId::new(0)],
            }),
            "structure node=17 added=3,4 removed=none changed=0"
        );
        assert_eq!(
            describe_event(&RegistryEvent::ValuesChanged {
                node,
                paths: vec![on_off()],
            }),
            "values node=17 paths=1/0x0006/0x0000"
        );
        assert_eq!(
            describe_event(&RegistryEvent::Removed {
                node,
                fabric: FabricRemoval::MayRemain {
                    reason: Error::NodeUnreachable(node)
                },
            }),
            "removed node=17 fabric=may-remain"
        );
    }

    #[test]
    fn a_report_the_engine_passes_on_is_printed_without_its_values() {
        let line = describe_event(&RegistryEvent::Engine(ControllerEvent::Report {
            subscription: SubscriptionId::new(4),
            node: NodeId::new(17),
            attributes: vec![AttributeReport {
                path: on_off(),
                outcome: AttributeOutcome::Value {
                    value: Value::Utf8(String::from("canary")),
                    data_version: 1,
                },
            }],
            events: Vec::new(),
        }));
        assert!(line.starts_with("engine Report"), "{line}");
        assert!(!line.contains("canary"), "{line}");
    }
}
