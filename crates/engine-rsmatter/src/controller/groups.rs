//! Commands for groups of the controller's fabric: the keys the controller sends with, and
//! the sending.
//!
//! A command for a group is one message, encrypted with a key derived from the group's key
//! and sent to the IPv6 multicast address that follows from the fabric and the group, port
//! 5540. rs-matter builds and encrypts it (`Exchange::initiate_group`), with the header
//! obfuscated as the Matter SDK and matter.js send it, and takes its message counter from
//! the node's storage, so that the members of a group do not take the first messages after a
//! restart for old ones. What this module adds:
//!
//! - **The key lives in the controller's fabric.** rs-matter looks for the key of a group
//!   where a device has it: in the group key sets and the group key map of the fabric.
//!   [`set_key`] writes both for the controller's own fabric and stores the fabric, so the
//!   key is there again after a restart, and is gone with the fabric when that is removed.
//!   A change the fabric has no room for is taken back.
//! - **The interface is the node's.** A multicast leaves on one interface. Which one is not
//!   said by the address but by the socket: the module `multicast` sets it to the interface
//!   the node announces itself on, and keeps it there. Without such an interface nothing is
//!   sent ([`Error::NetworkUnavailable`]).
//! - **Nobody answers.** [`send`] ends when rs-matter has taken the message; what happens to
//!   it on the network is not known to anybody.
//!
//! The key is never logged: this module names groups and key sets by their ids only.

use std::num::NonZeroU8;

use matter_rs_engine::{Error, GroupCommand, GroupId, GroupKey, Value};
use rs_matter::Matter;
use rs_matter::crypto::{CanonAeadKey, Crypto};
use rs_matter::error::ErrorCode;
use rs_matter::fabric::{FabricPersist, Fabrics, MAX_GROUP_KEYS_PER_FABRIC, MAX_GROUPS_PER_FABRIC};
use rs_matter::group_keys::{GroupEpochKeyEntry, GroupKeySet};
use rs_matter::im::{CmdDataTag, CmdPath};
use rs_matter::persist::{KvBlobStoreAccess, PersistErrorCode};
use rs_matter::tlv::TLVTag;
use rs_matter::transport::exchange::Exchange;
use rs_matter::utils::storage::Vec as BoundedVec;

use super::fabric::rs_error;
use super::interact::{Link, write_fields};

/// How many groups with a key set each the controller can send to: what the fabric of the
/// controller has room for in its two tables, the group key sets and the group key map.
pub const CONTROLLER_GROUPS: usize = if MAX_GROUP_KEYS_PER_FABRIC < MAX_GROUPS_PER_FABRIC {
    MAX_GROUP_KEYS_PER_FABRIC
} else {
    MAX_GROUPS_PER_FABRIC
};

/// The security policy of the key set: trust first, the one every device supports.
const TRUST_FIRST: u8 = 0;

fn invalid(reason: &str) -> Error {
    Error::InvalidRequest {
        reason: String::from(reason),
    }
}

/// Makes `key` the key of `group` in the fabric `fabric` of the node, which is the
/// controller's, and stores the fabric.
///
/// # Errors
///
/// [`Error::InvalidRequest`] for group 0 or key set 0, [`Error::CapacityExceeded`] when the
/// fabric has no room for the key set or the group, in its tables or in its record,
/// [`Error::Engine`] when the fabric cannot be stored. Nothing is changed then.
pub(crate) fn set_key<K>(
    matter: &Matter<'_>,
    kv: K,
    fabric: NonZeroU8,
    group: GroupId,
    key: &GroupKey,
) -> Result<(), Error>
where
    K: KvBlobStoreAccess,
{
    if group.raw() == 0 {
        return Err(invalid("0 names no group"));
    }
    if key.key_set == 0 {
        return Err(invalid("key set 0 is the fabric's own key set"));
    }
    let mut epoch_key = CanonAeadKey::new();
    epoch_key.load_from_array(key.epoch_key.expose());
    let mut epoch_keys = BoundedVec::new();
    epoch_keys
        .push(GroupEpochKeyEntry {
            epoch_key,
            epoch_start_time: key.epoch_start,
        })
        .map_err(|_| Error::Engine(String::from("a key set without room for a key")))?;
    let key_set = GroupKeySet {
        group_key_set_id: key.key_set,
        group_key_security_policy: TRUST_FIRST,
        epoch_keys,
    };

    matter.with_state(|state| {
        let groups = state
            .fabrics
            .fabric_mut(fabric)
            .map_err(rs_error)?
            .groups_mut();
        // What the change replaces, to put it back when the change does not go through.
        let set_before = groups.key_set_get(key.key_set).cloned();
        let mapped_before = groups.key_map_get(group.raw());
        let put_back = |fabrics: &mut Fabrics| {
            let Ok(fabric) = fabrics.fabric_mut(fabric) else {
                return;
            };
            let groups = fabric.groups_mut();
            match set_before.clone() {
                Some(before) => {
                    let _ = groups.key_set_add(before);
                }
                // Removing the key set takes the groups mapped to it along, which is only
                // this one: no other group could name a key set that was not there.
                None => {
                    let _ = groups.key_set_remove(key.key_set);
                }
            }
            match mapped_before {
                Some(before) => {
                    let _ = groups.key_map_set_group(group.raw(), before);
                }
                None => groups.key_map_remove_group(group.raw()),
            }
        };

        if groups.key_set_add(key_set).is_err() {
            return Err(Error::CapacityExceeded {
                what: "group key sets",
            });
        }
        if groups.key_map_set_group(group.raw(), key.key_set).is_err() {
            put_back(state.fabrics);
            return Err(Error::CapacityExceeded { what: "groups" });
        }
        let stored = (|| {
            let mut persist = FabricPersist::strict(&kv);
            persist.store_changed(state.fabrics, fabric)?;
            persist.run()
        })();
        match stored {
            Ok(()) => Ok(()),
            // rs-matter put the fabric back to its record itself.
            Err(error) if error.code() == PersistErrorCode::NoSpace => {
                Err(Error::CapacityExceeded {
                    what: "groups in the record of the fabric",
                })
            }
            Err(error) => {
                put_back(state.fabrics);
                Err(rs_error(error))
            }
        }
    })?;
    log::info!(
        "the controller has a key for group {group} (key set {})",
        key.key_set
    );
    Ok(())
}

/// Whether the fabric `fabric` has a key for `group`.
fn has_key(matter: &Matter<'_>, fabric: NonZeroU8, group: GroupId) -> bool {
    matter.with_state(|state| {
        state.fabrics.fabric(fabric).is_ok_and(|fabric| {
            let groups = fabric.groups();
            groups
                .key_map_get(group.raw())
                .and_then(|key_set| groups.key_set_get(key_set))
                .is_some_and(|key_set| !key_set.epoch_keys.is_empty())
        })
    })
}

/// Opens the exchange a command for `group` is sent on, with its place in the order of the
/// node's messages for groups reserved and stored.
///
/// # Errors
///
/// [`Error::UnknownGroup`] when the fabric has no key for the group,
/// [`Error::NetworkUnavailable`] when the node has no interface with IPv6,
/// [`Error::CapacityExceeded`] when the node has no room for one more session or exchange.
pub(crate) fn open<'t, C, K>(
    link: Link<'t, C>,
    kv: K,
    fabric: NonZeroU8,
    group: GroupId,
) -> Result<Exchange<'t>, Error>
where
    C: Crypto,
    K: KvBlobStoreAccess,
{
    if !has_key(link.matter, fabric, group) {
        return Err(Error::UnknownGroup(group));
    }
    if link.controller.discovery.ipv6_scope().is_none() {
        return Err(Error::NetworkUnavailable);
    }
    Exchange::initiate_group(link.matter, link.crypto, kv, fabric, group.raw()).map_err(|error| {
        match error.code() {
            ErrorCode::NotFound => Error::UnknownGroup(group),
            ErrorCode::NoSpaceSessions | ErrorCode::NoSpaceExchanges => {
                Error::CapacityExceeded { what: "exchanges" }
            }
            _ => rs_error(error),
        }
    })
}

/// Sends `command` with `fields` on the exchange [`open`] gave: one message, nothing comes
/// back.
pub(crate) async fn send(
    exchange: Exchange<'_>,
    command: GroupCommand,
    fields: &Value,
) -> Result<(), Error> {
    let path = CmdPath::new(
        None,
        Some(command.cluster.raw()),
        Some(command.command.raw()),
    );
    exchange
        .group_invoke_with(|requests| {
            requests
                .push()?
                .path_from(&path)?
                .data(|writer| {
                    write_fields(fields, &TLVTag::Context(CmdDataTag::Data as u8), writer)
                })?
                .end()
        })
        .await
        .map_err(rs_error)
}
