//! What the adapters of the service see of its updates, and the installation they may ask
//! for (`matter_rs_adapter_api::ServiceUpdateHub`).
//!
//! An adapter writes what it is shown where others read it, a broker for one. So it is shown
//! less than the operator's interfaces: no provider, no status of the helper, and of the last
//! attempt only the fixed names of its end and its reason. What is said about it in more
//! words can name an address, a path or a key.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use matter_rs_adapter_api::{
    AdapterId, EndedServiceUpdate, RunningServiceUpdate, ServiceUpdate, ServiceUpdateHost,
    ServiceUpdateHub, ServiceUpdateRefused, SoftwareVersion,
};
use matter_rs_config::{SelfUpdateConfig, UpdateConfirmation};
use matter_rs_engine::{BoxFuture, ImageSink, ImageWriteError};
use serde_json::{Value, json};
use tracing::info;

use super::{Off, Outcome, Request, SelfUpdates, Shown, Stage};

pub(super) fn lock(shown: &Mutex<Shown>) -> MutexGuard<'_, Shown> {
    shown.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How much of an image is here, of how much. The size is the one the file states about
/// itself, which the engine compares with the offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Download {
    done: u64,
    size: u64,
}

impl Download {
    pub(super) fn to_json(self) -> Value {
        json!({ "done": self.done, "size": self.size })
    }

    /// In whole percent; `None` for a file that says it is empty.
    fn percent(self) -> Option<u8> {
        let percent = u128::from(self.done.min(self.size)) * 100;
        u8::try_from(percent.checked_div(u128::from(self.size))?).ok()
    }
}

/// What is shown to the adapters, and where.
pub(super) struct Outward {
    pub(super) shown: Arc<Mutex<Shown>>,
    pub(super) hub: Option<Arc<ServiceUpdateHub>>,
    pub(super) confirm: UpdateConfirmation,
    pub(super) installed: SoftwareVersion,
}

impl Outward {
    /// What is shown while `version` is being downloaded.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn downloading(hub: &Arc<ServiceUpdateHub>, number: u32, text: &str) -> Self {
        Self {
            shown: Arc::new(Mutex::new(Shown {
                stage: Stage::Downloading,
                target: Some((number, Some(text.into()))),
                allowed_until: None,
                offered: None,
                last: None,
                download: None,
            })),
            hub: Some(Arc::clone(hub)),
            confirm: UpdateConfirmation::Administrator,
            installed: SoftwareVersion::default(),
        }
    }

    /// Shows the adapters what there is now.
    pub(super) fn show(&self) {
        let Some(hub) = &self.hub else {
            return;
        };
        // Set while the lock is held: what is shown last is what was there last.
        let shown = lock(&self.shown);
        let running = match shown.stage {
            Stage::Idle | Stage::Querying | Stage::DelayedOnQuery | Stage::WaitingForConsent => {
                None
            }
            Stage::Downloading
            | Stage::Checking
            | Stage::DelayedOnApply
            | Stage::Applying
            | Stage::RollingBack => {
                shown
                    .target
                    .clone()
                    .map(|(number, text)| RunningServiceUpdate {
                        version: SoftwareVersion { number, text },
                        step: shown.stage.name(),
                        percent: shown.download.and_then(Download::percent),
                    })
            }
        };
        hub.set(ServiceUpdate {
            off: None,
            confirm: self.confirm.name(),
            installed: self.installed.clone(),
            offered: shown.offered.clone(),
            running,
            last: shown.last.clone(),
        });
    }
}

/// What the adapters are shown of a service that takes no updates.
pub(super) fn off(why: &Off, config: &SelfUpdateConfig) -> ServiceUpdate {
    ServiceUpdate {
        off: Some(why.name()),
        confirm: config.confirm.name(),
        installed: SoftwareVersion {
            number: crate::identity::SOFTWARE_VERSION,
            text: Some(super::package_version()),
        },
        offered: None,
        running: None,
        last: None,
    }
}

/// A name of an end or a reason as this service and the helper write them: a few plain
/// words. The helper's come from its status file, which is external input: anything else is
/// not passed on.
fn fixed_name(name: &str) -> Option<&str> {
    (!name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic() || byte == b' ' || byte == b'-'))
    .then_some(name)
}

/// How an attempt ended, with the words of the updates of devices: `updated` is success, and
/// a name has no spaces.
pub(super) fn ended(outcome: &Outcome) -> EndedServiceUpdate {
    let end = match fixed_name(&outcome.result) {
        Some("installed") => String::from("updated"),
        Some(result) => result.replace(' ', "-"),
        None => String::from("unknown"),
    };
    EndedServiceUpdate {
        version: outcome.version.map(|number| SoftwareVersion {
            number,
            text: outcome.version_text.clone(),
        }),
        end,
        reason: outcome
            .reason
            .as_deref()
            .and_then(fixed_name)
            .map(String::from),
        ended: outcome.at,
    }
}

/// Where a Matter OTA file states its size: 8 bytes, little endian, behind the 4 bytes that
/// say what it is.
const SIZE_AT: usize = 4;
const START: usize = SIZE_AT + 8;

/// The sink of an image that counts what passes, for the progress.
pub(super) struct Counted<S> {
    sink: S,
    outward: Outward,
    /// The first bytes of the file, until the size is among them.
    start: Vec<u8>,
    done: u64,
    percent: Option<u8>,
}

impl<S> Counted<S> {
    pub(super) const fn new(sink: S, outward: Outward) -> Self {
        Self {
            sink,
            outward,
            start: Vec::new(),
            done: 0,
            percent: None,
        }
    }

    fn count(&mut self, piece: &[u8]) {
        self.done = self.done.saturating_add(piece.len() as u64);
        let missing = START.saturating_sub(self.start.len());
        self.start.extend(piece.iter().take(missing));
        let Some(size) = self
            .start
            .get(SIZE_AT..START)
            .and_then(|size| size.try_into().ok())
            .map(u64::from_le_bytes)
        else {
            return;
        };
        let download = Download {
            done: self.done,
            size,
        };
        {
            let mut shown = lock(&self.outward.shown);
            // A piece that is late, after the attempt was given up, says nothing.
            if shown.stage != Stage::Downloading {
                return;
            }
            shown.download = Some(download);
        }
        // The adapters hear of every whole percent, not of every kilobyte.
        let percent = download.percent();
        if percent != self.percent {
            self.percent = percent;
            self.outward.show();
        }
    }
}

impl<S: ImageSink> ImageSink for Counted<S> {
    fn write<'a>(&'a mut self, piece: &'a [u8]) -> BoxFuture<'a, Result<(), ImageWriteError>> {
        self.count(piece);
        self.sink.write(piece)
    }
}

/// The installation an adapter asks for. Weak: the adapters' supervisor holds this, and the
/// updates hold the node, which holds the supervisor.
pub(super) struct Installs(Weak<SelfUpdates>);

impl Installs {
    pub(super) fn of(updates: &Arc<SelfUpdates>) -> Self {
        Self(Arc::downgrade(updates))
    }
}

impl ServiceUpdateHost for Installs {
    fn install(
        &self,
        requester: &AdapterId,
        version: u32,
    ) -> BoxFuture<'static, Result<(), ServiceUpdateRefused>> {
        info!(%requester, version, "self-update: an installation is asked for by an adapter");
        let updates = Weak::clone(&self.0);
        Box::pin(async move {
            let refused = |reason: String| ServiceUpdateRefused { reason };
            let Some(updates) = updates.upgrade() else {
                return Err(refused(String::from("the service is stopping")));
            };
            // The same request the command line and the management API make.
            let request = Request::Install {
                version: version.to_string(),
            };
            match updates.call(request).await {
                Ok(_) => Ok(()),
                Err(refusal) => Err(refused(refusal.message)),
            }
        })
    }
}

/// Lets the adapters ask `updates` for an installation, as far as the hub allows them to.
pub(crate) fn serve(updates: &Arc<SelfUpdates>, hub: &ServiceUpdateHub) {
    hub.serve(Arc::new(Installs::of(updates)));
}

// On Linux only, like the update helper the service works with.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn outcome(result: &str, reason: Option<&str>) -> Outcome {
        Outcome {
            result: result.into(),
            reason: reason.map(String::from),
            detail: Some("see /var/lib/matter-rs-update and key 0123abcd".into()),
            version: Some(7),
            version_text: Some("0.0.7".into()),
            at: 12,
        }
    }

    #[test]
    fn only_fixed_names_leave_the_service() {
        for (result, reason, end, shown) in [
            ("installed", None, "updated", None),
            (
                "rolled back",
                Some("did not start"),
                "rolled-back",
                Some("did not start"),
            ),
            (
                "not confirmed",
                Some("not confirmed"),
                "not-confirmed",
                Some("not confirmed"),
            ),
            ("refused", Some("unknown key 0123abcd"), "refused", None),
            ("refused", Some("see /etc/passwd"), "refused", None),
            ("", Some(""), "unknown", None),
            ("<b>", Some(&"x".repeat(65)), "unknown", None),
        ] {
            let ended = ended(&outcome(result, reason));
            assert_eq!(ended.end, end, "{result}");
            assert_eq!(ended.reason.as_deref(), shown, "{result}");
            assert!(!format!("{ended:?}").contains("/var"));
        }
    }

    #[test]
    fn progress_is_whole_percent_of_what_the_file_says() {
        for (done, size, percent) in [
            (0, 10, Some(0)),
            (999, 1000, Some(99)),
            (1000, 1000, Some(100)),
            (2000, 1000, Some(100)),
            (u64::MAX, u64::MAX, Some(100)),
            (5, 0, None),
        ] {
            assert_eq!(Download { done, size }.percent(), percent, "{done} {size}");
        }
    }
}
