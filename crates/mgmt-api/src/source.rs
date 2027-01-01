//! What the management API serves: the trait the service implements and the data it returns.

use core::fmt;
use std::path::Path;
use std::time::SystemTime;

use matter_rs_adapter_api::{AdapterId, Health, NodeState, WindowDuration};
use matter_rs_config::{
    ConfigSource, Diagnostic, Environment, Loaded, Platform, SystemEnvironment, load_source,
};
use matter_rs_engine::{Attestation, BoxFuture, Secret, SetupCredentials, Window};

/// The state of the service: its version, the node and the adapters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// The version of the service.
    pub version: String,
    /// The node's commissioning state; `None` while the node is not running.
    pub node: Option<NodeState>,
    /// The adapter instances with their health, in the order they were added: that of the
    /// configuration at the start, then those a reload added.
    pub adapters: Vec<AdapterStatus>,
    /// The last reload of the configuration since the service started; `None` when there
    /// was none.
    pub reload: Option<ReloadReport>,
}

/// What a node that is paired over Bluetooth does about it: whether it advertises, and
/// where it stands with the Wi-Fi of its machine. Every name is one of the engine's stable
/// names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluetoothPairing {
    /// What the node does about advertising: `off`, `idle`, `not-needed`, `advertising`,
    /// `connected` or `unavailable`.
    pub advertising: &'static str,
    /// Why nothing can be advertised, when `advertising` is `unavailable`.
    pub advertising_reason: Option<&'static str>,
    /// Where the node stands with the Wi-Fi of its machine: `off`, `not-needed`, `offered`,
    /// `trial` or `joined`.
    pub host_wifi: &'static str,
    /// Why the Wi-Fi cannot be set up, or why the last attempt to join failed.
    pub host_wifi_fault: Option<&'static str>,
    /// That reason as a sentence that says what to do.
    pub host_wifi_message: Option<&'static str>,
    /// The rights the service lacks to set up the Wi-Fi, by the names the system has for
    /// them.
    pub missing_rights: Vec<String>,
}

/// How a reload of the configuration ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadResult {
    /// Everything a running service can apply was applied.
    Applied,
    /// Some adapters or devices could not be applied; the others were.
    Partial,
    /// The file is not valid; nothing changed.
    Invalid,
    /// The file is valid but does not fit the running node; nothing changed.
    Refused,
    /// The file could not be read; nothing changed.
    Failed,
}

impl ReloadResult {
    /// The result as the API spells it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Partial => "partial",
            Self::Invalid => "invalid",
            Self::Refused => "refused",
            Self::Failed => "failed",
        }
    }
}

/// What a reload of the configuration did. Nothing in it may hold a secret: it names adapter
/// and device ids and configuration keys, and its messages are the loader's and the adapters'.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReloadReport {
    /// When the reload ended.
    pub time: SystemTime,
    /// What asked for it: `signal` or `api`.
    pub trigger: String,
    /// How it ended.
    pub result: ReloadResult,
    /// The outcome in one sentence, for people.
    pub message: String,
    /// The keys of the file that differ from the running configuration and are not applied
    /// before a restart; empty when the running configuration is current.
    pub restart_required: Vec<String>,
    /// The adapter instances the reload added (started).
    pub adapters_added: Vec<String>,
    /// The adapter instances the reload removed (stopped).
    pub adapters_removed: Vec<String>,
    /// The adapter instances the reload restarted: their own configuration changed, or their
    /// devices did and the adapter does not take that while it runs.
    pub adapters_restarted: Vec<String>,
    /// The devices the reload added.
    pub devices_added: Vec<String>,
    /// The devices the reload removed.
    pub devices_removed: Vec<String>,
    /// The devices the reload replaced: their definition changed.
    pub devices_replaced: Vec<String>,
    /// What could not be applied; the rest was.
    pub failed: Vec<ReloadFailure>,
    /// What the loader said about the file: the errors of an invalid one, the warnings of a
    /// valid one.
    pub diagnostics: Vec<Diagnostic>,
}

/// One adapter or device a reload could not apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReloadFailure {
    /// What failed, such as ``adapter `home` ``.
    pub subject: String,
    /// Why. Must not contain a secret.
    pub message: String,
}

/// One adapter instance and its health.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterStatus {
    /// The instance: its kind and the name of its `[adapters.<name>]` table.
    pub id: AdapterId,
    /// Its health, as the adapter reports it and the supervisor observes it.
    pub health: Health,
}

/// A bridged device of the configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// The device key: the id of its `[devices.<id>]` table.
    pub key: String,
    /// The label controllers show.
    pub name: String,
    /// The parts, in order; one for a single device.
    pub parts: Vec<DevicePart>,
    /// The layout the device is configured with: `composed` or `split`.
    pub layout: &'static str,
    /// The name of the adapter instance that feeds the device.
    pub adapter: String,
    /// Whether the device is reachable; `None` while its adapter has not added it to the node.
    pub reachable: Option<bool>,
}

/// One part of a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevicePart {
    /// The device kind, as the configuration spells it (`dimmable-light`).
    pub kind: String,
    /// The label of the part, for composed devices.
    pub label: Option<String>,
    /// The name controllers show for the part when the device really is split (several parts
    /// in the split layout); `None` otherwise.
    pub name: Option<String>,
}

/// What identifies the node to a commissioner, without anything that lets one commission it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pairing {
    /// The discriminator.
    pub discriminator: u16,
    /// The vendor id.
    pub vendor_id: u16,
    /// The product id.
    pub product_id: u16,
    /// The node's commissioning state; `None` while the node is not running.
    pub state: Option<NodeState>,
    /// The kind of the commissioning window that is open; `None` when none is, and when the
    /// kind is not known.
    pub window: Option<Window>,
    /// How many seconds the open window has left; `None` when none is open, and when the
    /// service does not know because somebody else opened the window.
    pub window_seconds_left: Option<u64>,
    /// How many fabrics the node has places for; `None` when that is not limited or not known.
    pub max_fabrics: Option<u32>,
    /// Whether the service has the setup passcode and with it the pairing codes. A node that
    /// was given only the verifier of its passcode cannot show them.
    pub code_known: bool,
}

/// Why a commissioning window was not opened. Nothing in it may hold a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowRefusal {
    /// Every place for a fabric is taken: nobody could join through the window.
    NoFreePlace {
        /// How many fabrics the node is part of.
        fabrics: u32,
        /// How many it has places for.
        max_fabrics: u32,
    },
    /// The window cannot be changed right now, with the reason for the client.
    Unavailable(String),
}

impl fmt::Display for WindowRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoFreePlace {
                fabrics,
                max_fabrics,
            } => write!(
                f,
                "the node is part of {fabrics} fabrics and has places for {max_fabrics}: no \
                 further ecosystem can add it before it is removed from one of them \
                 (`matter-rs fabrics list`, or the list on the pairing page, shows them)"
            ),
            Self::Unavailable(reason) => f.write_str(reason),
        }
    }
}

/// A fabric the node itself is part of: an ecosystem the bridge is paired with, or the fabric
/// of the node's own controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeFabric {
    /// The index of the fabric on the node; `None` for the controller's own, whose index the
    /// engine does not give out.
    pub fabric_index: Option<u8>,
    /// The vendor id of the fabric's administrator.
    pub vendor_id: u16,
    /// A name for the vendor id, where the service knows one for certain.
    pub vendor_name: Option<&'static str>,
    /// The fabric id.
    pub fabric_id: u64,
    /// The label the administrator gave the fabric: any text it likes, often empty.
    pub label: String,
    /// Whether it is the fabric of the node's own controller; `None` when that cannot be told
    /// right now.
    pub ours: Option<bool>,
}

/// What confirms the removal of the node from a fabric: the ids of the entry, as the list
/// showed them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FabricConfirmation {
    /// The vendor id.
    pub vendor_id: u16,
    /// The fabric id.
    pub fabric_id: u64,
}

/// Why the node was not removed from a fabric, or its fabrics were not listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FabricRefusalKind {
    /// The vendor id and the fabric id of the entry were not both given.
    NotConfirmed,
    /// The node is in no fabric with this index.
    Unknown,
    /// The fabric with this index is not the one that was confirmed.
    Changed,
    /// The fabric is the one of the node's own controller.
    Own,
    /// The fabrics cannot be read or changed right now.
    Unavailable,
}

impl FabricRefusalKind {
    /// The stable code of the refusal.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotConfirmed => "confirmation_missing",
            Self::Unknown => "unknown_fabric",
            Self::Changed => "fabric_changed",
            Self::Own => "own_fabric",
            Self::Unavailable => "fabrics_unavailable",
        }
    }
}

/// A request about the fabrics of the node that was refused: nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FabricRefusal {
    /// Why.
    pub kind: FabricRefusalKind,
    /// Why, for the client. Must not contain a secret.
    pub message: String,
}

impl FabricRefusal {
    fn unavailable(message: &str) -> Self {
        Self {
            kind: FabricRefusalKind::Unavailable,
            message: String::from(message),
        }
    }
}

/// The codes a commissioner pairs with. Both encode the setup passcode.
///
/// The [`Debug`](fmt::Debug) output shows neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingCode {
    /// The payload of the QR code (`MT:...`).
    pub qr_payload: Secret<String>,
    /// The manual pairing code.
    pub manual_code: Secret<String>,
}

/// Something the source cannot give right now, with the reason for the client. The reason
/// must not contain a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable(pub String);

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The environment of the service, except that the devices file reads as the text a client
/// sent.
struct WithDevices<'a> {
    devices: &'a str,
    environment: &'a dyn Environment,
}

impl Environment for WithDevices<'_> {
    fn var(&self, name: &str) -> Option<String> {
        self.environment.var(name)
    }

    fn read_file(&self, path: &Path) -> std::io::Result<String> {
        self.environment.read_file(path)
    }

    fn read_devices_file(&self, _path: &Path) -> std::io::Result<String> {
        Ok(self.devices.to_owned())
    }

    fn read_credential_file(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        self.environment.read_credential_file(path)
    }

    fn file_mode(&self, path: &Path) -> Option<u32> {
        self.environment.file_mode(path)
    }

    fn check_setup(&self, setup: &SetupCredentials) -> Result<(), String> {
        self.environment.check_setup(setup)
    }

    fn check_attestation(
        &self,
        vendor_id: u16,
        product_id: u16,
        attestation: &Attestation,
    ) -> Result<(), String> {
        self.environment
            .check_attestation(vendor_id, product_id, attestation)
    }

    fn platform(&self) -> Platform {
        self.environment.platform()
    }

    fn is_privileged(&self) -> bool {
        self.environment.is_privileged()
    }
}

/// A request to the controller that failed: a stable code, a sentence for people, and for
/// some codes further members of the error object. Nothing in it may hold a secret or an
/// attribute value.
#[cfg(feature = "controller")]
#[derive(Debug, Clone, PartialEq)]
pub struct ControllerFailure {
    /// The stable name of the failure, such as `unknown_node`.
    pub code: String,
    /// What went wrong, for people.
    pub message: String,
    /// Further members of the error object.
    pub details: serde_json::Map<String, serde_json::Value>,
}

/// A request about the updates of the service itself that was refused: a stable code and a
/// sentence for people. Nothing in it may hold a token of an update.
#[cfg(feature = "self-update")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfUpdateFailure {
    /// The stable name of the refusal, such as `update_in_progress`.
    pub code: String,
    /// What went wrong, for people.
    pub message: String,
}

/// The controller in the status of the service.
#[cfg(feature = "controller")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerSummary {
    /// `running`, `failed`, `stopping` or `stopped`.
    pub state: String,
    /// Why the controller is not running, when it failed.
    pub reason: Option<String>,
}

/// What the management API serves. The service implements it over its supervisor and its
/// configuration file; tests implement it with fixed data.
///
/// The asynchronous methods return plain boxed futures, so the trait names no runtime.
pub trait ManagementSource: Send + Sync + 'static {
    /// The state of the service.
    fn status(&self) -> BoxFuture<'_, Status>;

    /// The bridged devices.
    fn devices(&self) -> BoxFuture<'_, Vec<Device>>;

    /// What identifies the node to a commissioner.
    fn pairing(&self) -> BoxFuture<'_, Pairing>;

    /// The pairing codes. The API hands them out to clients that presented the token only.
    fn pairing_code(&self) -> BoxFuture<'_, Result<PairingCode, Unavailable>>;

    /// Opens a basic commissioning window of the node for `duration`: one that takes the
    /// node's own pairing code. A window that is open already is replaced, so that the
    /// duration counts from now; the result says whether there was one. The API calls it for
    /// clients that presented the token only. The default is a source without a window to
    /// open.
    ///
    /// # Errors
    ///
    /// [`WindowRefusal`] when nothing was opened.
    fn open_window(&self, duration: WindowDuration) -> BoxFuture<'_, Result<bool, WindowRefusal>> {
        let _ = duration;
        Box::pin(async {
            Err(WindowRefusal::Unavailable(String::from(
                "this service does not open a commissioning window",
            )))
        })
    }

    /// Closes the commissioning window of the node, whoever opened it; the result says
    /// whether one was open. The API calls it for clients that presented the token only. The
    /// default is a source without a window to close.
    ///
    /// # Errors
    ///
    /// [`Unavailable`] when the window cannot be closed right now.
    fn close_window(&self) -> BoxFuture<'_, Result<bool, Unavailable>> {
        Box::pin(async {
            Err(Unavailable(String::from(
                "this service does not close a commissioning window",
            )))
        })
    }

    /// The fabrics the node itself is part of, that of its own controller included. The API
    /// calls it for clients that presented the token only. The default is a source that does
    /// not know them.
    ///
    /// # Errors
    ///
    /// [`FabricRefusal`] when they cannot be read right now.
    fn fabrics(&self) -> BoxFuture<'_, Result<Vec<NodeFabric>, FabricRefusal>> {
        Box::pin(async {
            Err(FabricRefusal::unavailable(
                "this service does not list the fabrics of its node",
            ))
        })
    }

    /// Takes the node out of the fabric with the index `fabric_index`, if that is still the
    /// one `confirmation` names; the fabric that was removed. The API calls it for clients
    /// that presented the token only. The default is a source that removes nothing.
    ///
    /// # Errors
    ///
    /// [`FabricRefusal`] when nothing was removed.
    fn remove_fabric(
        &self,
        fabric_index: u8,
        confirmation: Option<FabricConfirmation>,
    ) -> BoxFuture<'_, Result<NodeFabric, FabricRefusal>> {
        let _ = (fabric_index, confirmation);
        Box::pin(async {
            Err(FabricRefusal::unavailable(
                "this service does not remove its node from a fabric",
            ))
        })
    }

    /// The configuration file of the service: the file the API shows and writes.
    fn config_path(&self) -> &Path;

    /// Reloads the configuration file into the running service and reports what that did; the
    /// report is also the `reload` of the next [`status`](Self::status). The API calls it for
    /// clients that presented the token only. The default is a source that cannot reload.
    ///
    /// # Errors
    ///
    /// [`Unavailable`] when the source cannot reload at all or not right now.
    fn reload(&self) -> BoxFuture<'_, Result<ReloadReport, Unavailable>> {
        Box::pin(async {
            Err(Unavailable(String::from(
                "this service does not reload its configuration",
            )))
        })
    }

    /// What the node does about being paired over Bluetooth; `None` for a service whose
    /// configuration does not make the node advertise, which is the default.
    fn bluetooth_pairing(&self) -> BoxFuture<'_, Option<BluetoothPairing>> {
        Box::pin(async { None })
    }

    /// The controller in one line; `None` for a service that runs in bridge mode, which is
    /// the default.
    #[cfg(feature = "controller")]
    fn controller_summary(&self) -> Option<ControllerSummary> {
        None
    }

    /// Asks the running controller for the operation `op` with `arguments`, the members of
    /// a JSON object. The operations and their arguments are those of the service's control
    /// socket: `state`, `nodes`, `node` (`node`), `discover` (`window_s`, `discriminator`,
    /// `vendor_id`, `product_id`), `commission` (`code`, `label`, `exposure`; answers at once
    /// with the commissioning as it begins), `commissioning` (`id`), `cancel` (`id`), `label`
    /// (`node`, `label`), `remove` (`node`, `wait_s`), `exposure` (`node`) and `expose`
    /// (`node`, `topic`, `mirrored`, `set`, `bridged`, `expected`: the settings the change was
    /// made for; the source compares and changes in one step, and fails with
    /// `exposure_changed` when the node has others). The API calls the ones that show what
    /// devices reported or change something for clients that presented the token only.
    ///
    /// The default is a service without a controller.
    ///
    /// # Errors
    ///
    /// The failure of the operation; `not_controller_mode` from a service that runs in
    /// bridge mode.
    #[cfg(feature = "controller")]
    fn controller(
        &self,
        op: &'static str,
        arguments: serde_json::Map<String, serde_json::Value>,
    ) -> BoxFuture<'_, Result<serde_json::Value, ControllerFailure>> {
        let _ = (op, arguments);
        Box::pin(async {
            Err(ControllerFailure {
                code: String::from("not_controller_mode"),
                message: String::from(
                    "the service runs in bridge mode: set `mode = \"controller\"` in the \
                     configuration and restart it to run the controller",
                ),
                details: serde_json::Map::new(),
            })
        })
    }

    /// Asks the service about the updates of itself: the operation `op` with `arguments`,
    /// the members of a JSON object. The operations are those of `matter-rs self-update`:
    /// `status`, `check`, `allow` (`minutes`, optional), `install` (`version`, a text) and
    /// `cancel`. The API calls all of them for clients that presented the token only. No
    /// answer holds the token of an update.
    ///
    /// The default is a service that takes no updates of itself.
    ///
    /// # Errors
    ///
    /// The refusal of the operation; `self_update_off` from a service whose node takes no
    /// updates.
    #[cfg(feature = "self-update")]
    fn self_update(
        &self,
        op: &'static str,
        arguments: serde_json::Map<String, serde_json::Value>,
    ) -> BoxFuture<'_, Result<serde_json::Value, SelfUpdateFailure>> {
        let _ = (op, arguments);
        Box::pin(async {
            Err(SelfUpdateFailure {
                code: String::from("self_update_off"),
                message: String::from("this service takes no updates of itself"),
            })
        })
    }

    /// The Bluetooth radios other machines lend to the controller: who may connect is
    /// decided there, and each connection is handed to it. `None`, the default, for a
    /// service that accepts none; the route then answers as one that does not exist.
    #[cfg(feature = "ble-proxy")]
    fn lent_radios(&self) -> Option<matter_rs_ble_proxy::Hub> {
        None
    }

    /// What a configuration is loaded with: the variables and files it refers to, and the
    /// checks of the engine. The default is the real environment of the process without an
    /// engine; the service adds the checks of the one it runs on.
    fn environment(&self) -> &dyn Environment {
        &SystemEnvironment
    }

    /// Loads a configuration from its text, as the service would at its next start: with
    /// [`environment`](Self::environment).
    ///
    /// # Errors
    ///
    /// The errors of [`matter_rs_config::load_source`].
    fn load_config(&self, source: &ConfigSource<'_>) -> Result<Loaded, matter_rs_config::Error> {
        load_source(source, self.environment())
    }

    /// Loads a configuration from its text like [`load_config`](Self::load_config), with
    /// `devices` as the content of the devices file it names instead of what is on disk: how a
    /// devices file is checked before it is written.
    ///
    /// # Errors
    ///
    /// The errors of [`matter_rs_config::load_source`].
    fn load_config_with_devices(
        &self,
        source: &ConfigSource<'_>,
        devices: &str,
    ) -> Result<Loaded, matter_rs_config::Error> {
        load_source(
            source,
            &WithDevices {
                devices,
                environment: self.environment(),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use matter_rs_adapter_api::WindowDuration;
    use matter_rs_engine::BoxFuture;

    use super::{
        Device, ManagementSource, Pairing, PairingCode, ReloadResult, Status, Unavailable,
    };

    /// A source that implements what the trait demands and nothing else.
    struct Minimal;

    impl ManagementSource for Minimal {
        fn status(&self) -> BoxFuture<'_, Status> {
            Box::pin(async {
                Status {
                    version: String::new(),
                    node: None,
                    adapters: Vec::new(),
                    reload: None,
                }
            })
        }

        fn devices(&self) -> BoxFuture<'_, Vec<Device>> {
            Box::pin(async { Vec::new() })
        }

        fn pairing(&self) -> BoxFuture<'_, Pairing> {
            Box::pin(async {
                Pairing {
                    discriminator: 0,
                    vendor_id: 0,
                    product_id: 0,
                    state: None,
                    window: None,
                    window_seconds_left: None,
                    max_fabrics: None,
                    code_known: true,
                }
            })
        }

        fn pairing_code(&self) -> BoxFuture<'_, Result<PairingCode, Unavailable>> {
            Box::pin(async { Err(Unavailable(String::new())) })
        }

        fn config_path(&self) -> &Path {
            Path::new("config.toml")
        }
    }

    #[tokio::test]
    async fn a_source_without_reload_says_so() {
        let error = Minimal.reload().await.expect_err("no reload");
        assert_eq!(
            error.to_string(),
            "this service does not reload its configuration"
        );
    }

    #[tokio::test]
    async fn a_source_without_a_window_says_so() {
        let refused = Minimal
            .open_window(WindowDuration::DEFAULT)
            .await
            .expect_err("no window");
        assert_eq!(
            refused.to_string(),
            "this service does not open a commissioning window"
        );
        let refused = Minimal.close_window().await.expect_err("no window");
        assert_eq!(
            refused.to_string(),
            "this service does not close a commissioning window"
        );
    }

    #[tokio::test]
    async fn a_source_without_fabrics_says_so() {
        let refused = Minimal.fabrics().await.expect_err("no fabrics");
        assert_eq!(
            refused.message,
            "this service does not list the fabrics of its node"
        );
        let refused = Minimal
            .remove_fabric(1, None)
            .await
            .expect_err("no fabrics");
        assert_eq!(refused.kind.code(), "fabrics_unavailable");
    }

    #[test]
    fn reload_results_have_stable_names() {
        let names: Vec<&str> = [
            ReloadResult::Applied,
            ReloadResult::Partial,
            ReloadResult::Invalid,
            ReloadResult::Refused,
            ReloadResult::Failed,
        ]
        .into_iter()
        .map(ReloadResult::name)
        .collect();
        assert_eq!(
            names,
            ["applied", "partial", "invalid", "refused", "failed"]
        );
    }
}
