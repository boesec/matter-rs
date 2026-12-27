//! What the node is, from the configuration: the identity the engine takes, and the environment
//! a configuration is loaded in, with the checks of the engine the service runs on.

use std::io;
use std::path::Path;

use matter_rs_config::{Environment, NodeConfig, Platform, SystemEnvironment};
use matter_rs_engine::{Attestation, NodeIdentity, ProductId, SetupCredentials, VendorId};
use matter_rs_engine_rsmatter::{check_attestation, check_setup_credentials};

/// The version of this program as the number Matter asks for next to the text.
pub(crate) const SOFTWARE_VERSION: u32 = software_version(
    number(env!("CARGO_PKG_VERSION_MAJOR")),
    number(env!("CARGO_PKG_VERSION_MINOR")),
    number(env!("CARGO_PKG_VERSION_PATCH")),
);

/// The software version number of a release: `major` in millions, `minor` in thousands,
/// `patch`, and one more, so that it is never 0, which 0.0.0 would be. It rises with every
/// release; a pre-release has the number of the release it leads to.
///
/// Changing this rule must never lower a number: Matter takes a higher one for the newer
/// software. A version that does not fit fails the build.
const fn software_version(major: u32, minor: u32, patch: u32) -> u32 {
    assert!(major < 4_000 && minor < 1_000 && patch < 999);
    major * 1_000_000 + minor * 1_000 + patch + 1
}

/// A part of the crate version as a number, at compile time.
const fn number(text: &str) -> u32 {
    let bytes = text.as_bytes();
    let mut value = 0;
    let mut at = 0;
    while at < bytes.len() {
        assert!(bytes[at].is_ascii_digit());
        value = value * 10 + (bytes[at] - b'0') as u32;
        at += 1;
    }
    value
}

/// The identity of the configured node.
pub(crate) fn node_identity(node: &NodeConfig, unique_id: String) -> NodeIdentity {
    NodeIdentity {
        vendor_id: VendorId::new(node.vendor_id),
        product_id: ProductId::new(node.product_id),
        vendor_name: node.vendor_name.clone(),
        product_name: node.product_name.clone(),
        node_label: node.node_label.clone(),
        serial_number: node.serial_number.clone(),
        product: node.product.clone(),
        software_version: SOFTWARE_VERSION,
        software_version_string: String::from(env!("CARGO_PKG_VERSION")),
        unique_id,
        setup: node.setup.clone(),
        discriminator: node.discriminator,
    }
}

/// The real system, with the checks the engine makes when a node starts: a configuration the
/// node could not start with is refused when it is loaded, whoever loads it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ServiceEnvironment;

impl Environment for ServiceEnvironment {
    fn var(&self, name: &str) -> Option<String> {
        SystemEnvironment.var(name)
    }

    fn read_file(&self, path: &Path) -> io::Result<String> {
        SystemEnvironment.read_file(path)
    }

    fn read_credential_file(&self, path: &Path) -> io::Result<Vec<u8>> {
        SystemEnvironment.read_credential_file(path)
    }

    fn file_mode(&self, path: &Path) -> Option<u32> {
        SystemEnvironment.file_mode(path)
    }

    fn check_setup(&self, setup: &SetupCredentials) -> Result<(), String> {
        check_setup_credentials(setup).map_err(|error| error.to_string())
    }

    fn check_attestation(
        &self,
        vendor_id: u16,
        product_id: u16,
        attestation: &Attestation,
    ) -> Result<(), String> {
        check_attestation(
            VendorId::new(vendor_id),
            ProductId::new(product_id),
            attestation,
        )
        .map_err(|error| error.to_string())
    }

    fn platform(&self) -> Platform {
        SystemEnvironment.platform()
    }

    fn is_privileged(&self) -> bool {
        SystemEnvironment.is_privileged()
    }
}

#[cfg(test)]
mod tests {
    use super::{SOFTWARE_VERSION, number, software_version};

    #[test]
    fn the_software_version_is_never_zero_and_rises_with_the_release() {
        assert_ne!(SOFTWARE_VERSION, 0);
        let releases = [
            (0, 0, 0),
            (0, 0, 1),
            (0, 0, 998),
            (0, 1, 0),
            (0, 1, 2),
            (0, 10, 0),
            (0, 999, 998),
            (1, 0, 0),
            (1, 2, 3),
            (2, 0, 0),
            (3_999, 999, 998),
        ];
        let numbers = releases.map(|(major, minor, patch)| software_version(major, minor, patch));
        assert_eq!(numbers[0], 1);
        assert_eq!(numbers[8], 1_002_004);
        assert!(
            numbers.windows(2).all(|pair| pair[0] < pair[1]),
            "{numbers:?}"
        );
    }

    #[test]
    fn the_number_is_that_of_the_crate_version() {
        let release = env!("CARGO_PKG_VERSION").split(['-', '+']).next().unwrap();
        let parts: Vec<u32> = release.split('.').map(number).collect();
        assert_eq!(
            SOFTWARE_VERSION,
            software_version(parts[0], parts[1], parts[2])
        );
    }
}
