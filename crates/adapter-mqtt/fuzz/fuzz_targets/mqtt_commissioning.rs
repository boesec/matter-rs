//! Feeds arbitrary bytes to the reader of the bridge's own `set` item,
//! `<name>/set/commissioning/window_open`: the payload is a request to open the commissioning
//! window, a request to close it, or refused. None of it may panic, a window that is asked
//! for stays within the 180 to 900 seconds a basic window may last, a refusal has a message,
//! and the object form `{"val": ...}` reads like the plain payload.
//!
//! The same bytes are a message on the other `set` item of the instance, `<name>/set/update`,
//! and the texts of an update of the service, which come from whoever offers it: what is read
//! as a version is that number, and the status and the discovery message can be written.
//!
//! Run with `cargo fuzz run mqtt_commissioning` from `crates/adapter-mqtt` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;
use matter_rs_adapter_api::{EndedServiceUpdate, ServiceUpdate, SoftwareVersion};
use matter_rs_adapter_mqtt::commissioning::{WindowRequest, parse};
use matter_rs_adapter_mqtt::{payload, service_update};

fn check(bytes: &[u8]) -> Option<WindowRequest> {
    match parse(bytes) {
        Ok(request) => {
            if let WindowRequest::Open(duration) = request {
                assert!((180..=900).contains(&duration.seconds()));
                assert_eq!(duration.duration().as_secs(), u64::from(duration.seconds()));
            }
            Some(request)
        }
        Err(refused) => {
            assert!(!refused.to_string().is_empty());
            None
        }
    }
}

fn check_update(data: &[u8]) {
    let number = service_update::version_of(data);
    if let Ok(number) = number {
        assert_eq!(
            service_update::version_of(number.to_string().as_bytes()),
            Ok(number)
        );
    }
    let text = String::from_utf8_lossy(data).into_owned();
    let version = SoftwareVersion {
        number: number.unwrap_or(7),
        text: Some(text.clone()),
    };
    let update = ServiceUpdate {
        off: None,
        confirm: "local",
        installed: SoftwareVersion::default(),
        offered: Some(version.clone()),
        running: None,
        last: Some(EndedServiceUpdate {
            version: Some(version),
            end: String::from("failed"),
            reason: Some(text),
            ended: u64::MAX,
        }),
    };
    let status = service_update::json_of(&update);
    if let Some(failure) = status["failure"].as_str() {
        assert!(failure.chars().count() <= 255 && !failure.contains("://"));
    }
    for json_payloads in [true, false] {
        let document = service_update::document("matter", json_payloads, true, &update);
        assert!(serde_json::from_str::<serde_json::Value>(&document.to_string()).is_ok());
    }
}

fuzz_target!(|data: &[u8]| {
    check_update(data);
    let plain = check(data);

    // A scalar that is a request stays the same request inside the object form.
    if let Some(value) = payload::parse(data) {
        if !value.is_object() {
            let wrapped = payload::encode_val(value);
            assert_eq!(check(wrapped.as_bytes()), plain);
        }
    }
});
