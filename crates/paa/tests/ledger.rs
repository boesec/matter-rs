//! The trust store against a local HTTP server that stands in for the ledger.
//!
//! The certificates are stand-ins too: the inspector of these tests takes `[0xAA, n, ...]` as
//! the attestation authority with the key identifier `[n; 20]` and refuses everything else, as
//! the engine's inspector refuses what is no self-signed authority.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use matter_rs_engine::controller::AttestationTrust;
use matter_rs_paa::{Error, Inspector, KeyId, Ledger, Settings, TrustStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// The stand-in for an attestation authority with key identifier `[n; 20]`.
fn root(n: u8) -> Vec<u8> {
    vec![0xAA, n, 0x01, 0x02]
}

/// Something that is a certificate to PEM but no attestation authority.
fn other(n: u8) -> Vec<u8> {
    vec![0x30, n, 0x00]
}

fn inspector() -> Inspector {
    Arc::new(|der: &[u8]| -> Result<KeyId, String> {
        match der {
            [0xAA, n, ..] => Ok([*n; 20]),
            _ => Err(String::from("not a self-signed attestation authority")),
        }
    })
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn pem(der: &[u8]) -> String {
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        base64(der)
    )
}

/// A fresh directory for one test.
fn scratch(name: &str) -> PathBuf {
    // Every test starts here, so the log collector is in place before anything is logged.
    let _ = logs();
    let dir = std::env::temp_dir().join(format!("matter-rs-paa-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The log lines of this test binary; tests look for lines that name their own ledger.
fn logs() -> &'static Mutex<Vec<String>> {
    struct Collector;
    static LINES: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    impl log::Log for Collector {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, record: &log::Record<'_>) {
            if record.target().starts_with("matter_rs_paa") {
                LINES
                    .get_or_init(Mutex::default)
                    .lock()
                    .unwrap()
                    .push(format!("{} {}", record.level(), record.args()));
            }
        }
        fn flush(&self) {}
    }
    static INSTALL: OnceLock<()> = OnceLock::new();
    INSTALL.get_or_init(|| {
        log::set_logger(&Collector).unwrap();
        log::set_max_level(log::LevelFilter::Trace);
    });
    LINES.get_or_init(Mutex::default)
}

fn logged(needle: &str) -> bool {
    logs()
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains(needle))
}

/// What the fake ledger answers, by request path.
type Routes = Arc<Mutex<HashMap<String, (u16, String)>>>;

/// A local HTTP/1.1 server with fixed answers.
struct FakeLedger {
    url: String,
    routes: Routes,
    hits: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl FakeLedger {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let routes: Routes = Arc::default();
        let hits: Arc<Mutex<Vec<String>>> = Arc::default();
        let (task_routes, task_hits) = (routes.clone(), hits.clone());
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (routes, hits) = (task_routes.clone(), task_hits.clone());
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&buffer[..n]),
                        }
                    }
                    let request = String::from_utf8_lossy(&request);
                    let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
                    hits.lock().unwrap().push(path.clone());
                    let (status, body) = routes
                        .lock()
                        .unwrap()
                        .get(&path)
                        .cloned()
                        .unwrap_or((404, String::from("{}")));
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self {
            url,
            routes,
            hits,
            task,
        }
    }

    fn ledger(&self, name: &str) -> Ledger {
        Ledger::at(name, &self.url)
    }

    fn answer(&self, path: &str, status: u16, body: &str) {
        self.routes
            .lock()
            .unwrap()
            .insert(path.to_owned(), (status, body.to_owned()));
    }

    /// Lists the entries `(subject, key id, certificates)` as approved roots and serves each.
    fn approve(&self, entries: &[(&str, &str, Vec<Vec<u8>>)]) {
        self.routes.lock().unwrap().clear();
        let list: Vec<String> = entries
            .iter()
            .map(|(subject, key, _)| {
                format!(r#"{{"subject": "{subject}", "subjectKeyId": "{key}"}}"#)
            })
            .collect();
        self.answer(
            "/dcl/pki/root-certificates",
            200,
            &format!(
                r#"{{"approvedRootCertificates": {{"certs": [{}], "schemaVersion": 0}}}}"#,
                list.join(",")
            ),
        );
        for (subject, key, certificates) in entries {
            let certs: Vec<String> = certificates
                .iter()
                .map(|der| {
                    format!(
                        r#"{{"pemCert": {}, "subjectAsText": "CN=fixture", "isRoot": true}}"#,
                        serde_json_string(&pem(der))
                    )
                })
                .collect();
            self.answer(
                &certificate_path(subject, key),
                200,
                &format!(
                    r#"{{"approvedCertificates": {{"subject": "{subject}", "certs": [{}]}}}}"#,
                    certs.join(",")
                ),
            );
        }
    }

    fn hits(&self) -> Vec<String> {
        self.hits.lock().unwrap().clone()
    }

    /// Stops the server; later requests are refused.
    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// The path of one certificate entry as the client must ask for it.
fn certificate_path(subject: &str, key: &str) -> String {
    let encode = |text: &str| -> String {
        text.bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() {
                    char::from(b).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect()
    };
    format!("/dcl/pki/certificates/{}/{}", encode(subject), encode(key))
}

fn serde_json_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\n', "\\n"))
}

fn store(dir: &Path, trust_dir: Option<PathBuf>, ledgers: Vec<Ledger>) -> TrustStore {
    TrustStore::new(
        Settings {
            trust_dir,
            cache_dir: dir.join("cache"),
            ledgers,
        },
        inspector(),
    )
}

fn roots(trust: &AttestationTrust) -> Vec<Vec<u8>> {
    assert!(!trust.built_in_roots, "nothing is embedded in the build");
    let mut roots = trust.additional_roots.clone();
    roots.sort();
    roots
}

/// The ledger's own root for Certification Declarations, as the ledger lists it.
const DECLARATION_AUTHORITY: (&str, &str) = (
    "MFIxDDAKBgNVBAoMA0NTQTEsMCoGA1UEAwwjTWF0dGVyIENlcnRpZmljYXRpb24gYW5kIFRlc3RpbmcgQ0ExFDASBgorBgEEAYKifAIBDARDNUEw",
    "97:E4:69:D0:C5:04:14:C2:6F:C7:01:F7:7E:94:77:39:09:8D:F6:A5",
);

#[tokio::test]
async fn approved_roots_are_taken_others_skipped_and_the_cache_is_written() {
    let dir = scratch("takes");
    let fake = FakeLedger::start().await;
    fake.approve(&[
        ("QS9i+w==", "01:01", vec![root(1)]),
        ("Qg==", "02:02", vec![other(2)]),
        ("Qw==", "03:03", vec![root(3), root(1)]),
        (
            DECLARATION_AUTHORITY.0,
            DECLARATION_AUTHORITY.1,
            vec![root(9)],
        ),
    ]);
    let store = store(&dir, None, vec![fake.ledger("takes")]);

    assert_eq!(roots(&store.load()), Vec::<Vec<u8>>::new());
    store.refresh().await.unwrap();

    assert_eq!(roots(&store.load()), [root(1), root(3)]);
    let mut cached: Vec<String> = std::fs::read_dir(dir.join("cache").join("takes"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    cached.sort();
    assert_eq!(
        cached,
        [
            format!("{}.der", "01".repeat(20)),
            format!("{}.der", "03".repeat(20))
        ]
    );
    assert!(
        logged(
            "WARN attestation roots: ledger takes entry 02:02 is skipped: not a self-signed attestation authority"
        ),
        "{:?}",
        logs().lock().unwrap()
    );
    assert!(
        !fake.hits().contains(&certificate_path(
            DECLARATION_AUTHORITY.0,
            DECLARATION_AUTHORITY.1
        )),
        "the declaration authority is not a device root and is not fetched"
    );
    fake.stop().await;
}

#[tokio::test]
async fn a_start_without_the_ledger_uses_the_cache() {
    let dir = scratch("offline");
    let fake = FakeLedger::start().await;
    fake.approve(&[("QQ==", "01", vec![root(1)]), ("Qg==", "02", vec![root(2)])]);
    let ledger = fake.ledger("offline");
    store(&dir, None, vec![ledger.clone()])
        .refresh()
        .await
        .unwrap();
    fake.stop().await;

    // A second start: a new store over the same directories, and nobody answers.
    let second = store(&dir, None, vec![ledger]);
    assert_eq!(roots(&second.load()), [root(1), root(2)]);
    let error = second.refresh().await.unwrap_err();
    assert!(matches!(error, Error::Fetch { .. }), "{error}");
    assert_eq!(roots(&second.load()), [root(1), root(2)]);
    assert!(logged("WARN attestation roots: ledger offline: "));
}

#[tokio::test]
async fn the_test_ledger_is_asked_and_read_only_when_switched_on() {
    let dir = scratch("testnet");
    let main = FakeLedger::start().await;
    let test = FakeLedger::start().await;
    main.approve(&[("QQ==", "01", vec![root(1)])]);
    test.approve(&[("Qg==", "02", vec![root(2)])]);
    // An earlier run with the test ledger left its cache behind.
    let both = store(&dir, None, vec![main.ledger("main"), test.ledger("test")]);
    both.refresh().await.unwrap();
    assert_eq!(roots(&both.load()), [root(1), root(2)]);
    let asked_before = test.hits().len();
    assert!(dir.join("cache").join("test").is_dir());

    let main_only = store(&dir, None, vec![main.ledger("main")]);
    main_only.refresh().await.unwrap();
    assert_eq!(roots(&main_only.load()), [root(1)]);
    assert_eq!(
        test.hits().len(),
        asked_before,
        "the test ledger is not asked"
    );

    // The two switches of the configuration map to exactly these ledgers.
    let names = |ledgers: Vec<Ledger>| -> Vec<String> {
        ledgers.iter().map(|l| l.name().to_owned()).collect()
    };
    assert_eq!(names(Settings::ledgers(false, false)), [""; 0]);
    assert_eq!(names(Settings::ledgers(false, true)), [""; 0]);
    assert_eq!(names(Settings::ledgers(true, false)), ["mainnet"]);
    assert_eq!(names(Settings::ledgers(true, true)), ["mainnet", "testnet"]);
    assert_eq!(
        Ledger::mainnet(),
        Ledger::at("mainnet", "https://on.dcl.csa-iot.org/")
    );
    assert_eq!(
        Ledger::testnet(),
        Ledger::at("testnet", "https://on.test-net.dcl.csa-iot.org")
    );
    main.stop().await;
    test.stop().await;
}

#[tokio::test]
async fn a_failing_fetch_keeps_the_old_cache() {
    let dir = scratch("keeps");
    let fake = FakeLedger::start().await;
    fake.approve(&[("QQ==", "01", vec![root(1)]), ("Qg==", "02", vec![root(2)])]);
    let store = store(&dir, None, vec![fake.ledger("keeps")]);
    store.refresh().await.unwrap();
    let before = [root(1), root(2)];
    assert_eq!(roots(&store.load()), before);

    // The list fails.
    fake.answer("/dcl/pki/root-certificates", 500, "{}");
    assert!(matches!(store.refresh().await, Err(Error::Fetch { .. })));
    assert_eq!(roots(&store.load()), before);

    // The list is not JSON.
    fake.answer(
        "/dcl/pki/root-certificates",
        200,
        "<html>maintenance</html>",
    );
    assert!(matches!(store.refresh().await, Err(Error::Fetch { .. })));
    assert_eq!(roots(&store.load()), before);

    // The list is fine, one certificate on it cannot be fetched: a part is not a refresh.
    fake.approve(&[("QQ==", "01", vec![root(1)]), ("Qw==", "03", vec![root(3)])]);
    fake.answer(&certificate_path("Qw==", "03"), 503, "{}");
    assert!(matches!(store.refresh().await, Err(Error::Fetch { .. })));
    assert_eq!(roots(&store.load()), before);

    // The ledger names nothing usable.
    fake.approve(&[("Qg==", "02", vec![other(2)])]);
    let error = store.refresh().await.unwrap_err();
    assert!(matches!(error, Error::Empty { listed: 1, .. }), "{error}");
    assert_eq!(roots(&store.load()), before);

    // And a good answer replaces the cache as a whole.
    fake.approve(&[("Qw==", "03", vec![root(3)])]);
    store.refresh().await.unwrap();
    assert_eq!(roots(&store.load()), [root(3)]);
    fake.stop().await;
}

#[tokio::test]
async fn one_failing_ledger_does_not_stop_the_other() {
    let dir = scratch("isolation");
    let good = FakeLedger::start().await;
    let bad = FakeLedger::start().await;
    good.approve(&[("QQ==", "01", vec![root(1)])]);
    bad.answer("/dcl/pki/root-certificates", 500, "{}");
    let store = store(&dir, None, vec![bad.ledger("bad"), good.ledger("good")]);
    assert!(store.refresh().await.is_err());
    assert_eq!(roots(&store.load()), [root(1)]);
    good.stop().await;
    bad.stop().await;
}

#[tokio::test]
async fn the_configured_directory_is_read_and_wins_over_the_cache() {
    let dir = scratch("directory");
    let trust = dir.join("trust");
    std::fs::create_dir_all(trust.join("sub.der")).unwrap();
    std::fs::write(trust.join("a.der"), root(1)).unwrap();
    std::fs::write(
        trust.join("b.PEM"),
        pem(&root(2)) + "junk\n" + &pem(&root(3)),
    )
    .unwrap();
    std::fs::write(trust.join("c.der"), other(4)).unwrap();
    std::fs::write(trust.join("d.pem"), "no certificate here").unwrap();
    std::fs::write(trust.join("e.txt"), root(5)).unwrap();
    // The same authority as in a.der, in other bytes.
    let mut twin = root(1);
    twin.push(0xFF);
    std::fs::write(trust.join("f.der"), &twin).unwrap();

    let fake = FakeLedger::start().await;
    let mut ledger_twin = root(3);
    ledger_twin.push(0xEE);
    fake.approve(&[
        ("QQ==", "03", vec![ledger_twin]),
        ("Qg==", "06", vec![root(6)]),
    ]);
    let store = store(&dir, Some(trust.clone()), vec![fake.ledger("directory")]);

    assert_eq!(
        store.load().additional_roots,
        [root(1), root(2), root(3)],
        "in the order of the file names, each authority once"
    );
    store.refresh().await.unwrap();
    assert_eq!(
        store.load().additional_roots,
        [root(1), root(2), root(3), root(6)],
        "the directory's certificate stays, the cache adds what is new"
    );
    assert!(logged(
        "c.der is skipped: not a self-signed attestation authority"
    ));
    assert!(logged("d.pem is skipped: no certificate in it"));
    assert!(logged("sub.der is skipped: not a regular file"));

    // A directory that does not exist is a warning, not an error.
    let missing = self::store(&dir, Some(dir.join("nowhere")), Vec::new());
    assert_eq!(roots(&missing.load()), Vec::<Vec<u8>>::new());
    assert!(logged("nowhere cannot be read"));
    fake.stop().await;
}

#[tokio::test]
async fn run_publishes_at_start_and_after_every_refresh() {
    let dir = scratch("run");
    let fake = FakeLedger::start().await;
    fake.approve(&[("QQ==", "01", vec![root(1)])]);
    let store = Arc::new(store(&dir, None, vec![fake.ledger("run")]));
    let (sender, mut published) = tokio::sync::mpsc::unbounded_channel();
    let runner = {
        let store = store.clone();
        tokio::spawn(async move {
            store
                .run(Duration::from_millis(20), move |trust| {
                    let _ = sender.send(trust);
                })
                .await;
        })
    };
    let mut next = async |want: Vec<Vec<u8>>| {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let trust = published.recv().await.expect("run never ends");
                if roots(&trust) == want {
                    return;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the trust {want:?} was never published"));
    };

    // Nothing on disk at the start, then the first refresh, then a later one sees a change,
    // and a failing ledger leaves the roots published.
    next(Vec::new()).await;
    next(vec![root(1)]).await;
    fake.approve(&[("QQ==", "01", vec![root(1)]), ("Qg==", "02", vec![root(2)])]);
    next(vec![root(1), root(2)]).await;
    fake.answer("/dcl/pki/root-certificates", 500, "{}");
    let failures = fake.hits().len();
    while fake.hits().len() < failures + 2 {
        next(vec![root(1), root(2)]).await;
    }
    runner.abort();
    fake.stop().await;

    // Without a ledger there is one publication and the task ends.
    let offline = self::store(&dir, None, Vec::new());
    let mut count = 0;
    offline.run(Duration::from_secs(3600), |_| count += 1).await;
    assert_eq!(count, 1);
}
