//! Feeds arbitrary lines to the parser of the process adapter protocol: what a program
//! started by the service could write to its standard output.
//!
//! No line may panic. A line that is refused is refused with a text that is bounded and
//! holds no control character, and the `error` message built from it is one line of JSON. A
//! line that is taken is acted on as the adapter does: a device is put on a bridge on the
//! fake engine, values and events are given to it, so that nothing a program can say makes
//! the bridge panic either.
//!
//! Run with `cargo fuzz run process_line` from `crates/adapter-process` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use std::cell::RefCell;
use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use matter_rs_adapter_process::protocol::{
    self, MAX_HEALTH_CHARS, MAX_REFUSAL_CHARS, ProgramHealth, ProgramMessage,
};
use matter_rs_bridge::{Bridge, DeviceKey, DeviceOptions};
use matter_rs_engine::testing::FakeEngine;
use matter_rs_engine::{
    Attestation, MemoryStorage, NetworkConfig, NodeIdentity, ProductId, Secret, VendorId,
};
use tokio::runtime::Runtime;

fn identity() -> NodeIdentity {
    NodeIdentity {
        vendor_id: VendorId::new(0xFFF1),
        product_id: ProductId::new(0x8001),
        vendor_name: "matter-rs".into(),
        product_name: "Bridge".into(),
        node_label: "Bridge".into(),
        serial_number: None,
        product: Default::default(),
        software_version: 1,
        software_version_string: "0.1.0".into(),
        unique_id: "bridge-1".into(),
        setup: Secret::new(20_202_021).into(),
        discriminator: 3840,
    }
}

/// How many inputs one bridge takes. The fake engine remembers everything it was told, so a
/// bridge that lived for the whole run would grow without end.
const INPUTS_PER_BRIDGE: u32 = 2000;

/// A bridge on the fake engine and the runtime it is driven on.
struct Node {
    runtime: Runtime,
    bridge: Bridge,
    inputs: u32,
}

impl Node {
    fn start() -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime");
        let bridge = runtime
            .block_on(Bridge::start(
                Box::new(FakeEngine::new()),
                identity(),
                NetworkConfig::default(),
                Attestation::Test,
                Arc::new(MemoryStorage::new()),
            ))
            .expect("the bridge starts on the fake engine");
        Self {
            runtime,
            bridge,
            inputs: 0,
        }
    }
}

thread_local! {
    /// The bridge of this run; every input leaves it as it found it.
    static NODE: RefCell<Option<Node>> = const { RefCell::new(None) };
}

fn printable(text: &str, max: usize) {
    assert!(text.chars().count() <= max, "{text:?}");
    assert!(!text.chars().any(char::is_control), "{text:?}");
}

fuzz_target!(|data: &[u8]| {
    // The input is a few lines: a device first, as a rule, and messages about it.
    NODE.with_borrow_mut(|node| {
        if node
            .as_ref()
            .is_none_or(|node| node.inputs >= INPUTS_PER_BRIDGE)
        {
            if let Some(old) = node.take() {
                let _ = old.runtime.block_on(old.bridge.stop());
            }
            *node = Some(Node::start());
        }
        let node = node.as_mut().expect("a node was just started");
        node.inputs += 1;
        lines(&node.runtime, &node.bridge, data);
    });
});

/// Takes the lines of one input.
fn lines(runtime: &Runtime, bridge: &Bridge, data: &[u8]) {
    let mut added: Vec<DeviceKey> = Vec::new();
    for line in data.split(|byte| *byte == b'\n').take(8) {
        match protocol::parse(line) {
            Err(refusal) => {
                printable(refusal.message(), MAX_REFUSAL_CHARS);
                let error = protocol::error(&refusal);
                assert!(!error.contains('\n'));
                let parsed: serde_json::Value =
                    serde_json::from_str(&error).expect("an `error` message is JSON");
                assert_eq!(parsed["message"], refusal.message());
            }
            Ok(ProgramMessage::Health(ProgramHealth::Degraded(reason))) => {
                printable(&reason, MAX_HEALTH_CHARS);
            }
            Ok(ProgramMessage::Device(announcement)) => {
                let key = announcement.spec.key.clone();
                let options = DeviceOptions::new().with_confirm_commands(announcement.confirm);
                runtime.block_on(async {
                    if bridge.device(&key).is_some() {
                        let _ = bridge.remove_device(&key).await;
                    }
                    if bridge
                        .add_device_with(announcement.spec, announcement.initial, options)
                        .await
                        .is_ok()
                    {
                        added.push(key);
                    }
                });
            }
            Ok(ProgramMessage::Values { key, part, values }) => {
                if let Some(handle) = bridge.device(&key) {
                    runtime.block_on(async {
                        for (attribute, value) in values {
                            let _ = handle.set(part, attribute, value).await;
                        }
                        let _ = handle.awaited();
                    });
                }
            }
            Ok(ProgramMessage::Event { key, part, event }) => {
                if let Some(handle) = bridge.device(&key) {
                    let _ = runtime.block_on(handle.emit(part, event));
                }
            }
            Ok(ProgramMessage::Reachable { key, reachable }) => {
                if let Some(handle) = bridge.device(&key) {
                    let _ = runtime.block_on(handle.set_reachable(reachable));
                }
            }
            Ok(_) => {}
        }
    }
    runtime.block_on(async {
        for key in added {
            let _ = bridge.forget_device(&key).await;
        }
    });
}
