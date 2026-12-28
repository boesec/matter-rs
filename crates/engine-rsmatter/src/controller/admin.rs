//! Sharing a node with other administrators: opening and closing a commissioning window on
//! it, listing the fabrics it is on, and taking another administrator's fabric off it.
//!
//! **The window** is the enhanced one of the Matter Core Specification ("Administrator
//! Commissioning Cluster", `OpenCommissioningWindow`): the device is given a verifier, never
//! the passcode. Everything secret about it is drawn and computed here, from rs-matter's
//! random number generator and its SPAKE2+ code: a passcode, a discriminator and a salt for
//! every window, and the verifier of the passcode. The passcode leaves this module only inside
//! the two pairing codes of the [`OpenedWindow`]; nothing of it is kept or logged.
//!
//! **The fabrics** are read without fabric filtering. A filtered read, which is what every
//! other read of the controller is, answers with the entry of the asking fabric alone.
//!
//! What a device answers is taken as it comes: an entry of the list gives what it has, and an
//! entry without a usable fabric index is left out, since nothing could be done with it.

use std::time::Duration;

use matter_rs_engine::{
    AttributeId, AttributeOutcome, AttributePath, ClusterId, CommandId, CommandPath,
    ConcreteAttributePath, ControllerFabricInfo, EndpointId, Error, FabricIndex, InvokeResult,
    MAX_FABRIC_LABEL_LEN, MAX_WINDOW_TIMEOUT, MIN_WINDOW_TIMEOUT, NodeFabric, NodeId, OpenedWindow,
    PeerStatus, Secret, Value, VendorId, is_valid_passcode,
};
use rand::Rng as _;
use rs_matter::BasicCommData;
use rs_matter::crypto::Crypto;
use rs_matter::pairing::DiscoveryCapabilities;
use rs_matter::pairing::Spake2pVerifierStr;
use rs_matter::pairing::qr::{CommFlowType, QrPayload, no_optional_data};
use rs_matter::sc::pase::spake2p::Spake2P;
use rs_matter::sc::pase::{Spake2pVerifierPassword, Spake2pVerifierPasswordRef};

use super::interact::Link;

const ROOT_ENDPOINT: EndpointId = EndpointId::new(0);
const ADMINISTRATOR_COMMISSIONING: ClusterId = ClusterId::new(0x003C);
const OPEN_COMMISSIONING_WINDOW: CommandId = CommandId::new(0x00);
const REVOKE_COMMISSIONING: CommandId = CommandId::new(0x02);
/// The cluster status of Administrator Commissioning for a device that has a window open or
/// is being commissioned.
const STATUS_BUSY: u8 = 0x02;
/// The cluster status of Administrator Commissioning for a device without a window.
const STATUS_WINDOW_NOT_OPEN: u8 = 0x04;

const OPERATIONAL_CREDENTIALS: ClusterId = ClusterId::new(0x003E);
const FABRICS: AttributeId = AttributeId::new(0x0001);
const CURRENT_FABRIC_INDEX: AttributeId = AttributeId::new(0x0005);
const UPDATE_FABRIC_LABEL: CommandId = CommandId::new(0x09);
const REMOVE_FABRIC: CommandId = CommandId::new(0x0A);
/// `NodeOperationalCertStatusEnum`: the command was carried out.
pub(super) const NOC_OK: u64 = 0;
/// `NodeOperationalCertStatusEnum`: another fabric of the device has the label.
const NOC_LABEL_CONFLICT: u64 = 10;
/// `NodeOperationalCertStatusEnum`: the device has no fabric with the index.
const NOC_INVALID_FABRIC_INDEX: u64 = 11;

/// The fields of a fabric descriptor in the `Fabrics` list.
const FIELD_ROOT_PUBLIC_KEY: u64 = 1;
const FIELD_VENDOR_ID: u64 = 2;
const FIELD_FABRIC_ID: u64 = 3;
const FIELD_NODE_ID: u64 = 4;
const FIELD_LABEL: u64 = 5;
const FIELD_FABRIC_INDEX: u64 = 0xFE;

/// The largest fabric index a device hands out.
const MAX_FABRIC_INDEX: u64 = 254;

/// How long the device may take between the timed request and the command. Both commands of
/// Administrator Commissioning must be timed.
const TIMED: Duration = Duration::from_secs(10);

/// The PBKDF2 iteration count of a window's verifier: the minimum of the specification, as the
/// commissioning window opener of the Matter SDK uses it. The passcode protects a window of
/// minutes against guesses over the network, where the device counts the attempts; the count
/// only matters to someone who reads the verifier out of the device.
const ITERATIONS: u32 = 1000;

/// The salt of a window's verifier, in bytes: the most the specification allows.
const SALT_LEN: usize = 32;

/// The largest value 27 bits hold: the width of a passcode in a pairing code.
const PASSCODE_MASK: u32 = (1 << 27) - 1;

fn rs_error(error: impl Into<rs_matter::error::Error>) -> Error {
    Error::Engine(format!("rs-matter: {:?}", error.into().code()))
}

/// What is drawn and computed for one window. The passcode is in `commissioning` only.
struct WindowSetup {
    commissioning: BasicCommData,
    salt: [u8; SALT_LEN],
    verifier: Spake2pVerifierStr,
}

impl WindowSetup {
    /// Draws a passcode, a discriminator and a salt, and computes the verifier of the
    /// passcode.
    fn draw<C: Crypto>(crypto: &C) -> Result<Self, Error> {
        let mut rand = crypto.rand().map_err(rs_error)?;
        // Every valid passcode is as likely as any other: a draw that is none is repeated.
        let passcode = loop {
            let candidate = rand.next_u32() & PASSCODE_MASK;
            if is_valid_passcode(candidate) {
                break candidate;
            }
        };
        let discriminator = u16::try_from(rand.next_u32() & 0x0FFF).unwrap_or(0);
        let mut salt = [0_u8; SALT_LEN];
        rand.fill_bytes(&mut salt);
        let password = passcode.to_le_bytes();
        let mut verifier = Spake2pVerifierStr::new();
        Spake2P::compute_verifier(
            crypto,
            Spake2pVerifierPasswordRef::new(&password),
            ITERATIONS,
            &salt,
            &mut verifier,
        )
        .map_err(rs_error)?;
        #[cfg(test)]
        drawn::remember(passcode, verifier.access());
        Ok(Self {
            commissioning: BasicCommData {
                password: Spake2pVerifierPassword::new_from_ref(Spake2pVerifierPasswordRef::new(
                    &password,
                )),
                discriminator,
            },
            salt,
            verifier,
        })
    }

    /// The pairing codes of the window: the manual code without vendor and product id, and
    /// the QR text for the standard flow over IP with both ids unspecified, as a window that
    /// an administrator opened has them.
    fn codes(&self, timeout: Duration) -> Result<OpenedWindow, Error> {
        let manual_code = self.commissioning.compute_pairing_code();
        let payload = QrPayload::new(
            DiscoveryCapabilities::IP,
            CommFlowType::Standard,
            self.commissioning.clone(),
            0,
            0,
            "",
            no_optional_data,
        );
        let mut buffer = [0_u8; 128];
        let (qr_text, _) = payload.as_str(&mut buffer).map_err(rs_error)?;
        Ok(OpenedWindow {
            manual_code: Secret::new(manual_code.as_str().to_owned()),
            qr_text: Secret::new(qr_text.to_owned()),
            discriminator: self.commissioning.discriminator,
            timeout,
        })
    }

    /// The fields of `OpenCommissioningWindow`.
    fn fields(&self, timeout: Duration) -> Value {
        Value::Struct(vec![
            (
                0,
                Value::U16(u16::try_from(timeout.as_secs()).unwrap_or(u16::MAX)),
            ),
            (1, Value::Octets(self.verifier.access().to_vec())),
            (2, Value::U16(self.commissioning.discriminator)),
            (3, Value::U32(ITERATIONS)),
            (4, Value::Octets(self.salt.to_vec())),
        ])
    }
}

/// What the windows of this process were opened with, for the tests that look for it in the
/// log. It exists in test builds only: the engine keeps nothing of a window.
#[cfg(test)]
pub(crate) mod drawn {
    use std::sync::{Mutex, PoisonError};

    static DRAWN: Mutex<Vec<(u32, Vec<u8>)>> = Mutex::new(Vec::new());

    pub(super) fn remember(passcode: u32, verifier: &[u8]) {
        DRAWN
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((passcode, verifier.to_vec()));
    }

    /// The passcode and the verifier of every window drawn so far.
    pub(crate) fn all() -> Vec<(u32, Vec<u8>)> {
        DRAWN.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// Checks the time a window is asked for and cuts it to whole seconds.
pub(crate) fn window_timeout(timeout: Duration) -> Result<Duration, Error> {
    if (MIN_WINDOW_TIMEOUT..=MAX_WINDOW_TIMEOUT).contains(&timeout) {
        Ok(Duration::from_secs(timeout.as_secs()))
    } else {
        Err(Error::InvalidRequest {
            reason: format!(
                "a commissioning window is opened for {} to {} seconds",
                MIN_WINDOW_TIMEOUT.as_secs(),
                MAX_WINDOW_TIMEOUT.as_secs()
            ),
        })
    }
}

/// What the answer to a command of Administrator Commissioning means; `busy` and `no_window`
/// are the errors for the two cluster statuses that have a meaning of their own.
fn window_answer(node: NodeId, answer: &InvokeResult) -> Result<(), Error> {
    match answer {
        InvokeResult::Status(status) if status.is_success() => Ok(()),
        InvokeResult::Status(PeerStatus {
            cluster_code: Some(STATUS_BUSY),
            ..
        }) => Err(Error::WindowAlreadyOpen(node)),
        InvokeResult::Status(PeerStatus {
            cluster_code: Some(STATUS_WINDOW_NOT_OPEN),
            ..
        }) => Err(Error::NoWindowOpen(node)),
        InvokeResult::Status(status) => Err(Error::InteractionRefused {
            node,
            status: *status,
        }),
        // Neither command has a response command.
        InvokeResult::Response { command, .. } => Err(Error::Engine(format!(
            "node {node} answered with the unexpected command {command}"
        ))),
    }
}

/// Opens an enhanced commissioning window on `node` for `timeout`, which the caller has
/// checked with [`window_timeout`].
pub(crate) async fn open_window<C: Crypto>(
    link: Link<'_, C>,
    node: NodeId,
    timeout: Duration,
) -> Result<OpenedWindow, Error> {
    let setup = WindowSetup::draw(link.crypto)?;
    // Rendered before anything is sent: a window nobody has the codes of is of no use.
    let opened = setup.codes(timeout)?;
    let answer = link
        .invoke(
            node,
            CommandPath::new(
                ROOT_ENDPOINT,
                ADMINISTRATOR_COMMISSIONING,
                OPEN_COMMISSIONING_WINDOW,
            ),
            &setup.fields(timeout),
            Some(TIMED),
        )
        .await?;
    window_answer(node, &answer)?;
    log::info!(
        "commissioning window opened on node {node} for {} s",
        timeout.as_secs()
    );
    Ok(opened)
}

/// Closes the commissioning window that is open on `node`.
pub(crate) async fn close_window<C: Crypto>(link: Link<'_, C>, node: NodeId) -> Result<(), Error> {
    let answer = link
        .invoke(
            node,
            CommandPath::new(
                ROOT_ENDPOINT,
                ADMINISTRATOR_COMMISSIONING,
                REVOKE_COMMISSIONING,
            ),
            &Value::Null,
            Some(TIMED),
        )
        .await?;
    window_answer(node, &answer)?;
    log::info!("commissioning window closed on node {node}");
    Ok(())
}

/// An unsigned integer of any width, as a device encodes a number in as few octets as hold
/// it.
fn unsigned(value: &Value) -> Option<u64> {
    match value {
        Value::U8(number) => Some(u64::from(*number)),
        Value::U16(number) => Some(u64::from(*number)),
        Value::U32(number) => Some(u64::from(*number)),
        Value::U64(number) => Some(*number),
        _ => None,
    }
}

/// A fabric index a device can have: `None` for anything else.
pub(super) fn fabric_index(value: &Value) -> Option<FabricIndex> {
    unsigned(value)
        .filter(|index| (1..=MAX_FABRIC_INDEX).contains(index))
        .and_then(|index| u8::try_from(index).ok())
        .map(FabricIndex::new)
}

/// The fabrics a `Fabrics` attribute lists, or `None` when the value is no list.
///
/// `current` is the device's `CurrentFabricIndex` for the controller, when the device gave
/// one; `own` is the controller's fabric. An entry is the controller's when it has that index,
/// or the fabric id and the root key of the controller's fabric. An entry that is no
/// structure or has no usable fabric index is left out; a field of the wrong kind or out of
/// its range is as good as absent.
pub(crate) fn fabrics_from(
    list: &Value,
    current: Option<FabricIndex>,
    own: &ControllerFabricInfo,
) -> Option<Vec<NodeFabric>> {
    let Value::List(entries) = list else {
        return None;
    };
    let mut fabrics: Vec<NodeFabric> = Vec::new();
    for entry in entries {
        let Value::Struct(fields) = entry else {
            continue;
        };
        let field = |tag: u64| {
            fields
                .iter()
                .find(|(candidate, _)| *candidate == tag)
                .map(|(_, value)| value)
        };
        let Some(index) = field(FIELD_FABRIC_INDEX).and_then(fabric_index) else {
            continue;
        };
        // A device lists a fabric once; of two entries with one index the first counts.
        if fabrics.iter().any(|fabric| fabric.index == index) {
            continue;
        }
        let fabric_id = field(FIELD_FABRIC_ID).and_then(unsigned);
        let root_public_key = field(FIELD_ROOT_PUBLIC_KEY).and_then(|value| match value {
            Value::Octets(key) if key.len() == own.root_public_key.len() => Some(key.clone()),
            _ => None,
        });
        let same_fabric = fabric_id == Some(own.fabric_id)
            && root_public_key.as_ref() == Some(&own.root_public_key);
        fabrics.push(NodeFabric {
            index,
            vendor_id: field(FIELD_VENDOR_ID)
                .and_then(unsigned)
                .and_then(|id| u16::try_from(id).ok())
                .map(VendorId::new),
            fabric_id,
            node_id: field(FIELD_NODE_ID).and_then(unsigned).map(NodeId::new),
            label: field(FIELD_LABEL).and_then(|value| match value {
                Value::Utf8(label) if label.len() <= MAX_FABRIC_LABEL_LEN => Some(label.clone()),
                _ => None,
            }),
            root_public_key,
            ours: current == Some(index) || same_fabric,
        });
    }
    Some(fabrics)
}

/// The value the device reported for `path`, or the error for what it reported instead.
fn reported(
    node: NodeId,
    reports: &[matter_rs_engine::AttributeReport],
    path: ConcreteAttributePath,
) -> Result<Option<&Value>, Error> {
    match reports
        .iter()
        .find(|report| report.path == path)
        .map(|report| &report.outcome)
    {
        Some(AttributeOutcome::Value { value, .. }) => Ok(Some(value)),
        Some(AttributeOutcome::Status(status)) => Err(Error::InteractionRefused {
            node,
            status: *status,
        }),
        None => Ok(None),
    }
}

fn fabrics_path() -> ConcreteAttributePath {
    ConcreteAttributePath::new(ROOT_ENDPOINT, OPERATIONAL_CREDENTIALS, FABRICS)
}

fn current_index_path() -> ConcreteAttributePath {
    ConcreteAttributePath::new(ROOT_ENDPOINT, OPERATIONAL_CREDENTIALS, CURRENT_FABRIC_INDEX)
}

/// Reads the fabrics `node` is on.
pub(crate) async fn fabrics<C: Crypto>(
    link: Link<'_, C>,
    node: NodeId,
    own: &ControllerFabricInfo,
) -> Result<Vec<NodeFabric>, Error> {
    let reports = link
        .read_unfiltered(
            node,
            &[
                AttributePath::from(fabrics_path()),
                AttributePath::from(current_index_path()),
            ],
        )
        .await?;
    let list = reported(node, &reports, fabrics_path())?.ok_or_else(|| {
        Error::Engine(format!(
            "node {node} did not answer for its list of fabrics"
        ))
    })?;
    // A device that does not say its index for us may still list our fabric with our key.
    let current = reported(node, &reports, current_index_path())
        .ok()
        .flatten()
        .and_then(fabric_index);
    let fabrics = fabrics_from(list, current, own)
        .ok_or_else(|| Error::Engine(format!("node {node} reported no list of fabrics")))?;
    if !fabrics.iter().any(|fabric| fabric.ours) {
        return Err(Error::Engine(format!(
            "node {node} did not say which of its fabrics is the controller's"
        )));
    }
    Ok(fabrics)
}

/// Takes the fabric with the index `fabric` off `node`, unless it is the controller's own.
pub(crate) async fn remove_fabric<C: Crypto>(
    link: Link<'_, C>,
    node: NodeId,
    fabric: FabricIndex,
) -> Result<(), Error> {
    // Asked right before the removal, and not taken from an earlier list: the index of the
    // controller's fabric is what must not be removed here.
    let reports = link
        .read(node, &[AttributePath::from(current_index_path())])
        .await?;
    let own = reported(node, &reports, current_index_path())?
        .and_then(fabric_index)
        .ok_or_else(|| {
            Error::Engine(format!(
                "node {node} did not say which of its fabrics is the controller's"
            ))
        })?;
    if own == fabric {
        return Err(Error::OwnFabric(node));
    }
    let answer = link
        .invoke(
            node,
            CommandPath::new(ROOT_ENDPOINT, OPERATIONAL_CREDENTIALS, REMOVE_FABRIC),
            &Value::Struct(vec![(0, Value::U8(fabric.raw()))]),
            None,
        )
        .await?;
    match answer {
        InvokeResult::Response { fields, .. } => match noc_status(&fields) {
            Some(NOC_OK) => {
                log::info!("fabric {fabric} removed from node {node}");
                Ok(())
            }
            Some(NOC_INVALID_FABRIC_INDEX) => Err(Error::UnknownFabric(fabric)),
            Some(other) => Err(Error::Engine(format!(
                "node {node} did not remove the fabric: status {other}"
            ))),
            None => Err(Error::Engine(format!(
                "node {node} answered the removal without a status"
            ))),
        },
        InvokeResult::Status(status) => Err(Error::InteractionRefused { node, status }),
    }
}

/// The status of a `NOCResponse`, its field 0.
pub(super) fn noc_status(fields: &Value) -> Option<u64> {
    match fields {
        Value::Struct(fields) => fields
            .iter()
            .find(|(tag, _)| *tag == 0)
            .and_then(|(_, value)| unsigned(value)),
        _ => None,
    }
}

/// Checks a fabric label before anything is sent.
pub(crate) fn check_label(label: &str) -> Result<(), Error> {
    if label.len() > MAX_FABRIC_LABEL_LEN {
        return Err(Error::InvalidRequest {
            reason: format!("a fabric label has at most {MAX_FABRIC_LABEL_LEN} bytes"),
        });
    }
    Ok(())
}

/// What the answer to `UpdateFabricLabel` means.
fn label_answer(node: NodeId, answer: &InvokeResult) -> Result<(), Error> {
    match answer {
        InvokeResult::Response { fields, .. } => match noc_status(fields) {
            Some(NOC_OK) => Ok(()),
            Some(NOC_LABEL_CONFLICT) => Err(Error::FabricLabelConflict(node)),
            Some(other) => Err(Error::FabricLabelRefused {
                node,
                status: u8::try_from(other).unwrap_or(u8::MAX),
            }),
            None => Err(Error::Engine(format!(
                "node {node} answered the fabric label without a status"
            ))),
        },
        InvokeResult::Status(status) => Err(Error::InteractionRefused {
            node,
            status: *status,
        }),
    }
}

/// Sets the label `node` keeps for the controller's fabric, which the caller has checked with
/// [`check_label`]. The device takes the fabric from the session, so only the controller's own
/// entry can be named.
pub(crate) async fn update_label<C: Crypto>(
    link: Link<'_, C>,
    node: NodeId,
    label: String,
) -> Result<(), Error> {
    let answer = link
        .invoke(
            node,
            CommandPath::new(ROOT_ENDPOINT, OPERATIONAL_CREDENTIALS, UPDATE_FABRIC_LABEL),
            &Value::Struct(vec![(0, Value::Utf8(label))]),
            None,
        )
        .await?;
    label_answer(node, &answer)?;
    log::info!("fabric label set on node {node}");
    Ok(())
}

/// Feeds arbitrary bytes to the reader of a device's list of fabrics, as the TLV of the
/// `Fabrics` attribute; for the fuzz target. Neither the decoding nor the reader may panic,
/// and what the reader returns keeps its rules: usable indices, each once, and at most the
/// entries the list has.
///
/// # Panics
///
/// When the reader breaks one of its rules.
pub fn fuzz_fabrics_list(data: &[u8]) {
    let Some((&current, tlv)) = data.split_first() else {
        return;
    };
    let Ok(value) = crate::tlv::value_from_tlv(&rs_matter::tlv::TLVElement::new(tlv)) else {
        return;
    };
    let own = ControllerFabricInfo {
        fabric_id: 1,
        compressed_fabric_id: 1,
        root_public_key: vec![4; 65],
        node_id: NodeId::new(1),
        vendor_id: VendorId::new(0xFFF1),
        label: String::new(),
    };
    let current = fabric_index(&Value::U8(current));
    let Some(fabrics) = fabrics_from(&value, current, &own) else {
        assert!(!matches!(value, Value::List(_)));
        return;
    };
    let Value::List(entries) = &value else {
        panic!("fabrics were read from a value that is no list");
    };
    assert!(fabrics.len() <= entries.len());
    for (position, fabric) in fabrics.iter().enumerate() {
        assert!((1..=254).contains(&fabric.index.raw()));
        assert!(
            fabrics[..position]
                .iter()
                .all(|earlier| earlier.index != fabric.index)
        );
        assert!(fabric.label.as_ref().is_none_or(|label| label.len() <= 32));
        if current == Some(fabric.index) {
            assert!(fabric.ours);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use matter_rs_engine::{
        ControllerFabricInfo, Error, FabricIndex, InvokeResult, MAX_WINDOW_TIMEOUT,
        MIN_WINDOW_TIMEOUT, NodeId, PeerStatus, Status, Value, VendorId, is_valid_passcode,
    };
    use rs_matter::crypto::test_only_crypto;
    use rs_matter::pairing::qr::QrPayload;

    use super::{
        ITERATIONS, WindowSetup, fabrics_from, fuzz_fabrics_list, window_answer, window_timeout,
    };

    const NODE: NodeId = NodeId::new(7);

    fn own() -> ControllerFabricInfo {
        ControllerFabricInfo {
            fabric_id: 0xAB,
            compressed_fabric_id: 1,
            root_public_key: vec![4; 65],
            node_id: NodeId::new(1),
            vendor_id: VendorId::new(0xFFF1),
            label: String::from("ours"),
        }
    }

    fn entry(index: u8, vendor: u16, fabric: u64, key: u8) -> Value {
        Value::Struct(vec![
            (1, Value::Octets(vec![key; 65])),
            (2, Value::U16(vendor)),
            (3, Value::U64(fabric)),
            (4, Value::U64(0x11)),
            (5, Value::Utf8(String::from("label"))),
            (0xFE, Value::U8(index)),
        ])
    }

    #[test]
    fn every_window_has_a_valid_passcode_and_codes_that_carry_it() {
        let crypto = test_only_crypto();
        let mut seen = Vec::new();
        for _ in 0..8 {
            let setup = WindowSetup::draw(&crypto).expect("drawn");
            let passcode = u32::from_le_bytes(*setup.commissioning.password.access());
            assert!(is_valid_passcode(passcode));
            assert!(setup.commissioning.discriminator <= 0x0FFF);
            let opened = setup.codes(MIN_WINDOW_TIMEOUT).expect("rendered");
            assert_eq!(opened.discriminator, setup.commissioning.discriminator);
            assert_eq!(opened.timeout, MIN_WINDOW_TIMEOUT);

            // Both codes are what rs-matter's own readers take, and name the window.
            let manual = QrPayload::parse_pairing_code(opened.manual_code.expose())
                .expect("a manual pairing code");
            assert_eq!(manual.passcode(), passcode);
            assert_eq!(
                u16::from(manual.short_discriminator()),
                setup.commissioning.discriminator >> 8
            );
            let mut buffer = [0_u8; 128];
            let qr = QrPayload::parse(opened.qr_text.expose(), &mut buffer).expect("a QR text");
            assert_eq!(qr.passcode(), passcode);
            assert_eq!(qr.discriminator(), setup.commissioning.discriminator);
            assert_eq!((qr.vid(), qr.pid()), (0, 0));

            let Value::Struct(fields) = setup.fields(MIN_WINDOW_TIMEOUT) else {
                panic!("the fields are a structure");
            };
            assert_eq!(fields[0], (0, Value::U16(180)));
            assert!(matches!(&fields[1], (1, Value::Octets(verifier)) if verifier.len() == 97));
            assert_eq!(fields[3], (3, Value::U32(ITERATIONS)));
            assert!(matches!(&fields[4], (4, Value::Octets(salt)) if salt.len() == 32));
            // The device gets the verifier and never the passcode.
            let shown = format!("{fields:?}");
            assert!(!shown.contains(&passcode.to_string()), "{shown}");
            seen.push((passcode, setup.salt));
        }
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(
            seen.len(),
            8,
            "every window has a passcode and a salt of its own"
        );
    }

    #[test]
    fn a_window_is_opened_for_three_to_fifteen_minutes() {
        assert_eq!(window_timeout(MIN_WINDOW_TIMEOUT), Ok(MIN_WINDOW_TIMEOUT));
        assert_eq!(window_timeout(MAX_WINDOW_TIMEOUT), Ok(MAX_WINDOW_TIMEOUT));
        assert_eq!(
            window_timeout(Duration::from_millis(200_900)),
            Ok(Duration::from_secs(200))
        );
        for refused in [
            Duration::ZERO,
            Duration::from_secs(179),
            Duration::from_millis(900_001),
            Duration::from_secs(3600),
        ] {
            assert!(
                matches!(window_timeout(refused), Err(Error::InvalidRequest { .. })),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn answers_of_the_device_have_their_own_errors() {
        let status = |code: u8, cluster_code: Option<u8>| {
            InvokeResult::Status(PeerStatus { code, cluster_code })
        };
        assert_eq!(window_answer(NODE, &status(0, None)), Ok(()));
        assert_eq!(
            window_answer(NODE, &status(1, Some(2))),
            Err(Error::WindowAlreadyOpen(NODE))
        );
        assert_eq!(
            window_answer(NODE, &status(1, Some(4))),
            Err(Error::NoWindowOpen(NODE))
        );
        // A parameter the device does not like, and a status without a cluster code.
        assert_eq!(
            window_answer(NODE, &status(1, Some(3))),
            Err(Error::InteractionRefused {
                node: NODE,
                status: PeerStatus {
                    code: 1,
                    cluster_code: Some(3)
                },
            })
        );
        assert_eq!(
            window_answer(
                NODE,
                &InvokeResult::Status(Status::UnsupportedAccess.into())
            ),
            Err(Error::InteractionRefused {
                node: NODE,
                status: Status::UnsupportedAccess.into(),
            })
        );
    }

    #[test]
    fn fabrics_are_read_with_what_each_entry_has() {
        let list = Value::List(vec![
            entry(1, 0xFFF1, 0xAB, 4),
            entry(3, 0x1349, 0xCD, 9),
            // The widths a device encodes small numbers with.
            Value::Struct(vec![
                (2, Value::U8(7)),
                (3, Value::U8(9)),
                (0xFE, Value::U16(4)),
            ]),
        ]);
        let fabrics =
            fabrics_from(&list, Some(FabricIndex::new(1)), &own()).expect("a list of fabrics");
        assert_eq!(fabrics.len(), 3);
        assert!(fabrics[0].ours);
        assert_eq!(fabrics[0].fabric_id, Some(0xAB));
        assert_eq!(fabrics[0].node_id, Some(NodeId::new(0x11)));
        assert_eq!(fabrics[0].label.as_deref(), Some("label"));
        assert!(!fabrics[1].ours);
        assert_eq!(fabrics[1].index, FabricIndex::new(3));
        assert_eq!(fabrics[1].vendor_id, Some(VendorId::new(0x1349)));
        assert_eq!(fabrics[2].index, FabricIndex::new(4));
        assert_eq!(fabrics[2].vendor_id, Some(VendorId::new(7)));
        assert_eq!(fabrics[2].fabric_id, Some(9));
        // What the entry does not have is absent, not a default.
        assert_eq!(fabrics[2].node_id, None);
        assert_eq!(fabrics[2].label, None);
        assert_eq!(fabrics[2].root_public_key, None);
    }

    #[test]
    fn the_controllers_fabric_is_known_by_its_index_or_by_its_key() {
        let list = Value::List(vec![entry(2, 0xFFF1, 0xAB, 4), entry(3, 0xFFF1, 0xAB, 9)]);
        // Without an index from the device: the fabric id and the root key decide.
        let by_key = fabrics_from(&list, None, &own()).expect("a list");
        assert_eq!(
            by_key.iter().map(|fabric| fabric.ours).collect::<Vec<_>>(),
            [true, false],
            "the same fabric id under another root is another fabric"
        );
        // The device's own word counts as well.
        let by_index = fabrics_from(&list, Some(FabricIndex::new(3)), &own()).expect("a list");
        assert!(by_index[1].ours);
    }

    #[test]
    fn entries_that_name_nothing_are_left_out_and_wrong_fields_are_absent() {
        let list = Value::List(vec![
            Value::U8(1),
            Value::Null,
            Value::Struct(vec![(2, Value::U16(1))]),
            Value::Struct(vec![(0xFE, Value::U8(0))]),
            Value::Struct(vec![(0xFE, Value::U8(255))]),
            Value::Struct(vec![(0xFE, Value::Utf8(String::from("1")))]),
            Value::Struct(vec![
                (1, Value::Octets(vec![4; 3])),
                (2, Value::U32(0x1_0000)),
                (3, Value::Utf8(String::from("x"))),
                (4, Value::Bool(true)),
                (5, Value::Utf8("x".repeat(33))),
                (0xFE, Value::U8(5)),
            ]),
            // The index a second time.
            entry(5, 1, 1, 1),
        ]);
        let fabrics = fabrics_from(&list, None, &own()).expect("a list");
        assert_eq!(fabrics.len(), 1, "{fabrics:?}");
        let fabric = &fabrics[0];
        assert_eq!(fabric.index, FabricIndex::new(5));
        assert!(!fabric.ours);
        assert_eq!(
            (
                fabric.vendor_id,
                fabric.fabric_id,
                fabric.node_id,
                fabric.label.clone(),
                fabric.root_public_key.clone()
            ),
            (None, None, None, None, None)
        );
        assert_eq!(fabrics_from(&Value::Null, None, &own()), None);
        assert_eq!(fabrics_from(&Value::Struct(vec![]), None, &own()), None);
        assert_eq!(
            fabrics_from(&Value::List(vec![]), None, &own()),
            Some(vec![])
        );
    }

    #[test]
    fn the_fuzz_entry_takes_lists_and_rubbish() {
        fuzz_fabrics_list(&[]);
        fuzz_fabrics_list(&[1]);
        fuzz_fabrics_list(&[1, 0xFF, 0x00, 0x13]);
        // An anonymous array with one structure that has the fabric index 2 (tag 0xFE).
        fuzz_fabrics_list(&[2, 0x16, 0x15, 0x24, 0xFE, 0x02, 0x18, 0x18]);
    }
}
