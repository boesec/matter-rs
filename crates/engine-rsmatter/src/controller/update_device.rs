//! The device of the in-process tests of firmware updates: a node of this engine that takes
//! updates with rs-matter's own OTA requestor.
//!
//! The cluster is rs-matter's `OtaRequestorHandler`, and the questions to the provider, the
//! download and the notification afterwards are rs-matter's too (`Provider::query`,
//! `Exchange::download`, `Provider::apply_update`, `Provider::notify_applied`). What is here
//! is the loop a product writes around them, with a [`Script`] that says what the device of
//! a test does with an update, and that outlives the restarts of the device: a device that
//! applies an image is stopped and started again by its test, with another software version.
//!
//! Nothing of this is in a build that is no test.

use std::future::{Future, pending};
use std::num::NonZeroU8;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use embassy_time::Timer;
use matter_rs_engine::contract::controller::{USER_PATIENCE, UpdateBehaviour};
use rs_matter::Matter;
use rs_matter::bdx::{
    BDX_VERSION, BdxDownloadInitiator as _, BdxStatus, BlockQuery, OpCode, RangeControl,
    TransferControl, TransferInit,
};
use rs_matter::dm::clusters::ota_prov::{DownloadProtocolEnum, OtaApplyOutcome, StatusEnum};
use rs_matter::dm::clusters::ota_req::{
    ClusterHandler as _, HandlerAdaptor, OTA_MAX_BLOCK_SIZE, OtaRequestorHandler, OtaState,
    Provider, Providers, UpdateStateEnum, parse_bdx_url,
};
use rs_matter::dm::endpoints::ROOT_ENDPOINT_ID;
use rs_matter::dm::{
    Cluster, Dataver, DmError, DmErrorCode, Handler, HandlerContext, ImStatusErrorCode,
    InvokeContext, InvokeReply, LifecycleOp, MatchContext, NonBlockingHandler, ReadContext,
    ReadReply, WriteContext,
};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::sc::ExchangeInitiator as _;
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::proto::sc::OpCode as ScOpCode;
use rs_matter::utils::futures::select;

/// The OTA Software Update Requestor cluster as the device serves it.
pub(crate) const CLUSTER: Cluster<'static> = OtaRequestorHandler::CLUSTER;

/// How often the device looks whether its test wants something of it.
const TICK: embassy_time::Duration = embassy_time::Duration::from_millis(20);

/// Whether the requestor cluster is asked: the root endpoint, that cluster.
#[cfg(not(feature = "self-update"))]
pub(crate) fn serves(endpoint: u16, cluster: u32) -> bool {
    endpoint == ROOT_ENDPOINT_ID && cluster == CLUSTER.id
}

/// What a device that applied an image does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Restart {
    /// It starts again with this software version.
    With(u32),
    /// It starts again with the version it had.
    Same,
    /// It is gone.
    Never,
}

/// What a device that asked its provider was told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    /// This software version is there for it.
    Offered(u32),
    /// The provider has nothing for it.
    NotAvailable,
    /// The provider did not take the question: the device may not ask, or did not reach it.
    Refused,
}

/// What a device tells its provider once it is back.
#[derive(Clone)]
struct Applied {
    provider: Provider,
    token: Vec<u8>,
    version: u32,
}

#[derive(Default)]
struct Inner {
    /// The test wants the device to ask its provider.
    ask: bool,
    /// What the provider offered when the device asked for its test.
    answer: Option<Answer>,
    restart: Option<Restart>,
    applied: Option<Applied>,
    /// Whether the device tells its provider only when the test lets it, and not as soon
    /// and as often as it can.
    holds: bool,
    /// The test lets it, once.
    say: bool,
    /// Whether the provider took it then.
    told: Option<bool>,
    /// How many bytes of an image the device fetched in all.
    fetched: u64,
}

/// What the device of a test does with an update, shared by the device, which lives on its
/// engine's thread, and the test.
pub(crate) struct Script {
    behaviour: UpdateBehaviour,
    inner: Mutex<Inner>,
    changed: Condvar,
}

impl Script {
    pub(crate) fn new(behaviour: UpdateBehaviour) -> Arc<Self> {
        Arc::new(Self {
            behaviour,
            inner: Mutex::new(Inner::default()),
            changed: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes the device ask its provider for an update, and returns the version it was
    /// offered; `None` for "not available", and for a provider that refused the question.
    ///
    /// # Panics
    ///
    /// When the device does not get to it within `timeout`.
    pub(crate) fn ask(&self, timeout: Duration) -> Option<u32> {
        match self.question(timeout) {
            Answer::Offered(version) => Some(version),
            Answer::NotAvailable | Answer::Refused => None,
        }
    }

    /// Makes the device ask its provider for an update, and returns what it was told.
    ///
    /// # Panics
    ///
    /// When the device does not get to it within `timeout`.
    pub(crate) fn question(&self, timeout: Duration) -> Answer {
        let end = Instant::now() + timeout;
        let mut inner = self.lock();
        inner.answer = None;
        inner.ask = true;
        loop {
            if let Some(answer) = inner.answer.take() {
                return answer;
            }
            let left = end.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the device did not ask within {timeout:?}");
            inner = self
                .changed
                .wait_timeout(inner, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Waits up to `patience` for the device to apply an image, and returns what it does
    /// next.
    pub(crate) fn next_restart(&self, patience: Duration) -> Option<Restart> {
        let inner = self.lock();
        let (mut inner, _) = self
            .changed
            .wait_timeout_while(inner, patience, |inner| inner.restart.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        inner.restart.take()
    }

    /// Makes the device tell its provider that it is updated only when the test lets it.
    pub(crate) fn hold_notice(&self) {
        self.lock().holds = true;
    }

    /// Lets a device that holds its notice tell its provider that it is updated, once, and
    /// returns whether the provider took it.
    ///
    /// # Panics
    ///
    /// When the device does not get to it within `timeout`.
    pub(crate) fn say_updated(&self, timeout: Duration) -> bool {
        let mut inner = self.lock();
        inner.told = None;
        inner.say = true;
        let (mut inner, _) = self
            .changed
            .wait_timeout_while(inner, timeout, |inner| inner.told.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        inner
            .told
            .take()
            .unwrap_or_else(|| panic!("the device said nothing within {timeout:?}"))
    }

    /// Whether the device tells its provider now.
    fn says(&self) -> bool {
        let mut inner = self.lock();
        !inner.holds || std::mem::take(&mut inner.say)
    }

    fn told(&self, taken: bool) {
        self.lock().told = Some(taken);
        self.changed.notify_all();
    }

    /// How many bytes of an image the device fetched in all.
    pub(crate) fn fetched(&self) -> u64 {
        self.lock().fetched
    }

    fn take_ask(&self) -> bool {
        std::mem::take(&mut self.lock().ask)
    }

    fn answer(&self, answer: Answer) {
        self.lock().answer = Some(answer);
        self.changed.notify_all();
    }

    fn restart(&self, restart: Restart, applied: Option<Applied>) {
        let mut inner = self.lock();
        inner.restart = Some(restart);
        inner.applied = applied;
        self.changed.notify_all();
    }

    fn take_applied(&self) -> Option<Applied> {
        self.lock().applied.take()
    }

    fn fetch(&self, bytes: usize) {
        self.lock().fetched += bytes as u64;
    }
}

/// What rs-matter's requestor keeps: the providers the device was told about and the state
/// of its update. They live with the node.
pub(crate) struct State {
    providers: Providers,
    ota: OtaState,
}

impl State {
    pub(crate) fn new() -> Self {
        Self {
            providers: Providers::new(),
            ota: OtaState::new(ROOT_ENDPOINT_ID),
        }
    }
}

/// What a provider offered: the version, the address of the image and the token.
struct Found {
    version: u32,
    uri: String,
    token: Vec<u8>,
}

/// The requestor of a node: rs-matter's cluster, and the loop that takes the updates. A
/// node without a script has neither listed nor running.
pub(crate) struct Device<'a> {
    script: Option<Arc<Script>>,
    matter: &'a Matter<'a>,
    state: &'a State,
    cluster: HandlerAdaptor<OtaRequestorHandler<'a>>,
}

impl<'a> Device<'a> {
    /// Whether the node is such a device.
    #[cfg(feature = "self-update")]
    pub(crate) fn is_scripted(&self) -> bool {
        self.script.is_some()
    }

    pub(crate) fn new(
        script: Option<Arc<Script>>,
        matter: &'a Matter<'a>,
        state: &'a State,
        dataver: Dataver,
    ) -> Self {
        Self {
            script,
            matter,
            state,
            cluster: OtaRequestorHandler::new(dataver, matter, &state.providers, &state.ota)
                .adapt(),
        }
    }

    /// The provider a device asks when nobody told it about one: the node that
    /// commissioned it, which the first entry of its access control list names.
    fn commissioner(&self) -> Option<Provider> {
        self.matter.with_state(|state| {
            let fabric = state.fabrics.iter().next()?;
            let subject = fabric
                .acl_iter()
                .find_map(|entry| entry.subjects().into_option()?.first().copied())?;
            Some(Provider {
                fab_idx: fabric.fab_idx(),
                node_id: subject,
                endpoint: ROOT_ENDPOINT_ID,
            })
        })
    }

    /// Asks `provider` whether it has something newer than what the device runs.
    async fn query(
        &self,
        ctx: &impl HandlerContext,
        provider: &Provider,
    ) -> Result<Option<Found>, Error> {
        provider
            .query(
                self.matter,
                ctx.crypto(),
                &[DownloadProtocolEnum::BDXSynchronous],
                None,
                false,
                |response| {
                    if response.status()? != StatusEnum::UpdateAvailable {
                        return Ok(None);
                    }
                    let (Some(version), Some(uri), Some(token)) = (
                        response.software_version()?,
                        response.image_uri()?,
                        response.update_token()?,
                    ) else {
                        return Err(ErrorCode::InvalidData.into());
                    };
                    Ok(Some(Found {
                        version,
                        uri: uri.to_owned(),
                        token: token.0.to_vec(),
                    }))
                },
            )
            .await
    }

    /// Opens a transfer of the image by hand and fetches its first `blocks` blocks, which
    /// rs-matter's reader cannot do without going on to the end: it keeps every block in
    /// the buffer the node receives with, and a device that stops there hears nothing more.
    async fn fetch_by_hand<'e>(
        &'e self,
        ctx: &impl HandlerContext,
        fabric: NonZeroU8,
        node: u64,
        designator: &str,
        blocks: u32,
    ) -> Result<Exchange<'e>, Error> {
        let mut exchange = Exchange::initiate(self.matter, ctx.crypto(), fabric, node).await?;
        let init = TransferInit {
            transfer_control: TransferControl {
                version: BDX_VERSION,
                sender_drive: false,
                receiver_drive: true,
                async_mode: false,
            },
            range_control: RangeControl {
                def_len: false,
                start_offset: false,
                wide_range: false,
            },
            max_block_size: OTA_MAX_BLOCK_SIZE,
            start_offset: 0,
            length: 0,
            file_designator: designator.as_bytes(),
            metadata: &[],
        };
        exchange
            .send_with(|_, buffer| {
                init.write(buffer)?;
                Ok(Some(OpCode::ReceiveInit.into()))
            })
            .await?;
        exchange.recv_fetch().await?;
        exchange.rx_done()?;
        for block_counter in 0..blocks {
            exchange
                .send_with(|_, buffer| {
                    BlockQuery { block_counter }.write(buffer)?;
                    Ok(Some(OpCode::BlockQuery.into()))
                })
                .await?;
            let block = exchange.recv_fetch().await?.payload().len();
            exchange.rx_done()?;
            if let Some(script) = &self.script {
                // A block begins with its counter.
                script.fetch(block.saturating_sub(4));
            }
        }
        Ok(exchange)
    }

    /// Fetches the first block of the image and then ends the transfer with a failure, as
    /// a device does whose flash gives up.
    async fn fetch_and_break(
        &self,
        ctx: &impl HandlerContext,
        fabric: NonZeroU8,
        node: u64,
        designator: &str,
    ) -> Result<(), Error> {
        let mut exchange = self.fetch_by_hand(ctx, fabric, node, designator, 1).await?;
        exchange
            .send_with(|_, buffer| {
                BdxStatus::TransferFailedUnknownError
                    .as_report()
                    .write(buffer)?;
                Ok(Some(ScOpCode::StatusReport.meta()))
            })
            .await?;
        exchange.acknowledge().await
    }

    /// Fetches two blocks of the image, by which the first is confirmed, and then keeps
    /// the transfer without a word. The device goes on answering what it is asked.
    async fn fetch_and_stall(
        &self,
        ctx: &impl HandlerContext,
        fabric: NonZeroU8,
        node: u64,
        designator: &str,
    ) -> Result<(), Error> {
        let mut exchange = self.fetch_by_hand(ctx, fabric, node, designator, 2).await?;
        exchange.acknowledge().await?;
        pending().await
    }

    /// Does with an update what the script says, from the question on.
    async fn take(
        &self,
        ctx: &impl HandlerContext,
        script: &Script,
        provider: &Provider,
    ) -> Result<(), Error> {
        let behaviour = script.behaviour;
        let update = self.state.ota.initiate_update(ctx);
        update.querying();
        let Some(found) = self.query(ctx, provider).await? else {
            return Ok(());
        };
        update.set_target_version(found.version);
        if behaviour == UpdateBehaviour::AsksUser {
            update.report(UpdateStateEnum::DelayedOnUserConsent, None);
            let consent = USER_PATIENCE * 3 / 2;
            Timer::after(embassy_time::Duration::from_millis(
                u64::try_from(consent.as_millis()).unwrap_or(u64::MAX),
            ))
            .await;
        }
        update.downloading(Some(0));
        let (node, designator) = parse_bdx_url(&found.uri)?;
        if behaviour == UpdateBehaviour::Breaks {
            return self
                .fetch_and_break(ctx, provider.fab_idx, node, designator)
                .await;
        }
        if behaviour == UpdateBehaviour::Stalls {
            return self
                .fetch_and_stall(ctx, provider.fab_idx, node, designator)
                .await;
        }
        let exchange =
            Exchange::initiate(self.matter, ctx.crypto(), provider.fab_idx, node).await?;
        let mut reader = exchange
            .download(designator.as_bytes(), None, OTA_MAX_BLOCK_SIZE)
            .await?;
        let mut piece = [0_u8; 512];
        loop {
            let count = reader.read(&mut piece).await?;
            if count == 0 {
                break;
            }
            script.fetch(count);
        }
        let version = found.version;
        match provider
            .apply_update(self.matter, ctx.crypto(), &found.token, version)
            .await?
        {
            OtaApplyOutcome::Proceed { .. } => {}
            OtaApplyOutcome::Await { .. } | OtaApplyOutcome::Discontinue => return Ok(()),
        }
        update.applying();
        let applied = Applied {
            provider: *provider,
            token: found.token,
            version,
        };
        match behaviour {
            UpdateBehaviour::KeepsVersion => script.restart(Restart::Same, None),
            UpdateBehaviour::Vanishes => script.restart(Restart::Never, None),
            _ => script.restart(Restart::With(version), Some(applied)),
        }
        // The test stops the node, as an image that is applied restarts its device.
        pending().await
    }

    /// The loop of the device: what it is before any update, what it tells its provider
    /// after one, and what it does when it is told about one or its test makes it ask.
    async fn updates(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        let Some(script) = &self.script else {
            return pending().await;
        };
        let behaviour = script.behaviour;
        if behaviour == UpdateBehaviour::NotPossible {
            self.state.ota.set_update_possible(&ctx, false);
        }
        // A device at work on an update of its own, for as long as it lives.
        let _own = (behaviour == UpdateBehaviour::Busy).then(|| {
            let update = self.state.ota.initiate_update(&ctx);
            update.downloading(None);
            update
        });
        let mut applied = script.take_applied();
        let mut known = None;
        loop {
            if let Some(done) = applied.as_ref().filter(|_| script.says()) {
                // Back with the image applied: the provider is told, as soon as it is
                // reached.
                let told = done
                    .provider
                    .notify_applied(self.matter, ctx.crypto(), &done.token, done.version)
                    .await;
                script.told(told.is_ok());
                match told {
                    Ok(()) => applied = None,
                    Err(error) => log::debug!("the provider was not told yet: {error:?}"),
                }
            }
            select(self.state.providers.wait_changed(), Timer::after(TICK)).await;
            for provider in self.state.providers.take_announced() {
                known = Some(provider);
                let takes_part = !matches!(
                    behaviour,
                    UpdateBehaviour::Ignores | UpdateBehaviour::NotPossible | UpdateBehaviour::Busy
                );
                if takes_part && let Err(error) = self.take(&ctx, script, &provider).await {
                    log::debug!("the device did not get its update: {error:?}");
                }
            }
            if script.take_ask() {
                let answer = match known.or_else(|| self.commissioner()) {
                    Some(provider) => match self.query(&ctx, &provider).await {
                        Ok(Some(found)) => Answer::Offered(found.version),
                        Ok(None) => Answer::NotAvailable,
                        Err(error) => {
                            log::debug!("the provider refused the question: {error:?}");
                            Answer::Refused
                        }
                    },
                    None => Answer::Refused,
                };
                script.answer(answer);
            }
        }
    }
}

impl Handler for Device<'_> {
    fn read(&self, ctx: impl ReadContext, reply: impl ReadReply) -> Result<(), DmError> {
        self.cluster.read(ctx, reply)
    }

    fn write(&self, ctx: impl WriteContext) -> Result<(), DmError> {
        self.cluster.write(ctx)
    }

    fn invoke(&self, ctx: impl InvokeContext, reply: impl InvokeReply) -> Result<(), DmError> {
        let refuses = self
            .script
            .as_ref()
            .is_some_and(|script| script.behaviour == UpdateBehaviour::Refuses);
        if refuses {
            return Err(DmErrorCode::Status(ImStatusErrorCode::Failure).into());
        }
        self.cluster.invoke(ctx, reply)
    }

    fn bump_dataver(&self, ctx: impl MatchContext) {
        self.cluster.bump_dataver(ctx);
    }

    fn lifecycle(&self, ctx: impl HandlerContext, op: LifecycleOp) -> Result<(), Error> {
        // Only a node that is such a device: every other one keeps its storage as it is.
        if self.script.is_some() {
            self.cluster.lifecycle(ctx, op)
        } else {
            Ok(())
        }
    }

    fn run(&self, ctx: impl HandlerContext) -> impl Future<Output = Result<(), Error>> {
        self.updates(ctx)
    }
}

impl NonBlockingHandler for Device<'_> {}
