//! Which firmware update there is for a device: the decision, without any input or output.
//!
//! Two origins offer versions for a product: the ledger of the Connectivity Standards
//! Alliance, where vendors enter their software versions and may enter an update file for
//! each ([`Listed`]), and a folder of image files the operator keeps ([`Stored`]). [`choose`]
//! says, for the version a device runs, what there is for it ([`Availability`]).
//!
//! # The rules
//!
//! - Only a version **newer** than the installed one is an update.
//! - Only a version whose **range fits**: the installed version is within the lowest and
//!   highest version the origin says the update applies to. So every newer version is
//!   looked at, not only the newest: the newest may have no file, or may need a version in
//!   between first, and then an older one is the update.
//! - Of the ledger, only versions the vendor still calls **valid**, and only ones whose
//!   **file** can be used.
//! - The **highest** version that passes is the one found. When the ledger and the folder
//!   have the same version, **the folder wins**: the operator put the file there, and it
//!   needs no download.
//! - **No information is not "up to date".** A device is up to date only when the ledger
//!   has an entry for its product and lists nothing newer that is valid. A product without
//!   an entry, a ledger that is switched off and a ledger that was not asked yet are each
//!   their own answer, and none of them says that the device runs the newest version.
//!
//! What is found here is what may be installed; that the file is what its origin said, and
//! that it is for the device, is checked again when it is installed (by the product for the
//! size, by the engine for everything else).

use alloc::string::String;

/// Where an update comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// The ledger: the file is downloaded when the update is installed.
    Ledger,
    /// The operator's folder of image files.
    Folder,
}

impl Source {
    /// The source as interfaces spell it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ledger => "ledger",
            Self::Folder => "folder",
        }
    }
}

/// One software version of a product as the ledger has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// The version, the number that is compared.
    pub version: u32,
    /// Whether the vendor calls the version valid. A record that does not say counts as
    /// not valid.
    pub valid: bool,
    /// The lowest installed version the update applies to; none when the record names none.
    pub min_applicable: Option<u32>,
    /// The highest installed version the update applies to; none when the record names
    /// none.
    pub max_applicable: Option<u32>,
    /// Why the file of the version cannot be used, in words; `None` when it can: the vendor
    /// entered no file, its address is not one files are fetched from, it is larger than
    /// the configured limit.
    pub unusable: Option<String>,
}

/// One image file of the operator's folder, for the product in question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stored {
    /// The version of the image.
    pub version: u32,
    /// The lowest installed version the image applies to, when its header names one.
    pub min_applicable: Option<u32>,
    /// The highest installed version the image applies to, when its header names one.
    pub max_applicable: Option<u32>,
}

/// What is known of the ledger about a product.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ledger<'a> {
    /// The ledger is switched off: it is never asked.
    Off,
    /// The ledger was not asked with success yet.
    NotAsked,
    /// The ledger has no entry for the product.
    NoEntry,
    /// The versions the ledger has for the product, as far as they were looked at: at least
    /// every one newer than the installed version.
    Versions(&'a [Listed]),
}

/// What there is for a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    /// Not known: the device has not said what it runs, or the ledger was not asked with
    /// success yet and the folder has nothing.
    Unknown,
    /// Nobody says anything about the product: the ledger has no entry for it, or is
    /// switched off, and the folder has nothing newer. This is not "up to date".
    NoInformation,
    /// The ledger has the product and lists nothing newer that is valid, and the folder has
    /// nothing newer.
    UpToDate,
    /// The ledger lists a newer valid version, and there is no file that can be installed.
    NewerWithoutFile {
        /// The highest such version.
        version: u32,
        /// Why it cannot be installed, in words.
        reason: String,
    },
    /// This version can be installed.
    Available {
        /// The version.
        version: u32,
        /// Where its file comes from.
        source: Source,
    },
}

impl Availability {
    /// A short, stable name, for interfaces.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::NoInformation => "no-information",
            Self::UpToDate => "up-to-date",
            Self::NewerWithoutFile { .. } => "newer-without-file",
            Self::Available { .. } => "available",
        }
    }
}

/// Whether `installed` is within the range an update applies to.
#[must_use]
pub fn applies(installed: u32, min: Option<u32>, max: Option<u32>) -> bool {
    min.is_none_or(|min| min <= installed) && max.is_none_or(|max| installed <= max)
}

/// What there is for a device that runs `installed` (`None` while it has not said), by the
/// rules of this module.
#[must_use]
pub fn choose(installed: Option<u32>, ledger: Ledger<'_>, folder: &[Stored]) -> Availability {
    let Some(installed) = installed else {
        return Availability::Unknown;
    };
    let listed: &[Listed] = match ledger {
        Ledger::Versions(listed) => listed,
        _ => &[],
    };
    let from_ledger = listed
        .iter()
        .filter(|entry| {
            entry.version > installed
                && entry.valid
                && entry.unusable.is_none()
                && applies(installed, entry.min_applicable, entry.max_applicable)
        })
        .map(|entry| entry.version)
        .max();
    let from_folder = folder
        .iter()
        .filter(|image| {
            image.version > installed
                && applies(installed, image.min_applicable, image.max_applicable)
        })
        .map(|image| image.version)
        .max();
    match (from_ledger, from_folder) {
        // The same version in both: the folder.
        (Some(ledger), Some(folder)) if ledger > folder => {
            return Availability::Available {
                version: ledger,
                source: Source::Ledger,
            };
        }
        (_, Some(version)) => {
            return Availability::Available {
                version,
                source: Source::Folder,
            };
        }
        (Some(version), None) => {
            return Availability::Available {
                version,
                source: Source::Ledger,
            };
        }
        (None, None) => {}
    }
    match ledger {
        Ledger::Off | Ledger::NoEntry => Availability::NoInformation,
        Ledger::NotAsked => Availability::Unknown,
        Ledger::Versions(listed) => listed
            .iter()
            .filter(|entry| entry.version > installed && entry.valid)
            .max_by_key(|entry| entry.version)
            .map_or(Availability::UpToDate, |entry| {
                Availability::NewerWithoutFile {
                    version: entry.version,
                    reason: entry.unusable.clone().unwrap_or_else(|| {
                        alloc::format!(
                            "it does not apply to the installed version {installed}, and no \
                             version in between can be installed"
                        )
                    }),
                }
            }),
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString as _;
    use alloc::vec::Vec;

    use proptest::prelude::*;

    use super::*;

    fn listed(version: u32) -> Listed {
        Listed {
            version,
            valid: true,
            min_applicable: None,
            max_applicable: None,
            unusable: None,
        }
    }

    fn stored(version: u32) -> Stored {
        Stored {
            version,
            min_applicable: None,
            max_applicable: None,
        }
    }

    fn available(version: u32, source: Source) -> Availability {
        Availability::Available { version, source }
    }

    #[test]
    fn no_information_is_never_up_to_date() {
        // Nothing anywhere, in every state of the ledger.
        assert_eq!(
            choose(Some(5), Ledger::Off, &[]),
            Availability::NoInformation
        );
        assert_eq!(
            choose(Some(5), Ledger::NoEntry, &[]),
            Availability::NoInformation
        );
        assert_eq!(
            choose(Some(5), Ledger::NotAsked, &[]),
            Availability::Unknown
        );
        // Old images in the folder say nothing about what is newest.
        let old = [stored(4), stored(5)];
        assert_eq!(
            choose(Some(5), Ledger::NoEntry, &old),
            Availability::NoInformation
        );
        assert_eq!(
            choose(Some(5), Ledger::Off, &old),
            Availability::NoInformation
        );
        // Only a ledger that has the product says "up to date".
        assert_eq!(
            choose(Some(5), Ledger::Versions(&[listed(4), listed(5)]), &[]),
            Availability::UpToDate
        );
        assert_eq!(
            choose(Some(5), Ledger::Versions(&[]), &[]),
            Availability::UpToDate
        );
        // A device that has not said what it runs: nothing is known, whatever there is.
        assert_eq!(
            choose(None, Ledger::Versions(&[listed(9)]), &[stored(9)]),
            Availability::Unknown
        );
    }

    #[test]
    fn the_highest_version_that_can_be_installed_is_found_not_the_newest() {
        // The newest has no file; the one before has.
        let mut newest = listed(9);
        newest.unusable = Some("the vendor entered no file".to_string());
        let versions = [listed(6), listed(7), newest.clone()];
        assert_eq!(
            choose(Some(5), Ledger::Versions(&versions), &[]),
            available(7, Source::Ledger)
        );
        // The newest needs version 7 first.
        let mut needs_seven = listed(9);
        needs_seven.min_applicable = Some(7);
        let versions = [listed(6), listed(7), needs_seven];
        assert_eq!(
            choose(Some(5), Ledger::Versions(&versions), &[]),
            available(7, Source::Ledger)
        );
        assert_eq!(
            choose(Some(7), Ledger::Versions(&versions), &[]),
            available(9, Source::Ledger)
        );
        // A version the vendor withdrew is none.
        let mut withdrawn = listed(8);
        withdrawn.valid = false;
        assert_eq!(
            choose(
                Some(5),
                Ledger::Versions(&[listed(6), withdrawn.clone()]),
                &[]
            ),
            available(6, Source::Ledger)
        );
        assert_eq!(
            choose(Some(6), Ledger::Versions(&[listed(6), withdrawn]), &[]),
            Availability::UpToDate
        );
        // Nothing can be installed, and something newer is listed: said so, with the reason.
        assert_eq!(
            choose(Some(7), Ledger::Versions(&[listed(7), newest]), &[]),
            Availability::NewerWithoutFile {
                version: 9,
                reason: "the vendor entered no file".to_string()
            }
        );
        let mut out_of_range = listed(9);
        out_of_range.max_applicable = Some(6);
        let Availability::NewerWithoutFile { version: 9, reason } =
            choose(Some(7), Ledger::Versions(&[out_of_range]), &[])
        else {
            panic!("a newer version that does not apply is named");
        };
        assert!(reason.contains("does not apply to the installed version 7"));
    }

    #[test]
    fn the_folder_wins_for_the_same_version_and_the_higher_version_wins_otherwise() {
        let versions = [listed(8)];
        assert_eq!(
            choose(Some(5), Ledger::Versions(&versions), &[stored(8)]),
            available(8, Source::Folder)
        );
        assert_eq!(
            choose(Some(5), Ledger::Versions(&versions), &[stored(7)]),
            available(8, Source::Ledger)
        );
        assert_eq!(
            choose(Some(5), Ledger::Versions(&versions), &[stored(9)]),
            available(9, Source::Folder)
        );
        // The folder works without the ledger, in every state of it.
        for ledger in [Ledger::Off, Ledger::NotAsked, Ledger::NoEntry] {
            assert_eq!(
                choose(Some(5), ledger, &[stored(4), stored(6)]),
                available(6, Source::Folder)
            );
        }
        // An image of the folder has a range as well.
        let narrow = Stored {
            version: 9,
            min_applicable: Some(6),
            max_applicable: Some(8),
        };
        assert_eq!(
            choose(Some(5), Ledger::NoEntry, &[narrow, stored(6)]),
            available(6, Source::Folder)
        );
        assert_eq!(
            choose(Some(6), Ledger::NoEntry, &[narrow, stored(6)]),
            available(9, Source::Folder)
        );
    }

    #[test]
    fn a_range_is_inclusive_and_open_where_it_names_no_end() {
        assert!(applies(5, None, None));
        assert!(applies(5, Some(5), Some(5)));
        assert!(!applies(5, Some(6), None));
        assert!(!applies(5, None, Some(4)));
        assert!(applies(0, Some(0), None));
        assert!(applies(u32::MAX, None, Some(u32::MAX)));
    }

    fn any_listed() -> impl Strategy<Value = Listed> {
        (
            0_u32..12,
            any::<bool>(),
            proptest::option::of(0_u32..12),
            proptest::option::of(0_u32..12),
            any::<bool>(),
        )
            .prop_map(|(version, valid, min, max, unusable)| Listed {
                version,
                valid,
                min_applicable: min,
                max_applicable: max,
                unusable: unusable.then(|| "no file".to_string()),
            })
    }

    fn any_stored() -> impl Strategy<Value = Stored> {
        (
            0_u32..12,
            proptest::option::of(0_u32..12),
            proptest::option::of(0_u32..12),
        )
            .prop_map(|(version, min, max)| Stored {
                version,
                min_applicable: min,
                max_applicable: max,
            })
    }

    proptest! {
        /// What is found is newer, applies, comes from where it is said to, and nothing
        /// higher could have been installed.
        #[test]
        fn what_is_found_can_be_installed_and_is_the_highest(
            installed in 0_u32..12,
            listed in proptest::collection::vec(any_listed(), 0..8),
            folder in proptest::collection::vec(any_stored(), 0..8),
        ) {
            let usable_listed: Vec<u32> = listed
                .iter()
                .filter(|e| e.version > installed && e.valid && e.unusable.is_none()
                    && applies(installed, e.min_applicable, e.max_applicable))
                .map(|e| e.version)
                .collect();
            let usable_stored: Vec<u32> = folder
                .iter()
                .filter(|e| e.version > installed
                    && applies(installed, e.min_applicable, e.max_applicable))
                .map(|e| e.version)
                .collect();
            let highest = usable_listed.iter().chain(&usable_stored).max().copied();
            match choose(Some(installed), Ledger::Versions(&listed), &folder) {
                Availability::Available { version, source } => {
                    prop_assert_eq!(Some(version), highest);
                    prop_assert!(version > installed);
                    match source {
                        Source::Folder => prop_assert!(usable_stored.contains(&version)),
                        Source::Ledger => {
                            prop_assert!(usable_listed.contains(&version));
                            prop_assert!(!usable_stored.contains(&version));
                        }
                    }
                }
                Availability::NewerWithoutFile { version, .. } => {
                    prop_assert_eq!(highest, None);
                    prop_assert!(version > installed);
                }
                Availability::UpToDate => {
                    prop_assert_eq!(highest, None);
                    prop_assert!(!listed.iter().any(|e| e.version > installed && e.valid));
                }
                other => prop_assert!(false, "{:?} with a ledger that answered", other),
            }
        }

        /// Without an entry in the ledger nothing is ever "up to date".
        #[test]
        fn without_the_ledger_nothing_is_up_to_date(
            installed in proptest::option::of(0_u32..12),
            folder in proptest::collection::vec(any_stored(), 0..8),
            state in 0_u8..3,
        ) {
            let ledger = [Ledger::Off, Ledger::NotAsked, Ledger::NoEntry][usize::from(state)];
            let found = choose(installed, ledger, &folder);
            let said_newest = matches!(
                found,
                Availability::UpToDate | Availability::NewerWithoutFile { .. }
            );
            prop_assert!(!said_newest);
        }
    }
}
