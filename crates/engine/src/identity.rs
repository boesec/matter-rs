//! What a node is: its identity, its network settings, its attestation credentials and its
//! role.

use alloc::string::String;
use alloc::vec::Vec;

use crate::id::{EndpointId, ProductId, VendorId};
use crate::secret::Secret;

/// The default Matter UDP port.
pub const MATTER_PORT: u16 = 5540;

/// The largest value of the 12-bit commissioning discriminator.
pub const MAX_DISCRIMINATOR: u16 = 0x0FFF;

/// The largest valid setup passcode (`99999998`); passcode `0` is undefined.
pub const MAX_PASSCODE: u32 = 99_999_998;

/// The passcodes the Matter specification forbids because they are too easy to guess.
pub const INVALID_PASSCODES: [u32; 10] = [
    11_111_111, 22_222_222, 33_333_333, 44_444_444, 55_555_555, 66_666_666, 77_777_777, 88_888_888,
    12_345_678, 87_654_321,
];

/// Whether `passcode` is a setup passcode the specification allows: between 1 and
/// [`MAX_PASSCODE`] and not one of [`INVALID_PASSCODES`].
#[must_use]
pub fn is_valid_passcode(passcode: u32) -> bool {
    (1..=MAX_PASSCODE).contains(&passcode) && !INVALID_PASSCODES.contains(&passcode)
}

/// The length of a passcode verifier: `w0` (32 bytes), then the point `L` in its uncompressed
/// form (65 bytes).
pub const PASSCODE_VERIFIER_LEN: usize = 97;

/// The shortest salt of a passcode verifier, in bytes.
pub const MIN_VERIFIER_SALT_LEN: usize = 16;

/// The longest salt of a passcode verifier, in bytes.
pub const MAX_VERIFIER_SALT_LEN: usize = 32;

/// The fewest iterations a passcode verifier is computed with.
pub const MIN_VERIFIER_ITERATIONS: u32 = 1_000;

/// The most iterations a passcode verifier is computed with.
pub const MAX_VERIFIER_ITERATIONS: u32 = 100_000;

/// What a node authenticates commissioners with who know its setup passcode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupCredentials {
    /// The setup passcode itself. The node can show its pairing codes.
    Passcode(Secret<u32>),
    /// The verifier computed from the setup passcode. The passcode is not on the node, so
    /// the node cannot show its pairing codes: they are on the product or in its papers.
    Verifier(PasscodeVerifier),
}

impl SetupCredentials {
    /// The setup passcode, when the node has it.
    #[must_use]
    pub const fn passcode(&self) -> Option<&Secret<u32>> {
        match self {
            Self::Passcode(passcode) => Some(passcode),
            Self::Verifier(_) => None,
        }
    }

    /// The verifier, when the node has that instead of the passcode.
    #[must_use]
    pub const fn verifier(&self) -> Option<&PasscodeVerifier> {
        match self {
            Self::Passcode(_) => None,
            Self::Verifier(verifier) => Some(verifier),
        }
    }

    /// Checks the form of the credentials: a passcode the specification allows, or a verifier
    /// with the lengths and the iteration count it allows. Whether a verifier belongs to a
    /// passcode cannot be told without that passcode.
    ///
    /// # Errors
    ///
    /// What is wrong, without anything of the credentials.
    pub fn check(&self) -> Result<(), &'static str> {
        match self {
            Self::Passcode(passcode) if is_valid_passcode(*passcode.expose()) => Ok(()),
            Self::Passcode(_) => {
                Err("the passcode is outside 1..=99999998 or one of the forbidden passcodes")
            }
            Self::Verifier(verifier) => verifier.check(),
        }
    }
}

impl From<Secret<u32>> for SetupCredentials {
    fn from(passcode: Secret<u32>) -> Self {
        Self::Passcode(passcode)
    }
}

impl From<PasscodeVerifier> for SetupCredentials {
    fn from(verifier: PasscodeVerifier) -> Self {
        Self::Verifier(verifier)
    }
}

/// The SPAKE2+ verifier of a setup passcode with what it was computed with.
///
/// The verifier is a secret although it is not the passcode: there are so few passcodes that
/// whoever has the verifier finds the right one by trying them all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasscodeVerifier {
    /// `w0`, then the uncompressed point `L`: [`PASSCODE_VERIFIER_LEN`] bytes.
    pub verifier: Secret<Vec<u8>>,
    /// The salt, [`MIN_VERIFIER_SALT_LEN`] to [`MAX_VERIFIER_SALT_LEN`] bytes. Every
    /// commissioner is told it.
    pub salt: Vec<u8>,
    /// The PBKDF2 iteration count, [`MIN_VERIFIER_ITERATIONS`] to
    /// [`MAX_VERIFIER_ITERATIONS`].
    pub iterations: u32,
}

impl PasscodeVerifier {
    /// Checks the lengths, the marker of the point and the iteration count. Whether the
    /// point is on the curve is for the engine, which has the cryptography.
    ///
    /// # Errors
    ///
    /// What is wrong, without anything of the verifier.
    pub fn check(&self) -> Result<(), &'static str> {
        let verifier = self.verifier.expose();
        if verifier.len() != PASSCODE_VERIFIER_LEN {
            return Err("the passcode verifier is not 97 bytes long");
        }
        if verifier.get(32) != Some(&0x04) {
            return Err("the passcode verifier does not hold an uncompressed P-256 point");
        }
        if !(MIN_VERIFIER_SALT_LEN..=MAX_VERIFIER_SALT_LEN).contains(&self.salt.len()) {
            return Err("the salt of the passcode verifier is not 16 to 32 bytes long");
        }
        if !(MIN_VERIFIER_ITERATIONS..=MAX_VERIFIER_ITERATIONS).contains(&self.iterations) {
            return Err("the iteration count of the passcode verifier is outside 1000..=100000");
        }
        Ok(())
    }
}

/// What a node reports about its product beyond names and ids. Everything is optional.
///
/// An attribute that Matter lets a node leave out is left out when its value is `None`. The
/// hardware version and its text are mandatory in Matter: a node without them reports `0` and
/// an empty text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProductDetails {
    /// The numeric hardware version.
    pub hardware_version: Option<u16>,
    /// The human-readable hardware version, up to 64 bytes.
    pub hardware_version_string: Option<String>,
    /// The manufacturing date: `YYYYMMDD`, optionally followed by up to 8 characters of the
    /// vendor's choice.
    pub manufacturing_date: Option<String>,
    /// The vendor's part number, up to 32 bytes.
    pub part_number: Option<String>,
    /// A web page about the product, an `https` URL of up to 256 bytes.
    pub product_url: Option<String>,
    /// A label of the product that says more than its name, up to 64 bytes.
    pub product_label: Option<String>,
}

/// The identity of the node: what it reports in Basic Information and how it is commissioned.
///
/// The passcode and its verifier are secrets; their `Debug` output is redacted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeIdentity {
    /// The vendor id; `0xFFF1` to `0xFFF4` are the test vendor ids.
    pub vendor_id: VendorId,
    /// The product id.
    pub product_id: ProductId,
    /// The vendor name shown to controllers.
    pub vendor_name: String,
    /// The product name shown to controllers.
    pub product_name: String,
    /// The user-visible node label.
    pub node_label: String,
    /// The serial number, if the product has one.
    pub serial_number: Option<String>,
    /// The optional details of the product.
    pub product: ProductDetails,
    /// The numeric software version.
    pub software_version: u32,
    /// The human-readable software version.
    pub software_version_string: String,
    /// A unique id of this node instance, stable across restarts.
    pub unique_id: String,
    /// The setup passcode used for commissioning, or its verifier.
    pub setup: SetupCredentials,
    /// The 12-bit commissioning discriminator.
    pub discriminator: u16,
}

/// How the node reaches the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkConfig {
    /// The network interface to bind to, by name; `None` lets the engine choose.
    pub interface: Option<String>,
    /// Whether the node listens on IPv4.
    pub ipv4: bool,
    /// Whether the node listens on IPv6.
    pub ipv6: bool,
    /// The UDP port for Matter traffic.
    pub port: u16,
}

impl Default for NetworkConfig {
    /// Every interface, both IP families, the default Matter port.
    fn default() -> Self {
        Self {
            interface: None,
            ipv4: true,
            ipv6: true,
            port: MATTER_PORT,
        }
    }
}

/// The device attestation credentials the node presents when it is commissioned.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Attestation {
    /// The test credentials of the engine (test vendor id, test PAA). Not trusted by
    /// production ecosystems, accepted by development ones.
    Test,
    /// Credentials loaded from files by the product: the certification declaration, the
    /// product attestation intermediate certificate, the device attestation certificate and its
    /// private key, each as the bytes of its file. An engine refuses to start with
    /// credentials that contradict each other or the identity.
    Files {
        /// The certification declaration.
        cd: Vec<u8>,
        /// The product attestation intermediate certificate.
        pai: Vec<u8>,
        /// The device attestation certificate.
        dac: Vec<u8>,
        /// The private key of the device attestation certificate.
        dac_key: Secret<Vec<u8>>,
    },
}

/// The role the node plays; it decides which endpoints the engine creates on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NodeRole {
    /// A bridge: the engine creates the root endpoint and an aggregator endpoint with the
    /// utility clusters both need; the product adds bridged endpoints under the aggregator.
    Bridge {
        /// The id of the aggregator endpoint, chosen by the product like every other endpoint
        /// id. Bridged endpoints with `parent: None` hang under it.
        aggregator: EndpointId,
    },
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::string::String;

    use super::{
        Attestation, INVALID_PASSCODES, MATTER_PORT, MAX_PASSCODE, NetworkConfig, NodeIdentity,
        PasscodeVerifier, SetupCredentials, is_valid_passcode,
    };
    use crate::id::{ProductId, VendorId};
    use crate::secret::{REDACTED, Secret};

    #[test]
    fn passcode_validity_follows_the_specification() {
        assert!(is_valid_passcode(1));
        assert!(is_valid_passcode(20_202_021));
        assert!(is_valid_passcode(MAX_PASSCODE));
        assert!(!is_valid_passcode(0));
        assert!(!is_valid_passcode(MAX_PASSCODE + 1));
        for invalid in INVALID_PASSCODES {
            assert!(!is_valid_passcode(invalid), "{invalid} must be invalid");
        }
    }

    #[test]
    fn network_config_default_is_the_matter_port_on_every_interface() {
        let config = NetworkConfig::default();
        assert_eq!(config.interface, None);
        assert!(config.ipv4);
        assert!(config.ipv6);
        assert_eq!(config.port, MATTER_PORT);
    }

    #[test]
    fn identity_debug_redacts_the_passcode() {
        let identity = NodeIdentity {
            vendor_id: VendorId::new(0xFFF1),
            product_id: ProductId::new(0x8001),
            vendor_name: String::from("vendor"),
            product_name: String::from("product"),
            node_label: String::from("label"),
            serial_number: None,
            product: Default::default(),
            software_version: 1,
            software_version_string: String::from("1.0"),
            unique_id: String::from("unique"),
            setup: Secret::new(20_202_021).into(),
            discriminator: 3840,
        };
        let output = format!("{identity:?}");
        assert!(output.contains(REDACTED));
        assert!(!output.contains("20202021"));
        assert!(!output.contains("20_202_021"));
    }

    #[test]
    fn attestation_files_redact_the_key() {
        let attestation = Attestation::Files {
            cd: alloc::vec![1],
            pai: alloc::vec![2],
            dac: alloc::vec![3],
            dac_key: Secret::new(alloc::vec![0xAB, 0xCD]),
        };
        let output = format!("{attestation:?}");
        assert!(output.contains(REDACTED));
        assert!(!output.contains("171"), "{output}");
    }

    fn verifier() -> PasscodeVerifier {
        let mut bytes = alloc::vec![0xAB; 97];
        bytes[32] = 0x04;
        PasscodeVerifier {
            verifier: Secret::new(bytes),
            salt: alloc::vec![1; 16],
            iterations: 1000,
        }
    }

    #[test]
    fn a_verifier_is_checked_for_its_form() {
        assert_eq!(verifier().check(), Ok(()));
        type Change = fn(&mut PasscodeVerifier);
        let changes: [(Change, &str); 7] = [
            (|v| v.verifier = Secret::new(alloc::vec![4; 96]), "97 bytes"),
            (|v| v.verifier = Secret::new(alloc::vec![5; 97]), "point"),
            (|v| v.salt = alloc::vec![1; 15], "salt"),
            (|v| v.salt = alloc::vec![1; 33], "salt"),
            (|v| v.iterations = 999, "iteration"),
            (|v| v.iterations = 100_001, "iteration"),
            (|v| v.verifier = Secret::new(alloc::vec![]), "97 bytes"),
        ];
        for (change, names) in changes {
            let mut changed = verifier();
            change(&mut changed);
            let error = SetupCredentials::from(changed).check().unwrap_err();
            assert!(error.contains(names), "{error}");
        }
    }

    #[test]
    fn setup_credentials_show_neither_passcode_nor_verifier() {
        let setup = SetupCredentials::from(verifier());
        assert_eq!(setup.passcode(), None);
        let output = format!("{setup:?}");
        assert!(output.contains(REDACTED), "{output}");
        assert!(!output.contains("171"), "{output}");
        let setup = SetupCredentials::from(Secret::new(20_202_021));
        assert_eq!(setup.passcode(), Some(&Secret::new(20_202_021)));
        assert!(!format!("{setup:?}").contains("20202021"));
    }
}
