//! The device attestation vectors of the Matter SDK the tests of this crate use (see
//! `tests/vectors/attestation`).

use std::path::{Path, PathBuf};

use matter_rs_engine::{Attestation, Secret};

pub(crate) fn vectors() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/attestation")
}

pub(crate) fn unhex(text: &str) -> Vec<u8> {
    assert!(text.len().is_multiple_of(2), "an even number of digits");
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hexadecimal digits"))
        .collect()
}

/// A test vector of the reference SDK: what a device holds.
pub(crate) struct Vector {
    pub(crate) dac: Vec<u8>,
    pub(crate) pai: Vec<u8>,
    pub(crate) declaration: Vec<u8>,
    pub(crate) dac_key: Vec<u8>,
    pub(crate) product: u16,
    /// Whether the reference SDK's commissioner must accept the device.
    pub(crate) success: bool,
}

impl Vector {
    pub(crate) fn load(name: &str) -> Self {
        Self::read(&vectors().join(format!("{name}.json")))
    }

    pub(crate) fn read(path: &Path) -> Self {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        // The files are flat objects of strings and one number.
        let field = |name: &str| -> String {
            let key = format!("\"{name}\":");
            let at = text
                .find(&key)
                .unwrap_or_else(|| panic!("{name} in {}", path.display()));
            let rest = text[at + key.len()..].trim_start();
            let end = rest.find([',', '\n', '}']).unwrap_or(rest.len());
            rest[..end].trim().trim_matches('"').to_owned()
        };
        Self {
            dac: unhex(&field("dac_cert")),
            pai: unhex(&field("pai_cert")),
            declaration: unhex(&field("certification_declaration")),
            dac_key: unhex(&field("dac_private_key")),
            product: field("basic_info_pid").parse().expect("a product id"),
            success: field("is_success_case") == "true",
        }
    }

    /// The vector as the credentials of a node.
    pub(crate) fn credentials(&self) -> Attestation {
        Attestation::Files {
            cd: self.declaration.clone(),
            pai: self.pai.clone(),
            dac: self.dac.clone(),
            dac_key: Secret::new(self.dac_key.clone()),
        }
    }
}
