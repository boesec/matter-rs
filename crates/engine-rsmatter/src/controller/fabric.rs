//! The controller's fabric and its certificate authority.
//!
//! The controller administers one fabric. Its trust anchor is a root certificate; an
//! intermediate certificate under it signs the operational certificates of the controller's
//! own node and of every device it commissions. Certificates and keys come from rs-matter's
//! generators and crypto back-end; nothing is computed here.
//!
//! What is kept in the node's storage, outside the keys rs-matter itself persists and
//! therefore outside what a factory reset of the node removes:
//!
//! | Key | Value |
//! |---|---|
//! | `engine/controller/fabric` | The fabric record: fabric id, the controller's node id, vendor id, label, the root and the intermediate certificate. |
//! | `engine/controller/ca/root-key` | The private key of the root certificate. |
//! | `engine/controller/ca/intermediate-key` | The private key of the intermediate certificate. |
//! | `engine/controller/ca/ipk` | The identity protection key of the fabric. |
//!
//! The three key values are secrets: they are never logged and never part of an error. The
//! root key is written once and not read again by the engine; it is in the storage so that a
//! backup of the state directory holds the whole fabric.
//!
//! The fabric as rs-matter needs it (the controller node's own operational certificate and
//! key) is a fabric of the node's fabric table like any other and is persisted by rs-matter.
//! When the table does not hold it (first start, or after a factory reset of the node) it is
//! installed from the record with a fresh operational certificate: the fabric is the same,
//! since its root is.

use std::num::NonZeroU8;
use std::sync::Arc;

use matter_rs_engine::{
    ControllerFabricInfo, ControllerIdentity, Error, NodeId, Storage, Value, VendorId,
};
use rs_matter::Matter;
use rs_matter::cert::CertRef;
use rs_matter::cert::r#gen::VALID_FOREVER;
use rs_matter::crypto::{
    AEAD_CANON_KEY_LEN, CanonAeadKeyRef, CanonPkcSecretKey, Crypto, PKC_CANON_SECRET_KEY_LEN, Rng,
    SecretKey, SigningSecretKey,
};
use rs_matter::error::ErrorCode;
use rs_matter::fabric::FabricPersist;
use rs_matter::onboard::cac::{IcacGenerator, RcacGenerator};
use rs_matter::onboard::noc::NocGenerator;
use rs_matter::persist::KvBlobStoreAccess;
use rs_matter::tlv::TLVElement;

use crate::error::facade_error;
use crate::tlv::{encode, value_from_tlv};

/// The storage key of the fabric record.
pub(crate) const FABRIC_KEY: &str = "engine/controller/fabric";
/// The storage key of the root certificate's private key.
pub(crate) const ROOT_KEY: &str = "engine/controller/ca/root-key";
/// The storage key of the intermediate certificate's private key.
pub(crate) const INTERMEDIATE_KEY: &str = "engine/controller/ca/intermediate-key";
/// The storage key of the fabric's identity protection key.
pub(crate) const IPK_KEY: &str = "engine/controller/ca/ipk";

/// The longest fabric label Operational Credentials stores, in bytes.
const MAX_LABEL_LEN: usize = 32;

/// The largest operational node id; the ids above it are groups and reserved ranges.
const MAX_OPERATIONAL_NODE_ID: u64 = 0xFFFF_FFEF_FFFF_FFFF;

/// The size of the buffers certificates are generated into.
const CERT_BUFFER_LEN: usize = 1024;

/// Removes the controller's fabric and its certificate authority from `storage`.
pub(crate) fn remove(storage: &dyn Storage) -> Result<(), Error> {
    for key in [FABRIC_KEY, ROOT_KEY, INTERMEDIATE_KEY, IPK_KEY] {
        storage.remove(key).map_err(Error::Storage)?;
    }
    Ok(())
}

/// Whether `node` is an operational node id.
pub(crate) fn is_operational_node_id(node: NodeId) -> bool {
    (1..=MAX_OPERATIONAL_NODE_ID).contains(&node.raw())
}

/// Translates an error of rs-matter or one of its crates into the facade's error, as text.
pub(crate) fn rs_error<E: Into<rs_matter::error::Error>>(error: E) -> Error {
    facade_error(&error.into())
}

/// Checks an identity before anything is created from it.
///
/// # Errors
///
/// [`Error::InvalidIdentity`] for a fabric id of 0, a node id outside the operational range or
/// a label longer than a fabric label may be.
pub(crate) fn validate(identity: &ControllerIdentity) -> Result<(), Error> {
    let invalid = |reason: &str| {
        Err(Error::InvalidIdentity {
            reason: String::from(reason),
        })
    };
    if identity.fabric_id == 0 {
        return invalid("fabric id 0 is reserved");
    }
    if !is_operational_node_id(identity.node_id) {
        return invalid("the controller's node id is no operational node id");
    }
    if identity.fabric_label.len() > MAX_LABEL_LEN {
        return invalid("the fabric label is longer than 32 bytes");
    }
    Ok(())
}

/// The fabric as the storage keeps it, without any key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Record {
    pub(crate) fabric_id: u64,
    pub(crate) node_id: u64,
    pub(crate) vendor_id: u16,
    pub(crate) label: String,
    /// The root certificate, in Matter TLV.
    pub(crate) rcac: Vec<u8>,
    /// The intermediate certificate, in Matter TLV.
    pub(crate) icac: Vec<u8>,
}

const TAG_FABRIC_ID: u64 = 0;
const TAG_NODE_ID: u64 = 1;
const TAG_VENDOR_ID: u64 = 2;
const TAG_LABEL: u64 = 3;
const TAG_RCAC: u64 = 4;
const TAG_ICAC: u64 = 5;

fn unsigned(value: &Value) -> Option<u64> {
    match value {
        Value::U8(v) => Some(u64::from(*v)),
        Value::U16(v) => Some(u64::from(*v)),
        Value::U32(v) => Some(u64::from(*v)),
        Value::U64(v) => Some(*v),
        _ => None,
    }
}

impl Record {
    /// The record as a TLV structure.
    pub(crate) fn encode(&self) -> Vec<u8> {
        encode(&Value::Struct(vec![
            (TAG_FABRIC_ID, Value::U64(self.fabric_id)),
            (TAG_NODE_ID, Value::U64(self.node_id)),
            (TAG_VENDOR_ID, Value::U16(self.vendor_id)),
            (TAG_LABEL, Value::Utf8(self.label.clone())),
            (TAG_RCAC, Value::Octets(self.rcac.clone())),
            (TAG_ICAC, Value::Octets(self.icac.clone())),
        ]))
    }

    /// Reads a record; `None` when `bytes` is no record this version wrote. Unknown fields
    /// are ignored.
    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        let Ok(Value::Struct(fields)) = value_from_tlv(&TLVElement::new(bytes)) else {
            return None;
        };
        let field = |tag: u64| fields.iter().find(|(t, _)| *t == tag).map(|(_, v)| v);
        let octets = |tag: u64| match field(tag) {
            Some(Value::Octets(bytes)) => Some(bytes.clone()),
            _ => None,
        };
        Some(Self {
            fabric_id: unsigned(field(TAG_FABRIC_ID)?)?,
            node_id: unsigned(field(TAG_NODE_ID)?)?,
            vendor_id: u16::try_from(unsigned(field(TAG_VENDOR_ID)?)?).ok()?,
            label: match field(TAG_LABEL)? {
                Value::Utf8(label) => label.clone(),
                _ => return None,
            },
            rcac: octets(TAG_RCAC)?,
            icac: octets(TAG_ICAC)?,
        })
    }

    /// The record in `storage`, if there is one.
    ///
    /// # Errors
    ///
    /// [`Error::Storage`] when the storage cannot be read, [`Error::Engine`] when what it
    /// holds is no fabric record.
    pub(crate) fn load(storage: &dyn Storage) -> Result<Option<Self>, Error> {
        match storage.load(FABRIC_KEY)? {
            None => Ok(None),
            Some(bytes) => Self::decode(&bytes).map(Some).ok_or_else(|| {
                Error::Engine(String::from(
                    "the controller's fabric record in the storage cannot be read",
                ))
            }),
        }
    }

    /// The public key of the root certificate.
    fn root_public_key(&self) -> Result<Vec<u8>, Error> {
        CertRef::new(TLVElement::new(&self.rcac))
            .pubkey()
            .map(<[u8]>::to_vec)
            .map_err(rs_error)
    }
}

/// The certificate authority of the fabric as the running controller holds it: the record,
/// the key that signs operational certificates and the identity protection key.
pub(crate) struct Authority {
    pub(crate) record: Record,
    signing_key: CanonPkcSecretKey,
    ipk: [u8; AEAD_CANON_KEY_LEN],
}

impl Drop for Authority {
    fn drop(&mut self) {
        self.ipk.fill(0);
    }
}

impl Authority {
    /// A copy of the key that signs operational certificates, for one commissioning.
    pub(crate) fn signing_key(&self) -> CanonPkcSecretKey {
        CanonPkcSecretKey::new_from_ref(self.signing_key.reference())
    }

    /// Creates a fabric for `identity`: a root certificate, an intermediate certificate under
    /// it and an identity protection key. Returns the authority and the root's private key,
    /// which only [`Authority::persist`] takes.
    fn create<C: Crypto>(
        crypto: &C,
        identity: &ControllerIdentity,
    ) -> Result<(Self, CanonPkcSecretKey), Error> {
        let mut rcac_buffer = [0_u8; CERT_BUFFER_LEN];
        let mut rcac_generator = RcacGenerator::new(&mut rcac_buffer);
        let (root_key, rcac) = rcac_generator
            .generate(crypto, identity.fabric_id, VALID_FOREVER)
            .map_err(rs_error)?;
        let mut icac_buffer = [0_u8; CERT_BUFFER_LEN];
        let mut icac_generator = IcacGenerator::new(&mut icac_buffer);
        let (signing_key, icac) = icac_generator
            .generate(crypto, root_key.reference(), rcac, VALID_FOREVER)
            .map_err(rs_error)?;
        let mut ipk = [0_u8; AEAD_CANON_KEY_LEN];
        crypto.rand().map_err(rs_error)?.fill_bytes(&mut ipk);
        let authority = Self {
            record: Record {
                fabric_id: identity.fabric_id,
                node_id: identity.node_id.raw(),
                vendor_id: identity.vendor_id.raw(),
                label: identity.fabric_label.clone(),
                rcac: rcac.to_vec(),
                icac: icac.to_vec(),
            },
            signing_key,
            ipk,
        };
        Ok((authority, root_key))
    }

    /// Writes the fabric to `storage`: the keys first, the record last, so that a record in
    /// the storage always has its keys.
    fn persist(&self, storage: &dyn Storage, root_key: &CanonPkcSecretKey) -> Result<(), Error> {
        storage.store(ROOT_KEY, root_key.access())?;
        storage.store(INTERMEDIATE_KEY, self.signing_key.access())?;
        storage.store(IPK_KEY, &self.ipk)?;
        storage.store(FABRIC_KEY, &self.record.encode())?;
        Ok(())
    }

    /// The fabric in `storage`, if there is one.
    ///
    /// # Errors
    ///
    /// [`Error::Storage`] when the storage cannot be read, [`Error::Engine`] when the record
    /// is unreadable or a key it needs is missing or has the wrong size. No message contains
    /// key material.
    pub(crate) fn load(storage: &dyn Storage) -> Result<Option<Self>, Error> {
        let Some(record) = Record::load(storage)? else {
            return Ok(None);
        };
        let missing = |what: &str| {
            Error::Engine(format!(
                "the controller's fabric is in the storage but its {what} is missing or damaged"
            ))
        };
        let key_bytes = storage
            .load(INTERMEDIATE_KEY)?
            .ok_or_else(|| missing("intermediate key"))?;
        let key_bytes: [u8; PKC_CANON_SECRET_KEY_LEN] = key_bytes
            .try_into()
            .map_err(|_| missing("intermediate key"))?;
        let mut signing_key = CanonPkcSecretKey::new();
        signing_key.load_from_array(&key_bytes);
        let ipk = storage
            .load(IPK_KEY)?
            .ok_or_else(|| missing("identity protection key"))?;
        let ipk: [u8; AEAD_CANON_KEY_LEN] = ipk
            .try_into()
            .map_err(|_| missing("identity protection key"))?;
        Ok(Some(Self {
            record,
            signing_key,
            ipk,
        }))
    }

    /// The fabric of `storage`, created from `identity` when the storage has none.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidIdentity`] when `identity` names another fabric id or node id than the
    /// stored fabric, and what [`Authority::load`] and the storage report.
    pub(crate) fn load_or_create<C: Crypto>(
        crypto: &C,
        storage: &dyn Storage,
        identity: &ControllerIdentity,
    ) -> Result<Self, Error> {
        if let Some(mut authority) = Self::load(storage)? {
            let record = &authority.record;
            if record.fabric_id != identity.fabric_id || record.node_id != identity.node_id.raw() {
                return Err(Error::InvalidIdentity {
                    reason: format!(
                        "the storage holds fabric {:#x} with the controller as node {:#x}; a \
                         stored fabric is not replaced",
                        record.fabric_id, record.node_id
                    ),
                });
            }
            // The label is a name only, not part of what makes the fabric: the one of this
            // start counts.
            authority.record.label.clone_from(&identity.fabric_label);
            return Ok(authority);
        }
        let (authority, root_key) = Self::create(crypto, identity)?;
        authority.persist(storage, &root_key)?;
        log::info!(
            "controller fabric {:#x} created, the controller is node {:#x}",
            authority.record.fabric_id,
            authority.record.node_id
        );
        Ok(authority)
    }

    /// The index of the fabric in the node's fabric table, when the table holds it.
    pub(crate) fn find(&self, matter: &Matter<'_>) -> Option<NonZeroU8> {
        find(matter, &self.record)
    }

    /// Installs the fabric in the node's fabric table with a fresh operational certificate
    /// for the controller's node, and persists the table entry.
    ///
    /// # Errors
    ///
    /// [`Error::CapacityExceeded`] when the table is full, [`Error::Engine`] for anything
    /// else rs-matter refuses.
    pub(crate) fn install<C, K>(
        &self,
        matter: &Matter<'_>,
        crypto: &C,
        kv: K,
    ) -> Result<NonZeroU8, Error>
    where
        C: Crypto,
        K: KvBlobStoreAccess,
    {
        let record = &self.record;
        let node_key = crypto.generate_secret_key().map_err(rs_error)?;
        let mut node_secret = CanonPkcSecretKey::new();
        node_key.write_canon(&mut node_secret).map_err(rs_error)?;
        let mut csr_buffer = [0_u8; CERT_BUFFER_LEN];
        let csr = node_key.csr(&mut csr_buffer).map_err(rs_error)?;
        let mut noc_buffer = [0_u8; CERT_BUFFER_LEN];
        let mut generator = NocGenerator::create(
            self.signing_key.reference(),
            &record.rcac,
            &record.icac,
            &mut noc_buffer,
        )
        .map_err(rs_error)?;
        let noc = generator
            .generate(crypto, csr, record.node_id, &[], VALID_FOREVER)
            .map_err(rs_error)?;

        let index = matter.with_state(|state| {
            let table_error = |error: rs_matter::fabric::FabricError| {
                let error: rs_matter::error::Error = error.into();
                if error.code() == ErrorCode::NocFabricTableFull {
                    Error::CapacityExceeded { what: "fabrics" }
                } else {
                    facade_error(&error)
                }
            };
            let index = state
                .fabrics
                .add(
                    crypto,
                    node_secret.reference(),
                    &record.rcac,
                    noc,
                    &record.icac,
                    Some(CanonAeadKeyRef::new(&self.ipk)),
                    record.vendor_id,
                    // The one administrator of this node on this fabric is the controller.
                    record.node_id,
                )
                .map_err(table_error)?
                .fab_idx();
            if !record.label.is_empty()
                && let Err(error) = state.fabrics.update_label(index, &record.label)
            {
                // The label is what devices show for the fabric; this node works without.
                let error: rs_matter::error::Error = error.into();
                log::warn!("controller fabric label not set: {:?}", error.code());
            }
            let stored = (|| {
                let fabric = state.fabrics.fabric(index).map_err(rs_error)?;
                let mut persist = FabricPersist::new(&kv);
                persist.store(fabric).map_err(rs_error)?;
                persist
                    .store_next_fab_idx(state.fabrics.next_fab_idx())
                    .map_err(rs_error)?;
                persist.run().map_err(rs_error)
            })();
            if let Err(error) = stored {
                // A fabric that is not persisted would be gone after a restart while its
                // devices stay; rather no fabric now than half of one later.
                let _ = state.fabrics.remove(index);
                return Err(error);
            }
            Ok(index)
        })?;
        // The node announces itself on the new fabric.
        matter.transport().notify_mdns_changed();
        Ok(index)
    }

    /// The fabric as the product sees it.
    pub(crate) fn info(
        &self,
        matter: &Matter<'_>,
        index: NonZeroU8,
    ) -> Result<ControllerFabricInfo, Error> {
        let compressed_fabric_id = matter.with_state(|state| {
            state
                .fabrics
                .fabric(index)
                .map(rs_matter::fabric::Fabric::compressed_fabric_id)
                .map_err(rs_error)
        })?;
        let record = &self.record;
        Ok(ControllerFabricInfo {
            fabric_id: record.fabric_id,
            compressed_fabric_id,
            root_public_key: record.root_public_key()?,
            node_id: NodeId::new(record.node_id),
            vendor_id: VendorId::new(record.vendor_id),
            label: record.label.clone(),
        })
    }
}

/// The index of the fabric of `record` in the node's fabric table, when the table holds it:
/// the fabric with the record's root certificate on which this node has the record's node id.
pub(crate) fn find(matter: &Matter<'_>, record: &Record) -> Option<NonZeroU8> {
    matter.with_state(|state| {
        state
            .fabrics
            .iter()
            .find(|fabric| {
                fabric.root_ca() == record.rcac.as_slice()
                    && fabric.fabric_id() == record.fabric_id
                    && fabric.node_id() == record.node_id
            })
            .map(rs_matter::fabric::Fabric::fab_idx)
    })
}

/// The index of the stored controller fabric in the node's fabric table, for a node that
/// starts: the fabric is hidden from the product's view of the node before the controller is
/// started. A storage that cannot be read hides nothing; starting the controller reports it.
pub(crate) fn stored_index(matter: &Matter<'_>, storage: &Arc<dyn Storage>) -> Option<NonZeroU8> {
    match Record::load(&**storage) {
        Ok(Some(record)) => find(matter, &record),
        Ok(None) => None,
        Err(error) => {
            log::warn!("controller fabric record not read: {error}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use matter_rs_engine::{ControllerIdentity, Error, MemoryStorage, NodeId, Storage, VendorId};
    use rs_matter::crypto::test_only_crypto;

    use super::{
        Authority, FABRIC_KEY, INTERMEDIATE_KEY, IPK_KEY, ROOT_KEY, Record, is_operational_node_id,
        validate,
    };

    fn identity() -> ControllerIdentity {
        ControllerIdentity {
            fabric_id: 0x2A,
            node_id: NodeId::new(0x1_B669),
            vendor_id: VendorId::new(0xFFF1),
            fabric_label: String::from("home"),
        }
    }

    #[test]
    fn record_round_trips_and_rejects_garbage() {
        let record = Record {
            fabric_id: u64::MAX - 3,
            node_id: 7,
            vendor_id: 0xFFF1,
            label: String::from("home"),
            rcac: vec![1, 2, 3],
            icac: vec![],
        };
        assert_eq!(Record::decode(&record.encode()), Some(record));
        assert_eq!(Record::decode(&[]), None);
        assert_eq!(Record::decode(&[0x15, 0x18]), None, "an empty structure");
        assert_eq!(Record::decode(&[0xFF; 40]), None);
    }

    #[test]
    fn identities_are_validated() {
        assert!(validate(&identity()).is_ok());
        for broken in [
            ControllerIdentity {
                fabric_id: 0,
                ..identity()
            },
            ControllerIdentity {
                node_id: NodeId::new(0),
                ..identity()
            },
            ControllerIdentity {
                node_id: NodeId::new(u64::MAX),
                ..identity()
            },
            ControllerIdentity {
                fabric_label: "x".repeat(33),
                ..identity()
            },
        ] {
            assert!(matches!(
                validate(&broken),
                Err(Error::InvalidIdentity { .. })
            ));
        }
        assert!(is_operational_node_id(NodeId::new(1)));
        assert!(!is_operational_node_id(NodeId::new(0xFFFF_FFF0_0000_0000)));
    }

    /// The first call creates the fabric and writes record and keys; the next finds the same
    /// fabric; an identity that contradicts it is refused and changes nothing.
    #[test]
    fn a_fabric_is_created_once_per_storage() {
        let crypto = test_only_crypto();
        let storage = MemoryStorage::new();
        let first = Authority::load_or_create(&crypto, &storage, &identity()).unwrap();
        let mut keys = storage.keys();
        keys.sort();
        assert_eq!(keys, [INTERMEDIATE_KEY, IPK_KEY, ROOT_KEY, FABRIC_KEY]);
        assert_eq!(storage.load(ROOT_KEY).unwrap().unwrap().len(), 32);

        let again = Authority::load_or_create(&crypto, &storage, &identity()).unwrap();
        assert_eq!(again.record, first.record);
        assert_eq!(again.signing_key.access(), first.signing_key.access());
        assert_eq!(again.ipk, first.ipk);

        let other = ControllerIdentity {
            fabric_id: 0x2B,
            ..identity()
        };
        assert!(matches!(
            Authority::load_or_create(&crypto, &storage, &other),
            Err(Error::InvalidIdentity { .. })
        ));
        assert_eq!(
            Record::load(&storage).unwrap(),
            Some(first.record.clone()),
            "the refused identity left the fabric alone"
        );
    }

    /// A record without its key is reported, and the message names no key material.
    #[test]
    fn a_fabric_without_its_key_is_an_error() {
        let crypto = test_only_crypto();
        let storage = MemoryStorage::new();
        Authority::load_or_create(&crypto, &storage, &identity()).unwrap();
        storage.remove(INTERMEDIATE_KEY).unwrap();
        assert!(matches!(
            Authority::load(&storage),
            Err(Error::Engine(message)) if message.contains("intermediate key")
        ));
        storage.store(INTERMEDIATE_KEY, &[7; 5]).unwrap();
        assert!(matches!(Authority::load(&storage), Err(Error::Engine(_))));
    }
}
