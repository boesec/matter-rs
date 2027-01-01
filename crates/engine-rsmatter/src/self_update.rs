//! The node as one that takes updates of its own software: rs-matter's OTA requestor behind
//! the facade's `SelfUpdate`.
//!
//! The cluster is rs-matter's `OtaRequestorHandler`, with its registry of providers and the
//! state it shows; the questions to a provider, the download and the notification afterwards
//! are rs-matter's too (`Provider::query`, `Exchange::download`, `Provider::apply_update`,
//! `Provider::notify_applied`). What is here is what joins them to the facade: the calls of
//! the product arrive as [`Command`]s, wait in the node's [`State`] and are taken one after
//! the other by the job of the [`Requestor`], which is the handler of the cluster and so runs
//! with the node's other handlers on the engine thread.
//!
//! A node that was not told to take updates has the handler in its chain, because the chain
//! is a type, and nothing else: the root endpoint does not list the cluster, so no request
//! reaches the handler; the handler passes nothing on to rs-matter's, not even the start of
//! the node, so nothing is read from or written to the storage; and its job is a future that
//! never wakes.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::num::NonZeroU8;
use std::sync::Arc;
use std::time::Duration;

use embassy_time::Timer;
use matter_rs_engine::{
    AppliedUpdate, ApplyAnswer, BoxFuture, DeviceFirmware, EndpointId, Error, Event, FabricIndex,
    FetchEnd, ImageCheck, ImageSink, NodeId, ProductId, ProviderAnswer, RequestorState, SelfUpdate,
    StateReason, UpdateOffer, UpdateProvider, VendorId,
};
use rs_matter::Matter;
use rs_matter::bdx::BdxDownloadInitiator as _;
use rs_matter::crypto::{Crypto, CryptoSensitive, Digest};
use rs_matter::dm::clusters::ota_prov::{DownloadProtocolEnum, OtaApplyOutcome, StatusEnum};
use rs_matter::dm::clusters::ota_req::{
    ClusterHandler as _, HandlerAdaptor, OTA_MAX_BLOCK_SIZE, OtaRequestorHandler, OtaState,
    OtaUpdate, Provider, Providers, UpdateStateEnum, parse_bdx_url,
};
use rs_matter::dm::endpoints::ROOT_ENDPOINT_ID;
use rs_matter::dm::{
    Cluster, Dataver, DmError, Handler, HandlerContext, InvokeContext, InvokeReply, LifecycleOp,
    MatchContext, NonBlockingHandler, ReadContext, ReadReply, WriteContext,
};
use rs_matter::error::{Error as RsError, ErrorCode};
use rs_matter::sc::ExchangeInitiator as _;
use rs_matter::transport::exchange::Exchange;
use rs_matter::utils::futures::{Either, select};
use rs_matter::utils::sync::Notification;

use crate::channel::{Reply, Request, Shared};

/// The OTA Software Update Requestor cluster as the node serves it.
pub(crate) const CLUSTER: Cluster<'static> = OtaRequestorHandler::CLUSTER;

/// The shortest and the longest token a provider may name an update by.
const TOKEN_LEN: core::ops::RangeInclusive<usize> = 8..=32;

/// The longest version text of an offer.
const MAX_VERSION_TEXT: usize = 64;

/// How many bytes of an image are handed to the sink at a time: a block of a transfer.
const PIECE: usize = OTA_MAX_BLOCK_SIZE as usize;

/// How long the node waits for a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Patience {
    /// For a question and its answer, the session it needs included.
    pub(crate) answer: Duration,
    /// For the next block of an image. The specification gives a transfer five minutes
    /// of silence.
    pub(crate) block: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self {
            answer: Duration::from_secs(90),
            block: Duration::from_secs(300),
        }
    }
}

/// A call of the product, with the slot for its answer.
pub(crate) enum Command {
    Providers(Reply<Result<Vec<UpdateProvider>, Error>>),
    Ask {
        provider: UpdateProvider,
        can_consent: bool,
        reply: Reply<Result<ProviderAnswer, Error>>,
    },
    Fetch {
        offer: UpdateOffer,
        sink: Box<dyn ImageSink>,
        max_size: u64,
        reply: Reply<Result<FetchEnd, Error>>,
    },
    Apply {
        offer: UpdateOffer,
        reply: Reply<Result<ApplyAnswer, Error>>,
    },
    Report {
        state: RequestorState,
        reason: StateReason,
        target_version: Option<u32>,
        reply: Reply<Result<(), Error>>,
    },
    Notify {
        applied: AppliedUpdate,
        reply: Reply<Result<(), Error>>,
    },
}

impl Command {
    /// Answers the call with `error`.
    pub(crate) fn fail(self, error: Error) {
        match self {
            Self::Providers(reply) => reply.complete(Err(error)),
            Self::Ask { reply, .. } => reply.complete(Err(error)),
            Self::Fetch { reply, .. } => reply.complete(Err(error)),
            Self::Apply { reply, .. } => reply.complete(Err(error)),
            Self::Report { reply, .. } | Self::Notify { reply, .. } => reply.complete(Err(error)),
        }
    }
}

/// What the node keeps as one that takes updates: rs-matter's registry of providers and the
/// state the cluster shows, and the calls of the product that wait. It lives with the node,
/// on the engine thread.
pub(crate) struct State {
    on: bool,
    patience: Patience,
    providers: Providers,
    ota: OtaState,
    waiting: RefCell<VecDeque<Command>>,
    arrived: Notification,
}

impl State {
    /// The state of a node that takes updates when `on`, and of one that does not.
    pub(crate) fn new(on: bool, patience: Patience) -> Self {
        Self {
            on,
            patience,
            providers: Providers::new(),
            ota: OtaState::new(ROOT_ENDPOINT_ID),
            waiting: RefCell::new(VecDeque::new()),
            arrived: Notification::new(),
        }
    }

    /// The default providers of the node's fabrics, in the order of the fabric indexes.
    fn defaults(&self) -> Vec<UpdateProvider> {
        let mut defaults: Vec<UpdateProvider> = (0..self.providers.len())
            .filter_map(|index| self.providers.get(index))
            .map(from_rs)
            .collect();
        defaults.sort_by_key(|provider| provider.fabric);
        defaults
    }

    /// Takes a call of the product: the list of providers is answered at once, everything
    /// else waits for the job of the requestor.
    pub(crate) fn take(&self, command: Command) {
        if !self.on {
            command.fail(Error::Unsupported {
                operation: "updates of the node's own software",
            });
            return;
        }
        match command {
            Command::Providers(reply) => reply.complete(Ok(self.defaults())),
            other => {
                self.waiting.borrow_mut().push_back(other);
                self.arrived.notify();
            }
        }
    }

    /// The next call that waits.
    async fn next(&self) -> Command {
        loop {
            if let Some(command) = self.waiting.borrow_mut().pop_front() {
                return command;
            }
            self.arrived.wait().await;
        }
    }
}

/// A provider as the facade names it.
fn from_rs(provider: Provider) -> UpdateProvider {
    UpdateProvider {
        fabric: FabricIndex::new(provider.fab_idx.get()),
        node: NodeId::new(provider.node_id),
        endpoint: EndpointId::new(provider.endpoint),
    }
}

/// The state as rs-matter names it; `None` for what no node reports of itself.
const fn to_rs(state: RequestorState) -> Option<UpdateStateEnum> {
    Some(match state {
        RequestorState::Idle => UpdateStateEnum::Idle,
        RequestorState::Querying => UpdateStateEnum::Querying,
        RequestorState::DelayedOnQuery => UpdateStateEnum::DelayedOnQuery,
        RequestorState::Downloading => UpdateStateEnum::Downloading,
        RequestorState::Applying => UpdateStateEnum::Applying,
        RequestorState::DelayedOnApply => UpdateStateEnum::DelayedOnApply,
        RequestorState::RollingBack => UpdateStateEnum::RollingBack,
        RequestorState::DelayedOnUserConsent => UpdateStateEnum::DelayedOnUserConsent,
        RequestorState::Unknown | RequestorState::Other(_) => return None,
    })
}

/// What a provider said when it was asked for an update, field by field as its answer
/// carries them.
pub(crate) struct Answered<'a> {
    pub(crate) status: StatusEnum,
    pub(crate) delay_secs: Option<u32>,
    pub(crate) image_uri: Option<&'a str>,
    pub(crate) version: Option<u32>,
    pub(crate) version_text: Option<&'a str>,
    pub(crate) token: Option<&'a [u8]>,
    pub(crate) consent_needed: Option<bool>,
}

/// What the answer of `provider` means to a node that runs version `runs`.
///
/// An offer is one only when it has everything a node needs to take it: a version newer
/// than the node's, a token of a length a token may have, and an image the node fetches
/// over BDX from the provider itself. Where the image is matters to nobody's safety (the
/// product checks the signature of what it installs), but a node fetches from the node it
/// asked, whose fabric it is on; an address elsewhere is no offer.
pub(crate) fn answer_of(
    provider: UpdateProvider,
    runs: u32,
    said: &Answered<'_>,
) -> ProviderAnswer {
    match said.status {
        StatusEnum::Busy => ProviderAnswer::Busy {
            delay: Duration::from_secs(u64::from(said.delay_secs.unwrap_or(0))),
        },
        StatusEnum::NotAvailable => ProviderAnswer::Nothing,
        StatusEnum::DownloadProtocolNotSupported => ProviderAnswer::Refused,
        StatusEnum::UpdateAvailable => {
            let (Some(uri), Some(version), Some(token)) =
                (said.image_uri, said.version, said.token)
            else {
                return ProviderAnswer::Refused;
            };
            let from_provider =
                parse_bdx_url(uri).is_ok_and(|(node, _)| node == provider.node.raw());
            let text_fits = said
                .version_text
                .is_none_or(|text| text.len() <= MAX_VERSION_TEXT);
            if !from_provider || !TOKEN_LEN.contains(&token.len()) || !text_fits {
                return ProviderAnswer::Refused;
            }
            if version <= runs {
                return ProviderAnswer::Nothing;
            }
            ProviderAnswer::Offered(UpdateOffer {
                provider,
                version,
                version_text: said.version_text.map(str::to_owned),
                consent_needed: said.consent_needed.unwrap_or(false),
                token: token.to_vec(),
                image: uri.to_owned(),
            })
        }
    }
}

/// Whether `error` says that the provider was silent, and not that it said no.
fn is_silence(error: &RsError) -> bool {
    matches!(
        error.code(),
        ErrorCode::TxTimeout
            | ErrorCode::RxTimeout
            | ErrorCode::NoSession
            | ErrorCode::NoExchange
            | ErrorCode::NoNetworkInterface
            | ErrorCode::MdnsError
            | ErrorCode::StdIoError
    )
}

fn to_embassy(duration: Duration) -> embassy_time::Duration {
    embassy_time::Duration::from_millis(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
}

/// `work`, or `None` when it takes longer than `limit`.
async fn within<T>(limit: Duration, work: impl Future<Output = T>) -> Option<T> {
    match select(work, Timer::after(to_embassy(limit))).await {
        Either::First(done) => Some(done),
        Either::Second(()) => None,
    }
}

/// The requestor of a node: rs-matter's cluster, and the job that takes the calls of the
/// product. On a node that takes no updates it is neither listed nor at work.
pub(crate) struct Requestor<'a> {
    matter: &'a Matter<'a>,
    state: &'a State,
    shared: &'a Arc<Shared>,
    cluster: HandlerAdaptor<OtaRequestorHandler<'a>>,
    /// In the tests of the controller's updates, the scripted device this node is instead.
    #[cfg(all(test, feature = "controller"))]
    scripted: Option<crate::controller::update_device::Device<'a>>,
}

impl<'a> Requestor<'a> {
    pub(crate) fn new(
        matter: &'a Matter<'a>,
        state: &'a State,
        shared: &'a Arc<Shared>,
        dataver: Dataver,
    ) -> Self {
        Self {
            matter,
            state,
            shared,
            cluster: OtaRequestorHandler::new(dataver, matter, &state.providers, &state.ota)
                .adapt(),
            #[cfg(all(test, feature = "controller"))]
            scripted: None,
        }
    }

    /// Makes the node the scripted device of the tests of the controller's updates: a
    /// root endpoint has one requestor cluster, and the chain one handler for it.
    #[cfg(all(test, feature = "controller"))]
    pub(crate) fn scripted(mut self, device: crate::controller::update_device::Device<'a>) -> Self {
        self.scripted = Some(device);
        self
    }

    /// The answer of a node that takes no updates, should a request ever reach it.
    fn serving(&self) -> Result<(), DmError> {
        if self.state.on {
            Ok(())
        } else {
            Err(RsError::from(ErrorCode::ClusterNotFound).into())
        }
    }

    /// What the node runs, as its Basic Information cluster says it.
    fn firmware(&self) -> DeviceFirmware {
        let details = self.matter.dev_det();
        DeviceFirmware {
            vendor_id: VendorId::new(details.vid),
            product_id: ProductId::new(details.pid),
            software_version: details.sw_ver,
        }
    }

    /// The provider as rs-matter names it, when the node is on its fabric.
    fn target(&self, provider: UpdateProvider) -> Result<Provider, Error> {
        let unknown = Error::UnknownFabric(provider.fabric);
        let fabric = NonZeroU8::new(provider.fabric.raw()).ok_or_else(|| unknown.clone())?;
        let joined = self
            .matter
            .with_state(|state| state.fabrics.iter().any(|known| known.fab_idx() == fabric));
        if !joined {
            return Err(unknown);
        }
        Ok(Provider {
            fab_idx: fabric,
            node_id: provider.node.raw(),
            endpoint: provider.endpoint.raw(),
        })
    }

    /// Sets up the session with `provider`, so that what fails afterwards is the provider's
    /// answer and not the way to it.
    async fn reach(
        &self,
        ctx: &impl HandlerContext,
        provider: UpdateProvider,
    ) -> Result<Provider, Error> {
        let target = self.target(provider)?;
        let reached =
            Exchange::initiate(self.matter, ctx.crypto(), target.fab_idx, target.node_id).await;
        match reached {
            Ok(_) => Ok(target),
            Err(error) => {
                log::debug!("the update provider {provider} was not reached: {error:?}");
                Err(Error::ProviderUnreachable(provider))
            }
        }
    }

    async fn ask(
        &self,
        ctx: &impl HandlerContext,
        provider: UpdateProvider,
        can_consent: bool,
    ) -> Result<ProviderAnswer, Error> {
        let target = self.reach(ctx, provider).await?;
        let runs = self.firmware().software_version;
        let answered = target
            .query(
                self.matter,
                ctx.crypto(),
                &[DownloadProtocolEnum::BDXSynchronous],
                None,
                can_consent,
                |response| {
                    let token = response.update_token()?;
                    Ok(answer_of(
                        provider,
                        runs,
                        &Answered {
                            status: response.status()?,
                            delay_secs: response.delayed_action_time()?,
                            image_uri: response.image_uri()?,
                            version: response.software_version()?,
                            version_text: response.software_version_string()?,
                            token: token.as_ref().map(|token| token.0),
                            consent_needed: response.user_consent_needed()?,
                        },
                    ))
                },
            )
            .await;
        match answered {
            Ok(answer) => Ok(answer),
            Err(error) if is_silence(&error) => Err(Error::ProviderUnreachable(provider)),
            Err(error) => {
                log::debug!("the update provider {provider} answered no question: {error:?}");
                Ok(ProviderAnswer::Refused)
            }
        }
    }

    async fn apply(
        &self,
        ctx: &impl HandlerContext,
        offer: &UpdateOffer,
    ) -> Result<ApplyAnswer, Error> {
        let target = self.reach(ctx, offer.provider).await?;
        let seconds = |secs: u32| Duration::from_secs(u64::from(secs));
        match target
            .apply_update(self.matter, ctx.crypto(), &offer.token, offer.version)
            .await
        {
            Ok(OtaApplyOutcome::Proceed { delay_secs }) => Ok(ApplyAnswer::Proceed {
                delay: seconds(delay_secs),
            }),
            Ok(OtaApplyOutcome::Await { delay_secs }) => Ok(ApplyAnswer::Wait {
                delay: seconds(delay_secs),
            }),
            Ok(OtaApplyOutcome::Discontinue) => Ok(ApplyAnswer::Discard),
            Err(error) if is_silence(&error) => Err(Error::ProviderUnreachable(offer.provider)),
            // A provider that takes the question no more has nothing to be applied.
            Err(error) => {
                log::debug!(
                    "the update provider {} took no question about applying: {error:?}",
                    offer.provider
                );
                Ok(ApplyAnswer::Discard)
            }
        }
    }

    async fn notify(
        &self,
        ctx: &impl HandlerContext,
        applied: &AppliedUpdate,
    ) -> Result<(), Error> {
        let target = self.reach(ctx, applied.provider).await?;
        match target
            .notify_applied(self.matter, ctx.crypto(), &applied.token, applied.version)
            .await
        {
            Ok(()) => Ok(()),
            Err(error) if is_silence(&error) => {
                log::debug!(
                    "the update provider {} was not told of the new version: {error:?}",
                    applied.provider
                );
                Err(Error::ProviderUnreachable(applied.provider))
            }
            // It was reached and does not want to know: it may have ended the update when
            // it saw the new version itself. Saying it again changes nothing.
            Err(error) => {
                log::info!(
                    "the update provider {} took no message about the new version: {error:?}",
                    applied.provider
                );
                Ok(())
            }
        }
    }

    /// Fetches the image of `offer` into `sink`. `progress` is told how many percent of
    /// the file have arrived, whenever that is another number.
    async fn fetch(
        &self,
        ctx: &impl HandlerContext,
        offer: &UpdateOffer,
        sink: &mut dyn ImageSink,
        max_size: u64,
        mut progress: impl FnMut(u8),
    ) -> Result<FetchEnd, Error> {
        let target = self.target(offer.provider)?;
        let nothing = FetchEnd::Interrupted { fetched: 0 };
        // The image is fetched from the provider that offered it, and from nobody else.
        let designator = match parse_bdx_url(&offer.image) {
            Ok((node, designator)) if node == target.node_id => designator,
            _ => return Ok(nothing),
        };
        let patience = self.state.patience;
        let opened = within(patience.answer, async {
            let exchange =
                Exchange::initiate(self.matter, ctx.crypto(), target.fab_idx, target.node_id)
                    .await?;
            exchange
                .download(designator.as_bytes(), None, OTA_MAX_BLOCK_SIZE)
                .await
        })
        .await;
        let Some(Ok(mut reader)) = opened else {
            return Ok(nothing);
        };
        if reader.len().is_some_and(|stated| stated > max_size) {
            return Ok(FetchEnd::TooLarge { limit: max_size });
        }

        let crypto = ctx.crypto();
        let Ok(mut hash) = crypto.hash() else {
            return Err(Error::Engine(String::from(
                "the engine could not compute a digest",
            )));
        };
        let mut check = ImageCheck::new(self.firmware(), offer.version, max_size);
        let mut piece = [0_u8; PIECE];
        let mut shown = None;
        loop {
            let count = match within(patience.block, reader.read(&mut piece)).await {
                Some(Ok(count)) => count,
                silent => {
                    log::debug!(
                        "the transfer of the update image ended after {} bytes: {:?}",
                        check.taken(),
                        silent.map(|read| read.map_err(|error| error.code()))
                    );
                    return Ok(FetchEnd::Interrupted {
                        fetched: check.taken(),
                    });
                }
            };
            if count == 0 {
                break;
            }
            let released = match check.take(&piece[..count]) {
                Ok(released) => released,
                Err(end) => return Ok(end),
            };
            if hash.update(released.payload).is_err() {
                return Err(Error::Engine(String::from(
                    "the engine could not compute a digest",
                )));
            }
            for part in [released.start.as_slice(), released.payload] {
                if part.is_empty() {
                    continue;
                }
                if let Err(error) = sink.write(part).await {
                    return Ok(FetchEnd::SinkFailed { reason: error.0 });
                }
            }
            if let Some(total) = check.total_size().filter(|total| *total > 0) {
                let percent = u8::try_from(check.taken().saturating_mul(100) / total)
                    .unwrap_or(100)
                    .min(100);
                if shown != Some(percent) {
                    shown = Some(percent);
                    progress(percent);
                }
            }
        }
        let mut digest = CryptoSensitive::<32>::new();
        if hash.finish(&mut digest).is_err() {
            return Err(Error::Engine(String::from(
                "the engine could not compute a digest",
            )));
        }
        Ok(check.finish(digest.access()))
    }

    /// Tells the product which providers announced themselves and when the default
    /// providers are other ones; never completes.
    async fn watch(&self) {
        let mut known = self.state.defaults();
        loop {
            self.state.providers.wait_changed().await;
            for provider in self.state.providers.take_announced() {
                self.shared
                    .push_event(Event::UpdateProviderAnnounced(from_rs(provider)));
            }
            let now = self.state.defaults();
            if now != known {
                known = now;
                self.shared.push_event(Event::UpdateProvidersChanged);
            }
        }
    }

    /// Takes the calls of the product, one after the other; never completes.
    async fn serve(&self, ctx: &impl HandlerContext) {
        let patience = self.state.patience.answer;
        // What the node shows of an update in progress: rs-matter's session, which tells
        // the subscribers of every change and is idle again when it ends.
        let mut session: Option<OtaUpdate<'_, _>> = None;
        let mut shows = RequestorState::Idle;
        loop {
            match self.state.next().await {
                // Answered where it arrived.
                Command::Providers(reply) => reply.complete(Ok(self.state.defaults())),
                Command::Ask {
                    provider,
                    can_consent,
                    reply,
                } => {
                    let asked = within(patience, self.ask(ctx, provider, can_consent));
                    if let Either::First(answer) = select(asked, reply.abandoned()).await {
                        reply.complete(answer.unwrap_or(Err(Error::ProviderUnreachable(provider))));
                    }
                }
                Command::Apply { offer, reply } => {
                    let asked = within(patience, self.apply(ctx, &offer));
                    if let Either::First(answer) = select(asked, reply.abandoned()).await {
                        reply.complete(
                            answer.unwrap_or(Err(Error::ProviderUnreachable(offer.provider))),
                        );
                    }
                }
                Command::Notify { applied, reply } => {
                    let told = within(patience, self.notify(ctx, &applied));
                    if let Either::First(told) = select(told, reply.abandoned()).await {
                        reply.complete(
                            told.unwrap_or(Err(Error::ProviderUnreachable(applied.provider))),
                        );
                    }
                }
                Command::Fetch {
                    offer,
                    mut sink,
                    max_size,
                    reply,
                } => {
                    let downloading = session
                        .as_ref()
                        .filter(|_| shows == RequestorState::Downloading);
                    let fetched = self.fetch(ctx, &offer, &mut *sink, max_size, |percent| {
                        if let Some(session) = downloading {
                            session.downloading(Some(percent));
                        }
                    });
                    if let Either::First(end) = select(fetched, reply.abandoned()).await {
                        if let (Some(session), Ok(FetchEnd::Interrupted { fetched })) =
                            (downloading, &end)
                        {
                            session.download_failed(*fetched, None);
                        }
                        reply.complete(end);
                    }
                }
                Command::Report {
                    state,
                    reason,
                    target_version,
                    reply,
                } => {
                    let Some(reported) = to_rs(state) else {
                        reply.complete(Err(Error::InvalidUpdateState(state)));
                        continue;
                    };
                    if state != shows {
                        shows = state;
                        if state == RequestorState::Idle {
                            // Ended well, the session says so; dropped, it says that the
                            // update failed. rs-matter has no way to say that the provider
                            // did not answer in time: that is a failure to subscribers.
                            if let Some(ended) = session.take()
                                && reason == StateReason::Success
                            {
                                ended.complete();
                            }
                        } else {
                            let session =
                                session.get_or_insert_with(|| self.state.ota.initiate_update(ctx));
                            if let Some(version) = target_version {
                                session.set_target_version(version);
                            }
                            session.report(reported, None);
                        }
                    }
                    reply.complete(Ok(()));
                }
            }
        }
    }
}

impl Handler for Requestor<'_> {
    fn read(&self, ctx: impl ReadContext, reply: impl ReadReply) -> Result<(), DmError> {
        #[cfg(all(test, feature = "controller"))]
        if let Some(scripted) = &self.scripted {
            return scripted.read(ctx, reply);
        }
        self.serving()?;
        self.cluster.read(ctx, reply)
    }

    fn write(&self, ctx: impl WriteContext) -> Result<(), DmError> {
        #[cfg(all(test, feature = "controller"))]
        if let Some(scripted) = &self.scripted {
            return scripted.write(ctx);
        }
        self.serving()?;
        self.cluster.write(ctx)
    }

    fn invoke(&self, ctx: impl InvokeContext, reply: impl InvokeReply) -> Result<(), DmError> {
        #[cfg(all(test, feature = "controller"))]
        if let Some(scripted) = &self.scripted {
            return scripted.invoke(ctx, reply);
        }
        self.serving()?;
        self.cluster.invoke(ctx, reply)
    }

    fn bump_dataver(&self, ctx: impl MatchContext) {
        #[cfg(all(test, feature = "controller"))]
        if let Some(scripted) = &self.scripted {
            return scripted.bump_dataver(ctx);
        }
        self.cluster.bump_dataver(ctx);
    }

    fn lifecycle(&self, ctx: impl HandlerContext, op: LifecycleOp) -> Result<(), RsError> {
        #[cfg(all(test, feature = "controller"))]
        if let Some(scripted) = &self.scripted {
            return scripted.lifecycle(ctx, op);
        }
        if self.state.on {
            self.cluster.lifecycle(ctx, op)
        } else {
            Ok(())
        }
    }

    async fn run(&self, ctx: impl HandlerContext) -> Result<(), RsError> {
        #[cfg(all(test, feature = "controller"))]
        if let Some(scripted) = &self.scripted {
            return scripted.run(ctx).await;
        }
        if !self.state.on {
            return std::future::pending().await;
        }
        select(self.watch(), self.serve(&ctx)).await;
        Ok(())
    }
}

impl NonBlockingHandler for Requestor<'_> {}

/// The running node of an engine as one that takes updates, for a product that does not
/// hold the node itself: the role that owns the node hands on what it knows of, and the
/// part of a product that takes updates is not a role. [`RsMatterEngine::own_updates`]
/// gives it.
///
/// [`side`](OwnUpdates::side) is what [`Running::self_update`] of that node gives, and
/// [`next_signal`](OwnUpdates::next_signal) repeats the two events about providers that
/// the node also gives to whoever pulls its events. Both end with the node.
///
/// [`RsMatterEngine::own_updates`]: crate::RsMatterEngine::own_updates
/// [`Running::self_update`]: matter_rs_engine::Running::self_update
pub struct OwnUpdates {
    handle: Handle,
}

impl OwnUpdates {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        Self {
            handle: Handle { shared },
        }
    }

    /// The node as one that takes updates.
    #[must_use]
    pub fn side(&self) -> &dyn SelfUpdate {
        &self.handle
    }

    /// Waits for the next [`Event::UpdateProviderAnnounced`] or
    /// [`Event::UpdateProvidersChanged`] of the node. Of more than 64 that nobody took,
    /// the oldest are dropped.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`] once the node has stopped.
    pub fn next_signal(&self) -> BoxFuture<'_, Result<Event, Error>> {
        Box::pin(std::future::poll_fn(|cx| {
            self.handle.shared.poll_update_signal(cx)
        }))
    }
}

impl core::fmt::Debug for OwnUpdates {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OwnUpdates").finish_non_exhaustive()
    }
}

/// The side of a running node that takes updates: every method queues a call for the
/// engine thread.
pub(crate) struct Handle {
    pub(crate) shared: Arc<Shared>,
}

impl Handle {
    fn call<T>(
        &self,
        make: impl FnOnce(Reply<Result<T, Error>>) -> Command,
    ) -> BoxFuture<'_, Result<T, Error>>
    where
        T: Send + 'static,
    {
        let (reply, answer) = Reply::new();
        let queued = self.shared.enqueue(Request::SelfUpdate(make(reply)));
        Box::pin(async move {
            queued?;
            answer.await.unwrap_or(Err(Error::NotRunning))
        })
    }
}

impl SelfUpdate for Handle {
    fn providers(&self) -> BoxFuture<'_, Result<Vec<UpdateProvider>, Error>> {
        self.call(Command::Providers)
    }

    fn ask_provider(
        &self,
        provider: UpdateProvider,
        can_consent: bool,
    ) -> BoxFuture<'_, Result<ProviderAnswer, Error>> {
        self.call(|reply| Command::Ask {
            provider,
            can_consent,
            reply,
        })
    }

    fn fetch(
        &self,
        offer: UpdateOffer,
        sink: Box<dyn ImageSink>,
        max_size: u64,
    ) -> BoxFuture<'_, Result<FetchEnd, Error>> {
        self.call(|reply| Command::Fetch {
            offer,
            sink,
            max_size,
            reply,
        })
    }

    fn ask_to_apply(&self, offer: UpdateOffer) -> BoxFuture<'_, Result<ApplyAnswer, Error>> {
        self.call(|reply| Command::Apply { offer, reply })
    }

    fn report_state(
        &self,
        state: RequestorState,
        reason: StateReason,
        target_version: Option<u32>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.call(|reply| Command::Report {
            state,
            reason,
            target_version,
            reply,
        })
    }

    fn notify_applied(&self, applied: AppliedUpdate) -> BoxFuture<'_, Result<(), Error>> {
        self.call(|reply| Command::Notify { applied, reply })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROVIDER: UpdateProvider = UpdateProvider {
        fabric: FabricIndex::new(2),
        node: NodeId::new(0x0001_B669),
        endpoint: EndpointId::new(0),
    };
    const URI: &str = "bdx://000000000001B669/image";
    const TOKEN: [u8; 8] = [7; 8];

    /// A complete offer of version 5.
    fn available<'a>() -> Answered<'a> {
        Answered {
            status: StatusEnum::UpdateAvailable,
            delay_secs: None,
            image_uri: Some(URI),
            version: Some(5),
            version_text: Some("0.0.5"),
            token: Some(&TOKEN),
            consent_needed: None,
        }
    }

    #[test]
    fn a_complete_offer_of_a_newer_version_is_an_offer() {
        assert_eq!(
            answer_of(PROVIDER, 4, &available()),
            ProviderAnswer::Offered(UpdateOffer {
                provider: PROVIDER,
                version: 5,
                version_text: Some(String::from("0.0.5")),
                consent_needed: false,
                token: TOKEN.to_vec(),
                image: String::from(URI),
            })
        );
        let consent = Answered {
            consent_needed: Some(true),
            version_text: None,
            ..available()
        };
        let ProviderAnswer::Offered(offer) = answer_of(PROVIDER, 4, &consent) else {
            panic!("no offer");
        };
        assert!(offer.consent_needed);
        assert_eq!(offer.version_text, None);
    }

    #[test]
    fn the_version_the_node_runs_and_older_ones_are_nothing() {
        for runs in [5, 6, u32::MAX] {
            assert_eq!(
                answer_of(PROVIDER, runs, &available()),
                ProviderAnswer::Nothing
            );
        }
    }

    #[test]
    fn an_offer_that_lacks_what_a_node_needs_is_refused() {
        let long_token = [1_u8; 33];
        let long_text = "v".repeat(65);
        let broken = [
            Answered {
                image_uri: None,
                ..available()
            },
            Answered {
                version: None,
                ..available()
            },
            Answered {
                token: None,
                ..available()
            },
            Answered {
                token: Some(&TOKEN[..7]),
                ..available()
            },
            Answered {
                token: Some(&long_token),
                ..available()
            },
            Answered {
                version_text: Some(&long_text),
                ..available()
            },
            // An image somewhere else than at the provider that was asked.
            Answered {
                image_uri: Some("bdx://000000000001B66A/image"),
                ..available()
            },
            Answered {
                image_uri: Some("https://example.com/image"),
                ..available()
            },
            Answered {
                image_uri: Some(""),
                ..available()
            },
        ];
        for said in &broken {
            // Refused whatever the node runs: an older version does not make it nothing.
            for runs in [4, 5] {
                assert_eq!(answer_of(PROVIDER, runs, said), ProviderAnswer::Refused);
            }
        }
    }

    #[test]
    fn the_other_answers_have_their_names() {
        let busy = Answered {
            status: StatusEnum::Busy,
            delay_secs: Some(90),
            ..available()
        };
        assert_eq!(
            answer_of(PROVIDER, 4, &busy),
            ProviderAnswer::Busy {
                delay: Duration::from_secs(90)
            }
        );
        let busy = Answered {
            delay_secs: None,
            ..busy
        };
        assert_eq!(
            answer_of(PROVIDER, 4, &busy),
            ProviderAnswer::Busy {
                delay: Duration::ZERO
            }
        );
        let none = Answered {
            status: StatusEnum::NotAvailable,
            ..available()
        };
        assert_eq!(answer_of(PROVIDER, 4, &none), ProviderAnswer::Nothing);
        let protocol = Answered {
            status: StatusEnum::DownloadProtocolNotSupported,
            ..available()
        };
        assert_eq!(answer_of(PROVIDER, 4, &protocol), ProviderAnswer::Refused);
    }

    #[test]
    fn every_state_a_node_reports_is_one_of_the_cluster() {
        for raw in 1..=8 {
            let state = RequestorState::from_raw(raw);
            assert_eq!(
                to_rs(state).map(|state| state as u8),
                Some(raw),
                "{state:?}"
            );
        }
        assert_eq!(to_rs(RequestorState::Unknown), None);
        assert_eq!(to_rs(RequestorState::Other(9)), None);
    }

    #[test]
    fn a_node_that_takes_no_updates_answers_no_call() {
        let state = State::new(false, Patience::default());
        let (reply, answer) = Reply::new();
        state.take(Command::Providers(reply));
        assert!(matches!(
            matter_rs_engine::testing::block_on(answer),
            Some(Err(Error::Unsupported { .. }))
        ));
        assert!(state.waiting.borrow().is_empty());
    }
}
