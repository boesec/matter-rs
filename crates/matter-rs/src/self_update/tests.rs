//! The updates of the service itself on the fake engine: who is asked, whose confirmation
//! counts, what reaches the helper, and what is kept from whom.
//!
//! The clock of these tests is tokio's paused one: a wait of minutes takes no time. The
//! images are signed with a key that is made for the run and trusted by nothing else.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use matter_rs_adapter_api::{ServiceUpdate, ServiceUpdateHub, SoftwareVersion};
use matter_rs_config::{SelfUpdateConfig, UpdateConfirmation};
use matter_rs_engine::testing::update::TestImage;
use matter_rs_engine::testing::{FakeEngine, FakeProvider, FakeQuery};
use matter_rs_engine::{
    AppliedUpdate, ApplyAnswer, Attestation, BoxFuture, EndpointId, Engine, Error, Event,
    FabricIndex, FabricInfo, FetchEnd, ImageSink, MemoryStorage, NetworkConfig, NodeId,
    NodeIdentity, NodeRole, ProductId, ProviderAnswer, RequestorState, Running, Secret, SelfUpdate,
    StateReason, UpdateOffer, UpdateProvider, VendorId,
};
use matter_rs_update_image::sign::{SecretKey, describe, seal};
use matter_rs_update_image::{Architecture, Trust, TrustedKey, software_version_of};
use serde_json::{Value, json};

use super::files::{self, FabricIdentity, Pending, Spool};
use super::helper::{self, HelperStatus};
use super::{
    Node, Off, Refusal, RefusalKind, Request, SelfUpdates, Settings, Times, answer_trial, decide,
    outward,
};
use crate::update_turn::Turn;

/// A fresh directory for one test, removed when the value is dropped.
pub(crate) struct Scratch(PathBuf);

impl Scratch {
    pub(crate) fn new(name: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "matter-rs-self-update-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create the scratch directory");
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const VENDOR: u16 = 0xFFF1;
const PRODUCT: u16 = 0x8001;
/// What runs in these tests, and what is offered.
const RUNS: &str = "1.0.0";
const NEXT: &str = "1.1.0";
const LATER: &str = "1.2.0";
const NONCE: &str = "000102030405060708090a0b0c0d0e0f";

pub(crate) fn number(version: &str) -> u32 {
    software_version_of(version).expect("a release version")
}

/// Where a test holds the node back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// The provider never answers the question for an update.
    Ask,
    /// The transfer never begins.
    Fetch,
}

/// The fake node, as the service sees the real one; a test can hold a conversation back and
/// make a provider leave the confirmation to a node that said it asks nobody.
struct TestNode {
    running: Box<dyn Running>,
    hold: Mutex<Option<Hold>>,
    leaves_consent: AtomicBool,
}

impl TestNode {
    fn inner(&self) -> &dyn SelfUpdate {
        self.running
            .self_update()
            .expect("the fake node takes updates")
    }

    fn held(&self, at: Hold) -> bool {
        *self.hold.lock().unwrap_or_else(PoisonError::into_inner) == Some(at)
    }

    fn hold(&self, at: Option<Hold>) {
        *self.hold.lock().unwrap_or_else(PoisonError::into_inner) = at;
    }
}

impl SelfUpdate for TestNode {
    fn providers(&self) -> BoxFuture<'_, Result<Vec<UpdateProvider>, Error>> {
        self.inner().providers()
    }

    fn ask_provider(
        &self,
        provider: UpdateProvider,
        can_consent: bool,
    ) -> BoxFuture<'_, Result<ProviderAnswer, Error>> {
        Box::pin(async move {
            if self.held(Hold::Ask) {
                std::future::pending::<()>().await;
            }
            let answer = self.inner().ask_provider(provider, can_consent).await?;
            Ok(match answer {
                ProviderAnswer::Offered(offer) if self.leaves_consent.load(Ordering::Relaxed) => {
                    ProviderAnswer::Offered(UpdateOffer {
                        consent_needed: true,
                        ..offer
                    })
                }
                answer => answer,
            })
        })
    }

    fn fetch(
        &self,
        offer: UpdateOffer,
        sink: Box<dyn ImageSink>,
        max_size: u64,
    ) -> BoxFuture<'_, Result<FetchEnd, Error>> {
        Box::pin(async move {
            if self.held(Hold::Fetch) {
                std::future::pending::<()>().await;
            }
            self.inner().fetch(offer, sink, max_size).await
        })
    }

    fn ask_to_apply(&self, offer: UpdateOffer) -> BoxFuture<'_, Result<ApplyAnswer, Error>> {
        self.inner().ask_to_apply(offer)
    }

    fn report_state(
        &self,
        state: RequestorState,
        reason: StateReason,
        target_version: Option<u32>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.inner().report_state(state, reason, target_version)
    }

    fn notify_applied(&self, applied: AppliedUpdate) -> BoxFuture<'_, Result<(), Error>> {
        self.inner().notify_applied(applied)
    }
}

impl Node for TestNode {
    fn side(&self) -> &dyn SelfUpdate {
        self
    }

    fn next_signal(&self) -> BoxFuture<'_, Result<Event, Error>> {
        self.running.next_event()
    }

    fn fabrics(&self) -> BoxFuture<'_, Result<Vec<FabricInfo>, Error>> {
        self.running.fabrics()
    }
}

fn fabric(index: u8, fabric_id: u64) -> FabricInfo {
    FabricInfo {
        index: FabricIndex::new(index),
        vendor_id: VendorId::new(0x1349),
        fabric_id,
        node_id: 5,
        label: String::from("an ecosystem"),
    }
}

fn provider_on(index: u8) -> UpdateProvider {
    UpdateProvider {
        fabric: FabricIndex::new(index),
        node: NodeId::new(0x77),
        endpoint: EndpointId::new(0),
    }
}

/// The one provider of most tests: on fabric 1.
fn provider() -> UpdateProvider {
    provider_on(1)
}

fn unix_now() -> u64 {
    super::unix_seconds()
}

/// An update image as a release makes it: the package, its signed description, and the
/// header of a Matter image around both. `header` is the version the Matter header states.
fn image_of(
    key: &SecretKey,
    version: &str,
    header: u32,
    arch: Architecture,
    floor: u32,
) -> Vec<u8> {
    let package = package_of(version);
    image_around(key, version, header, arch, floor, &package, &package)
}

pub(crate) fn package_of(version: &str) -> Vec<u8> {
    format!("the package of {version}; ")
        .bytes()
        .cycle()
        .take(3000)
        .collect()
}

/// An image whose signed description is that of `described` and whose package is `sent`.
pub(crate) fn image_around(
    key: &SecretKey,
    version: &str,
    header: u32,
    arch: Architecture,
    floor: u32,
    described: &[u8],
    sent: &[u8],
) -> Vec<u8> {
    let manifest = describe(
        described,
        version,
        number(version),
        arch,
        floor,
        "2027-01-05T10:00:00Z",
    );
    let mut payload = seal(&manifest, &[key]).expect("an envelope");
    payload.extend_from_slice(sent);
    TestImage::new(VendorId::new(VENDOR), ProductId::new(PRODUCT), header)
        .with_payload(payload)
        .build()
}

/// Everything a test of the updates stands on.
struct Bench {
    /// Holds the directory of the test for as long as the test runs.
    _scratch: Scratch,
    fake: FakeEngine,
    node: Arc<TestNode>,
    key: SecretKey,
    settings: Settings,
    turn: Turn,
}

impl Bench {
    /// A node that runs `RUNS`, on one fabric, with a helper that is switched on.
    async fn new(name: &str, confirm: UpdateConfirmation) -> Self {
        Self::running(name, confirm, RUNS).await
    }

    async fn running(name: &str, confirm: UpdateConfirmation, runs: &str) -> Self {
        let scratch = Scratch::new(name);
        let fake = FakeEngine::new().taking_updates();
        let identity = NodeIdentity {
            vendor_id: VendorId::new(VENDOR),
            product_id: ProductId::new(PRODUCT),
            vendor_name: "matter-rs".into(),
            product_name: "Bridge".into(),
            node_label: "Bridge".into(),
            serial_number: None,
            product: Default::default(),
            software_version: number(runs),
            software_version_string: runs.into(),
            unique_id: "bridge-1".into(),
            setup: Secret::new(20_202_021).into(),
            discriminator: 3840,
        };
        let running = fake
            .start(
                identity,
                NetworkConfig::default(),
                Attestation::Test,
                NodeRole::Bridge {
                    aggregator: EndpointId::new(1),
                },
                Arc::new(MemoryStorage::new()),
            )
            .await
            .expect("the fake node starts");
        fake.add_fabric(fabric(1, 0xA1)).expect("a fabric");
        let key = SecretKey::generate().expect("a throw-away key");
        // The keys of a build are constants; those of a test live as long as the run.
        let keys: &'static [TrustedKey] = Box::leak(vec![key.public()].into_boxed_slice());
        let settings = Settings {
            confirm,
            check: true,
            max_image_size: 1024 * 1024,
            running: number(runs),
            version_text: String::from(runs),
            arch: Architecture::Amd64,
            trust: Trust::new(keys, &[]),
            spool: Spool::in_state_dir(scratch.path()),
            helper_status: scratch.path().join("status.json"),
            times: Times::default(),
            hub: None,
        };
        let bench = Self {
            _scratch: scratch,
            fake,
            node: Arc::new(TestNode {
                running,
                hold: Mutex::new(None),
                leaves_consent: AtomicBool::new(false),
            }),
            key,
            settings,
            turn: Turn::default(),
        };
        bench.helper_says(json!({}));
        bench
    }

    fn start(&self) -> SelfUpdates {
        SelfUpdates::start(
            Arc::clone(&self.node) as Arc<dyn Node>,
            self.settings.clone(),
            self.turn.clone(),
        )
    }

    fn spool(&self) -> &Spool {
        &self.settings.spool
    }

    /// Writes the status file of the helper: switched on and ready, and what `more` says.
    fn helper_says(&self, more: Value) {
        let mut status = json!({
            "format": 1, "enabled": true, "ready": true, "installed": self.settings.version_text,
            "keys": [], "failed": [],
        });
        for (name, value) in more.as_object().expect("an object") {
            status[name] = value.clone();
        }
        let path = &self.settings.helper_status;
        let new = path.with_extension("new");
        std::fs::write(&new, status.to_string()).expect("write the status");
        std::fs::rename(&new, path).expect("put the status in place");
    }

    /// The helper takes the image that was handed over, as it does: the file is gone from
    /// where the service put it, and the status names the attempt.
    fn helper_takes(&self, version: &str, phase: &str) {
        std::fs::remove_file(self.spool().path(files::OFFER)).expect("an image to take");
        self.helper_says(json!({ "phase": phase, "target": version, "nonce": NONCE }));
    }

    fn image(&self, version: &str) -> Vec<u8> {
        image_of(&self.key, version, number(version), Architecture::Amd64, 1)
    }

    /// The provider of fabric 1 has `script`, and the fabric names it as its default.
    fn provide(&self, script: FakeProvider) {
        self.fake
            .set_provider(provider(), script)
            .expect("a provider");
        self.fake
            .write_default_provider(provider().fabric, Some(provider()))
            .expect("a default provider");
    }

    /// The provider of fabric 1 offers the release `version`.
    fn offer(&self, version: &str) {
        self.provide(FakeProvider::offering(self.image(version)));
    }

    fn states(&self) -> Vec<RequestorState> {
        self.fake
            .reported_update_states()
            .into_iter()
            .map(|reported| reported.state)
            .collect()
    }

    fn handed_over(&self) -> bool {
        self.spool().is_offered()
    }

    /// The record of an update of `version` that an earlier run handed over just now.
    fn pending(&self, version: &str, fabric_id: u64) -> Pending {
        Pending {
            provider: provider(),
            fabric: FabricIdentity::of(&fabric(1, fabric_id)),
            token: Secret::new(vec![0xC0, 0xFF, 0xEE, 0x5E, 0xC2, 0xE7, 0x01, 0x02]),
            version: number(version),
            version_text: String::from(version),
            handed_over: unix_now(),
        }
    }
}

async fn status(updates: &SelfUpdates) -> Value {
    updates.call(Request::Status).await.expect("a status")
}

/// Waits, on the paused clock, until the status is as `wanted` says: for an hour at most.
#[track_caller]
fn until<'a>(
    what: &'a str,
    updates: &'a SelfUpdates,
    wanted: impl Fn(&Value) -> bool + 'a,
) -> impl std::future::Future<Output = Value> + 'a {
    let caller = std::panic::Location::caller();
    async move {
        let mut last = Value::Null;
        for _ in 0..3600 {
            last = status(updates).await;
            if wanted(&last) {
                return last;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        panic!("{what} never came (asked at {caller}); the status is {last:#}");
    }
}

async fn until_state(updates: &SelfUpdates, state: &str) -> Value {
    until(state, updates, |status| status["state"] == state).await
}

/// Waits until the image is with the helper.
async fn until_handed_over(bench: &Bench, updates: &SelfUpdates) -> Value {
    until("the hand-over", updates, |status| {
        status["state"] == "applying" && bench.handed_over()
    })
    .await
}

/// Waits until an attempt has ended with `reason`.
async fn until_ended(updates: &SelfUpdates, reason: &str) -> Value {
    until(reason, updates, |status| {
        status["state"] == "idle" && status["last"]["reason"] == reason
    })
    .await
}

fn refused(answer: Result<Value, Refusal>) -> RefusalKind {
    answer.expect_err("a refusal").kind
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// --- Two switches -------------------------------------------------------------------------

#[test]
fn the_node_takes_updates_only_when_the_section_and_the_helper_are_switched_on() {
    let on = SelfUpdateConfig {
        enabled: true,
        ..SelfUpdateConfig::default()
    };
    let says =
        |text: &str| helper::Read::Status(Box::new(HelperStatus::parse(text.as_bytes()).unwrap()));
    let spool = Path::new("/var/lib/matter-rs/self-update");
    let decide = |config: &SelfUpdateConfig, status: &helper::Read| decide(config, status, spool);
    let ready = says(r#"{"enabled":true,"ready":true,"offers":"/var/lib/matter-rs/self-update"}"#);

    assert_eq!(decide(&on, &ready), Ok(()));
    // A trailing separator is the same directory.
    assert_eq!(
        decide(
            &on,
            &says(r#"{"enabled":true,"ready":true,"offers":"/var/lib/matter-rs/self-update/"}"#)
        ),
        Ok(())
    );
    // A helper that takes its offers from elsewhere, or does not say from where, would
    // never see an image of this service.
    assert_eq!(
        decide(
            &on,
            &says(r#"{"enabled":true,"ready":true,"offers":"/srv/matter/self-update"}"#)
        ),
        Err(Off::OtherStateDir(Some(String::from(
            "/srv/matter/self-update"
        ))))
    );
    assert_eq!(
        decide(&on, &says(r#"{"enabled":true,"ready":true}"#)),
        Err(Off::OtherStateDir(None))
    );
    // The section alone, and the helper alone, switch nothing on.
    assert_eq!(
        decide(&SelfUpdateConfig::default(), &ready),
        Err(Off::NotConfigured)
    );
    assert_eq!(decide(&on, &helper::Read::Missing), Err(Off::NoHelper));
    assert_eq!(
        decide(&on, &says(r#"{"enabled":false,"ready":true}"#)),
        Err(Off::HelperNotEnabled)
    );
    // A status that does not say it is switched on is one that is not.
    assert_eq!(
        decide(&on, &says(r#"{"ready":true}"#)),
        Err(Off::HelperNotEnabled)
    );
    assert_eq!(
        decide(
            &on,
            &says(r#"{"enabled":true,"ready":false,"not_ready":"development build"}"#)
        ),
        Err(Off::HelperNotReady(Some(String::from("development build"))))
    );
    assert_eq!(
        decide(&on, &helper::Read::Unreadable(String::from("a directory"))),
        Err(Off::HelperUnreadable(String::from("a directory")))
    );
    // Every reason has a name and a sentence of its own.
    let all = [
        Off::NotConfigured,
        Off::NoHelper,
        Off::HelperUnreadable(String::new()),
        Off::HelperNotEnabled,
        Off::HelperNotReady(None),
        Off::NoPackages,
        Off::NoRequestor,
        Off::OtherStateDir(None),
    ];
    let names: std::collections::BTreeSet<_> = all.iter().map(Off::name).collect();
    assert_eq!(names.len(), all.len());
    assert!(all.iter().all(|off| !off.message().is_empty()));
}

#[tokio::test]
async fn a_service_that_takes_no_updates_says_why_and_does_nothing() {
    let updates = SelfUpdates::off(Off::HelperNotEnabled, &SelfUpdateConfig::default());
    assert!(!updates.is_on());
    let status = status(&updates).await;
    assert_eq!(status["enabled"], false);
    assert_eq!(status["reason"], "helper-not-enabled");
    assert!(
        status["message"]
            .as_str()
            .unwrap()
            .contains("matter-rs-update enable")
    );
    for request in [
        Request::Check,
        Request::Allow { minutes: None },
        Request::Install {
            version: String::from(NEXT),
        },
        Request::Cancel,
    ] {
        let refusal = updates.call(request).await.expect_err("a refusal");
        assert_eq!(refusal.kind, RefusalKind::Off);
        assert!(refusal.message.contains("matter-rs-update enable"));
    }
    updates.stop().await;
}

// --- The administrator's confirmation -----------------------------------------------------

#[tokio::test(start_paused = true)]
async fn an_offer_of_an_administrator_is_installed_without_a_question_here() {
    let bench = Bench::new("administrator", UpdateConfirmation::Administrator).await;
    bench.offer(NEXT);
    let updates = bench.start();
    assert!(updates.is_on());

    let status = until_handed_over(&bench, &updates).await;
    assert_eq!(status["target"]["version"], number(NEXT));
    assert_eq!(status["confirm"], "administrator");
    // The provider was told that nobody can be asked here.
    assert_eq!(bench.fake.provider_questions(), [(provider(), false)]);
    // What the helper finds is the image, whole, and the record the next run needs.
    assert_eq!(
        std::fs::read(bench.spool().path(files::OFFER)).unwrap(),
        bench.image(NEXT)
    );
    assert!(!bench.spool().path(files::PART).exists());
    let pending = bench.spool().read_pending().expect("the record");
    assert_eq!(pending.version, number(NEXT));
    assert_eq!(pending.version_text, NEXT);
    assert_eq!(pending.fabric, FabricIdentity::of(&fabric(1, 0xA1)));
    assert_eq!(
        bench.states(),
        [
            RequestorState::Querying,
            RequestorState::Downloading,
            RequestorState::Applying
        ]
    );
    // `allow` and `install` are not how this node is confirmed.
    assert_eq!(
        refused(updates.call(Request::Allow { minutes: None }).await),
        RefusalKind::NotLocal
    );
    assert_eq!(
        refused(
            updates
                .call(Request::Install {
                    version: String::from(NEXT)
                })
                .await
        ),
        RefusalKind::NotLocal
    );
    updates.stop().await;
    // A stop leaves the image with the helper.
    assert!(bench.handed_over());
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_leaves_the_confirmation_to_this_node_is_not_a_confirmation() {
    let bench = Bench::new("administrator-asks", UpdateConfirmation::Administrator).await;
    bench.node.leaves_consent.store(true, Ordering::Relaxed);
    bench.offer(NEXT);
    let updates = bench.start();

    let status = until_ended(&updates, "not confirmed").await;
    assert_eq!(status["last"]["result"], "not confirmed");
    assert_eq!(status["last"]["version"], number(NEXT));
    assert!(!bench.handed_over());
    assert!(!bench.spool().path(files::PART).exists());
    assert_eq!(bench.spool().read_pending(), None);
    assert!(!bench.states().contains(&RequestorState::Downloading));
    updates.stop().await;
}

// --- The confirmation here ----------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn an_offer_is_only_shown_where_the_confirmation_is_given_here() {
    let bench = Bench::new("local-shown", UpdateConfirmation::Local).await;
    bench.offer(NEXT);
    let updates = bench.start();

    let status = until_state(&updates, "waiting-for-consent").await;
    assert_eq!(status["offer"]["version"], number(NEXT));
    assert_eq!(status["offer"]["provider"]["fabric_index"], 1);
    assert_eq!(status["confirm"], "local");
    // The provider was told that the node asks itself.
    assert_eq!(bench.fake.provider_questions(), [(provider(), true)]);
    assert_eq!(
        bench.fake.update_state(),
        Some(RequestorState::DelayedOnUserConsent)
    );
    // Nothing was fetched, however long it waits.
    tokio::time::sleep(Duration::from_secs(3 * 60 * 60)).await;
    let status = self::status(&updates).await;
    assert_eq!(status["state"], "waiting-for-consent");
    assert!(!bench.handed_over());
    assert!(!bench.spool().path(files::PART).exists());
    assert!(!bench.states().contains(&RequestorState::Downloading));
    // Neither the token nor the address of the image is shown.
    let text = status.to_string();
    assert!(!text.contains("bdx://"), "{text}");
    assert!(!text.contains("token"), "{text}");
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_open_window_installs_the_offer_and_is_used_up_by_it() {
    let bench = Bench::new("local-allow", UpdateConfirmation::Local).await;
    bench.offer(NEXT);
    let updates = bench.start();
    until_state(&updates, "waiting-for-consent").await;

    let answer = updates
        .call(Request::Allow { minutes: Some(30) })
        .await
        .unwrap();
    assert_eq!(answer["minutes"], 30);
    let status = until_handed_over(&bench, &updates).await;
    assert_eq!(
        status["allowed_until"],
        Value::Null,
        "one confirmation, one installation"
    );
    assert_eq!(status["offer"], Value::Null);
    assert_eq!(bench.spool().read_pending().unwrap().version, number(NEXT));

    // A window is an hour to a day long at most, and at least a minute.
    for minutes in [0, super::MAX_ALLOW_MINUTES + 1] {
        assert_eq!(
            refused(
                updates
                    .call(Request::Allow {
                        minutes: Some(minutes)
                    })
                    .await
            ),
            RefusalKind::Invalid
        );
    }
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_offer_that_comes_while_the_window_is_open_is_installed() {
    let bench = Bench::new("local-allow-first", UpdateConfirmation::Local).await;
    bench.provide(FakeProvider::empty());
    let updates = bench.start();
    until("the provider", &updates, |status| {
        status["providers"]
            .as_array()
            .is_some_and(|all| all.len() == 1)
    })
    .await;
    updates
        .call(Request::Allow { minutes: None })
        .await
        .unwrap();
    let status = status(&updates).await;
    assert!(status["allowed_until"].is_u64());

    bench.offer(NEXT);
    updates.call(Request::Check).await.unwrap();
    until_handed_over(&bench, &updates).await;
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_window_whose_time_is_over_installs_nothing() {
    let bench = Bench::new("local-expired", UpdateConfirmation::Local).await;
    bench.provide(FakeProvider::empty());
    let updates = bench.start();
    updates
        .call(Request::Allow { minutes: Some(1) })
        .await
        .unwrap();
    assert!(status(&updates).await["allowed_until"].is_u64());

    tokio::time::sleep(Duration::from_secs(61)).await;
    assert_eq!(status(&updates).await["allowed_until"], Value::Null);
    bench.offer(NEXT);
    until("the provider", &updates, |status| {
        status["providers"]
            .as_array()
            .is_some_and(|all| all.len() == 1)
    })
    .await;
    updates.call(Request::Check).await.unwrap();

    let status = until_state(&updates, "waiting-for-consent").await;
    assert_eq!(status["offer"]["version"], number(NEXT));
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert!(!bench.handed_over());
    assert!(!bench.states().contains(&RequestorState::Downloading));
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_offer_that_is_shown_is_installed_when_its_version_is_named() {
    let bench = Bench::new("local-install", UpdateConfirmation::Local).await;
    bench.offer(NEXT);
    let updates = bench.start();
    until_state(&updates, "waiting-for-consent").await;

    // Another version is no confirmation of this one.
    for version in [LATER, "7", "", "latest"] {
        assert_eq!(
            refused(
                updates
                    .call(Request::Install {
                        version: String::from(version)
                    })
                    .await
            ),
            RefusalKind::UnknownOffer,
            "{version:?}"
        );
    }
    assert!(!bench.handed_over());

    let answer = updates
        .call(Request::Install {
            version: number(NEXT).to_string(),
        })
        .await
        .unwrap();
    assert_eq!(answer["installing"]["version"], number(NEXT));
    until_handed_over(&bench, &updates).await;
    // The provider was asked again before anything was fetched.
    assert_eq!(bench.fake.provider_questions().len(), 2);
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_offer_that_changed_after_the_confirmation_is_not_installed() {
    let bench = Bench::new("local-changed", UpdateConfirmation::Local).await;
    bench.offer(NEXT);
    let updates = bench.start();
    until_state(&updates, "waiting-for-consent").await;

    // The provider has another version by the time the confirmation comes.
    bench.offer(LATER);
    updates
        .call(Request::Install {
            version: number(NEXT).to_string(),
        })
        .await
        .unwrap();
    let status = until("the refusal", &updates, |status| {
        status["last"]["reason"] == "offer changed"
    })
    .await;
    assert_eq!(status["last"]["result"], "refused");
    assert_eq!(status["last"]["version"], number(NEXT));
    // The new offer is what is shown now, and it waits for a confirmation of its own.
    assert_eq!(status["state"], "waiting-for-consent");
    assert_eq!(status["offer"]["version"], number(LATER));
    assert!(!bench.handed_over());
    assert!(!bench.states().contains(&RequestorState::Downloading));

    // A provider that offers nothing any more has no offer either.
    bench.provide(FakeProvider::empty());
    updates
        .call(Request::Install {
            version: number(LATER).to_string(),
        })
        .await
        .unwrap();
    let status = until("the offer gone", &updates, |status| {
        status["offer"].is_null() && status["state"] == "idle"
    })
    .await;
    assert_eq!(status["last"]["reason"], "offer changed");
    assert_eq!(status["last"]["version"], number(LATER));
    assert!(!bench.handed_over());
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_image_that_is_not_the_version_that_was_offered_is_refused() {
    let bench = Bench::new("other-image", UpdateConfirmation::Administrator).await;
    // The Matter header says 1.1.0, the signed description says 1.2.0.
    bench.provide(FakeProvider::offering(image_of(
        &bench.key,
        LATER,
        number(NEXT),
        Architecture::Amd64,
        1,
    )));
    let updates = bench.start();
    let status = until_ended(&updates, "wrong version").await;
    assert_eq!(status["last"]["result"], "refused");
    assert!(!bench.handed_over());
    assert!(!bench.spool().path(files::PART).exists());
    updates.stop().await;
}

// --- Cancel -------------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn cancel_with_nothing_going_on_closes_the_window() {
    let bench = Bench::new("cancel-nothing", UpdateConfirmation::Local).await;
    let updates = bench.start();
    assert_eq!(
        updates.call(Request::Cancel).await.unwrap(),
        json!({ "cancelled": null, "window_closed": false })
    );
    updates
        .call(Request::Allow { minutes: None })
        .await
        .unwrap();
    assert_eq!(
        updates.call(Request::Cancel).await.unwrap(),
        json!({ "cancelled": null, "window_closed": true })
    );
    assert_eq!(status(&updates).await["allowed_until"], Value::Null);
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn cancel_ends_a_question_to_a_provider() {
    let bench = Bench::new("cancel-querying", UpdateConfirmation::Administrator).await;
    bench.node.hold(Some(Hold::Ask));
    bench.offer(NEXT);
    let updates = bench.start();
    until_state(&updates, "querying").await;
    // Something is under way: no second round beside it.
    assert_eq!(
        refused(updates.call(Request::Check).await),
        RefusalKind::InProgress
    );

    assert_eq!(
        updates.call(Request::Cancel).await.unwrap()["cancelled"],
        "querying"
    );
    assert_eq!(status(&updates).await["state"], "idle");
    bench.node.hold(None);
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert!(!bench.handed_over(), "the cancelled round installs nothing");
    // The provider is asked again the day after, as if nothing had been.
    tokio::time::sleep(Duration::from_secs(23 * 3600)).await;
    assert!(!bench.handed_over());
    until_handed_over(&bench, &updates).await;
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn cancel_drops_an_offer_that_waits_for_its_confirmation() {
    let bench = Bench::new("cancel-waiting", UpdateConfirmation::Local).await;
    bench.offer(NEXT);
    let updates = bench.start();
    until_state(&updates, "waiting-for-consent").await;

    assert_eq!(
        updates.call(Request::Cancel).await.unwrap()["cancelled"],
        "waiting-for-consent"
    );
    let status = status(&updates).await;
    assert_eq!(status["state"], "idle");
    assert_eq!(status["offer"], Value::Null);
    assert_eq!(status["last"]["result"], "cancelled");
    assert_eq!(status["last"]["version"], number(NEXT));
    // What was dropped cannot be confirmed any more.
    assert_eq!(
        refused(
            updates
                .call(Request::Install {
                    version: number(NEXT).to_string()
                })
                .await
        ),
        RefusalKind::UnknownOffer
    );
    assert_eq!(bench.fake.update_state(), Some(RequestorState::Idle));
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn cancel_ends_a_download_and_throws_the_piece_away() {
    let bench = Bench::new("cancel-downloading", UpdateConfirmation::Administrator).await;
    bench.node.hold(Some(Hold::Fetch));
    bench.offer(NEXT);
    let updates = bench.start();
    until_state(&updates, "downloading").await;
    assert!(bench.spool().path(files::PART).exists());

    assert_eq!(
        updates.call(Request::Cancel).await.unwrap()["cancelled"],
        "downloading"
    );
    let status = status(&updates).await;
    assert_eq!(status["state"], "idle");
    assert_eq!(status["last"]["result"], "cancelled");
    assert!(!bench.spool().path(files::PART).exists());
    assert!(!bench.handed_over());
    assert_eq!(bench.fake.update_state(), Some(RequestorState::Idle));
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn cancel_ends_the_wait_for_the_provider_to_let_the_image_be_applied() {
    let bench = Bench::new("cancel-delayed", UpdateConfirmation::Administrator).await;
    bench.provide(FakeProvider {
        apply: ApplyAnswer::Wait {
            delay: Duration::from_secs(3600),
        },
        ..FakeProvider::offering(bench.image(NEXT))
    });
    let updates = bench.start();
    until_state(&updates, "delayed-on-apply").await;
    assert!(bench.spool().path(files::PART).exists());

    assert_eq!(
        updates.call(Request::Cancel).await.unwrap()["cancelled"],
        "delayed-on-apply"
    );
    assert!(!bench.spool().path(files::PART).exists());
    tokio::time::sleep(Duration::from_secs(2 * 3600)).await;
    assert!(!bench.handed_over());
    assert_eq!(status(&updates).await["state"], "idle");
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn cancel_takes_back_an_image_the_helper_has_not_taken_and_no_other() {
    let bench = Bench::new("cancel-handed-over", UpdateConfirmation::Administrator).await;
    bench.offer(NEXT);
    let updates = bench.start();
    until_handed_over(&bench, &updates).await;
    assert!(bench.turn.is_own());

    // The helper has it: too late, and nothing is touched.
    let image = std::fs::read(bench.spool().path(files::OFFER)).unwrap();
    bench.helper_takes(NEXT, "installing");
    let refusal = updates.call(Request::Cancel).await.expect_err("too late");
    assert_eq!(refusal.kind, RefusalKind::TooLate);
    assert!(refusal.message.contains(NEXT));
    assert!(bench.spool().read_pending().is_some());
    assert!(bench.turn.is_own());
    assert_eq!(status(&updates).await["state"], "applying");

    // The helper has not taken it: it is taken back.
    std::fs::write(bench.spool().path(files::OFFER), image).unwrap();
    bench.helper_says(json!({}));
    assert_eq!(
        updates.call(Request::Cancel).await.unwrap()["cancelled"],
        "applying"
    );
    assert!(!bench.handed_over());
    assert_eq!(bench.spool().read_pending(), None);
    assert!(!bench.turn.is_own());
    let status = status(&updates).await;
    assert_eq!(status["state"], "idle");
    assert_eq!(status["last"]["result"], "cancelled");
    assert_eq!(status["last"]["version_string"], NEXT);
    updates.stop().await;
}

// --- Providers ----------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_busy_provider_is_asked_again_when_it_said() {
    let bench = Bench::new("busy", UpdateConfirmation::Administrator).await;
    bench.provide(FakeProvider {
        query: FakeQuery::Busy(Duration::from_secs(300)),
        ..FakeProvider::offering(Vec::new())
    });
    let updates = bench.start();
    until_state(&updates, "delayed-on-query").await;
    assert_eq!(
        bench.fake.update_state(),
        Some(RequestorState::DelayedOnQuery)
    );
    let asked = bench.fake.provider_questions().len();

    bench.offer(NEXT);
    // Not before the time it named.
    tokio::time::sleep(Duration::from_secs(200)).await;
    assert_eq!(bench.fake.provider_questions().len(), asked);
    until_handed_over(&bench, &updates).await;
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_announces_itself_is_asked_at_once() {
    let bench = Bench::new("announced", UpdateConfirmation::Administrator).await;
    let updates = bench.start();
    assert_eq!(
        refused(updates.call(Request::Check).await),
        RefusalKind::NoProvider
    );

    // No default provider of any fabric: it only announces itself.
    bench
        .fake
        .set_provider(provider(), FakeProvider::offering(bench.image(NEXT)))
        .unwrap();
    bench.fake.announce_provider(provider()).unwrap();
    until_handed_over(&bench, &updates).await;
    updates.stop().await;
}

/// A second fabric with a provider of its own that has `script`; `default` makes the fabric
/// name it as its default provider.
fn second_provider(bench: &Bench, script: FakeProvider, default: bool) -> UpdateProvider {
    let second = provider_on(2);
    bench.fake.add_fabric(fabric(2, 0xA2)).expect("a fabric");
    bench.fake.set_provider(second, script).expect("a provider");
    if default {
        bench
            .fake
            .write_default_provider(second.fabric, Some(second))
            .expect("a default provider");
    }
    second
}

fn questions_to(bench: &Bench, provider: UpdateProvider) -> usize {
    bench
        .fake
        .provider_questions()
        .iter()
        .filter(|(asked, _)| *asked == provider)
        .count()
}

#[tokio::test(start_paused = true)]
async fn a_provider_behind_one_whose_offer_waits_is_asked_at_the_next_check_and_first() {
    let bench = Bench::new("behind-waiting", UpdateConfirmation::Local).await;
    bench.offer(NEXT);
    let second = second_provider(&bench, FakeProvider::empty(), true);
    let updates = bench.start();

    // The round ends at the offer of the first: the second was not asked.
    until_state(&updates, "waiting-for-consent").await;
    assert_eq!(bench.fake.provider_questions(), [(provider(), true)]);
    // Not at once either: what it says would take the place of the offer just shown.
    tokio::time::sleep(Duration::from_secs(3 * 3600)).await;
    assert_eq!(bench.fake.provider_questions().len(), 1);

    // At the next daily check it is asked, and before the one that offered.
    tokio::time::sleep(Duration::from_secs(22 * 3600)).await;
    let asked = bench.fake.provider_questions();
    assert_eq!(
        asked,
        [(provider(), true), (second, true), (provider(), true)]
    );
    let status = status(&updates).await;
    assert_eq!(status["state"], "waiting-for-consent");
    assert_eq!(status["offer"]["provider"]["fabric_index"], 1);

    // And day after day: the one that always offers keeps nobody from its turn.
    tokio::time::sleep(Duration::from_secs(25 * 3600)).await;
    assert_eq!(questions_to(&bench, second), 2);
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_provider_behind_one_whose_offer_is_dropped_here_is_asked_then() {
    let bench = Bench::new("behind-cancelled", UpdateConfirmation::Local).await;
    bench.offer(NEXT);
    let second = second_provider(&bench, FakeProvider::empty(), true);
    let updates = bench.start();
    until_state(&updates, "waiting-for-consent").await;
    assert_eq!(questions_to(&bench, second), 0);

    updates.call(Request::Cancel).await.unwrap();
    until("the question to the second provider", &updates, |_| {
        questions_to(&bench, second) == 1
    })
    .await;
    // The one that offered is not asked again before its day is over.
    assert_eq!(questions_to(&bench, provider()), 1);
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_provider_behind_one_whose_image_failed_in_the_helper_is_asked_after_it() {
    let bench = Bench::new("behind-failed", UpdateConfirmation::Administrator).await;
    bench.offer(NEXT);
    let second = second_provider(&bench, FakeProvider::empty(), true);
    let updates = bench.start();
    until_handed_over(&bench, &updates).await;
    assert_eq!(questions_to(&bench, second), 0);
    // Nobody is asked while the helper has the image.
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(questions_to(&bench, second), 0);

    bench.helper_takes(NEXT, "checking");
    bench.helper_says(json!({
        "last": { "result": "refused", "reason": "bad signature", "to": NEXT, "at": unix_now() + 1 },
    }));
    until_ended(&updates, "bad signature").await;
    until("the question to the second provider", &updates, |_| {
        questions_to(&bench, second) == 1
    })
    .await;
    assert_eq!(questions_to(&bench, provider()), 1);
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_announced_itself_behind_one_that_offers_is_not_forgotten() {
    let bench = Bench::new("behind-announced", UpdateConfirmation::Administrator).await;
    // The default provider keeps an attempt waiting, so that two announcements come
    // while something is under way and are answered in one round.
    bench.provide(FakeProvider {
        apply: ApplyAnswer::Wait {
            delay: Duration::from_secs(600),
        },
        ..FakeProvider::offering(bench.image(NEXT))
    });
    let updates = bench.start();
    until_state(&updates, "delayed-on-apply").await;

    let offers = UpdateProvider {
        node: NodeId::new(0x78),
        ..provider()
    };
    bench
        .fake
        .set_provider(offers, FakeProvider::offering(bench.image(LATER)))
        .unwrap();
    let second = second_provider(&bench, FakeProvider::empty(), false);
    bench.fake.announce_provider(offers).unwrap();
    bench.fake.announce_provider(second).unwrap();
    // Both announcements are taken in before the attempt ends.
    status(&updates).await;
    status(&updates).await;
    status(&updates).await;
    bench.provide(FakeProvider {
        apply: ApplyAnswer::Discard,
        ..FakeProvider::offering(bench.image(NEXT))
    });

    // The first that announced itself offers, and its image goes to the helper: the
    // second, which is no default provider of anybody, has not been asked.
    until_handed_over(&bench, &updates).await;
    assert_eq!(questions_to(&bench, offers), 1);
    assert_eq!(questions_to(&bench, second), 0);

    bench.helper_takes(LATER, "checking");
    bench.helper_says(json!({
        "last": { "result": "refused", "reason": "bad signature", "to": LATER, "at": unix_now() + 1 },
    }));
    until_ended(&updates, "bad signature").await;
    until(
        "the question to the one that announced itself",
        &updates,
        |_| questions_to(&bench, second) == 1,
    )
    .await;
    // Asked once, as every provider that only announced itself.
    tokio::time::sleep(Duration::from_secs(30 * 3600)).await;
    assert_eq!(questions_to(&bench, second), 1);
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_default_providers_are_asked_after_the_start_and_then_once_a_day() {
    let bench = Bench::new("daily", UpdateConfirmation::Administrator).await;
    bench.provide(FakeProvider::empty());
    let updates = bench.start();
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(
        bench.fake.provider_questions().len(),
        0,
        "not in the first minute"
    );
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert_eq!(bench.fake.provider_questions().len(), 1);
    tokio::time::sleep(Duration::from_secs(23 * 3600)).await;
    assert_eq!(bench.fake.provider_questions().len(), 1);
    tokio::time::sleep(Duration::from_secs(2 * 3600)).await;
    assert_eq!(bench.fake.provider_questions().len(), 2);
    updates.stop().await;

    // With `check = false` nobody is asked unless somebody says so.
    let bench = Bench::new("never", UpdateConfirmation::Administrator).await;
    let bench = Bench {
        settings: Settings {
            check: false,
            ..bench.settings.clone()
        },
        ..bench
    };
    bench.provide(FakeProvider::empty());
    let updates = bench.start();
    tokio::time::sleep(Duration::from_secs(3 * 24 * 3600)).await;
    assert_eq!(bench.fake.provider_questions().len(), 0);
    assert_eq!(updates.call(Request::Check).await.unwrap()["asking"], 1);
    until("the question", &updates, |_| {
        bench.fake.provider_questions().len() == 1
    })
    .await;
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_provider_says_when_the_image_may_be_applied() {
    // Later: asked again, and handed over once it says yes.
    let bench = Bench::new("apply-wait", UpdateConfirmation::Administrator).await;
    let waits = |bench: &Bench| FakeProvider {
        apply: ApplyAnswer::Wait {
            delay: Duration::from_secs(600),
        },
        ..FakeProvider::offering(bench.image(NEXT))
    };
    bench.provide(waits(&bench));
    let updates = bench.start();
    until_state(&updates, "delayed-on-apply").await;
    assert_eq!(
        bench.fake.update_state(),
        Some(RequestorState::DelayedOnApply)
    );
    tokio::time::sleep(Duration::from_secs(500)).await;
    assert!(!bench.handed_over());
    bench.offer(NEXT);
    until_handed_over(&bench, &updates).await;
    updates.stop().await;

    // Not at all: the image is thrown away.
    let bench = Bench::new("apply-discard", UpdateConfirmation::Administrator).await;
    bench.provide(FakeProvider {
        apply: ApplyAnswer::Discard,
        ..waits(&bench)
    });
    let updates = bench.start();
    let status = until_ended(&updates, "discarded by the provider").await;
    assert_eq!(status["last"]["result"], "discarded");
    assert!(!bench.handed_over());
    assert!(!bench.spool().path(files::PART).exists());
    updates.stop().await;

    // No answer, three times: thrown away as well.
    let bench = Bench::new("apply-silent", UpdateConfirmation::Administrator).await;
    bench.provide(waits(&bench));
    let updates = bench.start();
    until_state(&updates, "delayed-on-apply").await;
    bench.fake.remove_provider(provider());
    let status = until_ended(&updates, "provider unreachable").await;
    assert_eq!(status["last"]["result"], "discarded");
    assert!(!bench.handed_over());
    assert!(!bench.spool().path(files::PART).exists());
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_image_the_service_can_see_is_wrong_never_reaches_the_helper() {
    type Make = fn(&Bench) -> (Vec<u8>, Value);
    let cases: [(&str, Make); 5] = [
        ("wrong architecture", |bench| {
            (
                image_of(&bench.key, NEXT, number(NEXT), Architecture::Arm64, 1),
                json!({}),
            )
        }),
        ("no way back", |bench| {
            (
                image_of(
                    &bench.key,
                    NEXT,
                    number(NEXT),
                    Architecture::Amd64,
                    number(NEXT),
                ),
                json!({}),
            )
        }),
        ("failed before", |bench| {
            (bench.image(NEXT), json!({ "failed": [NEXT] }))
        }),
        ("unknown key", |_| {
            let other = SecretKey::generate().unwrap();
            (
                image_of(&other, NEXT, number(NEXT), Architecture::Amd64, 1),
                json!({}),
            )
        }),
        ("digest mismatch", |bench| {
            // One bit of the package is another one, under a Matter header that states the
            // digest of the file as it is: what the engine checks holds, what is signed
            // does not.
            let package = package_of(NEXT);
            let mut sent = package.clone();
            *sent.last_mut().unwrap() ^= 1;
            let image = image_around(
                &bench.key,
                NEXT,
                number(NEXT),
                Architecture::Amd64,
                1,
                &package,
                &sent,
            );
            (image, json!({}))
        }),
    ];
    for (reason, make) in cases {
        let bench = Bench::new("refused", UpdateConfirmation::Administrator).await;
        let (image, helper) = make(&bench);
        bench.helper_says(helper);
        bench.provide(FakeProvider::offering(image));
        let updates = bench.start();
        let status = until("the refusal", &updates, |status| {
            status["state"] == "idle" && !status["last"].is_null()
        })
        .await;
        assert_eq!(status["last"]["reason"], reason, "{status:#}");
        assert_eq!(status["last"]["result"], "refused", "{reason}");
        assert!(!bench.handed_over(), "{reason}");
        assert!(!bench.spool().path(files::PART).exists(), "{reason}");
        assert_eq!(bench.spool().read_pending(), None, "{reason}");
        assert!(!bench.turn.is_own(), "{reason}");
        updates.stop().await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_image_larger_than_the_limit_is_not_downloaded() {
    let bench = Bench::new("too-large", UpdateConfirmation::Administrator).await;
    let bench = Bench {
        settings: Settings {
            max_image_size: 1000,
            ..bench.settings.clone()
        },
        ..bench
    };
    bench.offer(NEXT);
    let updates = bench.start();
    let status = until_ended(&updates, "too large").await;
    assert_eq!(status["last"]["result"], "refused");
    assert!(!bench.spool().path(files::PART).exists());
    updates.stop().await;
}

// --- What the adapters see ----------------------------------------------------------------

/// Waits, on the paused clock, until the adapters are shown what `wanted` says.
async fn until_shown(
    hub: &ServiceUpdateHub,
    wanted: impl Fn(&ServiceUpdate) -> bool,
) -> Arc<ServiceUpdate> {
    for _ in 0..3600 {
        if let Some(shown) = hub.current()
            && wanted(&shown)
        {
            return shown;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("never shown; it is {:#?}", hub.current());
}

fn shown_version(text: &str) -> SoftwareVersion {
    SoftwareVersion {
        number: number(text),
        text: Some(text.into()),
    }
}

#[tokio::test(start_paused = true)]
async fn the_adapters_follow_an_update_from_the_offer_to_its_end() {
    let mut bench = Bench::new("adapters", UpdateConfirmation::Local).await;
    let hub = ServiceUpdateHub::new(true);
    bench.settings.hub = Some(Arc::clone(&hub));
    bench.offer(NEXT);
    let updates = Arc::new(bench.start());
    outward::serve(&updates, &hub);

    let shown = until_shown(&hub, |_| true).await;
    assert_eq!(shown.off, None);
    assert_eq!(shown.confirm, "local");
    assert_eq!(shown.installed, shown_version(RUNS));
    assert_eq!(
        (&shown.offered, &shown.running, &shown.last),
        (&None, &None, &None)
    );
    let shown = until_shown(&hub, |shown| shown.offered.is_some()).await;
    // As the provider words it, which for the images of these tests is not the number's text.
    let offered = shown.offered.clone().unwrap();
    assert_eq!(offered.number, number(NEXT));
    assert!(offered.text.is_some());

    updates
        .call(Request::Install {
            version: number(NEXT).to_string(),
        })
        .await
        .unwrap();
    let shown = until_shown(&hub, |shown| shown.running.is_some()).await;
    let running = shown.running.clone().unwrap();
    assert_eq!(running.version.number, number(NEXT));
    until_handed_over(&bench, &updates).await;
    let shown = until_shown(&hub, |shown| {
        shown
            .running
            .as_ref()
            .is_some_and(|running| running.step == "applying")
    })
    .await;
    assert_eq!(shown.running.as_ref().unwrap().percent, None);

    bench.helper_takes(NEXT, "watching");
    bench.helper_says(json!({
        "last": { "result": "rolled back", "reason": "did not start",
                  "detail": "see /var/log/matter-rs", "from": RUNS, "to": NEXT,
                  "at": unix_now() + 1 },
    }));
    let shown = until_shown(&hub, |shown| shown.last.is_some()).await;
    assert_eq!((&shown.offered, &shown.running), (&None, &None));
    let last = shown.last.as_ref().unwrap();
    assert_eq!(last.version, Some(shown_version(NEXT)));
    assert_eq!(
        (&*last.end, last.reason.as_deref()),
        ("rolled-back", Some("did not start"))
    );
    // Nothing of the provider, the token or the words of the helper.
    let all = format!("{shown:?}");
    for secret in ["/var/log", "fabric", "token", "bdx"] {
        assert!(!all.contains(secret), "{secret} in {all}");
    }
    updates.stop().await;
}

/// What an adapter asks for goes the way of the command line, with its refusals.
#[tokio::test(start_paused = true)]
async fn an_adapter_installs_what_is_offered_and_is_refused_like_the_command_line() {
    use matter_rs_adapter_api::{AdapterId, ServiceUpdateHost as _};

    let requester = AdapterId::new("mqtt", "home");
    let bench = Bench::new("adapter-install", UpdateConfirmation::Local).await;
    bench.offer(NEXT);
    let updates = Arc::new(bench.start());
    until_state(&updates, "waiting-for-consent").await;
    let installs = outward::Installs::of(&updates);
    for wrong in [number(LATER), number(RUNS), 0, u32::MAX] {
        let refused = installs.install(&requester, wrong).await.unwrap_err();
        assert!(refused.reason.contains("is offered"), "{refused}");
    }
    assert!(!bench.handed_over());
    installs.install(&requester, number(NEXT)).await.unwrap();
    until_handed_over(&bench, &updates).await;
    let refused = installs
        .install(&requester, number(NEXT))
        .await
        .unwrap_err();
    assert!(refused.reason.contains("under way"), "{refused}");
    updates.stop().await;
    let refused = installs
        .install(&requester, number(NEXT))
        .await
        .unwrap_err();
    assert!(refused.reason.contains("stopping"), "{refused}");
    drop(updates);
    let refused = installs
        .install(&requester, number(NEXT))
        .await
        .unwrap_err();
    assert!(refused.reason.contains("stopping"), "{refused}");

    // Where the ecosystem confirms there is nothing to start here.
    let bench = Bench::new("adapter-administrator", UpdateConfirmation::Administrator).await;
    let updates = Arc::new(bench.start());
    let refused = outward::Installs::of(&updates)
        .install(&requester, number(NEXT))
        .await
        .unwrap_err();
    assert!(refused.reason.contains("administrator"), "{refused}");
    updates.stop().await;
}

/// The size of the image is in its first bytes, which may come in pieces.
#[tokio::test]
async fn the_progress_of_a_download_is_shown_in_whole_percent() {
    let bench = Bench::new("progress", UpdateConfirmation::Administrator).await;
    let image = bench.image(NEXT);
    let hub = ServiceUpdateHub::new(false);
    let mut sink = outward::Counted::new(
        Vec::new(),
        outward::Outward::downloading(&hub, number(NEXT), NEXT),
    );
    assert_eq!(hub.current(), None);
    let (start, rest) = image.split_at(7);
    sink.write(start).await.unwrap();
    assert_eq!(hub.current(), None, "the size is not known yet");
    let mut seen = Vec::new();
    for piece in rest.chunks(rest.len().div_ceil(10)) {
        sink.write(piece).await.unwrap();
        let shown = hub.current().unwrap();
        let running = shown.running.as_ref().unwrap();
        assert_eq!(running.step, "downloading");
        seen.push(running.percent.unwrap());
    }
    assert!(seen.is_sorted() && seen.len() == 10, "{seen:?}");
    assert!(seen[0] < 20 && seen[9] == 100, "{seen:?}");
}

// --- The helper's answer ------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn an_update_the_helper_took_back_is_shown_as_rolled_back() {
    let bench = Bench::new("rolled-back", UpdateConfirmation::Administrator).await;
    bench.offer(NEXT);
    let updates = bench.start();
    until_handed_over(&bench, &updates).await;
    // No device is updated while the service may be replaced.
    assert!(!bench.turn.device_begins());

    bench.helper_takes(NEXT, "watching");
    tokio::time::sleep(Duration::from_secs(30 * 60)).await;
    assert_eq!(
        status(&updates).await["state"],
        "applying",
        "the helper has all the time"
    );
    // This version is not the one on trial: it writes no sign of life.
    assert!(!bench.spool().path(files::ALIVE).exists());

    bench.helper_says(json!({
        "failed": [NEXT],
        "last": { "result": "rolled back", "reason": "did not start", "detail": "no sign of life",
                  "from": RUNS, "to": NEXT, "at": unix_now() + 1 },
    }));
    let status = until_ended(&updates, "did not start").await;
    assert_eq!(status["last"]["result"], "rolled back");
    assert_eq!(status["last"]["detail"], "no sign of life");
    assert_eq!(status["last"]["version_string"], NEXT);
    assert_eq!(status["helper"]["failed"], json!([NEXT]));
    let states = bench.states();
    assert_eq!(
        states[states.len() - 2..],
        [RequestorState::RollingBack, RequestorState::Idle]
    );
    assert_eq!(bench.spool().read_pending(), None);
    assert!(bench.fake.applied_updates().is_empty());
    // The turn is free again.
    assert!(bench.turn.device_begins());
    bench.turn.device_ended();

    // The version that failed is not fetched a second time.
    updates.call(Request::Check).await.unwrap();
    until_ended(&updates, "failed before").await;
    assert!(!bench.handed_over());
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_image_the_helper_refuses_is_shown_with_its_reason() {
    let bench = Bench::new("helper-refused", UpdateConfirmation::Administrator).await;
    bench.offer(NEXT);
    let updates = bench.start();
    until_handed_over(&bench, &updates).await;
    bench.helper_takes(NEXT, "checking");
    bench.helper_says(json!({
        "last": { "result": "refused", "reason": "bad signature", "to": NEXT, "at": unix_now() + 1 },
    }));
    let status = until_ended(&updates, "bad signature").await;
    assert_eq!(status["last"]["result"], "refused");
    assert!(!bench.states().contains(&RequestorState::RollingBack));
    assert!(!bench.turn.is_own());
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_image_the_helper_never_takes_is_taken_back() {
    let bench = Bench::new("helper-silent", UpdateConfirmation::Administrator).await;
    bench.offer(NEXT);
    // An older result about the same version is not the answer to this attempt.
    bench.helper_says(json!({
        "last": { "result": "refused", "reason": "bad signature", "to": NEXT, "at": unix_now() - 3600 },
    }));
    let updates = bench.start();
    until_handed_over(&bench, &updates).await;
    tokio::time::sleep(Duration::from_secs(9 * 60)).await;
    assert!(bench.handed_over());

    let status = until_ended(&updates, "helper did not take the image").await;
    assert_eq!(status["last"]["result"], "failed");
    assert!(!bench.handed_over());
    assert_eq!(bench.spool().read_pending(), None);
    assert!(!bench.turn.is_own());
    updates.stop().await;
}

// --- After the restart --------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn the_new_version_answers_the_helper_and_tells_the_provider_once_it_is_committed() {
    // The service that starts is the version that was handed over.
    let bench = Bench::running("resume", UpdateConfirmation::Administrator, NEXT).await;
    bench
        .fake
        .set_provider(provider(), FakeProvider::empty())
        .unwrap();
    bench.spool().prepare().unwrap();
    let pending = bench.pending(NEXT, 0xA1);
    bench.spool().write_pending(&pending).unwrap();
    bench.helper_says(json!({ "phase": "watching", "target": NEXT, "nonce": NONCE }));

    let updates = bench.start();
    let status = until_state(&updates, "applying").await;
    assert_eq!(status["target"]["version_string"], NEXT);
    // The sign of life, with the nonce of this attempt.
    assert_eq!(
        std::fs::read_to_string(bench.spool().path(files::ALIVE)).unwrap(),
        format!("nonce={NONCE}\nversion={NEXT}\n")
    );
    assert!(bench.turn.is_own());
    assert!(
        bench.fake.applied_updates().is_empty(),
        "not before the helper commits"
    );

    bench.helper_says(json!({
        "last": { "result": "installed", "from": RUNS, "to": NEXT, "at": unix_now() + 1 },
    }));
    let status = until("the end", &updates, |status| {
        status["state"] == "idle" && status["last"]["result"] == "installed"
    })
    .await;
    assert_eq!(status["last"]["version"], number(NEXT));
    // The provider is told, with the token of its offer.
    assert_eq!(
        bench.fake.applied_updates(),
        [AppliedUpdate {
            provider: provider(),
            token: pending.token.expose().clone(),
            version: number(NEXT),
        }]
    );
    assert_eq!(bench.spool().read_pending(), None);
    assert!(!bench.turn.is_own());
    assert_eq!(bench.fake.update_state(), Some(RequestorState::Idle));
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_old_version_learns_after_its_restart_that_the_update_was_taken_back() {
    let bench = Bench::new("resume-old", UpdateConfirmation::Administrator).await;
    bench
        .fake
        .set_provider(provider(), FakeProvider::empty())
        .unwrap();
    bench.spool().prepare().unwrap();
    bench
        .spool()
        .write_pending(&bench.pending(NEXT, 0xA1))
        .unwrap();
    bench.helper_says(json!({
        "failed": [NEXT],
        "last": { "result": "rolled back", "reason": "did not start", "from": RUNS, "to": NEXT,
                  "at": unix_now() + 1 },
    }));
    let updates = bench.start();
    let status = until_ended(&updates, "did not start").await;
    assert_eq!(status["last"]["result"], "rolled back");
    assert_eq!(
        bench.states(),
        [RequestorState::RollingBack, RequestorState::Idle]
    );
    assert!(bench.fake.applied_updates().is_empty());
    assert_eq!(bench.spool().read_pending(), None);
    updates.stop().await;
}

#[test]
fn the_sign_of_life_is_written_only_for_the_version_the_helper_watches() {
    let scratch = Scratch::new("alive");
    let spool = Spool::in_state_dir(scratch.path());
    spool.prepare().unwrap();
    let says = |text: Value| HelperStatus::parse(text.to_string().as_bytes()).unwrap();
    let alive = spool.path(files::ALIVE);

    // Nothing on trial, another version on trial, no nonce, a nonce that is none.
    for status in [
        json!({ "enabled": true }),
        json!({ "phase": "watching", "target": LATER, "nonce": NONCE }),
        json!({ "phase": "watching", "target": NEXT }),
        json!({ "phase": "watching", "target": NEXT, "nonce": "../../etc/passwd" }),
        json!({ "target": NEXT, "nonce": NONCE }),
    ] {
        assert!(
            !answer_trial(&spool, &says(status.clone()), NEXT),
            "{status}"
        );
        assert!(!alive.exists(), "{status}");
    }
    assert!(answer_trial(
        &spool,
        &says(json!({ "phase": "watching", "target": NEXT, "nonce": NONCE })),
        NEXT
    ));
    assert_eq!(
        std::fs::read_to_string(&alive).unwrap(),
        format!("nonce={NONCE}\nversion={NEXT}\n")
    );
    assert!(
        !spool.path("alive.new").exists(),
        "written beside and renamed"
    );
}

// --- Fabric indexes are used again --------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn an_update_record_of_a_fabric_that_is_gone_is_dropped_and_its_token_told_to_nobody() {
    // The index of the record's fabric stands for another fabric by now, and a provider
    // with the same node id answers there.
    let bench = Bench::running("reuse-pending", UpdateConfirmation::Administrator, NEXT).await;
    bench
        .fake
        .set_provider(provider(), FakeProvider::empty())
        .unwrap();
    bench.spool().prepare().unwrap();
    bench
        .spool()
        .write_pending(&bench.pending(NEXT, 0xDEAD))
        .unwrap();
    bench.helper_says(json!({
        "last": { "result": "installed", "from": RUNS, "to": NEXT, "at": unix_now() + 1 },
    }));
    let updates = bench.start();
    tokio::time::sleep(Duration::from_secs(600)).await;
    let status = status(&updates).await;
    assert_eq!(status["state"], "idle");
    assert_eq!(status["last"], Value::Null);
    assert!(bench.fake.applied_updates().is_empty());
    assert_eq!(bench.spool().read_pending(), None);
    assert!(!bench.turn.is_own());
    updates.stop().await;

    // The fabric goes while the helper installs: the new version tells nobody either.
    let bench = Bench::running("reuse-late", UpdateConfirmation::Administrator, NEXT).await;
    bench
        .fake
        .set_provider(provider(), FakeProvider::empty())
        .unwrap();
    bench.spool().prepare().unwrap();
    bench
        .spool()
        .write_pending(&bench.pending(NEXT, 0xA1))
        .unwrap();
    bench.helper_says(json!({ "phase": "watching", "target": NEXT, "nonce": NONCE }));
    let updates = bench.start();
    until_state(&updates, "applying").await;
    bench
        .node
        .running
        .remove_fabric(FabricIndex::new(1))
        .await
        .unwrap();
    bench.fake.add_fabric(fabric(1, 0xB2)).unwrap();
    bench
        .fake
        .set_provider(provider(), FakeProvider::empty())
        .unwrap();
    bench.helper_says(json!({
        "last": { "result": "installed", "from": RUNS, "to": NEXT, "at": unix_now() + 1 },
    }));
    until("the end", &updates, |status| {
        status["last"]["result"] == "installed"
    })
    .await;
    assert!(bench.fake.applied_updates().is_empty());
    assert_eq!(bench.spool().read_pending(), None);
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_offer_of_a_fabric_that_is_gone_is_no_offer_for_the_fabric_that_has_its_index() {
    let bench = Bench::new("reuse-offer", UpdateConfirmation::Local).await;
    bench.offer(NEXT);
    let updates = bench.start();
    until_state(&updates, "waiting-for-consent").await;
    let asked = bench.fake.provider_questions().len();

    // The fabric is removed, and another one gets its index, with a provider of the same
    // node id that offers the same version.
    bench
        .node
        .running
        .remove_fabric(FabricIndex::new(1))
        .await
        .unwrap();
    bench.fake.add_fabric(fabric(1, 0xB2)).unwrap();
    bench
        .fake
        .set_provider(provider(), FakeProvider::offering(bench.image(NEXT)))
        .unwrap();

    // Whether the service has noticed or not: the confirmation of the old offer asks nobody.
    assert_eq!(
        refused(
            updates
                .call(Request::Install {
                    version: number(NEXT).to_string()
                })
                .await
        ),
        RefusalKind::UnknownOffer
    );
    let status = until("the offer gone", &updates, |status| {
        status["offer"].is_null() && status["state"] == "idle"
    })
    .await;
    assert_eq!(status["providers"], json!([]));
    assert_eq!(bench.fake.provider_questions().len(), asked);
    assert!(!bench.handed_over());
    updates.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_attempt_ends_when_the_fabric_that_offered_is_gone_while_it_waits() {
    let bench = Bench::new("reuse-attempt", UpdateConfirmation::Administrator).await;
    bench.provide(FakeProvider {
        apply: ApplyAnswer::Wait {
            delay: Duration::from_secs(600),
        },
        ..FakeProvider::offering(bench.image(NEXT))
    });
    let updates = bench.start();
    until_state(&updates, "delayed-on-apply").await;

    // While the provider keeps the node waiting, its fabric is removed, and another one
    // gets its index, with a provider of the same node id that would let the image be
    // applied.
    bench
        .node
        .running
        .remove_fabric(FabricIndex::new(1))
        .await
        .unwrap();
    bench.fake.add_fabric(fabric(1, 0xB2)).unwrap();
    bench
        .fake
        .set_provider(provider(), FakeProvider::offering(bench.image(NEXT)))
        .unwrap();

    // The question with the token of the offer is not put to it, and nothing of the
    // attempt is kept under its name.
    let status = until_ended(&updates, "fabric removed").await;
    assert_eq!(status["last"]["result"], "discarded");
    assert!(!bench.handed_over());
    assert_eq!(bench.spool().read_pending(), None);
    assert!(!bench.spool().path(files::PART).exists());
    assert!(!bench.turn.is_own());
    updates.stop().await;
}

// --- Together with the updates of devices -------------------------------------------------

#[tokio::test(start_paused = true)]
async fn an_image_is_handed_over_only_once_no_device_is_being_updated() {
    let bench = Bench::new("turn", UpdateConfirmation::Administrator).await;
    assert!(bench.turn.device_begins(), "a device is being updated");
    bench.offer(NEXT);
    let updates = bench.start();

    // Asked, downloaded, checked, allowed: and then it waits.
    until_state(&updates, "applying").await;
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert!(!bench.handed_over());
    assert_eq!(bench.spool().read_pending(), None);
    assert!(bench.spool().path(files::PART).exists());

    bench.turn.device_ended();
    until_handed_over(&bench, &updates).await;
    assert!(
        !bench.turn.device_begins(),
        "and no device update begins from here on"
    );
    updates.stop().await;
}

// --- Secrets ------------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn the_update_token_is_shown_to_nobody() {
    let bench = Bench::new("token", UpdateConfirmation::Administrator).await;
    bench.offer(NEXT);
    let updates = bench.start();
    let while_applying = until_handed_over(&bench, &updates).await;
    let pending = bench.spool().read_pending().expect("the record");
    let token = pending.token.expose().clone();
    assert_eq!(token.len(), 8);

    let shown = [
        while_applying.to_string(),
        format!("{pending:?}"),
        updates.call(Request::Cancel).await.unwrap().to_string(),
        status(&updates).await.to_string(),
    ];
    let digits = hex(&token);
    let list = format!("{token:?}");
    for text in shown {
        assert!(!text.contains(&digits), "{text}");
        assert!(!text.contains(&digits.to_uppercase()), "{text}");
        assert!(!text.contains(&list), "{text}");
        assert!(!text.contains("bdx://"), "{text}");
    }
    updates.stop().await;
}

// --- Requests of the management API -------------------------------------------------------

#[cfg(feature = "mgmt-api")]
#[test]
fn a_request_of_the_api_is_read_strictly() {
    use super::request_from;
    let object = |value: Value| value.as_object().cloned().unwrap();
    let none = object(json!({}));
    assert_eq!(request_from("status", &none), Ok(Request::Status));
    assert_eq!(request_from("check", &none), Ok(Request::Check));
    assert_eq!(request_from("cancel", &none), Ok(Request::Cancel));
    assert_eq!(
        request_from("allow", &none),
        Ok(Request::Allow { minutes: None })
    );
    assert_eq!(
        request_from("allow", &object(json!({ "minutes": 20 }))),
        Ok(Request::Allow { minutes: Some(20) })
    );
    assert_eq!(
        request_from("install", &object(json!({ "version": "1.1.0" }))),
        Ok(Request::Install {
            version: String::from("1.1.0")
        })
    );
    for (op, arguments) in [
        ("allow", json!({ "minutes": "20" })),
        ("allow", json!({ "minutes": -1 })),
        ("allow", json!({ "minutes": 1.5 })),
        ("allow", json!({ "minutes": 4_294_967_296_u64 })),
        ("install", json!({})),
        ("install", json!({ "version": 7 })),
        ("install", json!({ "version": "" })),
        ("install", json!({ "version": "1".repeat(65) })),
        ("reboot", json!({})),
    ] {
        assert_eq!(
            request_from(op, &object(arguments.clone())).map_err(|refusal| refusal.kind),
            Err(RefusalKind::Invalid),
            "{op} {arguments}"
        );
    }
    // Every refusal has a code of its own, and is found by it.
    for kind in RefusalKind::ALL {
        assert_eq!(RefusalKind::from_code(kind.code()), Some(kind));
    }
    assert_eq!(RefusalKind::from_code("no such code"), None);
}
