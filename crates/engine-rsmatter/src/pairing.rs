//! Pairing information: the QR code text and the manual pairing code of a node identity.
//!
//! Both come from rs-matter's own computation (the QR payload and the Verhoeff-checked manual
//! code); rs-matter's `print_standard_qr_*` helpers, which log the codes, are never called.

use matter_rs_engine::{MAX_DISCRIMINATOR, NodeIdentity, PairingInfo, Secret, SetupCredentials};
use rs_matter::crypto::{CanonEcPointRef, CanonEcScalarRef, Crypto, test_only_crypto};
use rs_matter::pairing::qr::{CommFlowType, QrPayload, no_optional_data};
use rs_matter::pairing::{BasicCommData, DevCommData, DiscoveryCapabilities, VerifierCommData};
use rs_matter::sc::pase::{Spake2pVerifierPassword, Spake2pVerifierPasswordRef};

use crate::Error;

/// The length of the scalar `w0` a passcode verifier starts with.
const W0_LEN: usize = 32;

/// The commissioning data rs-matter needs: the passcode as a SPAKE2+ verifier password, or the
/// verifier itself, and the discriminator. Both secrets are exposed here and nowhere else in
/// this crate but for their checks.
///
/// # Errors
///
/// [`matter_rs_engine::Error::InvalidIdentity`] for a verifier rs-matter does not take.
pub(crate) fn commissioning_data(
    identity: &NodeIdentity,
) -> Result<DevCommData<'_>, matter_rs_engine::Error> {
    match &identity.setup {
        SetupCredentials::Passcode(passcode) => Ok(DevCommData::Passcode(passcode_data(
            passcode,
            identity.discriminator,
        ))),
        SetupCredentials::Verifier(verifier) => VerifierCommData::new(
            identity.discriminator,
            verifier.verifier.expose(),
            &verifier.salt,
            verifier.iterations,
        )
        .map(DevCommData::Verifier)
        .map_err(|_| invalid("the passcode verifier is not one the engine takes")),
    }
}

fn passcode_data(passcode: &Secret<u32>, discriminator: u16) -> BasicCommData {
    let passcode = passcode.expose().to_le_bytes();
    BasicCommData {
        password: Spake2pVerifierPassword::new_from_ref(Spake2pVerifierPasswordRef::new(&passcode)),
        discriminator,
    }
}

fn invalid(reason: impl Into<String>) -> matter_rs_engine::Error {
    matter_rs_engine::Error::InvalidIdentity {
        reason: reason.into(),
    }
}

/// Checks the setup credentials of a node the way the engine does before it starts one: the
/// form, and for a verifier also that its numbers are a scalar and a point of the curve.
///
/// # Errors
///
/// [`matter_rs_engine::Error::InvalidIdentity`] with the reason; the message never contains
/// the passcode or the verifier.
pub fn check_setup_credentials(setup: &SetupCredentials) -> Result<(), matter_rs_engine::Error> {
    setup.check().map_err(invalid)?;
    let SetupCredentials::Verifier(verifier) = setup else {
        return Ok(());
    };
    let (w0, point) = verifier.verifier.expose().split_at(W0_LEN);
    // Reading numbers needs neither randomness nor a key of this node.
    let crypto = test_only_crypto();
    let on_curve = CanonEcScalarRef::try_new(w0).is_ok_and(|w0| crypto.ec_scalar(w0).is_ok())
        && CanonEcPointRef::try_new(point).is_ok_and(|point| crypto.ec_point(point).is_ok());
    if on_curve {
        Ok(())
    } else {
        Err(invalid(
            "the passcode verifier does not hold a scalar and a point of the curve P-256",
        ))
    }
}

/// Checks the identity the way the engine does before it starts a node.
///
/// # Errors
///
/// [`matter_rs_engine::Error::InvalidIdentity`] for a discriminator beyond 12 bits, a passcode
/// the specification forbids or an unusable verifier; the message contains neither.
pub(crate) fn validate_identity(identity: &NodeIdentity) -> Result<(), matter_rs_engine::Error> {
    if identity.discriminator > MAX_DISCRIMINATOR {
        return Err(invalid(format!(
            "discriminator {} exceeds the 12-bit maximum {MAX_DISCRIMINATOR}",
            identity.discriminator
        )));
    }
    check_setup_credentials(&identity.setup)
}

/// The pairing information of a node identity, without a running node.
///
/// The QR code text is the standard commissioning flow payload with IP discovery; the manual
/// code is the 11-digit code without vendor and product ids. Both are secrets: they encode the
/// passcode. The one place that shows them is the `pairing-info` command of the service binary.
///
/// # Errors
///
/// [`Error::Engine`] with [`matter_rs_engine::Error::InvalidIdentity`] for a discriminator
/// beyond 12 bits or an invalid passcode, with [`matter_rs_engine::Error::PairingCodeUnknown`]
/// when the identity has only the verifier of the passcode, [`Error::RsMatter`] when rs-matter cannot render the
/// payload.
pub fn pairing_info_for(identity: &NodeIdentity) -> Result<PairingInfo, Error> {
    pairing_info(identity, DiscoveryCapabilities::IP)
}

/// The pairing information of a node that advertises over Bluetooth while its commissioning
/// window is open ([`RsMatterEngine::with_beacon`](crate::RsMatterEngine::with_beacon)),
/// without a running node.
///
/// As [`pairing_info_for`], but the QR code text names Bluetooth beside the IP network as a
/// way to find the node, so that a commissioner looks there as well. The manual code has no
/// room for that and is the same.
///
/// # Errors
///
/// As [`pairing_info_for`].
#[cfg(feature = "ble-advertise")]
pub fn pairing_info_with_bluetooth(identity: &NodeIdentity) -> Result<PairingInfo, Error> {
    pairing_info(
        identity,
        DiscoveryCapabilities::IP | DiscoveryCapabilities::BLE,
    )
}

fn pairing_info(
    identity: &NodeIdentity,
    found_over: DiscoveryCapabilities,
) -> Result<PairingInfo, Error> {
    validate_identity(identity)?;
    let passcode = identity
        .setup
        .passcode()
        .ok_or(matter_rs_engine::Error::PairingCodeUnknown)?;
    let commissioning = passcode_data(passcode, identity.discriminator);
    let manual_code = commissioning.compute_pairing_code();
    let serial_number = identity.serial_number.as_deref().unwrap_or("");
    let payload = QrPayload::new(
        found_over,
        CommFlowType::Standard,
        commissioning,
        identity.vendor_id.raw(),
        identity.product_id.raw(),
        serial_number,
        no_optional_data,
    );
    let mut buffer = [0_u8; 512];
    let (qr_text, _) = payload
        .as_str(&mut buffer)
        .map_err(rs_matter::error::Error::from)?;
    Ok(PairingInfo {
        qr_text: Secret::new(qr_text.to_owned()),
        manual_code: Secret::new(manual_code.as_str().to_owned()),
        discriminator: identity.discriminator,
    })
}

#[cfg(test)]
mod tests {
    use matter_rs_engine::{NodeIdentity, ProductId, REDACTED, Secret, VendorId};

    use super::pairing_info_for;

    pub(crate) fn test_identity() -> NodeIdentity {
        NodeIdentity {
            vendor_id: VendorId::new(0xFFF1),
            product_id: ProductId::new(0x8001),
            vendor_name: "matter-rs".into(),
            product_name: "On/Off node".into(),
            node_label: "Test node".into(),
            serial_number: None,
            product: Default::default(),
            software_version: 1,
            software_version_string: "0.0.0".into(),
            unique_id: "onoff-node-test".into(),
            setup: Secret::new(20_202_021).into(),
            discriminator: 3840,
        }
    }

    #[test]
    fn pairing_info_matches_known_vector() {
        let info = pairing_info_for(&test_identity()).unwrap();
        assert_eq!(info.manual_code.expose(), "34970112332");
        assert!(info.qr_text.expose().starts_with("MT:"));
        assert_eq!(info.discriminator, 3840);
        // The debug output of the result shows neither code.
        let output = format!("{info:?}");
        assert!(output.contains(REDACTED));
        assert!(!output.contains("34970112332"));
        assert!(!output.contains("MT:"));
    }

    #[test]
    fn qr_text_is_the_standard_payload() {
        // The same identity as rs-matter's test device, whose QR text is known.
        let mut identity = test_identity();
        identity.serial_number = Some("123456789".into());
        let info = pairing_info_for(&identity).unwrap();
        assert_eq!(
            info.qr_text.expose(),
            "MT:-24J0AFN00KA064IJ3P0WISA0DK5N1K8SQ1RYCU1O0"
        );
        let without_serial = pairing_info_for(&test_identity()).unwrap();
        assert_ne!(without_serial.qr_text, info.qr_text);
        assert_eq!(without_serial.manual_code, info.manual_code);
    }

    #[test]
    fn invalid_identities_are_rejected_without_the_passcode() {
        let mut identity = test_identity();
        identity.discriminator = 0x1000;
        let error = pairing_info_for(&identity).unwrap_err();
        assert!(error.to_string().contains("engine error"), "{error}");

        let mut identity = test_identity();
        identity.setup = Secret::new(12_345_678).into();
        let error = pairing_info_for(&identity).unwrap_err();
        let chain = format!(
            "{error} / {}",
            core::error::Error::source(&error)
                .map(ToString::to_string)
                .unwrap_or_default()
        );
        assert!(chain.contains("passcode"), "{chain}");
        assert!(!chain.contains("12345678"), "{chain}");
    }

    /// A verifier starts a node and gives no code; one whose numbers are not on the curve is
    /// refused, and neither message shows anything of it.
    #[test]
    fn a_verifier_is_checked_and_gives_no_code() {
        let mut identity = test_identity();
        let verifier = matter_rs_engine::contract::default_passcode_verifier();
        identity.setup = verifier.clone().into();
        assert_eq!(super::validate_identity(&identity), Ok(()));
        assert!(matches!(
            pairing_info_for(&identity),
            Err(crate::Error::Engine(
                matter_rs_engine::Error::PairingCodeUnknown
            ))
        ));

        for changed in [0, 60] {
            let mut broken = verifier.clone();
            let mut bytes = broken.verifier.expose().clone();
            if changed == 0 {
                // Beyond the order of the curve.
                bytes[..32].fill(0xFF);
            } else {
                bytes[changed] ^= 1;
            }
            broken.verifier = Secret::new(bytes);
            identity.setup = broken.into();
            let error = super::validate_identity(&identity).unwrap_err().to_string();
            assert!(error.contains("curve"), "{error}");
        }
    }
}
