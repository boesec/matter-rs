//! The fake engine as a node that takes updates of its own software, and the providers of
//! its tests.
//!
//! [`FakeEngine::taking_updates`] makes the node of a fake engine one that takes updates.
//! Its providers are scripts ([`FakeProvider`]): a test says what a provider has and how it
//! answers, writes it as the default of a fabric or has it announce itself, and looks at
//! what the node told it. The image is checked with the facade's own
//! [`ImageCheck`], as every engine checks it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use std::vec::Vec;

use super::update::RunningSha256;
use super::{FakeEngine, Shared, State};
use crate::engine::{BoxFuture, Event};
use crate::error::Error;
use crate::id::FabricIndex;
use crate::self_update::{
    AppliedUpdate, ApplyAnswer, FetchEnd, ImageCheck, ImageSink, ProviderAnswer, SelfUpdate,
    StateReason, UpdateOffer, UpdateProvider,
};
use crate::update::{DeviceFirmware, ImageHeader, RequestorState};

/// The size of the pieces the fake hands an image to its sink in.
const PIECE: usize = 1024;

/// What a provider of a test says when it is asked for an update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeQuery {
    /// It offers this image file, under the version its header states.
    Image(Vec<u8>),
    /// It is busy and wants to be asked again after this time.
    Busy(Duration),
    /// It has nothing.
    Nothing,
    /// It answers with a status.
    Refused,
}

/// A provider of a test: what it has, and how it answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeProvider {
    /// What it says when it is asked for an update.
    pub query: FakeQuery,
    /// Whether it leaves the consent of the user to a node that said it can ask.
    pub leaves_consent: bool,
    /// What it says when it is asked whether the image may be applied.
    pub apply: ApplyAnswer,
    /// After how many bytes it breaks a transfer off, if it does.
    pub breaks_after: Option<u64>,
}

impl FakeProvider {
    /// A provider that offers `image` and lets it be applied at once.
    #[must_use]
    pub const fn offering(image: Vec<u8>) -> Self {
        Self {
            query: FakeQuery::Image(image),
            leaves_consent: false,
            apply: ApplyAnswer::Proceed {
                delay: Duration::ZERO,
            },
            breaks_after: None,
        }
    }

    /// A provider that has nothing.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            query: FakeQuery::Nothing,
            leaves_consent: false,
            apply: ApplyAnswer::Discard,
            breaks_after: None,
        }
    }
}

/// A change of the state the node shows, as the product reported it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportedState {
    /// The state.
    pub state: RequestorState,
    /// Why it changed.
    pub reason: StateReason,
    /// The version the update installs, when the product said it.
    pub target_version: Option<u32>,
}

/// What a fake node that takes updates keeps.
#[derive(Debug)]
pub(super) struct Updates {
    /// The default provider of every fabric that has one.
    defaults: BTreeMap<FabricIndex, UpdateProvider>,
    /// The providers that answer, by who they are.
    providers: BTreeMap<(FabricIndex, u64), FakeProvider>,
    state: RequestorState,
    /// The progress of a transfer in percent, while one runs.
    progress: Option<u8>,
    reported: Vec<ReportedState>,
    /// What the node told its providers it applied.
    applied: Vec<AppliedUpdate>,
    /// How often a provider was asked for an update.
    questions: Vec<(UpdateProvider, bool)>,
    next_token: u8,
}

impl Updates {
    const fn new() -> Self {
        Self {
            defaults: BTreeMap::new(),
            providers: BTreeMap::new(),
            state: RequestorState::Idle,
            progress: None,
            reported: Vec::new(),
            applied: Vec::new(),
            questions: Vec::new(),
            next_token: 1,
        }
    }

    /// The node starts: what it shows begins anew, what it keeps stays.
    pub(super) fn started(&mut self) {
        self.state = RequestorState::Idle;
        self.progress = None;
    }

    /// A fabric is gone, and what belongs to it with it. Whether the default providers are
    /// other ones now.
    pub(super) fn fabric_removed(&mut self, fabric: FabricIndex) -> bool {
        self.providers.retain(|(of, _), _| *of != fabric);
        self.defaults.remove(&fabric).is_some()
    }

    /// The node is reset to its factory state.
    pub(super) fn reset(&mut self) {
        self.defaults.clear();
        self.providers.clear();
    }
}

impl FakeEngine {
    /// Makes the node of this engine one that takes updates of its own software.
    #[must_use]
    pub fn taking_updates(self) -> Self {
        self.shared.lock().updates = Some(Updates::new());
        self
    }

    fn with_updates<T>(
        &self,
        act: impl FnOnce(&mut State, &mut Updates) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut state = self.shared.lock();
        state.with_updates(act)
    }

    /// Puts a provider on the network of the test, or changes what it has and how it
    /// answers. A provider that is not there cannot be reached.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] on an engine that takes no updates,
    /// [`Error::UnknownFabric`] when the node is not on the fabric of the provider.
    pub fn set_provider(
        &self,
        provider: UpdateProvider,
        script: FakeProvider,
    ) -> Result<(), Error> {
        self.with_updates(|state, updates| {
            state.require_fabric(provider.fabric)?;
            updates
                .providers
                .insert((provider.fabric, provider.node.raw()), script);
            Ok(())
        })
    }

    /// Takes a provider off the network of the test.
    pub fn remove_provider(&self, provider: UpdateProvider) {
        let _ = self.with_updates(|_, updates| {
            updates
                .providers
                .remove(&(provider.fabric, provider.node.raw()));
            Ok(())
        });
    }

    /// Writes the default provider of a fabric as an administrator of that fabric does, or
    /// clears it with `None`. Reports [`Event::UpdateProvidersChanged`] when the list is
    /// another one afterwards.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] when no node runs, [`Error::Unsupported`] on an engine that
    /// takes no updates (a client of a real node is told that there is no such cluster),
    /// [`Error::UnknownFabric`] when the node is not on the fabric.
    pub fn write_default_provider(
        &self,
        fabric: FabricIndex,
        provider: Option<UpdateProvider>,
    ) -> Result<(), Error> {
        self.with_updates(|state, updates| {
            state.require_running()?;
            state.require_fabric(fabric)?;
            let before = updates.defaults.get(&fabric).copied();
            match provider {
                Some(provider) => {
                    updates
                        .defaults
                        .insert(fabric, UpdateProvider { fabric, ..provider });
                }
                None => {
                    updates.defaults.remove(&fabric);
                }
            }
            if before != updates.defaults.get(&fabric).copied() {
                state.push_event(Event::UpdateProvidersChanged);
            }
            Ok(())
        })
    }

    /// Has a provider announce itself to the node. Reports
    /// [`Event::UpdateProviderAnnounced`].
    ///
    /// # Errors
    ///
    /// As [`write_default_provider`](Self::write_default_provider).
    pub fn announce_provider(&self, provider: UpdateProvider) -> Result<(), Error> {
        self.with_updates(|state, _| {
            state.require_running()?;
            state.require_fabric(provider.fabric)?;
            state.push_event(Event::UpdateProviderAnnounced(provider));
            Ok(())
        })
    }

    /// The state of its update the node shows to its administrators, or `None` on an
    /// engine that takes no updates.
    #[must_use]
    pub fn update_state(&self) -> Option<RequestorState> {
        self.with_updates(|_, updates| Ok(updates.state)).ok()
    }

    /// The progress of a transfer the node shows, in percent.
    #[must_use]
    pub fn update_progress(&self) -> Option<u8> {
        self.with_updates(|_, updates| Ok(updates.progress))
            .ok()
            .flatten()
    }

    /// Every change of the state the node told its subscribers of, in order.
    #[must_use]
    pub fn reported_update_states(&self) -> Vec<ReportedState> {
        self.with_updates(|_, updates| Ok(updates.reported.clone()))
            .unwrap_or_default()
    }

    /// What the node told its providers it applied, in order.
    #[must_use]
    pub fn applied_updates(&self) -> Vec<AppliedUpdate> {
        self.with_updates(|_, updates| Ok(updates.applied.clone()))
            .unwrap_or_default()
    }

    /// The providers the node asked for an update, in order, each with whether the node
    /// said that it can ask its user.
    #[must_use]
    pub fn provider_questions(&self) -> Vec<(UpdateProvider, bool)> {
        self.with_updates(|_, updates| Ok(updates.questions.clone()))
            .unwrap_or_default()
    }
}

impl State {
    fn with_updates<T>(
        &mut self,
        act: impl FnOnce(&mut Self, &mut Updates) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let Some(mut updates) = self.updates.take() else {
            return Err(Error::Unsupported {
                operation: "updates of the node's own software",
            });
        };
        let result = act(self, &mut updates);
        self.updates = Some(updates);
        result
    }

    fn require_fabric(&self, fabric: FabricIndex) -> Result<(), Error> {
        if self.fabrics.contains_key(&fabric) {
            Ok(())
        } else {
            Err(Error::UnknownFabric(fabric))
        }
    }

    /// What the node runs, as its providers and the checks of an image see it.
    fn firmware(&self) -> Result<DeviceFirmware, Error> {
        let identity = self.identity.as_ref().ok_or(Error::NotRunning)?;
        Ok(DeviceFirmware {
            vendor_id: identity.vendor_id,
            product_id: identity.product_id,
            software_version: identity.software_version,
        })
    }

    /// The provider that answers as `provider`, when the node may ask it and it is there.
    fn reach(&mut self, provider: UpdateProvider) -> Result<FakeProvider, Error> {
        self.require_running()?;
        self.require_fabric(provider.fabric)?;
        self.with_updates(|_, updates| {
            updates
                .providers
                .get(&(provider.fabric, provider.node.raw()))
                .cloned()
                .ok_or(Error::ProviderUnreachable(provider))
        })
    }
}

/// The side of a running fake node that takes updates.
#[derive(Debug)]
pub(super) struct FakeSelfUpdate {
    pub(super) shared: Arc<Shared>,
}

impl FakeSelfUpdate {
    fn ask(&self, provider: UpdateProvider, can_consent: bool) -> Result<ProviderAnswer, Error> {
        let mut state = self.shared.lock();
        let script = state.reach(provider)?;
        let runs = state.firmware()?.software_version;
        state.with_updates(|_, updates| {
            updates.questions.push((provider, can_consent));
            Ok(match script.query {
                FakeQuery::Busy(delay) => ProviderAnswer::Busy { delay },
                FakeQuery::Nothing => ProviderAnswer::Nothing,
                FakeQuery::Refused => ProviderAnswer::Refused,
                FakeQuery::Image(image) => match ImageHeader::parse(&image) {
                    // A provider offers what is newer than what the node says it runs.
                    Ok(header) if header.software_version > runs => {
                        let token = vec![updates.next_token; 8];
                        updates.next_token = updates.next_token.wrapping_add(1);
                        ProviderAnswer::Offered(UpdateOffer {
                            provider,
                            version: header.software_version,
                            version_text: Some(header.software_version_string),
                            consent_needed: can_consent && script.leaves_consent,
                            token,
                            image: format!(
                                "bdx://{:016X}/fake-{}",
                                provider.node.raw(),
                                header.software_version
                            ),
                        })
                    }
                    Ok(_) => ProviderAnswer::Nothing,
                    // An offer of something that is no image: the version is the
                    // provider's word, and the file says otherwise when it is fetched.
                    Err(_) => ProviderAnswer::Offered(UpdateOffer {
                        provider,
                        version: runs.saturating_add(1),
                        version_text: None,
                        consent_needed: false,
                        token: vec![0xEE; 8],
                        image: format!("bdx://{:016X}/fake", provider.node.raw()),
                    }),
                },
            })
        })
    }

    async fn fetch(
        &self,
        offer: UpdateOffer,
        mut sink: Box<dyn ImageSink>,
        max_size: u64,
    ) -> Result<FetchEnd, Error> {
        let (script, firmware) = {
            let mut state = self.shared.lock();
            let script = match state.reach(offer.provider) {
                Ok(script) => script,
                Err(Error::ProviderUnreachable(_)) => {
                    return Ok(FetchEnd::Interrupted { fetched: 0 });
                }
                Err(error) => return Err(error),
            };
            (script, state.firmware()?)
        };
        let FakeQuery::Image(image) = script.query else {
            return Ok(FetchEnd::Interrupted { fetched: 0 });
        };
        let mut check = ImageCheck::new(firmware, offer.version, max_size);
        let mut digest = RunningSha256::default();
        let mut fetched = 0_u64;
        for piece in image.chunks(PIECE) {
            if script.breaks_after.is_some_and(|after| fetched >= after) {
                return Ok(FetchEnd::Interrupted { fetched });
            }
            // A fabric that is removed, and a node that stops, end the transfer.
            match self.shared.lock().reach(offer.provider) {
                Ok(_) => {}
                Err(Error::NotRunning) => return Err(Error::NotRunning),
                Err(_) => return Ok(FetchEnd::Interrupted { fetched }),
            }
            fetched += piece.len() as u64;
            let released = match check.take(piece) {
                Ok(released) => released,
                Err(end) => return Ok(end),
            };
            digest.update(released.payload);
            for part in [released.start.as_slice(), released.payload] {
                if part.is_empty() {
                    continue;
                }
                if let Err(error) = sink.write(part).await {
                    return Ok(FetchEnd::SinkFailed { reason: error.0 });
                }
            }
            let total = check.total_size().unwrap_or(0).max(1);
            let percent = u8::try_from(check.taken().saturating_mul(100) / total).unwrap_or(100);
            let _ = self.shared.lock().with_updates(|_, updates| {
                if updates.state == RequestorState::Downloading {
                    updates.progress = Some(percent.min(100));
                }
                Ok(())
            });
        }
        Ok(check.finish(&digest.finish()))
    }

    fn report(
        &self,
        state: RequestorState,
        reason: StateReason,
        target_version: Option<u32>,
    ) -> Result<(), Error> {
        let mut node = self.shared.lock();
        node.require_running()?;
        if matches!(state, RequestorState::Unknown | RequestorState::Other(_)) {
            return Err(Error::InvalidUpdateState(state));
        }
        node.with_updates(|_, updates| {
            if updates.state != state {
                updates.state = state;
                updates.progress = None;
                updates.reported.push(ReportedState {
                    state,
                    reason,
                    target_version,
                });
            }
            Ok(())
        })
    }
}

impl SelfUpdate for FakeSelfUpdate {
    fn providers(&self) -> BoxFuture<'_, Result<Vec<UpdateProvider>, Error>> {
        Box::pin(async move {
            let mut state = self.shared.lock();
            state.require_running()?;
            state.with_updates(|_, updates| Ok(updates.defaults.values().copied().collect()))
        })
    }

    fn ask_provider(
        &self,
        provider: UpdateProvider,
        can_consent: bool,
    ) -> BoxFuture<'_, Result<ProviderAnswer, Error>> {
        Box::pin(async move { self.ask(provider, can_consent) })
    }

    fn fetch(
        &self,
        offer: UpdateOffer,
        sink: Box<dyn ImageSink>,
        max_size: u64,
    ) -> BoxFuture<'_, Result<FetchEnd, Error>> {
        Box::pin(self.fetch(offer, sink, max_size))
    }

    fn ask_to_apply(&self, offer: UpdateOffer) -> BoxFuture<'_, Result<ApplyAnswer, Error>> {
        Box::pin(async move {
            let script = self.shared.lock().reach(offer.provider)?;
            Ok(script.apply)
        })
    }

    fn report_state(
        &self,
        state: RequestorState,
        reason: StateReason,
        target_version: Option<u32>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { self.report(state, reason, target_version) })
    }

    fn notify_applied(&self, applied: AppliedUpdate) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            let mut state = self.shared.lock();
            state.reach(applied.provider)?;
            state.with_updates(|_, updates| {
                updates.applied.push(applied);
                Ok(())
            })
        })
    }
}
