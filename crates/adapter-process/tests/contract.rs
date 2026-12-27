//! The contract, `doc/process-adapter.md`, says what the code does: it names every attribute,
//! feature and device kind a program can use, and its limits are those of the adapter. (That
//! the session it writes out runs as written is a test of `programs.rs`.)

#![cfg(feature = "role-bridge")]

use std::fs;
use std::path::Path;

use matter_rs_adapter_process::Limits;
use matter_rs_adapter_process::protocol::{
    MAX_HEALTH_CHARS, MAX_LINE_BYTES, MAX_REFUSAL_CHARS, PROTOCOL_VERSION, attribute_names,
    feature_names,
};
use matter_rs_bridge::{DeviceKind, MAX_PARTS};

fn contract() -> String {
    fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../doc/process-adapter.md"))
        .expect("read the contract")
        .replace("\r\n", "\n")
}

#[test]
fn the_contract_names_every_attribute_feature_and_kind() {
    let contract = contract();
    let kinds = DeviceKind::ALL.into_iter().map(DeviceKind::name);
    for name in attribute_names().chain(feature_names()).chain(kinds) {
        assert!(
            contract.contains(&format!("`{name}`")),
            "the contract does not name `{name}`"
        );
    }
}

#[test]
fn the_limits_of_the_contract_are_those_of_the_adapter() {
    let contract = contract();
    let limits = Limits::default();
    let table = contract
        .split("\n## 6. Limits\n")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("the contract has the section `6. Limits`");
    let row = |what: &str| -> &str {
        table
            .lines()
            .find(|line| line.starts_with(&format!("| {what} |")))
            .unwrap_or_else(|| panic!("the limits have no row `{what}`"))
    };
    // 65536 as the contract writes it: `65 536`.
    let spaced = |number: usize| {
        let digits = number.to_string();
        match digits.len() {
            0..=4 => digits,
            length => format!("{} {}", &digits[..length - 3], &digits[length - 3..]),
        }
    };
    for (what, bound) in [
        (
            "The first message of the program",
            format!("within {} s", limits.hello_timeout.as_secs()),
        ),
        (
            "A line on standard output",
            format!("{} bytes", spaced(limits.max_line_bytes)),
        ),
        (
            "Messages of the program",
            format!(
                "{} at once, then {} per second",
                limits.message_burst, limits.messages_per_second
            ),
        ),
        (
            "A line on standard error",
            format!("{} bytes logged", limits.max_log_line_bytes),
        ),
        (
            "Log lines the program causes (standard error, refused lines)",
            format!(
                "{} at once, then {} per minute",
                limits.log_burst, limits.log_lines_per_minute
            ),
        ),
        (
            "The answer to a `ping`",
            format!("within {} s", limits.ping_timeout.as_secs()),
        ),
        (
            "A line of the service waiting to be read",
            format!("{} s", limits.write_timeout.as_secs()),
        ),
        (
            "Lines of the service waiting to be written",
            limits.outbound_queue.to_string(),
        ),
        (
            "Commands waiting for their `result`",
            limits.max_pending_results.to_string(),
        ),
        (
            "The `result` of a command",
            format!(
                "within {} s",
                matter_rs_bridge::Options::default()
                    .response_timeout
                    .as_secs()
            ),
        ),
        (
            "The end after `stop`",
            format!("within {} s", limits.stop_timeout.as_secs()),
        ),
        (
            "The text of an `error` message",
            format!("{MAX_REFUSAL_CHARS} characters"),
        ),
        (
            "The text of a `health` message",
            format!("{MAX_HEALTH_CHARS} characters"),
        ),
        (
            "`args`, `env`",
            format!(
                "{} entries each, {} bytes per text",
                matter_rs_adapter_process::MAX_ARGS,
                spaced(matter_rs_adapter_process::MAX_TEXT_BYTES)
            ),
        ),
        ("Parts of a device", MAX_PARTS.to_string()),
    ] {
        let row = row(what);
        assert!(
            [" |", ","]
                .iter()
                .any(|end| row.contains(&format!("| {bound}{end}"))),
            "the row `{what}` does not say `{bound}`: {row}"
        );
    }
    assert_eq!(limits.max_line_bytes, MAX_LINE_BYTES);
    assert_eq!(
        matter_rs_adapter_process::MAX_ARGS,
        matter_rs_adapter_process::MAX_ENV
    );
    // The times the text repeats outside the table.
    assert!(contract.contains(&format!(
        "Sent every {} seconds",
        limits.ping_interval.as_secs()
    )));
    assert!(contract.contains(&format!("\"protocol\":{PROTOCOL_VERSION}}}")));
}
