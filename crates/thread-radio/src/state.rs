//! What can be said about the radio: the agent and what it reports, or why it reports nothing.
//!
//! Every value is one the agent or the service manager gave. What was not found out is `None`
//! or [`Reason::NotKnown`], never a guess.

/// The role of the radio in its Thread network, as `OpenThread` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Role {
    /// Thread is off: the radio is on no network.
    Disabled,
    /// The radio has a network and is not attached to it at the moment.
    Detached,
    /// Attached as a child of a router.
    Child,
    /// Attached as a router.
    Router,
    /// Attached as the leader of the network.
    Leader,
    /// The agent named a role this crate does not know.
    Unknown,
}

impl Role {
    /// The role from the agent's name for it.
    #[must_use]
    pub fn from_name(name: &str) -> Self {
        match name {
            "disabled" => Self::Disabled,
            "detached" => Self::Detached,
            "child" => Self::Child,
            "router" => Self::Router,
            "leader" => Self::Leader,
            _ => Self::Unknown,
        }
    }

    /// The name of the role in answers and texts.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Detached => "detached",
            Self::Child => "child",
            Self::Router => "router",
            Self::Leader => "leader",
            Self::Unknown => "unknown",
        }
    }

    /// Whether the radio is part of its network right now.
    #[must_use]
    pub const fn attached(self) -> bool {
        matches!(self, Self::Child | Self::Router | Self::Leader)
    }
}

/// The network the radio is on, as far as the agent says it. Nothing of its keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RadioNetwork {
    /// The network name.
    pub network_name: Option<String>,
    /// The channel.
    pub channel: Option<u16>,
    /// The PAN id.
    pub pan_id: Option<u16>,
    /// The extended PAN id.
    pub extended_pan_id: Option<[u8; 8]>,
}

/// A Thread device in radio range of the radio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Neighbour {
    /// The extended address of the device.
    pub extended_address: u64,
    /// Its short address in the network.
    pub rloc16: u16,
    /// Seconds since it was last heard.
    pub age_s: u32,
    /// The average signal strength, in dBm.
    pub average_rssi: i8,
    /// The signal strength of the last frame, in dBm.
    pub last_rssi: i8,
    /// The quality of the link towards the radio, 0 to 3.
    pub link_quality_in: u8,
    /// Whether the device is a child of the radio.
    pub child: bool,
    /// Whether it is a full Thread device.
    pub full_thread_device: bool,
    /// Whether its receiver is on when it is idle.
    pub rx_on_when_idle: bool,
}

/// An IEEE 802.15.4 network a scan of the radio heard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Beacon {
    /// The extended address of the device that answered.
    pub extended_address: u64,
    /// The PAN id of its network.
    pub pan_id: u16,
    /// The channel it answered on.
    pub channel: u8,
    /// The signal strength, in dBm.
    pub rssi: i16,
    /// The link quality indicator of the answer.
    pub lqi: u8,
}

/// An agent that runs and answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    /// The role of the radio.
    pub role: Role,
    /// The network the radio is on; `None` while Thread is off, when the agent's values are
    /// those of no network.
    pub network: Option<RadioNetwork>,
    /// The Thread devices in radio range; `None` when the agent did not say.
    pub neighbours: Option<Vec<Neighbour>>,
    /// The firmware of the radio, as it names itself.
    pub radio_version: Option<String>,
    /// The version of the agent.
    pub agent_version: Option<String>,
}

/// Why the agent reports nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Reason {
    /// The service manager knows no unit of the agent: the package is not installed.
    AgentNotInstalled,
    /// The unit of the agent is there and not started.
    AgentStopped,
    /// The unit of the agent runs and the agent has not come to the bus yet.
    AgentStarting,
    /// The agent was not started because the serial device of the radio does not exist.
    RadioMissing,
    /// The agent ended because the radio did not answer: nothing that speaks the protocol
    /// is behind the device at this speed.
    RadioSilent,
    /// The agent ended because the firmware of the radio does not fit it.
    RadioIncompatible,
    /// The agent was not started because the configuration its unit read names no radio it
    /// could use, or this build has no part for one.
    AgentNotConfigured,
    /// The agent ended otherwise, or was ended by a signal; the service manager starts it
    /// again.
    AgentFailed,
    /// The system bus cannot be reached.
    BusUnreachable,
    /// The bus does not let this user talk to the agent.
    AccessDenied,
    /// The agent is on the bus and did not answer in time.
    AgentNotAnswering,
    /// This platform has no part for a Thread radio.
    NotSupported,
    /// The agent is not on the bus and why could not be found out.
    NotKnown,
}

impl Reason {
    /// The name of the reason in answers.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::AgentNotInstalled => "agent-not-installed",
            Self::AgentStopped => "agent-stopped",
            Self::AgentStarting => "agent-starting",
            Self::RadioMissing => "radio-missing",
            Self::RadioSilent => "radio-silent",
            Self::RadioIncompatible => "radio-incompatible",
            Self::AgentNotConfigured => "agent-not-configured",
            Self::AgentFailed => "agent-failed",
            Self::BusUnreachable => "bus-unreachable",
            Self::AccessDenied => "access-denied",
            Self::AgentNotAnswering => "agent-not-answering",
            Self::NotSupported => "not-supported",
            Self::NotKnown => "not-known",
        }
    }

    /// The reason as a sentence for people, with what to do about it.
    #[must_use]
    pub const fn text(self) -> &'static str {
        match self {
            Self::AgentNotInstalled => {
                "the border router agent is not installed: the system knows no unit \
                 matter-rs-otbr.service (package matter-rs-otbr)"
            }
            Self::AgentStopped => {
                "the border router agent is not started (`systemctl enable --now matter-rs-otbr`)"
            }
            Self::AgentStarting => "the border router agent is starting",
            Self::RadioMissing => {
                "the radio is missing: the serial device `thread.radio.device` names does not \
                 exist. The agent is started again as soon as it does"
            }
            Self::RadioSilent => {
                "the radio does not answer: check `thread.radio.baudrate` and \
                 `thread.radio.flow_control` against the firmware of the stick, and that the \
                 device is a Thread radio co-processor (RCP)"
            }
            Self::RadioIncompatible => {
                "the firmware of the radio does not fit the border router agent: it needs a \
                 newer radio co-processor (RCP) firmware"
            }
            Self::AgentNotConfigured => {
                "the border router agent was not started: the configuration its unit reads has \
                 no usable `[thread.radio]`, or the installed matter-rs has no part for one \
                 (`journalctl -u matter-rs-otbr` says which)"
            }
            Self::AgentFailed => {
                "the border router agent ended with an error and is started again \
                 (`journalctl -u matter-rs-otbr` says why). When it ends a few seconds after \
                 every start, the radio usually does not answer: check `thread.radio.baudrate` \
                 and `thread.radio.flow_control` against the firmware of the stick"
            }
            Self::BusUnreachable => "the system bus (D-Bus) cannot be reached",
            Self::AccessDenied => {
                "the system bus does not let this user talk to the border router agent: the \
                 policy of the package matter-rs-otbr allows the user `matter-rs` and the \
                 Thread interface `wpan0`"
            }
            Self::AgentNotAnswering => "the border router agent is running and does not answer",
            Self::NotSupported => "a Thread radio is supported on Linux only",
            Self::NotKnown => {
                "the border router agent is not running, and why could not be found out"
            }
        }
    }
}

/// An agent that reports nothing, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Down {
    /// The reason.
    pub reason: Reason,
    /// The exit status of the agent's last run, where the service manager told one.
    pub exit_status: Option<i32>,
}

impl Down {
    /// An agent that is down for `reason`.
    #[must_use]
    pub const fn new(reason: Reason) -> Self {
        Self {
            reason,
            exit_status: None,
        }
    }
}

/// The state of the radio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RadioState {
    /// The agent runs and answers.
    Running(Running),
    /// It does not.
    Down(Down),
}

/// The exit statuses the command that starts the agent ends with when it does not start it.
pub mod exit {
    /// The serial device of the radio does not exist (`EX_NOINPUT`).
    pub const RADIO_MISSING: i32 = 66;
    /// The agent is not installed (`EX_UNAVAILABLE`).
    pub const AGENT_MISSING: i32 = 69;
    /// The configuration names no usable radio (`EX_CONFIG`).
    pub const NOT_CONFIGURED: i32 = 78;
    /// The command line was not understood, also by a build without the radio.
    pub const USAGE: i32 = 2;
}

/// What the service manager says about the unit of the agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitStatus {
    /// `LoadState`: `loaded`, `not-found`, ...
    pub load_state: Option<String>,
    /// `ActiveState`: `active`, `inactive`, `activating`, `failed`, ...
    pub active_state: Option<String>,
    /// `SubState`: `running`, `auto-restart`, `dead`, ...
    pub sub_state: Option<String>,
    /// `ExecMainCode`: how the last main process ended (1 exited, 2 killed, 3 dumped), 0
    /// when none has ended.
    pub exec_main_code: Option<i32>,
    /// `ExecMainStatus`: its exit status or the signal.
    pub exec_main_status: Option<i32>,
}

/// How a process ended, as the service manager counts it (`CLD_EXITED`).
const EXITED: i32 = 1;

impl UnitStatus {
    /// Why an agent whose unit is in this state is not on the bus.
    #[must_use]
    pub fn reason(&self) -> Down {
        let state = |value: &Option<String>| value.clone().unwrap_or_default();
        let (load, active, sub) = (
            state(&self.load_state),
            state(&self.active_state),
            state(&self.sub_state),
        );
        if load == "not-found" {
            return Down::new(Reason::AgentNotInstalled);
        }
        if load.is_empty() && active.is_empty() {
            return Down::new(Reason::NotKnown);
        }
        // What the last run ended with, where one has ended.
        let ended = match (self.exec_main_code, self.exec_main_status) {
            (Some(EXITED), Some(status)) => Some(Ok(status)),
            (Some(code), Some(signal)) if code > EXITED => Some(Err(signal)),
            _ => None,
        };
        let of_the_run = |fallback: Reason| match ended {
            Some(Ok(exit::RADIO_MISSING)) => Down {
                reason: Reason::RadioMissing,
                exit_status: Some(exit::RADIO_MISSING),
            },
            Some(Ok(exit::AGENT_MISSING)) => Down {
                reason: Reason::AgentNotInstalled,
                exit_status: Some(exit::AGENT_MISSING),
            },
            Some(Ok(status @ (exit::NOT_CONFIGURED | exit::USAGE))) => Down {
                reason: Reason::AgentNotConfigured,
                exit_status: Some(status),
            },
            // OpenThread's exit codes: the radio is of another protocol version (3) or did
            // not answer (6).
            Some(Ok(3)) => Down {
                reason: Reason::RadioIncompatible,
                exit_status: Some(3),
            },
            Some(Ok(6)) => Down {
                reason: Reason::RadioSilent,
                exit_status: Some(6),
            },
            Some(Ok(0)) | None => Down::new(fallback),
            Some(Ok(status)) => Down {
                reason: Reason::AgentFailed,
                exit_status: Some(status),
            },
            Some(Err(_signal)) => Down::new(Reason::AgentFailed),
        };
        match active.as_str() {
            // Between two runs: the last one says why.
            "activating" if sub == "auto-restart" => of_the_run(Reason::AgentStarting),
            "active" | "reloading" | "activating" => Down::new(Reason::AgentStarting),
            "failed" => of_the_run(Reason::AgentFailed),
            "inactive" | "deactivating" => of_the_run(Reason::AgentStopped),
            _ => Down::new(Reason::NotKnown),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(load: &str, active: &str, sub: &str, code: i32, status: i32) -> UnitStatus {
        UnitStatus {
            load_state: Some(String::from(load)),
            active_state: Some(String::from(active)),
            sub_state: Some(String::from(sub)),
            exec_main_code: Some(code),
            exec_main_status: Some(status),
        }
    }

    #[test]
    fn the_state_of_the_unit_names_why_the_agent_is_not_there() {
        let reason = |unit: UnitStatus| unit.reason().reason;
        assert_eq!(
            reason(unit("not-found", "inactive", "dead", 0, 0)),
            Reason::AgentNotInstalled
        );
        assert_eq!(
            reason(unit("loaded", "inactive", "dead", 0, 0)),
            Reason::AgentStopped
        );
        assert_eq!(
            reason(unit("loaded", "active", "running", 0, 0)),
            Reason::AgentStarting
        );
        assert_eq!(
            reason(unit("loaded", "activating", "start-pre", 0, 0)),
            Reason::AgentStarting
        );
        for (status, expected) in [
            (exit::RADIO_MISSING, Reason::RadioMissing),
            (exit::AGENT_MISSING, Reason::AgentNotInstalled),
            (exit::NOT_CONFIGURED, Reason::AgentNotConfigured),
            (exit::USAGE, Reason::AgentNotConfigured),
            (3, Reason::RadioIncompatible),
            (6, Reason::RadioSilent),
            (1, Reason::AgentFailed),
            (5, Reason::AgentFailed),
            // The agent ends itself this way after it left its network.
            (7, Reason::AgentFailed),
        ] {
            let down = unit("loaded", "activating", "auto-restart", 1, status).reason();
            assert_eq!(down.reason, expected, "{status}");
            assert_eq!(down.exit_status, Some(status));
            assert_eq!(
                reason(unit("loaded", "failed", "failed", 1, status)),
                expected,
                "{status}"
            );
        }
        // Ended by a signal: a crash. The number of the signal is no exit status.
        let crashed = unit("loaded", "activating", "auto-restart", 3, 11).reason();
        assert_eq!(crashed, Down::new(Reason::AgentFailed));
        assert_eq!(
            reason(unit("loaded", "failed", "failed", 2, 9)),
            Reason::AgentFailed
        );
        // A unit that was stopped after a run that failed says the failure.
        assert_eq!(
            reason(unit("loaded", "inactive", "dead", 1, exit::RADIO_MISSING)),
            Reason::RadioMissing
        );
    }

    #[test]
    fn what_was_not_found_out_is_not_known() {
        assert_eq!(UnitStatus::default().reason(), Down::new(Reason::NotKnown));
        let odd = UnitStatus {
            load_state: Some(String::from("loaded")),
            active_state: Some(String::from("maintenance")),
            ..UnitStatus::default()
        };
        assert_eq!(odd.reason(), Down::new(Reason::NotKnown));
        // A state without the last run says the state, not a guess about the run.
        let no_run = UnitStatus {
            load_state: Some(String::from("loaded")),
            active_state: Some(String::from("failed")),
            ..UnitStatus::default()
        };
        assert_eq!(no_run.reason(), Down::new(Reason::AgentFailed));
    }

    #[test]
    fn roles_have_their_names() {
        for role in [
            Role::Disabled,
            Role::Detached,
            Role::Child,
            Role::Router,
            Role::Leader,
        ] {
            assert_eq!(Role::from_name(role.name()), role);
        }
        assert_eq!(Role::from_name("sleepy"), Role::Unknown);
        assert!(Role::Leader.attached() && Role::Child.attached() && Role::Router.attached());
        assert!(!Role::Detached.attached() && !Role::Disabled.attached());
    }
}
