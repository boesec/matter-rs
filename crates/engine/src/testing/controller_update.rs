//! Firmware updates of the fake's devices: the rules of the [`update`](crate::update) module
//! over simulated requestors.
//!
//! A device takes updates when it describes the OTA Software Update Requestor cluster
//! ([`FakeDeviceConfig::updatable`](super::FakeDeviceConfig::updatable)); what it runs is the
//! `SoftwareVersion` of its Basic Information. What it does with an update it is told about
//! is its [`FakeUpdateBehaviour`], and every stage of it takes the time the test gave it
//! ([`FakeDevice::set_update_delay`](super::FakeDevice::set_update_delay)) on the fake's
//! clock.
//!
//! The image is read from its source as a real engine reads it, in pieces, and checked in
//! full, digests included.
//!
//! Simplification: an update moves when its future is polled, not when the clock is moved.
//! Its events are therefore queued at that moment, in their own order, and the time each
//! stage took is computed from the times the stages were due, however far the clock had
//! moved by then. The blocks of a transfer take no time.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::task::Poll;
use std::time::Duration;

use super::{Shared, State, light};
use crate::controller::{ConcreteAttributePath, ControllerEvent, PeerStatus};
use crate::error::Error;
use crate::id::{EndpointId, NodeId, ROOT_ENDPOINT};
use crate::status::Status;
use crate::testing::update::RunningSha256;
use crate::update::{
    DeviceFirmware, DigestAlgorithm, ImageDigest, ImageFault, ImageHeader, ImageSource,
    MAX_READ_LEN, RequestorState, UpdateEnd, UpdateRequest, UpdateStep,
};
use crate::value::Value;

/// How many bytes of an image a simulated device fetches at a time: the block of a transfer
/// over UDP.
const BLOCK_LEN: usize = 1024;

/// What a simulated device does with an update it is told about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum FakeUpdateBehaviour {
    /// It asks, fetches the image, applies it and comes back with the new version.
    #[default]
    Takes,
    /// It takes the announcement and never asks.
    Ignores,
    /// It answers the announcement with this status.
    Refuses(PeerStatus),
    /// It asks, then waits this long for its user before it fetches the image, and says so
    /// when it is asked for the state of its update.
    AsksUser(Duration),
    /// It ends the transfer itself once it has been sent this many bytes.
    Breaks {
        /// After how many bytes of the file.
        after: u64,
    },
    /// It stops fetching without a word once it has been sent this many bytes, and goes on
    /// saying that it downloads.
    Stalls {
        /// After how many bytes of the file.
        after: u64,
    },
    /// It fetches the image, is told to apply it and comes back with the version it had.
    KeepsVersion,
    /// It is told to apply the image and is gone from the network.
    Vanishes,
}

/// The update in progress, as the world keeps it.
#[derive(Debug)]
pub(super) struct UpdateSlot {
    /// Which update of this world it is.
    id: u64,
    pub(super) node: NodeId,
    /// The device, once it was reached.
    device: Option<usize>,
    version: u32,
    step: UpdateStep,
    cancelled: bool,
    /// Whether the controller stopped or lost its fabric meanwhile.
    pub(super) interrupted: bool,
    /// When the update has something to do next on the fake's clock.
    pub(super) due: Option<Duration>,
}

impl State {
    /// Cancels the update of `node`.
    pub(super) fn cancel_update(&mut self, node: NodeId) -> Result<(), Error> {
        match &mut self.update {
            Some(update) if update.node == node && !update.cancelled && !update.interrupted => {
                if update.step >= UpdateStep::Applying {
                    return Err(Error::UpdateNotCancellable(node));
                }
                update.cancelled = true;
                Ok(())
            }
            _ => Err(Error::NoUpdate(node)),
        }
    }

    /// The version the provider offers `device` when the device asks by itself.
    pub(super) fn offer_for(&self, device: usize) -> Option<u32> {
        self.update
            .as_ref()
            .filter(|update| {
                update.device == Some(device)
                    && !update.cancelled
                    && !update.interrupted
                    && (UpdateStep::WaitingForQuery..UpdateStep::Applying).contains(&update.step)
            })
            .map(|update| update.version)
    }

    /// The endpoint of `device` that carries the OTA Software Update Requestor cluster.
    fn requestor_of(&self, device: usize) -> Option<EndpointId> {
        self.devices[device]
            .clusters
            .keys()
            .find(|(_, cluster)| *cluster == light::OTA_REQUESTOR)
            .map(|(endpoint, _)| *endpoint)
    }

    fn attribute_of(&self, device: usize, path: ConcreteAttributePath) -> Option<&Value> {
        self.devices[device]
            .attribute(&path)
            .map(|attribute| &attribute.value)
    }

    /// What `device` says about an update of its own.
    fn requestor_state(&self, device: usize, requestor: EndpointId) -> RequestorState {
        let path = ConcreteAttributePath::new(requestor, light::OTA_REQUESTOR, light::UPDATE_STATE);
        match self.attribute_of(device, path) {
            Some(Value::U8(raw)) => RequestorState::from_raw(*raw),
            _ => RequestorState::Unknown,
        }
    }

    fn set_requestor_state(&mut self, device: usize, requestor: EndpointId, state: u8) {
        let path = ConcreteAttributePath::new(requestor, light::OTA_REQUESTOR, light::UPDATE_STATE);
        // A device that does not describe the attribute has no state to show.
        let _ = self.set_attribute(device, path, Value::U8(state));
    }

    /// Restarts `device` as an update that is applied does.
    fn restart_device(&mut self, device: usize) {
        self.settle_keep_alives(device);
        for subscription in self.subscriptions.values_mut() {
            if subscription.device == device {
                subscription.held = false;
            }
        }
        let now = self.now;
        let restarted = &mut self.devices[device];
        restarted.event_log.clear();
        restarted.started = now;
        self.announce(device);
    }
}

const SOFTWARE_VERSION: ConcreteAttributePath = ConcreteAttributePath::new(
    ROOT_ENDPOINT,
    light::BASIC_INFORMATION,
    light::SOFTWARE_VERSION,
);

/// The states of a requestor the fake's devices show.
const IDLE: u8 = 1;
const QUERYING: u8 = 2;
const DOWNLOADING: u8 = 4;
const APPLYING: u8 = 5;
const DELAYED_ON_USER_CONSENT: u8 = 8;

/// What the engine found when it looked at the device.
struct Target {
    device: usize,
    requestor: EndpointId,
    firmware: DeviceFirmware,
    behaviour: FakeUpdateBehaviour,
    delay: Duration,
}

/// One update while its future lives. Dropping it takes the update out of the world.
struct Update<'a> {
    shared: &'a Arc<Shared>,
    generation: u64,
    id: u64,
    node: NodeId,
    request: &'a UpdateRequest,
    extensions: AtomicU8,
}

impl Drop for Update<'_> {
    fn drop(&mut self) {
        self.shared.change(|state| {
            if state
                .update
                .as_ref()
                .is_some_and(|update| update.id == self.id)
            {
                state.update = None;
            }
        });
    }
}

/// Carries out the update of `node` in the world of `shared`.
pub(super) async fn run(
    shared: &Arc<Shared>,
    generation: u64,
    node: NodeId,
    request: UpdateRequest,
) -> Result<UpdateEnd, Error> {
    let id = shared.change(|state| {
        state.require(generation)?;
        if let Some(update) = &state.update {
            return Err(Error::UpdateInProgress(update.node));
        }
        if state.fabric_missing {
            return Err(Error::FabricMissing);
        }
        state.updates_begun += 1;
        state.update = Some(UpdateSlot {
            id: state.updates_begun,
            node,
            device: None,
            version: request.version,
            step: UpdateStep::Checking,
            cancelled: false,
            interrupted: false,
            due: None,
        });
        state.push(ControllerEvent::UpdateStep {
            node,
            step: UpdateStep::Checking,
        });
        Ok(state.updates_begun)
    })?;
    let update = Update {
        shared,
        generation,
        id,
        node,
        request: &request,
        extensions: AtomicU8::new(request.timing.extensions),
    };
    Ok(match update.steps().await {
        Ok(end) | Err(end) => end,
    })
}

impl Update<'_> {
    /// How the update has ended already, when it has: stopped from outside.
    fn ended(&self, state: &State) -> Option<UpdateEnd> {
        let update = state.update.as_ref().filter(|update| update.id == self.id);
        match update {
            Some(update) if !update.interrupted && state.require(self.generation).is_ok() => {
                update.cancelled.then_some(UpdateEnd::Cancelled)
            }
            _ => Some(UpdateEnd::Interrupted),
        }
    }

    /// Looks at the world, or changes it, unless the update has ended from outside.
    fn with<T>(
        &self,
        change: impl FnOnce(&mut State) -> Result<T, UpdateEnd>,
    ) -> Result<T, UpdateEnd> {
        self.shared.change(|state| match self.ended(state) {
            Some(end) => Err(end),
            None => change(state),
        })
    }

    /// Begins `step`.
    fn begin(&self, step: UpdateStep) -> Result<(), UpdateEnd> {
        self.with(|state| {
            if let Some(update) = &mut state.update {
                update.step = step;
            }
            state.push(ControllerEvent::UpdateStep {
                node: self.node,
                step,
            });
            Ok(())
        })
    }

    /// Waits on the fake's clock until `due`, when the device does its next thing, and
    /// returns that time. When `deadline` comes first, the wait is prolonged by `patience`
    /// while the device says it is `at_work` and extensions are left, and ends as no answer
    /// otherwise. A device that is off the network does nothing.
    async fn wait(
        &self,
        step: UpdateStep,
        device: usize,
        due: Option<Duration>,
        mut deadline: Duration,
        patience: Duration,
        at_work: Option<RequestorState>,
    ) -> Result<Duration, UpdateEnd> {
        std::future::poll_fn(|cx| {
            self.shared.poll(cx, |state| {
                // The task is at work again until it waits for a moment below; the clock
                // stands still meanwhile, see `FakeControllerEngine::advance`.
                if let Some(update) = state.update.as_mut().filter(|update| update.id == self.id) {
                    update.due = None;
                }
                loop {
                    if let Some(end) = self.ended(state) {
                        return Poll::Ready(Err(end));
                    }
                    let reached = state.devices[device].on_network();
                    let due = due.filter(|due| reached && *due <= deadline);
                    if let Some(due) = due.filter(|due| *due <= state.now) {
                        return Poll::Ready(Ok(due));
                    }
                    if deadline <= state.now {
                        let state_now = at_work
                            .filter(|_| reached && self.extensions.load(Ordering::Relaxed) > 0);
                        let Some(state_now) = state_now else {
                            return Poll::Ready(Err(UpdateEnd::NoAnswer { step }));
                        };
                        self.extensions.fetch_sub(1, Ordering::Relaxed);
                        state.push(ControllerEvent::UpdateDelayed {
                            node: self.node,
                            step,
                            state: state_now,
                        });
                        deadline = deadline.saturating_add(patience);
                        continue;
                    }
                    if let Some(update) =
                        state.update.as_mut().filter(|update| update.id == self.id)
                    {
                        update.due = Some(due.map_or(deadline, |due| due.min(deadline)));
                    }
                    return Poll::Pending;
                }
            })
        })
        .await
    }

    /// What the engine finds when it looks at the device before anything else.
    fn look(&self) -> Result<Target, UpdateEnd> {
        self.with(|state| {
            let unreached = UpdateEnd::NoAnswer {
                step: UpdateStep::Checking,
            };
            let device = match state.reachable(self.node) {
                Ok(device) => device,
                Err(Error::FabricMissing) => return Err(UpdateEnd::Interrupted),
                Err(_) => return Err(unreached),
            };
            let Some(requestor) = state.requestor_of(device) else {
                return Err(UpdateEnd::NoRequestor);
            };
            let Some(Value::U32(version)) = state.attribute_of(device, SOFTWARE_VERSION) else {
                return Err(unreached);
            };
            let found = &state.devices[device];
            let target = Target {
                device,
                requestor,
                firmware: DeviceFirmware {
                    vendor_id: found.vendor_id,
                    product_id: found.product_id,
                    software_version: *version,
                },
                behaviour: found.update_behaviour,
                delay: found.update_delay,
            };
            if let Some(update) = &mut state.update {
                update.device = Some(device);
            }
            Ok(target)
        })
    }

    /// Whether the device can take an update now, by what its requestor says.
    fn ready(&self, target: &Target) -> Result<(), UpdateEnd> {
        self.with(|state| {
            let possible = ConcreteAttributePath::new(
                target.requestor,
                light::OTA_REQUESTOR,
                light::UPDATE_POSSIBLE,
            );
            if state.attribute_of(target.device, possible) == Some(&Value::Bool(false)) {
                return Err(UpdateEnd::NotPossible);
            }
            let at = state.requestor_state(target.device, target.requestor);
            if at.is_at_work() {
                return Err(UpdateEnd::DeviceBusy { state: at });
            }
            Ok(())
        })
    }

    async fn steps(&self) -> Result<UpdateEnd, UpdateEnd> {
        let timing = self.request.timing;
        let image = &*self.request.image;
        let target = self.look()?;
        let device = target.device;
        check_image(image, self.request, &target.firmware)
            .await
            .map_err(UpdateEnd::ImageRefused)?;
        self.ready(&target)?;

        self.begin(UpdateStep::Announcing)?;
        let announced = self.with(|state| {
            if !state.devices[device].on_network() {
                return Err(UpdateEnd::NoAnswer {
                    step: UpdateStep::Announcing,
                });
            }
            match target.behaviour {
                FakeUpdateBehaviour::Refuses(status) if status == Status::Busy => {
                    Err(UpdateEnd::DeviceBusy {
                        state: state.requestor_state(device, target.requestor),
                    })
                }
                FakeUpdateBehaviour::Refuses(status) => Err(UpdateEnd::DeviceRefused { status }),
                _ => Ok(state.now),
            }
        })?;

        self.begin(UpdateStep::WaitingForQuery)?;
        let asks = (target.behaviour != FakeUpdateBehaviour::Ignores)
            .then(|| announced.saturating_add(target.delay));
        let asked = self
            .wait(
                UpdateStep::WaitingForQuery,
                device,
                asks,
                announced.saturating_add(timing.query),
                timing.query,
                None,
            )
            .await?;

        self.begin(UpdateStep::Offered)?;
        let (consent, at_work) = match target.behaviour {
            FakeUpdateBehaviour::AsksUser(consent) => {
                self.set_state(&target, DELAYED_ON_USER_CONSENT)?;
                (consent, Some(RequestorState::DelayedOnUserConsent))
            }
            _ => {
                self.set_state(&target, QUERYING)?;
                (Duration::ZERO, None)
            }
        };
        let fetches = asked.saturating_add(target.delay).saturating_add(consent);
        let began = self
            .wait(
                UpdateStep::Offered,
                device,
                Some(fetches),
                asked.saturating_add(timing.transfer),
                timing.transfer,
                at_work,
            )
            .await?;

        self.begin(UpdateStep::Transferring)?;
        self.set_state(&target, DOWNLOADING)?;
        self.transfer(&target, began).await?;
        self.begin(UpdateStep::Transferred)?;
        let asks_to_apply = began.saturating_add(target.delay);
        let told = self
            .wait(
                UpdateStep::Transferred,
                device,
                Some(asks_to_apply),
                began.saturating_add(timing.transfer),
                timing.transfer,
                None,
            )
            .await?;

        self.begin(UpdateStep::Applying)?;
        self.set_state(&target, APPLYING)?;
        if target.behaviour == FakeUpdateBehaviour::Vanishes {
            self.with(|state| {
                state.settle_keep_alives(device);
                state.devices[device].online = false;
                Ok(())
            })?;
        }
        self.wait(
            UpdateStep::Applying,
            device,
            Some(told.saturating_add(target.delay)),
            told.saturating_add(timing.apply),
            timing.apply,
            None,
        )
        .await?;
        let version = self.request.version;
        self.with(|state| {
            let kept = target.behaviour == FakeUpdateBehaviour::KeepsVersion;
            if !kept {
                let _ = state.set_attribute(device, SOFTWARE_VERSION, Value::U32(version));
            }
            state.set_requestor_state(device, target.requestor, IDLE);
            state.restart_device(device);
            Ok(if kept {
                UpdateEnd::NotApplied {
                    version: target.firmware.software_version,
                }
            } else {
                UpdateEnd::Updated { version }
            })
        })
    }

    fn set_state(&self, target: &Target, requestor_state: u8) -> Result<(), UpdateEnd> {
        self.with(|state| {
            state.set_requestor_state(target.device, target.requestor, requestor_state);
            Ok(())
        })
    }

    /// The device fetches the image block by block, from the moment `began`.
    async fn transfer(&self, target: &Target, began: Duration) -> Result<(), UpdateEnd> {
        let image = &*self.request.image;
        let size = image.size();
        let mut block = [0_u8; BLOCK_LEN];
        let mut sent = 0_u64;
        let mut hundredths = 0;
        let idle = |update: &Self| {
            let _ = update.set_state(target, IDLE);
        };
        loop {
            match target.behaviour {
                FakeUpdateBehaviour::Breaks { after } if sent >= after && sent < size => {
                    idle(self);
                    return Err(UpdateEnd::TransferBroken { sent, size });
                }
                FakeUpdateBehaviour::Stalls { after } if sent >= after && sent < size => {
                    let timing = self.request.timing;
                    let waited = self
                        .wait(
                            UpdateStep::Transferring,
                            target.device,
                            None,
                            began.saturating_add(timing.transfer),
                            timing.transfer,
                            Some(RequestorState::Downloading),
                        )
                        .await;
                    idle(self);
                    return match waited {
                        // A transfer that began and went silent is a broken transfer.
                        Err(UpdateEnd::NoAnswer { .. }) => {
                            Err(UpdateEnd::TransferBroken { sent, size })
                        }
                        other => other.map(|_| ()),
                    };
                }
                _ => {}
            }
            if sent >= size {
                return Ok(());
            }
            // The update may have ended from outside between two blocks.
            self.with(|_| Ok(()))?;
            let read = image.read_at(sent, &mut block).await;
            let count = match read {
                Ok(0) => {
                    idle(self);
                    return Err(UpdateEnd::SourceFailed {
                        sent,
                        reason: String::from("the image ended before its size"),
                    });
                }
                Ok(count) => count.min(BLOCK_LEN),
                Err(error) => {
                    idle(self);
                    return Err(UpdateEnd::SourceFailed {
                        sent,
                        reason: error.0,
                    });
                }
            };
            sent = sent.saturating_add(count as u64).min(size);
            let now = sent.saturating_mul(100) / size.max(1);
            if now > hundredths || sent == size {
                hundredths = now;
                self.with(|state| {
                    state.push(ControllerEvent::UpdateProgress {
                        node: self.node,
                        sent,
                        size,
                    });
                    Ok(())
                })?;
            }
        }
    }
}

fn is_sha256(algorithm: u8, len: usize) -> Result<(), ImageFault> {
    if DigestAlgorithm::from_iana(algorithm) == Some(DigestAlgorithm::Sha256)
        && len == DigestAlgorithm::Sha256.digest_len()
    {
        Ok(())
    } else {
        Err(ImageFault::DigestUnsupported { algorithm })
    }
}

/// Every check of an image an engine owes, in the order the real one makes them: the header
/// and the size, the device and the version, the kinds of the digests, the digests.
async fn check_image(
    image: &dyn ImageSource,
    request: &UpdateRequest,
    device: &DeviceFirmware,
) -> Result<(), ImageFault> {
    let header = ImageHeader::read(image).await?;
    header.check(device, request.version)?;
    is_sha256(header.digest_algorithm, header.digest.len())?;
    if let Some(ImageDigest { algorithm, value }) = &request.file_digest {
        is_sha256(*algorithm, value.len())?;
    }

    let mut payload = RunningSha256::default();
    let mut file = RunningSha256::default();
    let mut piece = [0_u8; MAX_READ_LEN];
    let size = image.size();
    let mut offset = 0_u64;
    while offset < size {
        let wanted = usize::try_from(size - offset)
            .unwrap_or(usize::MAX)
            .min(piece.len());
        let count = image
            .read_at(offset, &mut piece[..wanted])
            .await
            .map_err(|error| ImageFault::Unreadable { reason: error.0 })?
            .min(wanted);
        if count == 0 {
            return Err(ImageFault::SizeMismatch {
                stated: size,
                actual: offset,
            });
        }
        let read = &piece[..count];
        file.update(read);
        // The part of this piece that is payload.
        let skip = usize::try_from(header.payload_offset.saturating_sub(offset))
            .unwrap_or(usize::MAX)
            .min(count);
        payload.update(&read[skip..]);
        offset += count as u64;
    }
    if payload.finish() != header.digest {
        return Err(ImageFault::DigestMismatch);
    }
    match &request.file_digest {
        Some(expected) if file.finish() != expected.value => Err(ImageFault::FileDigestMismatch),
        _ => Ok(()),
    }
}
