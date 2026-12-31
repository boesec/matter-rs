//! The fabrics the node itself is part of: which ecosystems the bridge is paired with, and
//! taking it out of one.
//!
//! Two routes lead here: the management API, and `matter-rs fabrics` through a signal and two
//! files in the state directory (see the [`files`] module). Both list and remove through one
//! [`NodeFabrics`], one request at a time, so the rules are the same on each:
//!
//! - a removal names the entry twice, by its index and by its vendor id and fabric id. An index
//!   is given again after a removal, so an index alone could hit another ecosystem than the one
//!   that was looked at;
//! - the fabric of the node's own controller is never removed. The engine does not list it, and
//!   the service recognises it by its fabric id, which it drew at random and keeps in the state
//!   directory; never by its label or its vendor id, which any administrator can choose. When
//!   that id cannot be read nothing is removed at all.
//!
//! An entry holds what the node tells about a fabric: no key, no certificate and no code.

#[cfg(unix)]
pub(crate) mod cli;
#[cfg(unix)]
pub(crate) mod files;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use matter_rs_adapter_api::WindowDuration;
use matter_rs_bridge::Bridge;
use matter_rs_engine::{FabricIndex, FabricInfo, Storage, Window};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::error_chain;

/// The storage key of the fabric id of the controller's fabric.
pub(crate) const CONTROLLER_FABRIC_KEY: &str = "service/controller-fabric-id";

/// The fabric id of the controller's fabric as it is stored: 16 hexadecimal digits. `None` on
/// a state directory no controller ever ran on.
///
/// # Errors
///
/// A message when the id is there and cannot be read.
pub(crate) fn stored_controller_fabric(storage: &dyn Storage) -> Result<Option<u64>, String> {
    let Some(bytes) = storage
        .load(CONTROLLER_FABRIC_KEY)
        .map_err(|error| format!("the fabric id cannot be read: {error}"))?
    else {
        return Ok(None);
    };
    std::str::from_utf8(&bytes)
        .ok()
        .filter(|text| text.len() == 16)
        .and_then(parse_fabric_id)
        .filter(|id| *id != 0)
        .map(Some)
        .ok_or_else(|| {
            // Not replaced: a new id would be another fabric, and the devices of the
            // old one would be lost to it.
            format!(
                "the stored fabric id `{CONTROLLER_FABRIC_KEY}` is corrupt; restore the state \
                 directory from a backup"
            )
        })
}

/// The name of an ecosystem, for the vendor ids that are known for certain. Any other vendor
/// id goes without a name: a guessed one could make somebody remove the wrong ecosystem.
pub(crate) const fn vendor_name(vendor_id: u16) -> Option<&'static str> {
    match vendor_id {
        0x1217 => Some("Amazon"),
        0x6006 => Some("Google"),
        0x1349 => Some("Apple Home"),
        0x134B => Some("Home Assistant"),
        0x1384 => Some("Apple Keychain"),
        _ => None,
    }
}

/// Reads a fabric id as the lists print it: 1 to 16 hexadecimal digits, with or without `0x`.
pub(crate) fn parse_fabric_id(text: &str) -> Option<u64> {
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    // Checked digit by digit: the number parser would take a sign as well.
    (digits.len() <= 16 && digits.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| u64::from_str_radix(digits, 16).ok())
        .flatten()
}

/// A fabric of the node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The index on the node; `None` for the controller's own, which the engine keeps to
    /// itself.
    pub(crate) fabric_index: Option<u8>,
    /// The vendor id of the administrator.
    pub(crate) vendor_id: u16,
    /// The fabric id.
    pub(crate) fabric_id: u64,
    /// The label the administrator gave it: any text, often empty.
    pub(crate) label: String,
    /// Whether it is the fabric of the node's own controller; `None` when that cannot be told.
    pub(crate) ours: Option<bool>,
}

impl Entry {
    fn of(fabric: FabricInfo, own: Result<Option<u64>, ()>) -> Self {
        Self {
            fabric_index: Some(fabric.index.raw()),
            vendor_id: fabric.vendor_id.raw(),
            ours: own.ok().map(|own| own == Some(fabric.fabric_id)),
            fabric_id: fabric.fabric_id,
            label: fabric.label,
        }
    }
}

/// The vendor id and the fabric id a removal is confirmed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Confirmation {
    pub(crate) vendor_id: u16,
    pub(crate) fabric_id: u64,
}

/// Why nothing was removed or listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefusalKind {
    /// The vendor id and the fabric id were not both given.
    NotConfirmed,
    /// The node is in no fabric with this index.
    Unknown,
    /// The fabric with this index is another one than the confirmed one.
    Changed,
    /// It is the fabric of the node's own controller.
    Own,
    /// The fabrics cannot be read or changed right now.
    Unavailable,
}

impl RefusalKind {
    /// The code of the refusal, the same one the management API answers with.
    #[cfg(unix)]
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::NotConfirmed => "confirmation_missing",
            Self::Unknown => "unknown_fabric",
            Self::Changed => "fabric_changed",
            Self::Own => "own_fabric",
            Self::Unavailable => "fabrics_unavailable",
        }
    }

    /// The refusal with the code `code`.
    #[cfg(unix)]
    fn from_code(code: &str) -> Option<Self> {
        [
            Self::NotConfirmed,
            Self::Unknown,
            Self::Changed,
            Self::Own,
            Self::Unavailable,
        ]
        .into_iter()
        .find(|kind| kind.code() == code)
    }
}

/// A refusal with its message. Nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) kind: RefusalKind,
    pub(crate) message: String,
}

impl Refusal {
    fn new(kind: RefusalKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn own() -> Self {
        Self::new(
            RefusalKind::Own,
            "this is the fabric of the controller of this service, not an ecosystem the bridge \
             is paired with; without it the controller loses its devices. Nothing was removed",
        )
    }

    fn unknown(fabric_index: u8) -> Self {
        Self::new(
            RefusalKind::Unknown,
            format!(
                "the bridge is in no fabric with index {fabric_index}; read the list again. \
                 Nothing was removed"
            ),
        )
    }
}

/// Where a request came from, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    /// `matter-rs fabrics`.
    #[cfg_attr(not(unix), allow(dead_code))]
    Cli,
    /// A client of the management API.
    #[cfg(feature = "mgmt-api")]
    Api,
}

impl Route {
    const fn name(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            #[cfg(feature = "mgmt-api")]
            Self::Api => "api",
        }
    }
}

/// Sees to it that a node that was taken out of its last fabric has its commissioning window
/// open; without one nobody could pair with the bridge until its next start. The engine on
/// rs-matter has opened it by then, whoever removed the fabric, and nothing is left to do
/// here. The engine facade leaves that to the engine, though, and the test engine does not
/// do it, so a removal through this service does not rely on it.
async fn keep_commissionable(bridge: &Bridge) {
    let opened = match bridge.commissioning_state().await {
        Ok(state) if state.commissioned || state.window.is_some() => return,
        Ok(_) => {
            bridge
                .open_commissioning_window(Window::Basic, WindowDuration::DEFAULT.duration())
                .await
        }
        Err(error) => Err(error),
    };
    match opened {
        Ok(()) => info!("the node is in no fabric any more; its commissioning window is open"),
        // The removal is done all the same.
        Err(error) => warn!(
            error = %error_chain(&error),
            "the node is in no fabric any more, but its commissioning window did not open"
        ),
    }
}

/// The fabrics of the node of the running service.
///
/// The bridge is handed in with every call instead of kept, so that whoever holds this does
/// not keep the node alive.
pub(crate) struct NodeFabrics {
    storage: Arc<dyn Storage>,
    #[cfg(feature = "role-controller")]
    controller: Option<crate::controller::ControllerService>,
    /// Held while a removal is checked and carried out: two that name the same index must not
    /// both pass the check.
    removing: Mutex<()>,
}

impl NodeFabrics {
    pub(crate) fn new(
        storage: Arc<dyn Storage>,
        #[cfg(feature = "role-controller")] controller: Option<
            crate::controller::ControllerService,
        >,
    ) -> Self {
        Self {
            storage,
            #[cfg(feature = "role-controller")]
            controller,
            removing: Mutex::new(()),
        }
    }

    /// The fabric id of the node's own controller. An id that cannot be read is logged; what
    /// is wrong with it is for the operator of the service, not for a client.
    fn own(&self) -> Result<Option<u64>, ()> {
        stored_controller_fabric(&*self.storage).map_err(|error| {
            warn!(
                error = error.as_str(),
                "the fabric of the node's own controller cannot be told from the others"
            );
        })
    }

    /// The fabrics of the node behind `bridge`, the running controller's own at the end.
    pub(crate) async fn list(&self, bridge: &Bridge) -> Result<Vec<Entry>, Refusal> {
        let own = self.own();
        let fabrics = bridge.fabrics().await.map_err(|error| {
            Refusal::new(
                RefusalKind::Unavailable,
                format!(
                    "the fabrics of the node cannot be read: {}",
                    error_chain(&error)
                ),
            )
        })?;
        #[cfg_attr(not(feature = "role-controller"), allow(unused_mut))]
        let mut entries: Vec<Entry> = fabrics
            .into_iter()
            .map(|fabric| Entry::of(fabric, own))
            .collect();
        #[cfg(feature = "role-controller")]
        if let Some(fabric) = self
            .controller
            .as_ref()
            .and_then(crate::controller::ControllerService::own_fabric)
            && !entries.iter().any(|entry| entry.ours == Some(true))
        {
            entries.push(Entry {
                fabric_index: None,
                vendor_id: fabric.vendor_id.raw(),
                fabric_id: fabric.fabric_id,
                label: fabric.label,
                ours: Some(true),
            });
        }
        Ok(entries)
    }

    /// Takes the node behind `bridge` out of the fabric with the index `fabric_index`, if that
    /// is the one `confirmation` names; the entry that was removed.
    pub(crate) async fn remove(
        &self,
        bridge: &Bridge,
        fabric_index: u8,
        confirmation: Option<Confirmation>,
        route: Route,
    ) -> Result<Entry, Refusal> {
        let _one_at_a_time = self.removing.lock().await;
        let result = self
            .remove_checked(bridge, fabric_index, confirmation)
            .await;
        match &result {
            Ok(entry) => info!(
                route = route.name(),
                fabric_index,
                vendor_id = entry.vendor_id,
                "the node was removed from a fabric"
            ),
            Err(refusal) => warn!(
                route = route.name(),
                fabric_index,
                error = refusal.message.as_str(),
                "the node was not removed from a fabric"
            ),
        }
        result
    }

    async fn remove_checked(
        &self,
        bridge: &Bridge,
        fabric_index: u8,
        confirmation: Option<Confirmation>,
    ) -> Result<Entry, Refusal> {
        let Some(confirmation) = confirmation else {
            return Err(Refusal::new(
                RefusalKind::NotConfirmed,
                "the removal must be confirmed with the vendor id and the fabric id of the \
                 entry, as the list shows them. Nothing was removed",
            ));
        };
        let Ok(own) = self.own() else {
            return Err(Refusal::new(
                RefusalKind::Unavailable,
                "the service cannot tell the fabric of its own controller from the others right \
                 now; its log says why. Nothing was removed",
            ));
        };
        if own == Some(confirmation.fabric_id) {
            return Err(Refusal::own());
        }
        let entry = self
            .list(bridge)
            .await?
            .into_iter()
            .find(|entry| entry.fabric_index == Some(fabric_index))
            .ok_or_else(|| Refusal::unknown(fabric_index))?;
        if entry.ours != Some(false) {
            return Err(Refusal::own());
        }
        if (entry.vendor_id, entry.fabric_id) != (confirmation.vendor_id, confirmation.fabric_id) {
            return Err(Refusal::new(
                RefusalKind::Changed,
                format!(
                    "the fabric with index {fabric_index} is not the one that was confirmed; \
                     read the list again. Nothing was removed"
                ),
            ));
        }
        match bridge.remove_fabric(FabricIndex::new(fabric_index)).await {
            Ok(()) => {
                keep_commissionable(bridge).await;
                Ok(entry)
            }
            Err(matter_rs_bridge::Error::Engine(matter_rs_engine::Error::UnknownFabric(_))) => {
                Err(Refusal::unknown(fabric_index))
            }
            Err(error) => Err(Refusal::new(
                RefusalKind::Unavailable,
                format!(
                    "the node could not be removed from the fabric: {}",
                    error_chain(&error)
                ),
            )),
        }
    }
}
