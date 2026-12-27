//! The Thread networks the controller knows: their datasets, kept in the storage.
//!
//! A network is known by a name the operator chooses, by default the network name of its
//! dataset, and is the same network as long as its extended PAN id is the same: importing a
//! dataset of a network that is known replaces the dataset. As long as there is a network,
//! one of them is the default, which a device that asks for Thread is given when its
//! commissioning names none: the first one that was imported, until another is chosen.
//!
//! Everything is one record under [`NETWORKS_KEY`], written before a change counts:
//!
//! | Octets | Content |
//! |---|---|
//! | 1 | The version, [`RECORD_VERSION`] |
//! | 1 | The index of the default network; `0xff` in a record without networks |
//! | 1 | The number of networks |
//! | per network | The length of its name (1 octet) and the name as UTF-8, then the length of its dataset (1 octet) and the dataset |
//!
//! The record holds the network keys. The storage of the service keeps it in the state
//! directory, readable by the user of the service only, like the keys of the fabric.
//! A record that cannot be read is left as it is and no network is known: it is not
//! replaced by an empty one.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use matter_rs_engine::{Storage, StorageError};

use super::dataset::{Dataset, DatasetError, MAX_DATASET_LEN};

/// The storage key of the record of the networks.
pub const NETWORKS_KEY: &str = "controller/thread/networks";

/// The version byte of the record this build writes.
pub const RECORD_VERSION: u8 = 1;

/// The most networks that are kept.
pub const MAX_NETWORKS: usize = 16;

/// The longest name of a network, in bytes.
pub const MAX_NAME_LEN: usize = 32;

/// The default index of a record without networks.
const NO_DEFAULT: u8 = 0xff;

/// Why a request about the Thread networks is refused. No variant carries any octet of a
/// dataset.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ThreadError {
    /// What was given is no dataset.
    #[error(transparent)]
    Dataset(#[from] DatasetError),
    /// The dataset names no network: it has no extended PAN id, which is what a device is
    /// told to join.
    #[error("the dataset has no extended PAN id: it is not the dataset of a network")]
    NoExtendedPanId,
    /// The dataset is a pending one: what a network will change to, not what it uses.
    #[error(
        "this is a pending dataset: export the active dataset of the network (`dataset active -x`)"
    )]
    PendingDataset,
    /// The dataset has no network name and the request gave none.
    #[error("the dataset has no network name: give the network a name")]
    NameMissing,
    /// The text is no name of a network.
    #[error("a network name has 1 to 32 bytes, no control characters and no space at its ends")]
    InvalidName,
    /// Another network has the name.
    #[error("another network is called {name:?}: give this one a name of its own")]
    NameTaken {
        /// The name.
        name: String,
    },
    /// No network has the name.
    #[error("no Thread network is called {name:?}")]
    UnknownNetwork {
        /// The name.
        name: String,
    },
    /// There is no room for another network.
    #[error("{MAX_NETWORKS} Thread networks are known already: forget one first")]
    Full,
    /// The record of the networks cannot be read. It is left as it is.
    #[error("the stored Thread networks cannot be read ({NETWORKS_KEY})")]
    CorruptRecord,
    /// The storage failed.
    #[error("storage error")]
    Storage(#[from] StorageError),
}

/// One network that is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Network {
    /// The name the operator knows it by.
    pub name: String,
    /// Its dataset. A secret.
    pub dataset: Dataset,
}

/// What an import did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Imported {
    /// The name of the network.
    pub name: String,
    /// Whether the network was known and its dataset was replaced.
    pub replaced: bool,
    /// Whether it is the default network now.
    pub default: bool,
}

/// Checks the name of a network.
///
/// # Errors
///
/// [`ThreadError::InvalidName`] for a name that is empty, too long, has a control character
/// or begins or ends with white space.
pub fn check_name(name: &str) -> Result<(), ThreadError> {
    if name.is_empty()
        || name.len() > MAX_NAME_LEN
        || name.chars().any(char::is_control)
        || name.trim() != name
    {
        return Err(ThreadError::InvalidName);
    }
    Ok(())
}

/// The Thread networks of the controller.
pub struct ThreadNetworks {
    storage: Arc<dyn Storage>,
    networks: Vec<Network>,
    default: usize,
}

impl core::fmt::Debug for ThreadNetworks {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ThreadNetworks")
            .field("networks", &self.networks.len())
            .finish_non_exhaustive()
    }
}

impl ThreadNetworks {
    /// Reads the networks from the storage; none when nothing was ever stored.
    ///
    /// # Errors
    ///
    /// [`ThreadError::CorruptRecord`] for a record this build cannot read, which is left as
    /// it is; [`ThreadError::Storage`] when the storage fails.
    pub fn load(storage: Arc<dyn Storage>) -> Result<Self, ThreadError> {
        let (networks, default) = match storage.load(NETWORKS_KEY)? {
            Some(record) => decode(&record).ok_or(ThreadError::CorruptRecord)?,
            None => (Vec::new(), 0),
        };
        Ok(Self {
            storage,
            networks,
            default,
        })
    }

    /// The networks, in the order they were imported.
    #[must_use]
    pub fn networks(&self) -> &[Network] {
        &self.networks
    }

    /// The default network; `None` when no network is known.
    #[must_use]
    pub fn default_network(&self) -> Option<&Network> {
        self.networks.get(self.default)
    }

    /// Whether the network of this name is the default.
    #[must_use]
    pub fn is_default(&self, name: &str) -> bool {
        self.default_network()
            .is_some_and(|network| network.name == name)
    }

    /// The network of this name.
    ///
    /// # Errors
    ///
    /// [`ThreadError::UnknownNetwork`] when there is none.
    pub fn get(&self, name: &str) -> Result<&Network, ThreadError> {
        self.networks
            .iter()
            .find(|network| network.name == name)
            .ok_or_else(|| ThreadError::UnknownNetwork { name: name.into() })
    }

    /// The network with this extended PAN id.
    #[must_use]
    pub fn by_extended_pan_id(&self, id: [u8; 8]) -> Option<&Network> {
        self.networks
            .iter()
            .find(|network| network.dataset.info().extended_pan_id == Some(id))
    }

    /// Takes a dataset in: as a new network, or as the new dataset of the network with its
    /// extended PAN id. `name` names it; without one a new network gets the network name of
    /// its dataset and a known one keeps its name. `make_default` makes it the default; the
    /// first network is the default anyway.
    ///
    /// # Errors
    ///
    /// [`ThreadError`]: a dataset that names no network or is a pending one, a name that
    /// is missing, unusable or taken, no room, a storage that fails. Nothing changed then.
    pub fn import(
        &mut self,
        name: Option<&str>,
        dataset: Dataset,
        make_default: bool,
    ) -> Result<Imported, ThreadError> {
        let info = dataset.info();
        let id = info.extended_pan_id.ok_or(ThreadError::NoExtendedPanId)?;
        if info.pending {
            return Err(ThreadError::PendingDataset);
        }
        let known = self
            .networks
            .iter()
            .position(|network| network.dataset.info().extended_pan_id == Some(id));
        let name = match (name, known) {
            (Some(name), _) => String::from(name),
            (None, Some(known)) => self.networks[known].name.clone(),
            (None, None) => info.network_name.clone().ok_or(ThreadError::NameMissing)?,
        };
        check_name(&name)?;
        if self
            .networks
            .iter()
            .enumerate()
            .any(|(index, network)| network.name == name && Some(index) != known)
        {
            return Err(ThreadError::NameTaken { name });
        }
        let mut networks = self.networks.clone();
        let index = match known {
            Some(known) => {
                networks[known] = Network {
                    name: name.clone(),
                    dataset,
                };
                known
            }
            None => {
                if networks.len() >= MAX_NETWORKS {
                    return Err(ThreadError::Full);
                }
                networks.push(Network {
                    name: name.clone(),
                    dataset,
                });
                networks.len() - 1
            }
        };
        let default = if make_default || networks.len() == 1 {
            index
        } else {
            self.default
        };
        self.replace(networks, default)?;
        Ok(Imported {
            name,
            replaced: known.is_some(),
            default: default == index,
        })
    }

    /// Forgets the network of this name. When it was the default, the first of the others
    /// becomes the default; the answer is the name of the default afterwards.
    ///
    /// # Errors
    ///
    /// [`ThreadError::UnknownNetwork`], or a storage that fails; nothing changed then.
    pub fn forget(&mut self, name: &str) -> Result<Option<String>, ThreadError> {
        let index = self
            .networks
            .iter()
            .position(|network| network.name == name)
            .ok_or_else(|| ThreadError::UnknownNetwork { name: name.into() })?;
        let mut networks = self.networks.clone();
        networks.remove(index);
        let default = match self.default {
            default if default == index => 0,
            default if default > index => default - 1,
            default => default,
        };
        self.replace(networks, default)?;
        Ok(self.default_network().map(|network| network.name.clone()))
    }

    /// Makes the network of this name the default.
    ///
    /// # Errors
    ///
    /// [`ThreadError::UnknownNetwork`], or a storage that fails; nothing changed then.
    pub fn set_default(&mut self, name: &str) -> Result<(), ThreadError> {
        let index = self
            .networks
            .iter()
            .position(|network| network.name == name)
            .ok_or_else(|| ThreadError::UnknownNetwork { name: name.into() })?;
        self.replace(self.networks.clone(), index)
    }

    /// Writes the new state and takes it over once it is written.
    fn replace(&mut self, networks: Vec<Network>, default: usize) -> Result<(), ThreadError> {
        self.storage
            .store(NETWORKS_KEY, &encode(&networks, default))?;
        self.networks = networks;
        self.default = default;
        Ok(())
    }
}

fn encode(networks: &[Network], default: usize) -> Vec<u8> {
    // The lengths fit their octet: a name has at most 32 bytes, a dataset 254, and there
    // are at most 16 networks.
    let octet = |length: usize| u8::try_from(length).unwrap_or(u8::MAX);
    let mut record = Vec::new();
    record.push(RECORD_VERSION);
    record.push(if networks.is_empty() {
        NO_DEFAULT
    } else {
        octet(default)
    });
    record.push(octet(networks.len()));
    for network in networks {
        record.push(octet(network.name.len()));
        record.extend(network.name.as_bytes());
        let tlvs = network.dataset.expose_tlvs();
        record.push(octet(tlvs.len()));
        record.extend(tlvs);
    }
    record
}

/// Reads the record: the networks and the index of the default. `None` for anything this
/// build did not write.
fn decode(record: &[u8]) -> Option<(Vec<Network>, usize)> {
    let (&[version, default, count], mut rest) = record.split_first_chunk::<3>()?;
    if version != RECORD_VERSION || usize::from(count) > MAX_NETWORKS {
        return None;
    }
    let mut networks: Vec<Network> = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        let (&length, after) = rest.split_first()?;
        let (name, after) = after.split_at_checked(usize::from(length))?;
        let (&length, after) = after.split_first()?;
        let (tlvs, after) = after.split_at_checked(usize::from(length))?;
        rest = after;
        let name = core::str::from_utf8(name).ok()?;
        check_name(name).ok()?;
        if tlvs.len() > MAX_DATASET_LEN {
            return None;
        }
        let dataset = Dataset::from_tlvs(tlvs).ok()?;
        let id = dataset.info().extended_pan_id?;
        if networks.iter().any(|network| {
            network.name == name || network.dataset.info().extended_pan_id == Some(id)
        }) {
            return None;
        }
        networks.push(Network {
            name: String::from(name),
            dataset,
        });
    }
    if !rest.is_empty() {
        return None;
    }
    match (networks.is_empty(), default) {
        (true, NO_DEFAULT) => Some((networks, 0)),
        (false, default) if usize::from(default) < networks.len() => {
            Some((networks, usize::from(default)))
        }
        _ => None,
    }
}

/// What a fuzz target does with arbitrary bytes: reads them as the record. What is read is
/// written and read back the same.
#[doc(hidden)]
pub fn fuzz_networks(data: &[u8]) {
    if let Some((networks, default)) = decode(data) {
        let written = encode(&networks, default);
        assert_eq!(decode(&written), Some((networks, default)));
    }
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::string::{String, ToString};
    use alloc::sync::Arc;
    use alloc::vec;
    use alloc::vec::Vec;

    use matter_rs_engine::{MemoryStorage, Storage};
    use proptest::prelude::*;

    use super::{
        MAX_NETWORKS, NETWORKS_KEY, ThreadError, ThreadNetworks, check_name, fuzz_networks,
    };
    use crate::thread::dataset::Dataset;

    /// A dataset of a network with this extended PAN id and name, with a key.
    fn dataset(id: u8, name: &str) -> Dataset {
        let mut tlvs = vec![2, 8, 0xd0, 0, 0, 0, 0, 0, 0, id];
        tlvs.extend([3, u8::try_from(name.len()).expect("a short name")]);
        tlvs.extend(name.as_bytes());
        tlvs.extend([5, 16]);
        tlvs.extend([0xa0 | id; 16]);
        tlvs.extend([0, 3, 0, 0, 15]);
        Dataset::from_tlvs(&tlvs).expect("a dataset")
    }

    fn names(networks: &ThreadNetworks) -> Vec<&str> {
        networks
            .networks()
            .iter()
            .map(|network| network.name.as_str())
            .collect()
    }

    #[test]
    fn networks_are_imported_listed_and_kept() {
        let storage = Arc::new(MemoryStorage::new());
        let mut networks = ThreadNetworks::load(storage.clone()).expect("an empty store");
        assert!(networks.networks().is_empty() && networks.default_network().is_none());

        let first = networks
            .import(None, dataset(1, "home"), false)
            .expect("imported");
        assert_eq!(
            (first.name.as_str(), first.replaced, first.default),
            ("home", false, true)
        );
        let second = networks
            .import(Some("garden"), dataset(2, "home"), false)
            .expect("imported");
        assert_eq!(
            (second.name.as_str(), second.replaced, second.default),
            ("garden", false, false)
        );
        assert_eq!(names(&networks), ["home", "garden"]);
        assert!(networks.is_default("home") && !networks.is_default("garden"));

        // After a restart they are the same.
        let again = ThreadNetworks::load(storage).expect("the stored networks");
        assert_eq!(again.networks(), networks.networks());
        assert!(again.is_default("home"));
        assert_eq!(
            again
                .by_extended_pan_id([0xd0, 0, 0, 0, 0, 0, 0, 2])
                .map(|n| n.name.as_str()),
            Some("garden")
        );
        assert!(again.by_extended_pan_id([0; 8]).is_none());
    }

    #[test]
    fn the_default_is_chosen_and_follows_a_forgotten_network() {
        let storage = Arc::new(MemoryStorage::new());
        let mut networks = ThreadNetworks::load(storage.clone()).expect("an empty store");
        for (id, name) in [(1, "a"), (2, "b"), (3, "c")] {
            networks
                .import(None, dataset(id, name), false)
                .expect("imported");
        }
        networks.set_default("c").expect("a known network");
        assert!(networks.is_default("c"));
        // Forgetting one before the default leaves the default.
        assert_eq!(
            networks.forget("a").expect("forgotten").as_deref(),
            Some("c")
        );
        assert!(networks.is_default("c"));
        // Forgetting the default makes the first of the others the default.
        assert_eq!(
            networks.forget("c").expect("forgotten").as_deref(),
            Some("b")
        );
        let imported = networks
            .import(None, dataset(4, "d"), true)
            .expect("imported");
        assert!(imported.default && networks.is_default("d"));
        assert!(
            ThreadNetworks::load(storage.clone())
                .expect("stored")
                .is_default("d")
        );
        assert_eq!(
            networks.forget("d").expect("forgotten").as_deref(),
            Some("b")
        );
        assert_eq!(networks.forget("b").expect("forgotten"), None);
        assert!(
            ThreadNetworks::load(storage)
                .expect("stored")
                .networks()
                .is_empty()
        );
        assert_eq!(
            networks.forget("b"),
            Err(ThreadError::UnknownNetwork { name: "b".into() })
        );
        assert_eq!(
            networks.set_default("b"),
            Err(ThreadError::UnknownNetwork { name: "b".into() })
        );
        assert!(matches!(
            networks.get("b"),
            Err(ThreadError::UnknownNetwork { .. })
        ));
    }

    #[test]
    fn a_known_network_gets_its_new_dataset_and_keeps_its_name() {
        let mut networks =
            ThreadNetworks::load(Arc::new(MemoryStorage::new())).expect("an empty store");
        networks
            .import(Some("mine"), dataset(1, "home"), false)
            .expect("imported");
        networks
            .import(None, dataset(2, "other"), false)
            .expect("imported");
        // The same network with another network name in its dataset.
        let update = dataset(1, "renamed");
        let imported = networks
            .import(None, update.clone(), false)
            .expect("imported");
        assert_eq!((imported.name.as_str(), imported.replaced), ("mine", true));
        assert_eq!(networks.get("mine").expect("known").dataset, update);
        assert_eq!(names(&networks), ["mine", "other"]);
        // With a name it is renamed, unless another network has that name.
        assert_eq!(
            networks.import(Some("other"), update.clone(), false),
            Err(ThreadError::NameTaken {
                name: "other".into()
            })
        );
        networks
            .import(Some("house"), update, false)
            .expect("imported");
        assert_eq!(names(&networks), ["house", "other"]);
    }

    #[test]
    fn what_cannot_be_a_network_is_refused_and_changes_nothing() {
        let storage = Arc::new(MemoryStorage::new());
        let mut networks = ThreadNetworks::load(storage.clone()).expect("an empty store");
        networks
            .import(None, dataset(1, "home"), false)
            .expect("imported");
        let before = storage.load(NETWORKS_KEY).expect("readable");

        let no_id = Dataset::from_tlvs(&[3, 4, b'h', b'o', b'm', b'e']).expect("a dataset");
        assert_eq!(
            networks.import(None, no_id, false),
            Err(ThreadError::NoExtendedPanId)
        );
        let unnamed = Dataset::from_tlvs(&[2, 8, 1, 2, 3, 4, 5, 6, 7, 8]).expect("a dataset");
        assert_eq!(
            networks.import(None, unnamed.clone(), false),
            Err(ThreadError::NameMissing)
        );
        let pending =
            Dataset::from_tlvs(&[2, 8, 1, 2, 3, 4, 5, 6, 7, 8, 52, 4, 0, 0, 0, 1]).expect("one");
        assert_eq!(
            networks.import(Some("p"), pending, false),
            Err(ThreadError::PendingDataset)
        );
        assert_eq!(
            networks.import(None, dataset(2, "home"), false),
            Err(ThreadError::NameTaken {
                name: "home".into()
            })
        );
        for name in ["", " x", "x ", "a\nb", "\u{1b}[2J", &"n".repeat(33)] {
            assert_eq!(
                networks.import(Some(name), unnamed.clone(), false),
                Err(ThreadError::InvalidName),
                "{name:?}"
            );
            assert_eq!(check_name(name), Err(ThreadError::InvalidName));
        }
        assert_eq!(storage.load(NETWORKS_KEY).expect("readable"), before);
        assert_eq!(names(&networks), ["home"]);

        // A name of 32 bytes is one; the seventeenth network has no room.
        networks
            .import(Some(&"n".repeat(32)), unnamed, false)
            .expect("imported");
        for id in 3..=16 {
            networks
                .import(None, dataset(id, &format!("n{id}")), false)
                .expect("imported");
        }
        assert_eq!(networks.networks().len(), MAX_NETWORKS);
        assert_eq!(
            networks.import(None, dataset(99, "late"), false),
            Err(ThreadError::Full)
        );
    }

    #[test]
    fn no_error_and_no_debug_output_shows_a_dataset() {
        let mut networks =
            ThreadNetworks::load(Arc::new(MemoryStorage::new())).expect("an empty store");
        networks
            .import(None, dataset(1, "home"), false)
            .expect("imported");
        let errors = [
            networks
                .import(None, dataset(2, "home"), false)
                .expect_err("taken"),
            networks.forget("nobody").expect_err("unknown"),
        ];
        let mut shown = format!("{networks:?} {:?}", networks.networks());
        for error in errors {
            shown.push_str(&format!("{error} {error:?}"));
        }
        // The key octets of the datasets are 0xa1 and 0xa2.
        assert!(
            !shown.contains("a1a1") && !shown.contains("161, 161"),
            "{shown}"
        );
        assert!(
            !shown.contains("a2a2") && !shown.contains("162, 162"),
            "{shown}"
        );
        assert!(shown.contains("REDACTED"));
    }

    #[test]
    fn a_record_that_cannot_be_read_is_left_alone() {
        let storage = Arc::new(MemoryStorage::new());
        let mut networks = ThreadNetworks::load(storage.clone()).expect("an empty store");
        networks
            .import(None, dataset(1, "home"), false)
            .expect("imported");
        networks
            .import(None, dataset(2, "away"), false)
            .expect("imported");
        let record = storage
            .load(NETWORKS_KEY)
            .expect("readable")
            .expect("a record");

        // Cut anywhere, with something behind it, of another version, with a default that
        // is none: never read, never replaced.
        let mut damaged: Vec<Vec<u8>> = (0..record.len())
            .map(|end| record[..end].to_vec())
            .collect();
        damaged.push([record.as_slice(), &[0]].concat());
        damaged.push([&[2], &record[1..]].concat());
        damaged.push([&record[..1], &[2], &record[2..]].concat());
        damaged.push([&record[..1], &[0xff], &record[2..]].concat());
        for bytes in damaged {
            storage.store(NETWORKS_KEY, &bytes).expect("stored");
            let error = ThreadNetworks::load(storage.clone()).expect_err("no networks");
            assert_eq!(error, ThreadError::CorruptRecord);
            assert!(error.to_string().contains(NETWORKS_KEY));
            assert_eq!(storage.load(NETWORKS_KEY).expect("readable"), Some(bytes));
        }
    }

    proptest! {
        #[test]
        fn any_bytes_are_the_record_or_none(data in proptest::collection::vec(any::<u8>(), 0..200)) {
            fuzz_networks(&data);
        }

        #[test]
        fn any_changes_are_what_a_restart_finds(steps in proptest::collection::vec((0u8..3, 1u8..6, any::<bool>()), 1..24)) {
            let storage = Arc::new(MemoryStorage::new());
            let mut networks = ThreadNetworks::load(storage.clone()).expect("an empty store");
            for (step, id, flag) in steps {
                let name = format!("net-{id}");
                let _ = match step {
                    0 => networks.import(None, dataset(id, &name), flag).map(|_| ()),
                    1 => networks.forget(&name).map(|_| ()),
                    _ => networks.set_default(&name),
                };
                // There is a default exactly while there is a network.
                prop_assert_eq!(networks.default_network().is_some(), !networks.networks().is_empty());
                let stored = ThreadNetworks::load(storage.clone()).expect("the stored networks");
                prop_assert_eq!(stored.networks(), networks.networks());
                prop_assert_eq!(
                    stored.default_network().map(|n| n.name.to_string()),
                    networks.default_network().map(|n| n.name.to_string())
                );
            }
        }
    }

    #[test]
    fn names_are_checked() {
        for name in ["home", "Büro 2", &String::from("n").repeat(32)] {
            assert_eq!(check_name(name), Ok(()));
        }
    }
}
