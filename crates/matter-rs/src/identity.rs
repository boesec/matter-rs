//! What the node is, from the configuration: the identity the engine takes, and the environment
//! a configuration is loaded in, with the checks of the engine the service runs on.

use std::io;
use std::path::Path;

use matter_rs_config::{Environment, NodeConfig, Platform, SystemEnvironment};
use matter_rs_engine::{Attestation, NodeIdentity, ProductId, SetupCredentials, VendorId};
use matter_rs_engine_rsmatter::{check_attestation, check_setup_credentials};

/// The version of this program as the number Matter asks for next to the text: the major
/// version in millions, the minor version in thousands, the patch version, and one more, so
/// that it is never 0, which 0.0.0 would be. It rises with every release; a pre-release has
/// the number of the release it leads to.
///
/// The rule is the one of the update images (`matter_rs_update_image::software_version_of`),
/// and it is taken from there: an image is for this program when its number is higher than
/// this one, so the two must never differ. A version that does not fit fails the build.
pub(crate) const SOFTWARE_VERSION: u32 =
    match matter_rs_update_image::software_version_of(env!("CARGO_PKG_VERSION")) {
        Some(number) => number,
        None => panic!("the crate version has no software version number"),
    };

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
    use super::SOFTWARE_VERSION;

    #[test]
    fn the_software_version_is_never_zero_and_is_that_of_the_crate_version() {
        assert_ne!(SOFTWARE_VERSION, 0);
        let parts: Vec<u32> = [
            env!("CARGO_PKG_VERSION_MAJOR"),
            env!("CARGO_PKG_VERSION_MINOR"),
            env!("CARGO_PKG_VERSION_PATCH"),
        ]
        .iter()
        .map(|part| part.parse().expect("a number"))
        .collect();
        assert_eq!(
            SOFTWARE_VERSION,
            parts[0] * 1_000_000 + parts[1] * 1_000 + parts[2] + 1
        );
    }
}
