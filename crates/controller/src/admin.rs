//! The other administrators of a device, and removing one of them.
//!
//! A Matter device can have several administrators, each with a fabric of its own on the
//! device: this controller, and for example the ecosystem the device was set up with first.
//! The engine lists them ([`ControllerRunning::fabrics`]) and removes one by the index the
//! device gave it ([`ControllerRunning::remove_fabric`]). An index alone is a weak name: the
//! device hands a freed index out again, so the entry a requester saw a minute ago may be
//! another administrator now. Removing an administrator cannot be undone from here, so this
//! module decides what a removal needs before the device is told:
//!
//! - **A confirmation.** The requester repeats the vendor id and the fabric id of the entry
//!   next to its index ([`AdminConfirmation`]). Without both, nothing is removed
//!   ([`Error::ConfirmationMissing`]) and the device is not even asked.
//! - **A fresh list.** The device is read right before the removal, never a list from earlier.
//! - **The same entry.** The entry with that index must have exactly the confirmed vendor id
//!   and fabric id ([`Error::AdminChanged`] otherwise). An entry whose device does not say one
//!   of the two confirms nothing and is refused the same way: a missing value is not a match.
//! - **Not this controller.** The controller's own fabric is refused
//!   ([`matter_rs_engine::Error::OwnFabric`]): leaving a device is removing the node, which
//!   also forgets it here.

use alloc::vec::Vec;

use matter_rs_engine::{ControllerRunning, FabricIndex, NodeFabric, NodeId, VendorId};

use crate::Error;

/// What a requester repeats to confirm the removal of an administrator: the entry as the
/// list showed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdminConfirmation {
    /// The index of the entry on the device.
    pub fabric_index: FabricIndex,
    /// The vendor id the entry had, when the requester gave one.
    pub vendor_id: Option<VendorId>,
    /// The fabric id the entry had, when the requester gave one.
    pub fabric_id: Option<u64>,
}

/// The administrators of `node`, read from the device now. Exactly one entry is the
/// controller's own ([`NodeFabric::ours`]).
///
/// # Errors
///
/// The engine's errors, wrapped in [`Error::Engine`].
pub async fn admins(
    controller: &dyn ControllerRunning,
    node: NodeId,
) -> Result<Vec<NodeFabric>, Error> {
    Ok(controller.fabrics(node).await?)
}

/// Removes the confirmed administrator from `node` and returns its entry as the device
/// listed it last. See the [module](self) for what is checked first.
///
/// # Errors
///
/// - [`Error::ConfirmationMissing`] without a vendor id or a fabric id; the device is not
///   asked.
/// - [`matter_rs_engine::Error::UnknownFabric`] when the device has no entry with the index.
/// - [`matter_rs_engine::Error::OwnFabric`] when the entry is the controller's own.
/// - [`Error::AdminChanged`] when the entry is not the confirmed one.
/// - The engine's errors of reading the list and of the removal, wrapped in
///   [`Error::Engine`].
pub async fn remove_admin(
    controller: &dyn ControllerRunning,
    node: NodeId,
    confirmation: AdminConfirmation,
) -> Result<NodeFabric, Error> {
    let fabric = confirmation.fabric_index;
    let (Some(vendor_id), Some(fabric_id)) = (confirmation.vendor_id, confirmation.fabric_id)
    else {
        return Err(Error::ConfirmationMissing { node, fabric });
    };
    let listed = controller.fabrics(node).await?;
    let Some(entry) = listed.into_iter().find(|entry| entry.index == fabric) else {
        return Err(matter_rs_engine::Error::UnknownFabric(fabric).into());
    };
    if entry.ours {
        return Err(matter_rs_engine::Error::OwnFabric(node).into());
    }
    if entry.vendor_id != Some(vendor_id) || entry.fabric_id != Some(fabric_id) {
        return Err(Error::AdminChanged { node, fabric });
    }
    controller.remove_fabric(node, fabric).await?;
    Ok(entry)
}
