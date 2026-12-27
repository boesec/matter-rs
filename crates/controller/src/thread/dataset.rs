//! The reader of Thread operational datasets.
//!
//! A dataset is what a Thread network hands to whoever may join it: a sequence of `MeshCoP`
//! TLVs (Thread Specification, "`MeshCoP` TLVs"; the types are listed in `OpenThread`'s
//! `src/core/meshcop/meshcop_tlvs.hpp`, <https://github.com/openthread/openthread>), as
//! `ot-ctl dataset active -x` and the apps of border routers print it in hexadecimal. It
//! contains the network key, so the whole dataset is a secret: [`Dataset`] keeps the octets
//! in a [`Secret`], its `Debug` output shows none of them, and [`DatasetInfo`], which is
//! what may be shown, has only the fields every beacon and every border router announce
//! anyway, and of the two keys only whether they are there.
//!
//! The reader is tolerant where a dataset says more than it understands and strict where
//! the framing is broken:
//!
//! - a TLV of a type it does not know is skipped;
//! - a TLV of a known type with a length that type does not have is not read, and the field
//!   stays unknown: no value is made up for it;
//! - of two TLVs of one type the first counts;
//! - a TLV that claims more octets than are left, an empty dataset and one longer than
//!   [`MAX_DATASET_LEN`] are errors, as is text that is not hexadecimal.
//!
//! No error names an octet of the input, and nothing here panics on any input: a fuzz
//! target feeds [`fuzz_dataset`] arbitrary bytes.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use matter_rs_engine::Secret;

/// The longest dataset, in octets: what one Matter command carries and what a Thread
/// network accepts.
pub const MAX_DATASET_LEN: usize = 254;

/// The longest hexadecimal text that is read as a dataset, in bytes, white space included.
pub const MAX_DATASET_TEXT_LEN: usize = 4 * MAX_DATASET_LEN;

const TLV_CHANNEL: u8 = 0;
const TLV_PAN_ID: u8 = 1;
const TLV_EXTENDED_PAN_ID: u8 = 2;
const TLV_NETWORK_NAME: u8 = 3;
const TLV_PSKC: u8 = 4;
const TLV_NETWORK_KEY: u8 = 5;
const TLV_MESH_LOCAL_PREFIX: u8 = 7;
const TLV_ACTIVE_TIMESTAMP: u8 = 14;
const TLV_DELAY_TIMER: u8 = 52;
const TLV_PENDING_TIMESTAMP: u8 = 51;

/// The length octet that says that the length follows in two octets.
const EXTENDED_LENGTH: u8 = 0xff;

/// The longest network name, in bytes.
const MAX_NETWORK_NAME_LEN: usize = 16;

/// Why something is no dataset. No variant carries any of the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DatasetError {
    /// There is nothing.
    #[error("the dataset is empty")]
    Empty,
    /// It is longer than a dataset can be.
    #[error("the dataset is longer than 254 octets")]
    TooLong,
    /// The text has a character that is no hexadecimal digit, or an odd number of digits.
    #[error("the dataset is not hexadecimal text: pairs of the digits 0-9 and a-f")]
    NotHex,
    /// A TLV claims more octets than the dataset has.
    #[error("the dataset is cut short or damaged: its last part ends before its length says")]
    Truncated,
}

/// The radio channel of a network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Channel {
    /// The channel page; 0 is the 2.4 GHz band.
    pub page: u8,
    /// The channel number.
    pub number: u16,
}

/// What a dataset says about its network that is no secret.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DatasetInfo {
    /// The name of the network; `None` when the dataset has none or it is no UTF-8 text of
    /// at most 16 bytes.
    pub network_name: Option<String>,
    /// The channel.
    pub channel: Option<Channel>,
    /// The PAN id.
    pub pan_id: Option<u16>,
    /// The extended PAN id: what a device and a border router name the network by.
    pub extended_pan_id: Option<[u8; 8]>,
    /// The first 64 bits of the mesh-local prefix.
    pub mesh_local_prefix: Option<[u8; 8]>,
    /// The seconds of the active timestamp: which of two datasets of one network is newer.
    pub active_timestamp: Option<u64>,
    /// Whether the dataset holds a network key. The key itself is never given out.
    pub has_network_key: bool,
    /// Whether the dataset holds a `PSKc`. It is never given out.
    pub has_pskc: bool,
    /// Whether this is a pending dataset: it has a pending timestamp or a delay timer, and
    /// is what a network changes to, not what it uses.
    pub pending: bool,
}

/// A Thread operational dataset. The octets are a secret; see the [module](self).
#[derive(Clone, PartialEq, Eq)]
pub struct Dataset {
    tlvs: Secret<Vec<u8>>,
    info: DatasetInfo,
}

impl fmt::Debug for Dataset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Dataset([REDACTED])")
    }
}

impl Dataset {
    /// Reads a dataset from its octets.
    ///
    /// # Errors
    ///
    /// [`DatasetError`] for octets that are no sequence of TLVs of a dataset's length.
    pub fn from_tlvs(tlvs: &[u8]) -> Result<Self, DatasetError> {
        let info = read(tlvs)?;
        Ok(Self {
            tlvs: Secret::new(tlvs.to_vec()),
            info,
        })
    }

    /// Reads a dataset from hexadecimal text, as border routers print it. White space
    /// anywhere, a leading `0x` and both cases of the digits are accepted.
    ///
    /// # Errors
    ///
    /// [`DatasetError::NotHex`] for other text, and what [`Dataset::from_tlvs`] says about
    /// the octets.
    pub fn from_hex(text: &str) -> Result<Self, DatasetError> {
        if text.len() > MAX_DATASET_TEXT_LEN {
            return Err(DatasetError::TooLong);
        }
        let text = text.trim();
        let text = text
            .strip_prefix("0x")
            .or_else(|| text.strip_prefix("0X"))
            .unwrap_or(text);
        let mut tlvs = Vec::with_capacity(text.len() / 2);
        let mut high = None;
        for character in text.chars() {
            if character.is_whitespace() {
                continue;
            }
            let digit = character.to_digit(16).ok_or(DatasetError::NotHex)?;
            // A hexadecimal digit is below 16.
            let digit = u8::try_from(digit).map_err(|_| DatasetError::NotHex)?;
            match high.take() {
                None => high = Some(digit),
                Some(high) => tlvs.push(high << 4 | digit),
            }
        }
        if high.is_some() {
            return Err(DatasetError::NotHex);
        }
        Self::from_tlvs(&tlvs)
    }

    /// What may be shown of the dataset.
    #[must_use]
    pub const fn info(&self) -> &DatasetInfo {
        &self.info
    }

    /// The octets of the dataset, network key included. For the engine and the storage
    /// only: they must not be formatted, logged or answered.
    #[must_use]
    pub fn expose_tlvs(&self) -> &[u8] {
        self.tlvs.expose()
    }
}

/// The octets of a TLV of exactly `N` octets; `None` for another length.
fn exact<const N: usize>(value: &[u8]) -> Option<[u8; N]> {
    value.try_into().ok()
}

fn read(tlvs: &[u8]) -> Result<DatasetInfo, DatasetError> {
    if tlvs.is_empty() {
        return Err(DatasetError::Empty);
    }
    if tlvs.len() > MAX_DATASET_LEN {
        return Err(DatasetError::TooLong);
    }
    let mut info = DatasetInfo::default();
    let mut rest = tlvs;
    while let Some((&kind, after)) = rest.split_first() {
        let (&short, after) = after.split_first().ok_or(DatasetError::Truncated)?;
        let (length, after) = if short == EXTENDED_LENGTH {
            let (length, after) = after.split_at_checked(2).ok_or(DatasetError::Truncated)?;
            (usize::from(length[0]) << 8 | usize::from(length[1]), after)
        } else {
            (usize::from(short), after)
        };
        let (value, after) = after
            .split_at_checked(length)
            .ok_or(DatasetError::Truncated)?;
        rest = after;
        match kind {
            TLV_CHANNEL if info.channel.is_none() => {
                info.channel = exact::<3>(value).map(|[page, high, low]| Channel {
                    page,
                    number: u16::from_be_bytes([high, low]),
                });
            }
            TLV_PAN_ID if info.pan_id.is_none() => {
                info.pan_id = exact::<2>(value).map(u16::from_be_bytes);
            }
            TLV_EXTENDED_PAN_ID if info.extended_pan_id.is_none() => {
                info.extended_pan_id = exact::<8>(value);
            }
            TLV_NETWORK_NAME if info.network_name.is_none() => {
                info.network_name = core::str::from_utf8(value)
                    .ok()
                    .filter(|name| name.len() <= MAX_NETWORK_NAME_LEN)
                    .map(String::from);
            }
            TLV_MESH_LOCAL_PREFIX if info.mesh_local_prefix.is_none() => {
                info.mesh_local_prefix = exact::<8>(value);
            }
            TLV_ACTIVE_TIMESTAMP if info.active_timestamp.is_none() => {
                // 48 bits of seconds, 15 of ticks and one flag.
                info.active_timestamp =
                    exact::<8>(value).map(|octets| u64::from_be_bytes(octets) >> 16);
            }
            TLV_NETWORK_KEY => info.has_network_key |= value.len() == 16,
            TLV_PSKC => info.has_pskc |= value.len() == 16,
            TLV_PENDING_TIMESTAMP | TLV_DELAY_TIMER => info.pending = true,
            _ => {}
        }
    }
    Ok(info)
}

/// What a fuzz target does with arbitrary bytes: reads them as octets and as text. Either
/// is a dataset or an error; a dataset shows nothing of itself and is read the same again.
#[doc(hidden)]
pub fn fuzz_dataset(data: &[u8]) {
    if let Ok(dataset) = Dataset::from_tlvs(data) {
        assert_eq!(dataset.expose_tlvs(), data);
        assert_eq!(alloc::format!("{dataset:?}"), "Dataset([REDACTED])");
        assert_eq!(Dataset::from_tlvs(dataset.expose_tlvs()), Ok(dataset));
    }
    if let Ok(text) = core::str::from_utf8(data)
        && let Ok(dataset) = Dataset::from_hex(text)
    {
        assert_eq!(Dataset::from_tlvs(dataset.expose_tlvs()), Ok(dataset));
    }
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::string::String;
    use alloc::vec;
    use alloc::vec::Vec;

    use proptest::prelude::*;

    use super::{Channel, Dataset, DatasetError, MAX_DATASET_LEN, fuzz_dataset};

    /// The dataset of the chip-tool guide of the Matter SDK
    /// (<https://github.com/project-chip/connectedhomeip/blob/master/docs/development_controllers/chip-tool/chip_tool_guide.md>,
    /// "Commissioning into a Thread network over Bluetooth LE"). A public example.
    pub(crate) const SDK_GUIDE: &str = "0e080000000000010000000300001335060004001fffe002084fe76e9a8b5edaf50708fde46f999f0698e20510d47f5027a414ffeebaefa92285cc84fa030f4f70656e5468726561642d653439630102e49c0410b92f8c7fbb4f9f3e08492ee3915fbd2f0c0402a0fff8";
    /// The network key of [`SDK_GUIDE`], as its hexadecimal digits: what no output may have.
    pub(crate) const SDK_GUIDE_KEY: &str = "d47f5027a414ffeebaefa92285cc84fa";
    const SDK_GUIDE_PSKC: &str = "b92f8c7fbb4f9f3e08492ee3915fbd2f";

    /// An active dataset of `OpenThread`'s command line reference
    /// (<https://github.com/openthread/openthread/blob/main/src/cli/README_DATASET.md>,
    /// "active"): it has a TLV this reader does not know (type 74).
    const OPENTHREAD_ACTIVE: &str = "0e08000000000001000000030000164a0300001735060004001fffe00208b182e6a17996cecc0708fd3f363fa8f1b0bc0510ebb6f6a447c96e1542176df3a834ac0e030f4f70656e5468726561642d3663393901026c99041096e9cdfe1eb1363a3676e2b94df0271b0c0402a0f7f8";

    /// A pending dataset of the same reference ("pending").
    const OPENTHREAD_PENDING: &str = "0e0800000000000100003308000000000002000034040000b512000300001a35060004001fffe00208a74182f4d3f4de410708fd46c1b9e15955740510ed916e454d96fd00184f10a6f5c9e1d3030f4f70656e5468726561642d626666380102bff80410264f78414adc683191863d968f72d1b70c0402a0f7f8";

    #[test]
    fn the_dataset_of_the_sdk_guide_is_read() {
        let dataset = Dataset::from_hex(SDK_GUIDE).expect("a dataset");
        let info = dataset.info();
        assert_eq!(info.network_name.as_deref(), Some("OpenThread-e49c"));
        assert_eq!(
            info.channel,
            Some(Channel {
                page: 0,
                number: 19
            })
        );
        assert_eq!(info.pan_id, Some(0xe49c));
        assert_eq!(
            info.extended_pan_id,
            Some([0x4f, 0xe7, 0x6e, 0x9a, 0x8b, 0x5e, 0xda, 0xf5])
        );
        assert_eq!(
            info.mesh_local_prefix,
            Some([0xfd, 0xe4, 0x6f, 0x99, 0x9f, 0x06, 0x98, 0xe2])
        );
        assert_eq!(info.active_timestamp, Some(1));
        assert!(info.has_network_key && info.has_pskc && !info.pending);
        assert_eq!(dataset.expose_tlvs().len(), SDK_GUIDE.len() / 2);
    }

    #[test]
    fn a_tlv_the_reader_does_not_know_is_skipped() {
        let dataset = Dataset::from_hex(OPENTHREAD_ACTIVE).expect("a dataset");
        let info = dataset.info();
        assert_eq!(info.network_name.as_deref(), Some("OpenThread-6c99"));
        assert_eq!(info.channel.map(|channel| channel.number), Some(22));
        assert_eq!(info.pan_id, Some(0x6c99));
        assert!(info.has_network_key && !info.pending);
    }

    #[test]
    fn a_pending_dataset_is_told_apart() {
        let info = Dataset::from_hex(OPENTHREAD_PENDING)
            .expect("a dataset")
            .info()
            .clone();
        assert!(info.pending);
        assert_eq!(info.network_name.as_deref(), Some("OpenThread-bff8"));
        assert_eq!(info.channel.map(|channel| channel.number), Some(26));
    }

    #[test]
    fn nothing_of_a_dataset_is_shown() {
        let dataset = Dataset::from_hex(SDK_GUIDE).expect("a dataset");
        let shown = format!("{dataset:?} {:?}", dataset.info()).to_lowercase();
        let digits: String = shown.chars().filter(char::is_ascii_hexdigit).collect();
        for secret in [SDK_GUIDE_KEY, SDK_GUIDE_PSKC] {
            assert!(!shown.contains(secret) && !digits.contains(secret));
        }
        // Neither as the numbers a derived `Debug` of octets would print.
        assert!(!shown.contains("212, 127, 80") && !shown.contains("185, 47, 140"));
        assert!(format!("{dataset:?}").contains("REDACTED"));
    }

    #[test]
    fn the_text_may_have_space_a_prefix_and_capitals() {
        let plain = Dataset::from_hex(SDK_GUIDE).expect("a dataset");
        let (first, second) = SDK_GUIDE.split_at(31);
        let spread = format!("  0x{}\n {}\r\n", first.to_uppercase(), second);
        assert_eq!(Dataset::from_hex(&spread), Ok(plain));
    }

    #[test]
    fn what_is_no_dataset_is_refused_without_its_content() {
        let cases = [
            ("", DatasetError::Empty),
            ("   \n", DatasetError::Empty),
            ("0x", DatasetError::Empty),
            ("0e08zz", DatasetError::NotHex),
            ("0e0", DatasetError::NotHex),
            ("hunter2", DatasetError::NotHex),
            // A length without its value, a type without a length, an extended length
            // that is cut.
            ("0e08000000", DatasetError::Truncated),
            ("0e", DatasetError::Truncated),
            ("0eff00", DatasetError::Truncated),
            ("0eff0002aa", DatasetError::Truncated),
        ];
        for (text, expected) in cases {
            let error = Dataset::from_hex(text).expect_err(text);
            assert_eq!(error, expected, "{text}");
            let said = error.to_string();
            assert!(!said.contains("hunter2") && !said.contains("0e08"));
        }
        let long = "00".repeat(MAX_DATASET_LEN + 1);
        assert_eq!(Dataset::from_hex(&long), Err(DatasetError::TooLong));
        assert_eq!(
            Dataset::from_hex(&"0".repeat(5000)),
            Err(DatasetError::TooLong)
        );
        assert_eq!(
            Dataset::from_tlvs(&[0u8; MAX_DATASET_LEN + 1]),
            Err(DatasetError::TooLong)
        );
        assert_eq!(Dataset::from_tlvs(&[]), Err(DatasetError::Empty));
    }

    #[test]
    fn a_field_of_another_length_stays_unknown() {
        // A channel of two octets, a PAN id of one, an extended PAN id of seven, a name
        // that is no UTF-8, a key of fifteen octets.
        let mut tlvs = vec![0, 2, 0, 11, 1, 1, 0x12, 2, 7, 1, 2, 3, 4, 5, 6, 7];
        tlvs.extend([3, 2, 0xff, 0xfe]);
        tlvs.extend([5, 15]);
        tlvs.extend([0x5a; 15]);
        let info = Dataset::from_tlvs(&tlvs).expect("a dataset").info().clone();
        assert_eq!(info, super::DatasetInfo::default());
    }

    #[test]
    fn the_first_of_two_fields_counts_and_an_extended_length_is_read() {
        // The PAN id twice, then a name with a length in two octets.
        let mut tlvs = vec![1, 2, 0x12, 0x34, 1, 2, 0xab, 0xcd, 3, 0xff, 0, 4];
        tlvs.extend(*b"home");
        let info = Dataset::from_tlvs(&tlvs).expect("a dataset").info().clone();
        assert_eq!(info.pan_id, Some(0x1234));
        assert_eq!(info.network_name.as_deref(), Some("home"));
    }

    /// TLVs of any type with a value of any length that fits.
    fn any_tlvs() -> impl Strategy<Value = Vec<u8>> {
        proptest::collection::vec(
            (any::<u8>(), proptest::collection::vec(any::<u8>(), 0..20)),
            1..10,
        )
        .prop_map(|tlvs| {
            let mut octets = Vec::new();
            for (kind, value) in tlvs {
                octets.push(kind);
                octets.push(u8::try_from(value.len()).expect("a short value"));
                octets.extend(value);
            }
            octets
        })
    }

    proptest! {
        #[test]
        fn any_bytes_are_a_dataset_or_an_error(data in proptest::collection::vec(any::<u8>(), 0..300)) {
            fuzz_dataset(&data);
        }

        #[test]
        fn any_text_is_a_dataset_or_an_error(text in "\\PC{0,80}") {
            fuzz_dataset(text.as_bytes());
        }

        #[test]
        fn well_formed_tlvs_are_always_a_dataset(tlvs in any_tlvs()) {
            let dataset = Dataset::from_tlvs(&tlvs).expect("framed TLVs");
            prop_assert_eq!(dataset.expose_tlvs(), &tlvs[..]);
            // As text it is the same dataset.
            let text: String = tlvs.iter().map(|octet| format!("{octet:02x}")).collect();
            prop_assert_eq!(Dataset::from_hex(&text), Ok(dataset));
        }

        #[test]
        fn a_dataset_cut_in_its_first_tlv_is_refused(value in proptest::collection::vec(any::<u8>(), 1..20), cut in 1usize..20) {
            let mut tlvs = vec![2, u8::try_from(value.len()).expect("short")];
            tlvs.extend(&value);
            let cut = cut.min(tlvs.len() - 1);
            prop_assert_eq!(Dataset::from_tlvs(&tlvs[..cut]), Err(DatasetError::Truncated));
        }
    }
}
