//! The Thread radio of this machine in the controller of the service (Cargo feature
//! `thread-radio`, `[thread.radio]`).
//!
//! The radio is driven by the border router agent, a service of its own with a unit of its
//! own; this part asks it over the system bus and has no privilege. It says the state of the
//! radio, looks around, and on request lets the radio form a network, join one that is known
//! or leave its network.
//!
//! - **Nothing is formed by itself.** Forming and leaving need a confirmation in the request;
//!   without it the agent is not even asked. A radio that is on a network forms and joins
//!   none.
//! - **The network of the radio is a known network.** The dataset of a network the radio
//!   formed goes to the store of the Thread networks and becomes the default, so the next
//!   Thread device is given it. When it cannot be stored, the radio leaves the network it
//!   just formed: a network whose key nobody has is of no use.
//! - **A radio that cannot be asked stops nothing.** Every request answers with the named
//!   reason within a bounded time; nothing else of the controller waits for the agent.
//!
//! A dataset passes from the agent to the store and from the store to the agent, as a
//! secret. Nothing here formats one.

use std::sync::Arc;
use std::time::Duration;

use matter_rs_controller::thread::{Dataset, MAX_NETWORKS, ThreadError, check_name};
use matter_rs_engine::Secret;
use matter_rs_thread_radio::{
    Agent, AgentError, Beacon, Down, RadioSettings, RadioState, Reason, Role, Running,
};
use serde_json::{Value, json};
use tracing::{info, warn};

use super::{Part, failure, hex, network_json, plain};
use crate::control::protocol::{DEFAULT_THREAD_NETWORK_NAME, ErrorCode, Failure};

/// How long the agent has to say its state or its dataset.
const STATE_TIMEOUT: Duration = Duration::from_secs(8);

/// How long a scan of all channels may take.
const SCAN_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the radio has to form or join a network. The agent answers when it is attached.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(120);

/// How long the radio has to leave its network.
const LEAVE_TIMEOUT: Duration = Duration::from_secs(30);

/// How often the state of the radio is looked at for the log.
const WATCH_INTERVAL: Duration = Duration::from_secs(15);

/// The network a request to leave was confirmed for, as far as the request names it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Confirmed {
    /// Its extended PAN id.
    pub(crate) id: Option<[u8; 8]>,
    /// The name the controller knows it under.
    pub(crate) name: Option<String>,
}

/// The network a radio is on.
struct Membership {
    /// The extended PAN id; `None` when neither the agent nor its dataset names it.
    id: Option<[u8; 8]>,
}

/// The radio of this machine.
pub(crate) struct Radio {
    agent: Arc<dyn Agent>,
    settings: RadioSettings,
    /// Held while the network of the radio is changed: one change at a time.
    changing: tokio::sync::Mutex<()>,
}

impl Radio {
    /// The radio `settings` name, behind `agent`.
    pub(crate) fn new(settings: RadioSettings, agent: Arc<dyn Agent>) -> Self {
        Self {
            agent,
            settings,
            changing: tokio::sync::Mutex::new(()),
        }
    }

    /// The radio `settings` name, behind the border router agent of this machine.
    pub(crate) fn of_this_machine(settings: RadioSettings) -> Self {
        #[cfg(target_os = "linux")]
        let agent: Arc<dyn Agent> =
            Arc::new(matter_rs_thread_radio::DbusAgent::new(&settings.interface));
        #[cfg(not(target_os = "linux"))]
        let agent: Arc<dyn Agent> = Arc::new(matter_rs_thread_radio::Unsupported);
        Self::new(settings, agent)
    }

    /// The state of the radio, within a bounded time.
    async fn state(&self) -> RadioState {
        tokio::time::timeout(STATE_TIMEOUT, self.agent.state())
            .await
            .unwrap_or(RadioState::Down(Down::new(Reason::AgentNotAnswering)))
    }

    /// The agent's answer about a radio that runs, or the failure that names why it does
    /// not.
    async fn running(&self) -> Result<Running, Failure> {
        match self.state().await {
            RadioState::Running(running) => Ok(running),
            RadioState::Down(down) => Err(unavailable(down.reason)),
        }
    }

    /// The network the radio that answered `running` is on, or would be on again with the
    /// dataset its agent keeps; `None` for a radio without a network.
    async fn membership(&self, running: &Running) -> Result<Option<Membership>, Failure> {
        let dataset = Self::within(STATE_TIMEOUT, self.agent.dataset()).await?;
        if running.role == Role::Disabled && dataset.is_none() {
            return Ok(None);
        }
        // The dataset names the network the radio has; without one the agent does.
        let id = dataset
            .and_then(|dataset| Dataset::from_tlvs(dataset.expose()).ok())
            .and_then(|dataset| dataset.info().extended_pan_id)
            .or_else(|| running.network.as_ref()?.extended_pan_id);
        Ok(Some(Membership { id }))
    }

    /// Runs a call to the agent within `limit`.
    async fn within<T>(
        limit: Duration,
        call: impl Future<Output = Result<T, AgentError>>,
    ) -> Result<T, Failure> {
        match tokio::time::timeout(limit, call).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(agent_failure(&error)),
            Err(_) => Err(unavailable(Reason::AgentNotAnswering)),
        }
    }
}

/// The failure for a radio that cannot be asked.
fn unavailable(reason: Reason) -> Failure {
    Failure::new(
        ErrorCode::ThreadRadioUnavailable,
        format!("the Thread radio cannot be used: {}", reason.text()),
    )
    .with("reason", json!(reason.name()))
}

/// The failure for what the agent answered. It names the agent's error, never what was sent.
fn agent_failure(error: &AgentError) -> Failure {
    match error {
        AgentError::Down(reason) => unavailable(*reason),
        AgentError::Refused(name) => Failure::new(
            ErrorCode::ThreadRadioUnavailable,
            format!("the border router agent refused: {name}"),
        )
        .with("reason", json!("agent-refused"))
        .with("agent_error", json!(name)),
        _ => Failure::new(
            ErrorCode::ThreadRadioUnavailable,
            "the border router agent answered something unexpected",
        )
        .with("reason", json!("agent-protocol")),
    }
}

/// The failure for a radio that is on another network than the one that was confirmed: `id`
/// and `known` are the ones of the network it is on now.
fn other_network(id: Option<[u8; 8]>, known: Option<&str>) -> Failure {
    let id = id.map(|id| hex(&id));
    let now = match (known, &id) {
        (Some(name), _) => format!("is on the network {name:?}"),
        (None, Some(id)) => {
            format!("is on a network the controller does not know (extended PAN id {id})")
        }
        (None, None) => String::from("does not name the network it is on"),
    };
    Failure::new(
        ErrorCode::ThreadNetworkChanged,
        format!(
            "the Thread radio {now}, which is not the one that was confirmed: nothing was \
                 changed"
        ),
    )
    .with("thread_network", json!(known))
    .with("extended_pan_id", json!(id))
}

/// The failure for a network that is forgotten only with a confirmation. `on` says that the
/// radio is on it, or why that is not known.
fn unconfirmed(name: &str, on: Result<(), &str>) -> Failure {
    let why = match on {
        Ok(()) => format!("the Thread radio of this machine is on the network {name:?}"),
        Err(reason) => format!(
            "it is not known whether the Thread radio of this machine is on the network \
             {name:?} ({reason})"
        ),
    };
    Failure::new(
        ErrorCode::ConfirmationMissing,
        format!(
            "{why}: forgetting it needs a confirmation, nothing was changed. The radio stays \
             on the network, but the controller has its key no longer: once the radio has \
             left, no device and no radio joins the network again without its dataset. \
             `matter-rs thread forget` asks, a request confirms with `confirm=true`"
        ),
    )
    .with("kind", json!("thread-network"))
    .with("thread_network", json!(name))
    // `null` where it is not known.
    .with("in_use", json!(on.is_ok().then_some(true)))
}

fn not_enabled() -> Failure {
    Failure::new(
        ErrorCode::ThreadRadioNotEnabled,
        "no Thread radio is configured: add a `[thread.radio]` table with the serial device \
         of the radio stick to the configuration and restart the service",
    )
}

fn beacon_json(beacon: &Beacon) -> Value {
    json!({
        "pan_id": format!("{:04x}", beacon.pan_id),
        "channel": beacon.channel,
        "rssi": beacon.rssi,
        "lqi": beacon.lqi,
        "extended_address": format!("{:016x}", beacon.extended_address),
    })
}

impl Part {
    fn radio(&self) -> Result<&Radio, Failure> {
        self.radio.as_ref().ok_or_else(not_enabled)
    }

    /// Whether the configuration names a radio.
    pub(crate) const fn has_radio(&self) -> bool {
        self.radio.is_some()
    }

    /// Forgets a network, but the one the radio is on only with a confirmation: its key is
    /// then kept by the radio alone, and with the radio's next network by nobody here. A
    /// radio that cannot say which network it is on needs the confirmation as well.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::ConfirmationMissing`] as said above, and what
    /// [`forget`](Self::forget) fails with. Nothing changed then.
    pub(crate) async fn forget_unused(&self, name: &str, confirm: bool) -> Result<Value, Failure> {
        let Some(radio) = self.radio.as_ref().filter(|_| !confirm) else {
            return self.forget(name);
        };
        let id = self.with(|networks| Ok(networks.get(name)?.dataset.info().extended_pan_id))?;
        // Held until the network is forgotten, so that the radio does not join it meanwhile.
        let Ok(_changing) = radio.changing.try_lock() else {
            return Err(unconfirmed(name, Err("its network is being changed")));
        };
        let on = match radio.running().await {
            Ok(running) => radio.membership(&running).await,
            Err(failure) => Err(failure),
        };
        match on {
            Ok(None) => self.forget(name),
            Ok(Some(Membership { id: Some(on) })) if Some(on) != id => self.forget(name),
            Ok(Some(Membership { id: Some(_) })) => Err(unconfirmed(name, Ok(()))),
            Ok(Some(Membership { id: None })) => Err(unconfirmed(
                name,
                Err("the border router agent does not name its network"),
            )),
            Err(failure) => Err(unconfirmed(name, Err(&failure.message))),
        }
    }

    /// The name the network with this extended PAN id is known under.
    fn known_as(&self, id: Option<[u8; 8]>) -> Option<String> {
        let id = id?;
        self.with(|networks| {
            Ok(networks
                .by_extended_pan_id(id)
                .map(|network| network.name.clone()))
        })
        .ok()
        .flatten()
    }

    /// A state of the radio as answers carry it.
    fn radio_json(&self, radio: &Radio, state: &RadioState) -> Value {
        let settings = json!({
            "device": radio.settings.device,
            "interface": radio.settings.interface,
        });
        match state {
            RadioState::Running(running) => json!({
                "configured": true,
                "settings": settings,
                "state": "running",
                "reason": null,
                "message": null,
                "exit_status": null,
                "role": running.role.name(),
                "network": running.network.as_ref().map(|network| json!({
                    "network_name": network.network_name.as_deref().map(plain),
                    "channel": network.channel,
                    "pan_id": network.pan_id.map(|id| format!("{id:04x}")),
                    "extended_pan_id": network.extended_pan_id.map(|id| hex(&id)),
                    "known_as": self.known_as(network.extended_pan_id),
                })),
                "neighbours": running.neighbours.as_ref().map(|neighbours| {
                    neighbours
                        .iter()
                        .map(|neighbour| json!({
                            "extended_address": format!("{:016x}", neighbour.extended_address),
                            "rloc16": format!("{:04x}", neighbour.rloc16),
                            "age_s": neighbour.age_s,
                            "average_rssi": neighbour.average_rssi,
                            "last_rssi": neighbour.last_rssi,
                            "link_quality_in": neighbour.link_quality_in,
                            "child": neighbour.child,
                            "full_thread_device": neighbour.full_thread_device,
                            "rx_on_when_idle": neighbour.rx_on_when_idle,
                        }))
                        .collect::<Vec<_>>()
                }),
                "radio_version": running.radio_version.as_deref().map(plain),
                "agent_version": running.agent_version.as_deref().map(plain),
            }),
            RadioState::Down(down) => json!({
                "configured": true,
                "settings": settings,
                "state": "down",
                "reason": down.reason.name(),
                "message": down.reason.text(),
                "exit_status": down.exit_status,
                "role": null,
                "network": null,
                "neighbours": null,
                "radio_version": null,
                "agent_version": null,
            }),
        }
    }

    /// What the state of the controller says about the radio: its state, or that none is
    /// configured.
    pub(crate) async fn radio_status(&self) -> Value {
        match &self.radio {
            Some(radio) => self.radio_json(radio, &radio.state().await),
            None => json!({ "configured": false }),
        }
    }

    /// The state of the radio.
    pub(crate) async fn radio_state(&self) -> Result<Value, Failure> {
        let radio = self.radio()?;
        Ok(self.radio_json(radio, &radio.state().await))
    }

    /// What is around: the IEEE 802.15.4 networks the radio hears and the border routers
    /// that answer a search on the local network.
    pub(crate) async fn survey(&self, window: Duration) -> Result<Value, Failure> {
        let radio = self.radio()?;
        let running = radio.running().await?;
        let (heard, routers) = tokio::join!(
            Radio::within(SCAN_TIMEOUT, radio.agent.scan()),
            self.lan.search(window),
        );
        let heard = heard?;
        Ok(json!({
            "radio": self.radio_json(radio, &RadioState::Running(running)),
            "heard": heard.iter().map(beacon_json).collect::<Vec<_>>(),
            // `null` when the local network could not be asked, which is not the same as
            // nobody answering.
            "border_routers": routers.map(|routers| {
                routers
                    .iter()
                    .map(|router| self.router_json(router))
                    .collect::<Vec<_>>()
            }),
            "window_s": window.as_secs(),
        }))
    }

    /// Whether the radio is on a network: the failure that says so, or nothing.
    async fn in_use(&self, radio: &Radio, running: &Running) -> Result<(), Failure> {
        let Some(Membership { id }) = radio.membership(running).await? else {
            return Ok(());
        };
        let known = self.known_as(id);
        let which = match &known {
            Some(name) => format!("the network {name:?}"),
            None => String::from("a network the controller does not know"),
        };
        Err(Failure::new(
            ErrorCode::ThreadRadioInUse,
            format!(
                "the Thread radio is on {which} already: nothing was changed. It forms or \
                 joins another one after `matter-rs thread leave`"
            ),
        )
        .with("thread_network", json!(known))
        .with("role", json!(running.role.name())))
    }

    /// Forms a new network with the radio and takes its dataset into the store, as the
    /// default network.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::ConfirmationMissing`] without `confirm`,
    /// [`ErrorCode::ThreadNameTaken`] and what else the store says about the name,
    /// [`ErrorCode::ThreadRadioInUse`] for a radio that is on a network,
    /// [`ErrorCode::ThreadRadioUnavailable`] for an agent that cannot be asked or refuses,
    /// [`ErrorCode::Storage`] when the new network could not be stored. Nothing changed
    /// in every case but the last, where the radio left the network again.
    pub(crate) async fn form(
        &self,
        name: Option<&str>,
        network_name: Option<&str>,
        channel: Option<u8>,
        confirm: bool,
    ) -> Result<Value, Failure> {
        let radio = self.radio()?;
        if !confirm {
            return Err(Failure::new(
                ErrorCode::ConfirmationMissing,
                "forming a Thread network needs a confirmation: nothing was changed. \
                 `matter-rs thread form` shows the networks and border routers around and \
                 asks; a request confirms with `confirm`",
            )
            .with("kind", json!("thread-radio")));
        }
        let network_name = network_name.unwrap_or(DEFAULT_THREAD_NETWORK_NAME);
        let name = name.unwrap_or(network_name);
        // What the store would refuse afterwards is said before the radio is touched.
        self.with(|networks| {
            check_name(name)?;
            if networks.get(name).is_ok() {
                return Err(ThreadError::NameTaken {
                    name: String::from(name),
                });
            }
            if networks.networks().len() >= MAX_NETWORKS {
                return Err(ThreadError::Full);
            }
            Ok(())
        })?;
        let Ok(_changing) = radio.changing.try_lock() else {
            return Err(Failure::new(
                ErrorCode::Busy,
                "the network of the Thread radio is being changed already",
            ));
        };
        let running = radio.running().await?;
        self.in_use(radio, &running).await?;

        Radio::within(ATTACH_TIMEOUT, radio.agent.form(network_name, channel)).await?;
        let stored = async {
            let Some(dataset) = Radio::within(STATE_TIMEOUT, radio.agent.dataset()).await? else {
                return Err(Failure::new(
                    ErrorCode::Internal,
                    "the border router agent formed a network and gives no dataset of it",
                ));
            };
            let dataset = Dataset::from_tlvs(dataset.expose())
                .map_err(|error| failure(&ThreadError::Dataset(error)))?;
            self.with(|networks| {
                let imported = networks.import(Some(name), dataset, true)?;
                let network = networks.get(&imported.name)?;
                Ok(network_json(network, imported.default))
            })
        }
        .await;
        let mut answer = match stored {
            Ok(answer) => answer,
            Err(mut failure) => {
                // A network whose key is kept nowhere: the radio leaves it again.
                let left = Radio::within(LEAVE_TIMEOUT, radio.agent.leave()).await;
                failure.message = format!(
                    "the new Thread network could not be kept: {}. {}",
                    failure.message,
                    if left.is_ok() {
                        "The radio left it again: nothing was changed"
                    } else {
                        "The radio could not be told to leave it again: `matter-rs thread \
                         leave` does that"
                    }
                );
                warn!(
                    network = name,
                    left = left.is_ok(),
                    "a Thread network was formed and could not be stored"
                );
                return Err(failure);
            }
        };
        info!(
            network = name,
            "Thread network formed with the radio of this machine; it is the default network"
        );
        answer["formed"] = json!(true);
        answer["radio"] = self.radio_json(radio, &radio.state().await);
        Ok(answer)
    }

    /// Lets the radio join the network known as `name`, or the default network.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::UnknownThreadNetwork`] for a name no network has and when no network
    /// is known, [`ErrorCode::InvalidDataset`] for a network without its key,
    /// [`ErrorCode::ThreadRadioInUse`] for a radio that is on another network,
    /// [`ErrorCode::ThreadRadioUnavailable`] for an agent that cannot be asked or refuses.
    pub(crate) async fn join(&self, name: Option<&str>) -> Result<Value, Failure> {
        let radio = self.radio()?;
        let (name, id, has_key, dataset) = self.with(|networks| {
            let network = match name {
                Some(name) => networks.get(name)?,
                None => networks
                    .default_network()
                    .ok_or_else(|| ThreadError::UnknownNetwork {
                        name: String::from("(the default network: none is known)"),
                    })?,
            };
            let info = network.dataset.info();
            Ok((
                network.name.clone(),
                info.extended_pan_id,
                info.has_network_key,
                Secret::new(network.dataset.expose_tlvs().to_vec()),
            ))
        })?;
        if !has_key {
            return Err(Failure::new(
                ErrorCode::InvalidDataset,
                format!(
                    "the dataset of the Thread network {name:?} has no network key: the radio \
                     cannot join with it. Import the whole active dataset of the network"
                ),
            )
            .with("thread_network", json!(name)));
        }
        let Ok(_changing) = radio.changing.try_lock() else {
            return Err(Failure::new(
                ErrorCode::Busy,
                "the network of the Thread radio is being changed already",
            ));
        };
        let running = radio.running().await?;
        let on = running
            .network
            .as_ref()
            .and_then(|network| network.extended_pan_id);
        if running.role != Role::Disabled && on.is_some() && on == id {
            // It is on that network: nothing to do.
            return Ok(json!({
                "name": name,
                "joined": false,
                "radio": self.radio_json(radio, &RadioState::Running(running)),
            }));
        }
        self.in_use(radio, &running).await?;
        // Not a network that was forgotten since it was looked up.
        self.with(|networks| networks.get(&name).map(|_| ()))?;
        Radio::within(ATTACH_TIMEOUT, radio.agent.join(&dataset)).await?;
        info!(
            network = name,
            "the Thread radio of this machine joined a network"
        );
        Ok(json!({
            "name": name,
            "joined": true,
            "radio": self.radio_json(radio, &radio.state().await),
        }))
    }

    /// Lets the radio leave its network and forget it. The store keeps the network. With a
    /// network in `confirmed` it leaves that one and no other.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::ConfirmationMissing`] without `confirm`,
    /// [`ErrorCode::ThreadNetworkChanged`] for a radio that is on another network than the
    /// confirmed one, or on one that cannot be told,
    /// [`ErrorCode::ThreadRadioIdle`] for a radio that is on no network,
    /// [`ErrorCode::ThreadRadioUnavailable`] for an agent that cannot be asked or refuses.
    pub(crate) async fn leave(
        &self,
        confirm: bool,
        confirmed: &Confirmed,
    ) -> Result<Value, Failure> {
        let radio = self.radio()?;
        if !confirm {
            return Err(Failure::new(
                ErrorCode::ConfirmationMissing,
                "leaving the Thread network needs a confirmation: nothing was changed. The \
                 devices of the network are not reached through this machine afterwards; \
                 `matter-rs thread leave` asks, a request confirms with `confirm`",
            )
            .with("kind", json!("thread-radio")));
        }
        let Ok(_changing) = radio.changing.try_lock() else {
            return Err(Failure::new(
                ErrorCode::Busy,
                "the network of the Thread radio is being changed already",
            ));
        };
        let running = radio.running().await?;
        let Some(Membership { id }) = radio.membership(&running).await? else {
            return Err(Failure::new(
                ErrorCode::ThreadRadioIdle,
                "the Thread radio is on no network: nothing to leave",
            ));
        };
        let known = self.known_as(id);
        if (confirmed.id.is_some() && confirmed.id != id)
            || (confirmed.name.is_some() && confirmed.name != known)
        {
            return Err(other_network(id, known.as_deref()));
        }
        Radio::within(LEAVE_TIMEOUT, radio.agent.leave()).await?;
        info!(
            network = known.as_deref().unwrap_or("(not known)"),
            "the Thread radio of this machine left its network"
        );
        Ok(json!({
            "left": true,
            // The network stays known, with its dataset, where it was known.
            "name": known,
        }))
    }

    /// Looks at the radio from time to time and says in the log when its state changed: a
    /// radio that is missing or an agent that does not run is a warning and stops nothing.
    pub(crate) fn watch_radio(self: &Arc<Self>) {
        if self.radio.is_none() {
            return;
        }
        let part = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut last = None;
            loop {
                let Some(part) = part.upgrade() else { return };
                let Some(radio) = &part.radio else { return };
                let state = radio.state().await;
                let line = log_line(&state, part.known_as(network_id(&state)).as_deref());
                if last.as_ref() != Some(&line) {
                    match &state {
                        RadioState::Running(_) => info!("{line}"),
                        RadioState::Down(_) => warn!("{line}"),
                    }
                    last = Some(line);
                }
                drop(part);
                tokio::time::sleep(WATCH_INTERVAL).await;
            }
        });
    }
}

fn network_id(state: &RadioState) -> Option<[u8; 8]> {
    match state {
        RadioState::Running(running) => running
            .network
            .as_ref()
            .and_then(|network| network.extended_pan_id),
        RadioState::Down(_) => None,
    }
}

/// The state of the radio as one line of the log. Two states that read the same are the
/// same to the log: the neighbours come and go without a line.
fn log_line(state: &RadioState, known_as: Option<&str>) -> String {
    match state {
        RadioState::Running(running) => {
            let network = match (&running.network, known_as) {
                (None, _) => String::from("on no network"),
                (Some(_), Some(name)) => format!("on the network {name:?}"),
                (Some(network), None) => format!(
                    "on a network the controller does not know (extended PAN id {})",
                    network
                        .extended_pan_id
                        .map_or_else(|| String::from("not known"), |id| hex(&id))
                ),
            };
            let channel = running
                .network
                .as_ref()
                .and_then(|network| network.channel)
                .map(|channel| format!(", channel {channel}"))
                .unwrap_or_default();
            format!(
                "Thread radio: role {}, {network}{channel}",
                running.role.name()
            )
        }
        RadioState::Down(down) => format!(
            "Thread radio: {} ({}); devices on other networks are not concerned",
            down.reason.text(),
            down.reason.name()
        ),
    }
}

#[cfg(test)]
mod tests {
    use matter_rs_thread_radio::RadioNetwork;

    use super::*;

    #[test]
    fn the_log_says_the_state_and_not_the_neighbours() {
        let running = |role, network: Option<RadioNetwork>| {
            RadioState::Running(Running {
                role,
                network,
                neighbours: None,
                radio_version: None,
                agent_version: None,
            })
        };
        assert_eq!(
            log_line(&running(Role::Disabled, None), None),
            "Thread radio: role disabled, on no network"
        );
        let home = RadioNetwork {
            network_name: Some(String::from("home")),
            channel: Some(15),
            pan_id: Some(1),
            extended_pan_id: Some([1, 2, 3, 4, 5, 6, 7, 8]),
        };
        assert_eq!(
            log_line(&running(Role::Leader, Some(home.clone())), Some("home")),
            "Thread radio: role leader, on the network \"home\", channel 15"
        );
        assert_eq!(
            log_line(&running(Role::Router, Some(home)), None),
            "Thread radio: role router, on a network the controller does not know (extended \
             PAN id 0102030405060708), channel 15"
        );
        let down = log_line(&RadioState::Down(Down::new(Reason::RadioMissing)), None);
        assert!(down.contains("the radio is missing"), "{down}");
        assert!(down.contains("(radio-missing)"), "{down}");
    }
}
