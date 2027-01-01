//! The steps of an update, from the offer to the committed version or back.
//!
//! One call of [`run`] is one start of the helper. Without a journal it looks for an offer:
//!
//! 1. Copy the offer into the helper's directory and verify the copy: signature, manifest,
//!    size and digest; then whether it is for this installation: architecture, a newer
//!    version, a version installed that the update can be undone to, not a version that
//!    failed here before. Anything else is refused, and nothing was changed.
//! 2. `staged`: cut the package out of the copy, hashing it again; compare what the package
//!    says it is with the manifest; build the way back from the installed files; let the new
//!    program check the configuration, not as root.
//! 3. `prepared`, then `installing`: the package manager installs the package. Its
//!    maintainer script restarts the service.
//! 4. `watching`: within [`Timing::start_window`] the service must be active and have
//!    written its sign of life with the nonce of this attempt; then it must stay up for
//!    [`Timing::stable`] with the same main process.
//! 5. `committed`, or `rolling-back`: the way back is installed, the version is put on the
//!    list of failed versions, then `rolled-back`.
//!
//! With a journal it goes on from the phase the journal names:
//!
//! | Phase | After a power loss |
//! |---|---|
//! | `staged` | verify the copy again and prepare again, if the installed version is still the one the update began with |
//! | `prepared` | install, on the same condition |
//! | `installing` | let the package manager finish what it began; watch if the new version is installed, otherwise install again |
//! | `watching` | start the service and watch again from zero |
//! | `committed`, `rolled-back` | tidy up |
//! | `rolling-back` | go back again |
//!
//! A journal that cannot be read is removed and reported; it is never guessed at.

use std::io::{self, Read, Write as _};
use std::time::Duration;

use matter_rs_update_image::{
    PACKAGE, PackageCheck, Target, Trust, Verified, software_version_of, verify_image,
};

use crate::journal::{Journal, Phase};
use crate::status::{Finished, Status};
use crate::system::{
    Ineligible, InstallOutcome, Installation, PackageState, Refusal, System, Which,
};
use crate::text::{nonce_text, one_line};
use crate::tools::{failed_bytes, failed_versions};

/// The space an installation needs beside four times the length of the image: the copy,
/// the package, the way back and the unpacked files.
const SPARE_SPACE: u64 = 64_000_000;

/// How much of the copy is read at a time.
const PIECE: usize = 64 * 1024;

/// How long the helper waits, and for what.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// How long the new version has to become active and write its sign of life.
    pub start_window: Duration,
    /// How long it must stay up after that, with the same main process.
    pub stable: Duration,
    /// How often the helper looks.
    pub poll: Duration,
    /// How long it waits before it asks a busy package manager again.
    pub busy_retry: Duration,
    /// How long it waits for a busy package manager before it gives an update up.
    pub busy_limit: Duration,
    /// The shortest time a start of the helper takes. The unit that starts the helper
    /// starts it again while an offer exists; an offer that is refused at once, again and
    /// again, would otherwise trip its start limit.
    pub linger: Duration,
    /// How long it waits for the service to take an offer back that it refused and cannot
    /// remove. The service does so once it has read the refusal, and after ten minutes in
    /// any case.
    pub leftover: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            start_window: Duration::from_secs(120),
            stable: Duration::from_secs(60),
            poll: Duration::from_secs(1),
            busy_retry: Duration::from_secs(15),
            busy_limit: Duration::from_secs(600),
            linger: Duration::from_secs(3),
            leftover: Duration::from_secs(15 * 60),
        }
    }
}

/// What the helper is: its version, the keys it trusts and how long it waits.
#[derive(Debug, Clone, Copy)]
pub struct Helper<'a> {
    /// The version of the helper, for the status file.
    pub version: &'a str,
    /// Whether this is a build for tests.
    pub test_build: bool,
    /// Whether the unit that starts the helper for an offer is switched on; the status
    /// file says so to the service.
    pub enabled: bool,
    /// The keys an image must be signed with.
    pub trust: Trust<'a>,
    /// The directory offers are taken from, for the status file.
    pub offers: &'a str,
    /// How long it waits.
    pub timing: Timing,
}

/// How a start of the helper ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// There was no offer and no journal.
    Nothing,
    /// The offer was refused; nothing was installed.
    Refused(Refusal),
    /// The new version is installed and stays.
    Installed {
        /// The version before.
        from: String,
        /// The version now.
        to: String,
    },
    /// The new version did not work; the version before is installed again.
    RolledBack {
        /// The version that is installed again.
        from: String,
        /// The version that failed.
        to: String,
        /// The fixed name of what failed.
        reason: String,
    },
    /// The installed version changed under an update that was interrupted; the helper left
    /// everything as it found it.
    Abandoned {
        /// What was found.
        detail: String,
    },
    /// Neither version could be brought into a working state, or the journal was
    /// unreadable. A person has to look.
    Broken {
        /// What was found.
        detail: String,
    },
}

/// One start of the helper on `system`: goes on with an interrupted update, or takes an
/// offer.
pub fn run<S: System>(system: &mut S, helper: &Helper<'_>) -> Outcome {
    let started = system.now();
    let mut run = Run {
        status: Status {
            helper: helper.version.to_owned(),
            test_build: helper.test_build,
            enabled: helper.enabled,
            keys: helper
                .trust
                .keys()
                .iter()
                .map(|key| key.id().to_string())
                .collect(),
            offers: helper.offers.to_owned(),
            ..Status::default()
        },
        system,
        helper,
    };
    if helper.test_build {
        run.system
            .log("TEST BUILD: this helper trusts a test key and must never be installed");
    }
    let outcome = run.go();
    let elapsed = run.system.now().saturating_sub(started);
    if let Some(rest) = helper.timing.linger.checked_sub(elapsed) {
        run.system.sleep(rest);
    }
    outcome
}

/// A start of the helper in progress.
struct Run<'a, S: System> {
    system: &'a mut S,
    helper: &'a Helper<'a>,
    status: Status,
}

impl<S: System> Run<'_, S> {
    fn go(&mut self) -> Outcome {
        match self.system.read_journal() {
            Ok(None) => self.fresh(),
            Ok(Some(bytes)) => match Journal::parse(&bytes) {
                Some(journal) => self.resume(journal),
                None => self.unreadable_journal("it is not a journal of this helper"),
            },
            Err(error) => self.unreadable_journal(&error.kind().to_string()),
        }
    }

    // ---- an offer -----------------------------------------------------------------------

    fn fresh(&mut self) -> Outcome {
        let length = match self.system.stage_offer() {
            Ok(None) => return Outcome::Nothing,
            Ok(Some(length)) => length,
            Err(refusal) => return self.refuse_offer(refusal, None),
        };
        let (installation, installed) = match self.eligible() {
            Ok(found) => found,
            Err(why) => {
                self.status.not_ready = Some(why.name().to_owned());
                return self.refuse_offer(Refusal::new("not eligible", why.name()), None);
            }
        };
        self.status.installed = Some(installation.version.clone());
        self.system.log(&format!("an offer of {length} bytes"));
        let verified = match self.verify_staged() {
            Ok(verified) => verified,
            Err(refusal) => return self.refuse_offer(refusal, None),
        };
        let to = verified.manifest.version.clone();
        if let Err(refusal) = self.applies(&verified, &installation, installed) {
            return self.refuse_offer(refusal, Some(to));
        }
        if !self.system.service().active {
            return self.refuse_offer(
                Refusal::new(
                    "service not running",
                    "the service must run when it is updated, so that the new version can be \
                     watched",
                ),
                Some(to),
            );
        }
        let nonce = match self.system.nonce() {
            Ok(nonce) => nonce_text(nonce),
            Err(error) => {
                return self.refuse_offer(
                    Refusal::new(
                        "helper failed",
                        format!("no random bytes: {}", error.kind()),
                    ),
                    Some(to),
                );
            }
        };
        let journal = Journal {
            phase: Phase::Staged,
            nonce,
            from: installation.version,
            to: to.clone(),
            reason: None,
        };
        if let Err(error) = self.system.write_journal(&journal.to_bytes()) {
            return self.refuse_offer(journal_refusal(&error), Some(to));
        }
        self.system.remove_offer();
        self.system.checkpoint(Phase::Staged);
        self.prepare(journal, &verified)
    }

    /// Whether this installation takes updates, with the installed version as a number.
    fn eligible(&mut self) -> Result<(Installation, u32), Ineligible> {
        if self.helper.trust.is_empty() {
            return Err(Ineligible::NoReleaseKey);
        }
        let installation = self.system.installation()?;
        match software_version_of(&installation.version) {
            // 0.0.0 is the version of a build that is no release.
            Some(number) if number > 1 => Ok((installation, number)),
            _ => Err(Ineligible::DevelopmentBuild),
        }
    }

    /// The whole check of the copy: an image, signed by a trusted key, with the package the
    /// manifest describes.
    fn verify_staged(&mut self) -> Result<Verified, Refusal> {
        let (mut reader, length) = self.system.staged().map_err(|error| read_refusal(&error))?;
        Ok(verify_image(&mut reader, length, &self.helper.trust)?)
    }

    /// Whether the verified image is for this installation.
    fn applies(
        &mut self,
        verified: &Verified,
        installation: &Installation,
        installed: u32,
    ) -> Result<(), Refusal> {
        let manifest = &verified.manifest;
        manifest.applies_to(&Target {
            arch: installation.arch,
            installed,
        })?;
        if failed_versions(&self.system.read_failed()).contains(&manifest.version) {
            return Err(Refusal::new(
                "failed before",
                format!(
                    "version {} did not start here; `matter-rs-update forget-failed` allows \
                     it again",
                    manifest.version
                ),
            ));
        }
        // The number in the manifest and the text of the package manager must agree on what
        // is newer: the package manager is the one that installs.
        if !self
            .system
            .is_newer(&manifest.version, &installation.version)
        {
            return Err(Refusal::new(
                "not newer",
                format!(
                    "the package manager does not order {} after {}",
                    manifest.version, installation.version
                ),
            ));
        }
        Ok(())
    }

    // ---- the steps ----------------------------------------------------------------------

    fn prepare(&mut self, journal: Journal, verified: &Verified) -> Outcome {
        self.publish(&journal);
        if let Err(refusal) = self.prepared(verified) {
            return self.abort(&journal, refusal);
        }
        let journal = Journal {
            phase: Phase::Prepared,
            ..journal
        };
        if let Err(error) = self.system.write_journal(&journal.to_bytes()) {
            return self.abort(&journal, journal_refusal(&error));
        }
        self.system.checkpoint(Phase::Prepared);
        self.install(journal)
    }

    /// Everything between the verified copy and the installation; nothing of it changes
    /// what is installed.
    fn prepared(&mut self, verified: &Verified) -> Result<(), Refusal> {
        let length = self.cut_package(verified)?;
        let manifest = &verified.manifest;
        let fields = self
            .system
            .package_fields()
            .map_err(|said| Refusal::new("package mismatch", said))?;
        if fields.package != PACKAGE
            || fields.version != manifest.version
            || fields.architecture != manifest.arch.debian()
        {
            return Err(Refusal::new(
                "package mismatch",
                format!(
                    "the package says it is {} {} for {}, the manifest {PACKAGE} {} for {}",
                    one_line(&fields.package, 64),
                    one_line(&fields.version, 64),
                    one_line(&fields.architecture, 64),
                    manifest.version,
                    manifest.arch.debian()
                ),
            ));
        }
        let needed = length.saturating_mul(4).saturating_add(SPARE_SPACE);
        match self.system.free_space() {
            Ok(free) if free >= needed => {}
            Ok(free) => {
                return Err(Refusal::new(
                    "no space",
                    format!("{free} bytes are free, the update needs {needed}"),
                ));
            }
            Err(error) => {
                return Err(Refusal::new(
                    "no space",
                    format!("the free space is unknown: {}", error.kind()),
                ));
            }
        }
        self.system
            .build_way_back()
            .map_err(|said| Refusal::new("cannot build the way back", said))?;
        self.system
            .preflight()
            .map_err(|said| Refusal::new("pre-flight failed", said))
    }

    /// Cuts the package out of the copy. The bytes are hashed again as they are written,
    /// and the file gets the name the package manager is given only when size and digest
    /// are those of the signed manifest. Returns the length of the copy.
    fn cut_package(&mut self, verified: &Verified) -> Result<u64, Refusal> {
        let manifest = &verified.manifest;
        let (mut reader, length) = self.system.staged().map_err(|error| read_refusal(&error))?;
        let mut piece = vec![0_u8; PIECE];
        let mut to_skip = verified.package_offset;
        while to_skip > 0 {
            let want = usize::try_from(to_skip).map_or(PIECE, |rest| rest.min(PIECE));
            let read = read_some(&mut reader, &mut piece[..want]).map_err(|e| read_refusal(&e))?;
            if read == 0 {
                return Err(Refusal::new(
                    "size mismatch",
                    "the copy ends before the package",
                ));
            }
            to_skip -= read as u64;
        }
        let mut sink = self
            .system
            .package_sink()
            .map_err(|error| write_refusal(&error))?;
        let mut check = PackageCheck::new();
        loop {
            let read = read_some(&mut reader, &mut piece).map_err(|e| read_refusal(&e))?;
            if read == 0 {
                break;
            }
            check.update(&piece[..read]);
            if check.seen() > manifest.package_size {
                return Err(Refusal::new(
                    "size mismatch",
                    "the copy is longer than the package",
                ));
            }
            sink.write_all(&piece[..read])
                .map_err(|error| write_refusal(&error))?;
        }
        check.finish(manifest)?;
        sink.keep().map_err(|error| write_refusal(&error))?;
        Ok(length)
    }

    fn install(&mut self, journal: Journal) -> Outcome {
        self.system.clear_alive();
        let journal = Journal {
            phase: Phase::Installing,
            ..journal
        };
        if let Err(error) = self.system.write_journal(&journal.to_bytes()) {
            return self.abort(&journal, journal_refusal(&error));
        }
        // The new version reads the nonce from the status file, so it is there before the
        // package manager starts the new version.
        self.publish(&journal);
        self.system.checkpoint(Phase::Installing);
        self.system
            .log(&format!("installing {} over {}", journal.to, journal.from));
        match self.install_patiently(Which::Update, true) {
            InstallOutcome::Done => self.installed(journal),
            // Nothing was changed: the update is given up, not marked as failed.
            InstallOutcome::Busy => self.abort(
                &journal,
                Refusal::new(
                    "package manager busy",
                    "another program held the lock of the package manager for too long",
                ),
            ),
            InstallOutcome::Failed(said) => self.roll_back(journal, "installation failed", &said),
        }
    }

    /// Asks the package manager until it is not busy; with `limited`, for
    /// [`Timing::busy_limit`] at most.
    fn install_patiently(&mut self, which: Which, limited: bool) -> InstallOutcome {
        let started = self.system.now();
        let mut told = false;
        loop {
            match self.system.install(which) {
                InstallOutcome::Busy => {
                    let waited = self.system.now().saturating_sub(started);
                    if limited && waited >= self.helper.timing.busy_limit {
                        return InstallOutcome::Busy;
                    }
                    if !told {
                        self.system.log("the package manager is busy; waiting");
                        told = true;
                    }
                    self.system.sleep(self.helper.timing.busy_retry);
                }
                outcome => return outcome,
            }
        }
    }

    /// The package manager has installed the new version.
    fn installed(&mut self, journal: Journal) -> Outcome {
        if !self.system.new_helper_works() {
            return self.roll_back(
                journal,
                "helper self-test failed",
                "the helper of the new version does not start or trusts no key",
            );
        }
        let journal = Journal {
            phase: Phase::Watching,
            ..journal
        };
        // If this cannot be written the journal still says `installing`, and going on from
        // there leads here again.
        let _ = self.system.write_journal(&journal.to_bytes());
        self.publish(&journal);
        self.system.checkpoint(Phase::Watching);
        self.watch(journal)
    }

    fn watch(&mut self, journal: Journal) -> Outcome {
        let timing = self.helper.timing;
        let started = self.system.now();
        // A service that ends and is started again by its unit looks active now and then.
        // It is told from one that runs and only stays silent by its main process.
        let mut first_pid = None;
        let mut came_and_went = false;
        let service = loop {
            let service = self.system.service();
            if service.active {
                came_and_went |= *first_pid.get_or_insert(service.main_pid) != service.main_pid;
            } else {
                came_and_went |= first_pid.is_some();
            }
            let alive = self
                .system
                .alive()
                .is_some_and(|alive| alive.answers(&journal.nonce, &journal.to));
            if service.active && alive {
                break service;
            }
            if self.system.now().saturating_sub(started) >= timing.start_window {
                let (reason, detail) = if service.active && !came_and_went {
                    (
                        "did not report alive",
                        "the service is active but did not write its sign of life",
                    )
                } else if came_and_went {
                    (
                        "did not start",
                        "the service ended and was started again, over and over",
                    )
                } else {
                    ("did not start", "the service did not become active")
                };
                return self.roll_back(journal, reason, detail);
            }
            self.system.sleep(timing.poll);
        };
        self.system.log(&format!(
            "{} is alive; watching it for {} seconds",
            journal.to,
            timing.stable.as_secs()
        ));
        let alive_at = self.system.now();
        while self.system.now().saturating_sub(alive_at) < timing.stable {
            self.system.sleep(timing.poll);
            let now = self.system.service();
            if !now.active || now.main_pid != service.main_pid {
                return self.roll_back(
                    journal,
                    "did not stay up",
                    "the service stopped or was started again while it was watched",
                );
            }
        }
        let journal = Journal {
            phase: Phase::Committed,
            ..journal
        };
        // If this cannot be written the update is watched again after a power loss.
        let _ = self.system.write_journal(&journal.to_bytes());
        self.system.checkpoint(Phase::Committed);
        self.finish_committed(&journal)
    }

    fn finish_committed(&mut self, journal: &Journal) -> Outcome {
        self.system
            .log(&format!("{} is installed and stays", journal.to));
        self.status.installed = Some(journal.to.clone());
        self.finished(Finished {
            result: "installed",
            reason: None,
            detail: None,
            from: Some(journal.from.clone()),
            to: Some(journal.to.clone()),
            at: 0,
        });
        self.system.clear_work();
        self.system.remove_journal();
        Outcome::Installed {
            from: journal.from.clone(),
            to: journal.to.clone(),
        }
    }

    // ---- the way back -------------------------------------------------------------------

    fn roll_back(&mut self, journal: Journal, reason: &'static str, detail: &str) -> Outcome {
        self.system.log(&format!(
            "going back to {}: {reason}: {}",
            journal.from,
            one_line(detail, 300)
        ));
        let journal = Journal {
            phase: Phase::RollingBack,
            reason: Some(reason.to_owned()),
            ..journal
        };
        // If this cannot be written the journal names an earlier phase, and going on from
        // there finds the same failure again.
        let _ = self.system.write_journal(&journal.to_bytes());
        self.mark_failed(&journal.to);
        self.publish(&journal);
        self.system.checkpoint(Phase::RollingBack);
        self.go_back(journal, Some(one_line(detail, 300)))
    }

    fn mark_failed(&mut self, version: &str) {
        let mut failed = failed_versions(&self.system.read_failed());
        if !failed.iter().any(|known| known == version) {
            failed.push(version.to_owned());
            // Through the reader once more, which keeps the list short.
            let failed = failed_versions(&failed_bytes(&failed));
            self.system.write_failed(&failed_bytes(&failed));
        }
    }

    fn go_back(&mut self, journal: Journal, detail: Option<String>) -> Outcome {
        // A package that is installed in the version before needs nothing from the package
        // manager: its files are those of that version.
        if self.system.package_state() != PackageState::Installed(journal.from.clone()) {
            // Without a limit: giving up here would leave a version that does not work. The
            // journal stays, so the helper is started again if it is stopped meanwhile.
            if let InstallOutcome::Failed(said) = self.install_patiently(Which::WayBack, false) {
                self.system.configure();
                if self.system.package_state() != PackageState::Installed(journal.from.clone()) {
                    return self.broken(&journal, &said);
                }
            }
        }
        self.system.start_service();
        let timing = self.helper.timing;
        let started = self.system.now();
        let mut active = self.system.service().active;
        while !active && self.system.now().saturating_sub(started) < timing.start_window {
            self.system.sleep(timing.poll);
            active = self.system.service().active;
        }
        let journal = Journal {
            phase: Phase::RolledBack,
            ..journal
        };
        // If this cannot be written the helper goes back once more, which changes nothing.
        let _ = self.system.write_journal(&journal.to_bytes());
        self.system.checkpoint(Phase::RolledBack);
        let detail = if active {
            detail
        } else {
            Some(format!(
                "{}; the service is not active after the way back",
                detail.unwrap_or_default()
            ))
        };
        self.finish_rolled_back(&journal, detail)
    }

    fn finish_rolled_back(&mut self, journal: &Journal, detail: Option<String>) -> Outcome {
        let reason = journal
            .reason
            .clone()
            .unwrap_or_else(|| "unknown".to_owned());
        self.system.log(&format!(
            "{} is installed again; {} is not tried again",
            journal.from, journal.to
        ));
        self.status.installed = Some(journal.from.clone());
        self.finished(Finished {
            result: "rolled back",
            reason: Some(reason.clone()),
            detail,
            from: Some(journal.from.clone()),
            to: Some(journal.to.clone()),
            at: 0,
        });
        self.system.clear_work();
        self.system.remove_journal();
        Outcome::RolledBack {
            from: journal.from.clone(),
            to: journal.to.clone(),
            reason,
        }
    }

    /// The version before could not be installed again. The way back is kept for a person.
    fn broken(&mut self, journal: &Journal, said: &str) -> Outcome {
        let detail = format!(
            "{} could not be installed again after {} failed ({}): {}; its package is kept as \
             work/rollback.deb in the directory of the helper",
            journal.from,
            journal.to,
            journal.reason.as_deref().unwrap_or("unknown"),
            one_line(said, 300)
        );
        self.system.log(&format!("broken: {detail}"));
        self.status.installed = None;
        self.finished(Finished {
            result: "broken",
            reason: Some("no version works".to_owned()),
            detail: Some(detail.clone()),
            from: Some(journal.from.clone()),
            to: Some(journal.to.clone()),
            at: 0,
        });
        self.system.remove_journal();
        Outcome::Broken { detail }
    }

    // ---- after a power loss -------------------------------------------------------------

    fn resume(&mut self, journal: Journal) -> Outcome {
        self.system.log(&format!(
            "going on with the update from {} to {} at `{}`",
            journal.from, journal.to, journal.phase
        ));
        let state = self.system.package_state();
        if let PackageState::Installed(version) = &state {
            self.status.installed = Some(version.clone());
        }
        let unchanged = state == PackageState::Installed(journal.from.clone());
        match journal.phase {
            Phase::Staged => {
                // The offer of this very update, if the power went before it was removed.
                self.system.remove_offer();
                if !unchanged {
                    return self.abandon(&journal, &state);
                }
                match self.verify_staged() {
                    Ok(verified) if verified.manifest.version == journal.to => {
                        self.prepare(journal, &verified)
                    }
                    Ok(_) => {
                        let refusal = Refusal::new(
                            "helper failed",
                            "the copy is not the image of the journal",
                        );
                        self.abort(&journal, refusal)
                    }
                    Err(refusal) => self.abort(&journal, refusal),
                }
            }
            Phase::Prepared if unchanged => self.install(journal),
            Phase::Prepared => self.abandon(&journal, &state),
            Phase::Installing => {
                self.publish(&journal);
                self.system.configure();
                if self.system.package_state() == PackageState::Installed(journal.to.clone()) {
                    self.system.start_service();
                    return self.installed(journal);
                }
                // Half installed, or not begun: the same package once more. Without a limit:
                // the package may be in a state that only this ends.
                match self.install_patiently(Which::Update, false) {
                    InstallOutcome::Done => {
                        // The maintainer script restarts a service that runs. After a power
                        // loss in the middle of an installation it may not have come up.
                        self.system.start_service();
                        self.installed(journal)
                    }
                    InstallOutcome::Busy | InstallOutcome::Failed(_) => {
                        self.roll_back(journal, "installation failed", "after a power loss")
                    }
                }
            }
            Phase::Watching => {
                if state != PackageState::Installed(journal.to.clone()) {
                    return self.abandon(&journal, &state);
                }
                self.publish(&journal);
                self.system.start_service();
                self.watch(journal)
            }
            Phase::Committed => self.finish_committed(&journal),
            Phase::RollingBack => {
                self.mark_failed(&journal.to);
                self.publish(&journal);
                self.go_back(journal, None)
            }
            Phase::RolledBack => self.finish_rolled_back(&journal, None),
        }
    }

    /// Someone else changed the package while an update was interrupted.
    fn abandon(&mut self, journal: &Journal, state: &PackageState) -> Outcome {
        let detail = match state {
            PackageState::Installed(version) => format!(
                "the update from {} to {} was interrupted at `{}`, and version {version} is \
                 installed now",
                journal.from, journal.to, journal.phase
            ),
            PackageState::Unfinished => format!(
                "the update from {} to {} was interrupted at `{}`, and the package is not \
                 properly installed now",
                journal.from, journal.to, journal.phase
            ),
        };
        self.system.log(&format!("abandoned: {detail}"));
        self.finished(Finished {
            result: "abandoned",
            reason: Some("installed version changed".to_owned()),
            detail: Some(detail.clone()),
            from: Some(journal.from.clone()),
            to: Some(journal.to.clone()),
            at: 0,
        });
        self.system.remove_journal();
        self.system.clear_work();
        Outcome::Abandoned { detail }
    }

    fn unreadable_journal(&mut self, why: &str) -> Outcome {
        let detail = format!("the journal of the helper cannot be read: {why}");
        self.system.log(&format!("broken: {detail}"));
        if let PackageState::Installed(version) = self.system.package_state() {
            self.status.installed = Some(version);
        }
        self.finished(Finished {
            result: "broken",
            reason: Some("journal unreadable".to_owned()),
            detail: Some(detail.clone()),
            from: None,
            to: None,
            at: 0,
        });
        // Without it the helper would be started for it for ever.
        self.system.remove_journal();
        Outcome::Broken { detail }
    }

    // ---- refusing and telling -----------------------------------------------------------

    /// Refuses an offer before a journal exists.
    /// The status is written first: once the offer is gone the helper is not started
    /// again, and a power loss in between must not leave the refusal untold.
    fn refuse_offer(&mut self, refusal: Refusal, to: Option<String>) -> Outcome {
        let outcome = self.refused(refusal, to);
        let removed = self.system.remove_offer();
        self.system.clear_work();
        if !removed {
            self.wait_for_the_service();
        }
        outcome
    }

    /// Waits until an offer that was refused and is still there is taken back. The unit
    /// starts the helper for as long as one lies there: a helper that cannot even remove it
    /// would be started for it over and over.
    fn wait_for_the_service(&mut self) {
        self.system
            .log("the offer cannot be removed; waiting for the service to take it back");
        let Timing { poll, leftover, .. } = self.helper.timing;
        let until = self.system.now().saturating_add(leftover);
        while self.system.offer_lies() && self.system.now() < until {
            self.system.sleep(poll);
        }
    }

    /// Gives an update up before anything was installed. The status is written first, for
    /// the same reason; then the journal goes before the files: a power loss after that
    /// leaves files nobody reads, not a journal without its files.
    fn abort(&mut self, journal: &Journal, refusal: Refusal) -> Outcome {
        let outcome = self.refused(refusal, Some(journal.to.clone()));
        self.system.remove_journal();
        self.system.clear_work();
        outcome
    }

    fn refused(&mut self, refusal: Refusal, to: Option<String>) -> Outcome {
        self.system.log(&format!(
            "refused: {}: {}",
            refusal.name,
            one_line(&refusal.detail, 300)
        ));
        self.finished(Finished {
            result: "refused",
            reason: Some(refusal.name.to_owned()),
            detail: Some(one_line(&refusal.detail, 300)),
            from: self.status.installed.clone(),
            to,
            at: 0,
        });
        Outcome::Refused(refusal)
    }

    /// Writes the status of an update in progress.
    fn publish(&mut self, journal: &Journal) {
        self.status.phase = Some(journal.phase);
        self.status.target = Some(journal.to.clone());
        self.status.nonce = Some(journal.nonce.clone());
        self.status.last = None;
        self.write_status();
    }

    /// Writes the status of an attempt that is over.
    fn finished(&mut self, mut last: Finished) {
        last.at = self.system.wall();
        self.status.phase = None;
        self.status.target = None;
        self.status.nonce = None;
        self.status.last = Some(last);
        self.write_status();
    }

    fn write_status(&mut self) {
        self.status.failed = failed_versions(&self.system.read_failed());
        let json = self.status.to_json();
        self.system.write_status(&json);
    }
}

/// Reads into `buffer`, again when interrupted.
fn read_some(reader: &mut dyn Read, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            other => return other,
        }
    }
}

fn read_refusal(error: &io::Error) -> Refusal {
    Refusal::new(
        "helper failed",
        format!("the copy of the offer cannot be read: {}", error.kind()),
    )
}

fn write_refusal(error: &io::Error) -> Refusal {
    Refusal::new(
        "helper failed",
        format!("the package cannot be written: {}", error.kind()),
    )
}

fn journal_refusal(error: &io::Error) -> Refusal {
    Refusal::new(
        "helper failed",
        format!("the journal cannot be written: {}", error.kind()),
    )
}
