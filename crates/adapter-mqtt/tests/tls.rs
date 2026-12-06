//! `mqtts://` in process: a TLS client against a broker that does not speak TLS fails the
//! handshake at every attempt, the adapter stays degraded with a TLS message naming the broker's
//! host, logs every attempt, and never logs the password. The full handshake with a right and a
//! wrong CA runs against Mosquitto in the interop harness.

#![cfg(all(feature = "tls", feature = "role-bridge"))]

mod support;

use std::path::Path;

use matter_rs_adapter_api::Health;
use support::{Harness, LogCapture, start_broker, two_devices};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_handshake_degrades_with_a_tls_message_and_no_password() {
    let capture = LogCapture::install();
    // rumqttd here speaks plain MQTT only, so the TLS client hello never gets an answer.
    let port = start_broker();
    let ca = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/ca-a.pem")
        .display()
        .to_string()
        .replace('\\', "/");
    let config: matter_rs_adapter_mqtt::Config = toml::from_str(&format!(
        "url = \"mqtts://localhost:{port}\"\ntls_ca = \"{ca}\"\nusername = \"bridge\"\n\
         password = \"tls-hunter2-secret\"\nname = \"tlstest\"\n\
         reconnect = {{ initial = 0.05, max = 0.1 }}\n"
    ))
    .expect("the section parses");
    let harness = Harness::start(config, two_devices()).await;
    harness
        .wait_for(
            || matches!(harness.health(), Health::Degraded(ref reason) if reason.contains("TLS")),
        )
        .await;
    let Health::Degraded(reason) = harness.health() else {
        panic!("not degraded: {}", harness.health());
    };
    assert!(
        reason.starts_with("TLS connection to broker localhost failed: "),
        "{reason}"
    );
    // Every attempt is logged at warning level, not only the first.
    harness
        .wait_for(|| {
            capture
                .lines()
                .iter()
                .filter(|line| {
                    line.starts_with("WARN")
                        && line.contains(&format!("connection to mqtts://localhost:{port} failed"))
                })
                .count()
                >= 3
        })
        .await;
    harness.shutdown().await;

    let lines = capture.lines();
    let failures = lines
        .iter()
        .filter(|line| {
            line.starts_with("WARN")
                && line.contains(&format!("connection to mqtts://localhost:{port} failed"))
        })
        .count();
    assert!(
        failures >= 3,
        "TLS failures are logged per attempt: {lines:#?}"
    );
    for line in &lines {
        assert!(!line.contains("hunter2"), "password in the log: {line}");
    }
}
