//! The Thread radio of matter-rs: `OpenThread`'s border router agent beside the service.
//!
//! matter-rs has no Thread stack. A machine with a Thread radio stick runs `OpenThread`'s
//! `otbr-agent` as a companion service with a unit of its own (the package `matter-rs-otbr`);
//! the service has no privilege and drives the agent over the system bus. This crate is what
//! both sides of that need:
//!
//! - [`RadioSettings`]: the radio as the configuration names it (`[thread.radio]`), held to a
//!   narrow form, and the arguments the agent is started with. The command that starts the
//!   agent runs as root in the agent's unit; nothing that is not a device node or a name of
//!   an interface ever becomes an argument.
//! - [`RadioState`]: what the agent reports (role, network, neighbours), or the reason it
//!   reports nothing, named ([`Reason`]): the radio is missing, the agent is not installed,
//!   not started, ended with an error. What cannot be found out is said as not known.
//! - [`Agent`]: the agent as the service uses it, and with the feature `dbus` on Linux
//!   [`DbusAgent`], its client on the system bus, which also asks the service manager why
//!   an agent is not there.
//!
//! # Secrets
//!
//! A dataset holds the key of its network. It passes through this crate as a
//! [`Secret`](matter_rs_engine::Secret) between the bus and the caller; no error, no
//! `Debug` output and no argument of the agent has an octet of it.
//!
//! # Features
//!
//! - `dbus`: the client on D-Bus. Without it the crate links no D-Bus code.
//! - `testing`: [`testing::FakeBus`], a bus in a thread with an agent and a service manager
//!   that say what a test tells them to.

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

mod agent;
#[cfg(all(feature = "dbus", target_os = "linux"))]
mod dbus;
mod settings;
mod state;
#[cfg(all(feature = "testing", target_os = "linux"))]
pub mod testing;

pub use agent::{Agent, AgentError, Unsupported};
#[cfg(all(feature = "dbus", target_os = "linux"))]
pub use dbus::DbusAgent;
pub use settings::{
    AGENT_PATH, AGENT_UNIT, BAUDRATES, DEFAULT_BAUDRATE, DEFAULT_INTERFACE, RadioSettings,
    SettingsError, default_route_interface, is_interface_name,
};
pub use state::{
    Beacon, Down, Neighbour, RadioNetwork, RadioState, Reason, Role, Running, UnitStatus, exit,
};
