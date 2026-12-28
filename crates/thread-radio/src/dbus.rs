//! The client of the agent on the system bus.
//!
//! The agent (`io.openthread.BorderRouter.<interface>`) is asked for single properties, never
//! for all of them at once: the dataset with the network key is one of them, and it is read
//! only where the caller asks for it. When the agent is not on the bus, the service manager
//! (`org.freedesktop.systemd1`) is asked for the state of the agent's unit, which every user
//! may read; the last exit status of the unit names the reason.

use std::sync::{Mutex, PoisonError};

use matter_rs_engine::{BoxFuture, Secret};
use zbus::{Connection, fdo};
use zbus::{OwnedVariant as OwnedValue, Variant as Value};

use crate::agent::{Agent, AgentError};
use crate::settings::AGENT_UNIT;
use crate::state::{
    Beacon, Down, Neighbour, RadioNetwork, RadioState, Reason, Role, Running, UnitStatus,
};

pub(crate) const BUS: &str = "org.freedesktop.DBus";
pub(crate) const BUS_PATH: &str = "/org/freedesktop/DBus";
pub(crate) const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
pub(crate) const AGENT: &str = "io.openthread.BorderRouter";
pub(crate) const AGENT_ERROR: &str = "io.openthread.Error.";
pub(crate) const MANAGER: &str = "org.freedesktop.systemd1";
pub(crate) const MANAGER_PATH: &str = "/org/freedesktop/systemd1";
pub(crate) const MANAGER_INTERFACE: &str = "org.freedesktop.systemd1.Manager";
pub(crate) const UNIT_INTERFACE: &str = "org.freedesktop.systemd1.Unit";
pub(crate) const SERVICE_INTERFACE: &str = "org.freedesktop.systemd1.Service";

/// Every channel of the 2.4 GHz band, 11 to 26.
const ALL_CHANNELS: u32 = 0x07ff_f800;

/// The longest name of an error of the agent that is passed on.
const MAX_ERROR_NAME_LEN: usize = 48;

/// What went wrong with a call.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fault {
    /// The connection to the bus is gone.
    Bus,
    /// The bus refused the call.
    Denied,
    /// Nobody has the name, or its owner went away before it answered.
    Gone,
    /// The agent answered with an error of its own.
    Refused(String),
    /// Something else.
    Other,
}

impl From<Fault> for AgentError {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::Bus => Self::Down(Reason::BusUnreachable),
            Fault::Denied => Self::Down(Reason::AccessDenied),
            Fault::Gone => Self::Down(Reason::NotKnown),
            Fault::Refused(name) => Self::Refused(name),
            Fault::Other => Self::Protocol,
        }
    }
}

/// The name of an error of the agent, without what could change a line it is shown in. The
/// text of an error is never passed on.
fn error_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(MAX_ERROR_NAME_LEN)
        .collect()
}

fn fault(error: &zbus::Error) -> Fault {
    match error {
        zbus::Error::InputOutput(_) => Fault::Bus,
        zbus::Error::MethodError(name, _, _) => match name.as_str() {
            "org.freedesktop.DBus.Error.AccessDenied" => Fault::Denied,
            "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.DBus.Error.NoReply"
            | "org.freedesktop.DBus.Error.Disconnected" => Fault::Gone,
            name => name
                .strip_prefix(AGENT_ERROR)
                .map_or(Fault::Other, |name| Fault::Refused(error_name(name))),
        },
        zbus::Error::FDO(error) => match &**error {
            fdo::Error::AccessDenied(_) => Fault::Denied,
            fdo::Error::ServiceUnknown(_)
            | fdo::Error::NameHasNoOwner(_)
            | fdo::Error::NoReply(_)
            | fdo::Error::Disconnected(_) => Fault::Gone,
            fdo::Error::IOError(_) | fdo::Error::NoServer(_) => Fault::Bus,
            _ => Fault::Other,
        },
        _ => Fault::Other,
    }
}

/// The agent of this machine, on the system bus.
pub struct DbusAgent {
    /// The address of the bus; `None` for the system bus.
    address: Option<String>,
    name: String,
    path: String,
    unit: String,
    connection: Mutex<Option<Connection>>,
}

impl std::fmt::Debug for DbusAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbusAgent")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl DbusAgent {
    /// The agent that serves the Thread interface `interface`, on the system bus.
    #[must_use]
    pub fn new(interface: &str) -> Self {
        Self {
            address: None,
            name: format!("{AGENT}.{interface}"),
            path: format!("/io/openthread/BorderRouter/{interface}"),
            unit: String::from(AGENT_UNIT),
            connection: Mutex::new(None),
        }
    }

    /// The same agent on the bus at `address`, such as `unix:path=/run/dbus/system_bus_socket`.
    #[must_use]
    pub fn on_bus(mut self, address: impl Into<String>) -> Self {
        self.address = Some(address.into());
        self
    }

    /// The connection to the bus: the one of the last call, or a new one.
    async fn connection(&self) -> Result<Connection, Fault> {
        let kept = self
            .connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(connection) = kept {
            return Ok(connection);
        }
        let builder = match &self.address {
            Some(address) => zbus::connection::Builder::address(address.as_str()),
            None => zbus::connection::Builder::system(),
        };
        let connection = builder.build().await.map_err(|_| Fault::Bus)?;
        *self
            .connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(connection.clone());
        Ok(connection)
    }

    /// Lets go of a connection that failed, so that the next call makes a new one.
    fn forget(&self, fault: &Fault) {
        if *fault == Fault::Bus {
            *self
                .connection
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = None;
        }
    }

    /// Calls a method and reads its answer as `T`.
    async fn call<B, T>(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        body: &B,
    ) -> Result<T, Fault>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType + Sync,
        T: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
    {
        let connection = self.connection().await?;
        let answer = connection
            .call_method(Some(destination), path, Some(interface), member, body)
            .await
            .map_err(|error| {
                let fault = fault(&error);
                self.forget(&fault);
                fault
            })?;
        answer.body().deserialize::<T>().map_err(|_| Fault::Other)
    }

    /// One property of an object.
    async fn property(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        name: &str,
    ) -> Result<OwnedValue, Fault> {
        self.call(destination, path, PROPERTIES, "Get", &(interface, name))
            .await
    }

    /// One property of the agent, as `T`; `None` when the agent does not give it as that.
    async fn agent_property<T>(&self, name: &str) -> Result<Option<T>, Fault>
    where
        T: TryFrom<OwnedValue>,
    {
        match self.property(&self.name, &self.path, AGENT, name).await {
            Ok(value) => Ok(T::try_from(value).ok()),
            // A property the agent does not have, or cannot give right now.
            Err(Fault::Refused(_) | Fault::Other) => Ok(None),
            Err(fault) => Err(fault),
        }
    }

    /// What the service manager says about the unit of the agent.
    async fn unit_status(&self) -> Result<UnitStatus, Fault> {
        let unit: zbus::OwnedObjectPath = self
            .call(
                MANAGER,
                MANAGER_PATH,
                MANAGER_INTERFACE,
                "LoadUnit",
                &(self.unit.as_str(),),
            )
            .await?;
        let text =
            |value: Result<OwnedValue, Fault>| value.ok().and_then(|v| String::try_from(v).ok());
        let number =
            |value: Result<OwnedValue, Fault>| value.ok().and_then(|v| i32::try_from(v).ok());
        let unit = unit.as_str();
        Ok(UnitStatus {
            load_state: text(
                self.property(MANAGER, unit, UNIT_INTERFACE, "LoadState")
                    .await,
            ),
            active_state: text(
                self.property(MANAGER, unit, UNIT_INTERFACE, "ActiveState")
                    .await,
            ),
            sub_state: text(
                self.property(MANAGER, unit, UNIT_INTERFACE, "SubState")
                    .await,
            ),
            exec_main_code: number(
                self.property(MANAGER, unit, SERVICE_INTERFACE, "ExecMainCode")
                    .await,
            ),
            exec_main_status: number(
                self.property(MANAGER, unit, SERVICE_INTERFACE, "ExecMainStatus")
                    .await,
            ),
        })
    }

    /// Why the agent is not on the bus.
    async fn absent(&self) -> RadioState {
        RadioState::Down(match self.unit_status().await {
            Ok(unit) => unit.reason(),
            Err(Fault::Bus) => Down::new(Reason::BusUnreachable),
            // No service manager that answers, or one that may not be asked.
            Err(_) => Down::new(Reason::NotKnown),
        })
    }

    async fn read_state(&self) -> RadioState {
        let owned: Result<bool, Fault> = self
            .call(BUS, BUS_PATH, BUS, "NameHasOwner", &(self.name.as_str(),))
            .await;
        match owned {
            Ok(true) => {}
            Ok(false) => return self.absent().await,
            Err(Fault::Bus) => return RadioState::Down(Down::new(Reason::BusUnreachable)),
            Err(_) => return RadioState::Down(Down::new(Reason::NotKnown)),
        }
        // The role first: an agent that answers it is there and may be asked.
        let role = match self.agent_property::<String>("DeviceRole").await {
            Ok(Some(role)) => Role::from_name(&role),
            Ok(None) => Role::Unknown,
            Err(Fault::Denied) => return RadioState::Down(Down::new(Reason::AccessDenied)),
            Err(Fault::Bus) => return RadioState::Down(Down::new(Reason::BusUnreachable)),
            // It went away between the two questions.
            Err(_) => return self.absent().await,
        };
        // Everything else is told where the agent tells it.
        let network = if role == Role::Disabled {
            // With Thread off the agent answers the values of no network.
            None
        } else {
            Some(RadioNetwork {
                network_name: self.agent_property("NetworkName").await.ok().flatten(),
                channel: self.agent_property("Channel").await.ok().flatten(),
                pan_id: self.agent_property("PanId").await.ok().flatten(),
                extended_pan_id: self
                    .agent_property::<u64>("ExtPanId")
                    .await
                    .ok()
                    .flatten()
                    .map(u64::to_be_bytes),
            })
        };
        let neighbours = match self
            .property(&self.name, &self.path, AGENT, "NeighborTable")
            .await
        {
            Ok(table) => neighbours(&table),
            Err(_) => None,
        };
        RadioState::Running(Running {
            role,
            network,
            neighbours,
            radio_version: self.agent_property("OtRcpVersion").await.ok().flatten(),
            agent_version: self.agent_property("OtbrVersion").await.ok().flatten(),
        })
    }
}

/// The neighbour table as the agent gives it: an array of structures of fifteen fields. An
/// entry of another shape is passed over; a value that is no array says nothing.
fn neighbours(table: &Value<'_>) -> Option<Vec<Neighbour>> {
    let Value::Array(entries) = table else {
        return None;
    };
    Some(
        entries
            .iter()
            .filter_map(|entry| {
                let Value::Structure(entry) = entry else {
                    return None;
                };
                let [
                    Value::U64(extended_address),
                    Value::U32(age_s),
                    Value::U16(rloc16),
                    _link_frame_counter,
                    _mle_frame_counter,
                    Value::U8(link_quality_in),
                    Value::U8(average_rssi),
                    Value::U8(last_rssi),
                    _frame_error_rate,
                    _message_error_rate,
                    _version,
                    Value::Bool(rx_on_when_idle),
                    Value::Bool(full_thread_device),
                    _full_network_data,
                    Value::Bool(child),
                ] = entry.fields()
                else {
                    return None;
                };
                Some(Neighbour {
                    extended_address: *extended_address,
                    rloc16: *rloc16,
                    age_s: *age_s,
                    // The agent sends the signed octets as unsigned ones.
                    average_rssi: i8::from_ne_bytes([*average_rssi]),
                    last_rssi: i8::from_ne_bytes([*last_rssi]),
                    link_quality_in: *link_quality_in,
                    child: *child,
                    full_thread_device: *full_thread_device,
                    rx_on_when_idle: *rx_on_when_idle,
                })
            })
            .collect(),
    )
}

/// One result of a scan as the agent sends it: extended address, network name, extended PAN
/// id, steering data, PAN id, joiner port, channel, RSSI, LQI, version and two flags.
type ScanResult = (
    u64,
    String,
    u64,
    Vec<u8>,
    u16,
    u16,
    u8,
    i16,
    u8,
    u8,
    bool,
    bool,
);

impl Agent for DbusAgent {
    fn state(&self) -> BoxFuture<'_, RadioState> {
        Box::pin(self.read_state())
    }

    fn scan(&self) -> BoxFuture<'_, Result<Vec<Beacon>, AgentError>> {
        Box::pin(async move {
            let results: Vec<ScanResult> = self
                .call(&self.name, &self.path, AGENT, "Scan", &())
                .await?;
            Ok(results
                .into_iter()
                .map(|result| Beacon {
                    extended_address: result.0,
                    pan_id: result.4,
                    channel: result.6,
                    rssi: result.7,
                    lqi: result.8,
                })
                .collect())
        })
    }

    fn dataset(&self) -> BoxFuture<'_, Result<Option<Secret<Vec<u8>>>, AgentError>> {
        Box::pin(async move {
            let value = match self
                .property(&self.name, &self.path, AGENT, "ActiveDatasetTlvs")
                .await
            {
                Ok(value) => value,
                // OpenThread says so when it has no dataset.
                Err(Fault::Refused(name)) if name == "NotFound" => return Ok(None),
                Err(fault) => return Err(fault.into()),
            };
            let tlvs = Vec::<u8>::try_from(value).map_err(|_| AgentError::Protocol)?;
            Ok((!tlvs.is_empty()).then(|| Secret::new(tlvs)))
        })
    }

    fn form<'a>(
        &'a self,
        network_name: &'a str,
        channel: Option<u8>,
    ) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            let mask = match channel {
                Some(channel @ 11..=26) => 1_u32 << channel,
                Some(_) => return Err(AgentError::Refused(String::from("InvalidArgs"))),
                None => ALL_CHANNELS,
            };
            // An empty key and an empty PSKc, and all bits set for the two ids: the agent
            // makes them, at random.
            let body = (
                Vec::<u8>::new(),
                u16::MAX,
                network_name,
                u64::MAX,
                Vec::<u8>::new(),
                mask,
            );
            self.call::<_, ()>(&self.name, &self.path, AGENT, "Attach", &body)
                .await?;
            Ok(())
        })
    }

    fn join<'a>(&'a self, dataset: &'a Secret<Vec<u8>>) -> BoxFuture<'a, Result<(), AgentError>> {
        Box::pin(async move {
            let tlvs = Value::from(dataset.expose().as_slice());
            self.call::<_, ()>(
                &self.name,
                &self.path,
                PROPERTIES,
                "Set",
                &(AGENT, "ActiveDatasetTlvs", tlvs),
            )
            .await?;
            self.call::<_, ()>(&self.name, &self.path, AGENT, "Attach", &())
                .await?;
            Ok(())
        })
    }

    fn leave(&self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            self.call::<_, ()>(&self.name, &self.path, AGENT, "LeaveNetwork", &())
                .await?;
            Ok(())
        })
    }
}
