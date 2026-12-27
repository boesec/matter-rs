//! Feeds arbitrary text to the settings of the Thread radio. Settings that pass their check
//! must become the five arguments of the border router agent, and no value of them may be
//! read by the agent as an option or as more than one argument.
//!
//! Run with `cargo fuzz run agent_arguments` from `crates/thread-radio` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;
use matter_rs_thread_radio::RadioSettings;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let mut fields = text.split('\n');
    let mut next = || String::from(fields.next().unwrap_or_default());
    let device = next();
    let interface = next();
    let backbone = next();
    let speed = next();
    let settings = RadioSettings {
        device,
        baudrate: speed.trim().parse().unwrap_or(460_800),
        flow_control: speed.ends_with(' '),
        interface,
        backbone: (!backbone.is_empty()).then(|| backbone.clone()),
        forwarding: true,
    };
    let checked = settings.validate();
    let arguments = settings.agent_arguments(if backbone.is_empty() { "eth0" } else { &backbone });
    let Ok(arguments) = arguments else { return };
    // Arguments are only made of settings that pass their check.
    assert!(checked.is_ok(), "{settings:?}");
    let [interface_option, interface, backbone_option, backbone, url] = &arguments[..] else {
        panic!("not five arguments: {arguments:?}");
    };
    assert_eq!((interface_option.as_str(), backbone_option.as_str()), ("-I", "-B"));
    for value in [interface, backbone, url] {
        assert!(!value.starts_with('-'), "{arguments:?}");
        assert!(
            !value.chars().any(|c| c.is_whitespace() || c.is_control()),
            "{arguments:?}"
        );
    }
    // The device is the path of the URL and nothing of it is read as a parameter.
    assert!(url.starts_with("spinel+hdlc+uart:///dev/"), "{url}");
    assert_eq!(url.matches('?').count(), 1, "{url}");
    assert!(url.matches('&').count() <= 1, "{url}");
});
