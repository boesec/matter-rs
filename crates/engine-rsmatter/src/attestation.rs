//! Device attestation credentials: rs-matter's test set, or certificates and a key from files.

use matter_rs_engine::{Attestation, Error, ProductId, Secret, VendorId};
use rs_matter::attest::cd::{CertificationElements, CmsSignedData};
use rs_matter::cert::x509::cert::{DacCert, PaiCert};
use rs_matter::crypto::{
    CanonPkcPublicKey, CanonPkcPublicKeyRef, CanonPkcSecretKey, CanonPkcSecretKeyRef, Crypto,
    PublicKey, SigningSecretKey, test_only_crypto,
};
use rs_matter::dm::clusters::dev_att::DeviceAttestation;
use rs_matter::dm::devices::test::{DAC_PRIVKEY, TEST_DEV_ATT, TestDeviceAttestation};

use crate::certificate::{Outer, readable, signed_by};

/// The length of a raw P-256 private scalar.
const PRIVATE_KEY_LEN: usize = 32;

/// The length of an uncompressed P-256 point (`0x04` followed by X and Y).
const PUBLIC_KEY_LEN: usize = 65;

/// Checks attestation credentials the way the engine does before it starts a node: whether they
/// belong together, and whether they are for this vendor and product.
///
/// For [`Attestation::Files`] that means: the files are DER; the private key is the one of the
/// device attestation certificate (DAC); the product attestation intermediate (PAI) issued the
/// DAC; the certification declaration covers `vendor` and `product`, and so do the
/// certificates. A declaration may name other ids for the certificates (`dac_origin_vendor_id`
/// and `dac_origin_product_id`, for a product sold under another name); the certificates then
/// have to carry those.
///
/// What only a commissioner can judge is not checked: whether the root behind the PAI is
/// trusted, who signed the declaration, and whether a certificate has expired.
///
/// # Errors
///
/// [`Error::InvalidIdentity`] with the reason, which names the file and never its content.
pub fn check_attestation(
    vendor: VendorId,
    product: ProductId,
    attestation: &Attestation,
) -> Result<(), Error> {
    let Attestation::Files {
        cd,
        pai,
        dac,
        dac_key,
    } = attestation
    else {
        return Ok(());
    };
    check_files(vendor.raw(), product.raw(), cd, pai, dac, dac_key)
        .map_err(|reason| Error::InvalidIdentity { reason })
}

fn check_files(
    vendor: u16,
    product: u16,
    cd: &[u8],
    pai: &[u8],
    dac: &[u8],
    dac_key: &Secret<Vec<u8>>,
) -> Result<(), String> {
    const DAC: &str = "the device attestation certificate (DAC)";
    const PAI: &str = "the product attestation intermediate certificate (PAI)";
    const CD: &str = "the certification declaration";

    let unusable = |what: &str, content: &[u8], expected: &str| {
        if content.starts_with(b"-----BEGIN") {
            format!("{what} is in PEM form; the engine takes DER")
        } else {
            format!("{what} is not {expected}")
        }
    };
    let lacks = |what: &'static str| move |_| format!("{what} lacks a field its kind requires");

    let scalar = private_scalar(dac_key.expose()).ok_or_else(|| {
        unusable(
            "the private key of the DAC",
            dac_key.expose(),
            "a P-256 key: neither a raw 32-byte scalar nor a DER ECPrivateKey",
        )
    })?;
    let expected = "a DER certificate as Matter requires it";
    let dac_outer = Outer::split(dac).ok_or_else(|| unusable(DAC, dac, expected))?;
    let dac_readable = readable(dac);
    let dac = DacCert::new(&dac_readable).map_err(|_| unusable(DAC, dac, expected))?;
    Outer::split(pai).ok_or_else(|| unusable(PAI, pai, expected))?;
    let pai_readable = readable(pai);
    let pai = PaiCert::new(&pai_readable).map_err(|_| unusable(PAI, pai, expected))?;

    // Deriving a public key and verifying need no randomness.
    let crypto = test_only_crypto();
    let mut public = CanonPkcPublicKey::new();
    let derived = crypto
        .secret_key(CanonPkcSecretKeyRef::new(&scalar))
        .and_then(|key| key.pub_key()?.write_canon(&mut public));
    if derived.is_err() || public.access()[..] != *dac.public_key().map_err(lacks(DAC))? {
        return Err(format!("the private key does not belong to {DAC}"));
    }

    let issued = dac.authority_key_id().map_err(lacks(DAC))?
        == pai.subject_key_id().map_err(lacks(PAI))?
        && signed_by(
            &crypto,
            pai.public_key().map_err(lacks(PAI))?,
            dac_outer.signed,
            &dac_outer.signature,
        );
    if !issued {
        return Err(format!("{DAC} was not issued by {PAI}"));
    }

    let declaration = CmsSignedData::parse(cd)
        .and_then(|signed| CertificationElements::decode(signed.cd_content))
        .map_err(|_| unusable(CD, cd, "a DER certification declaration"))?;
    if declaration.vendor_id != vendor {
        return Err(format!(
            "{CD} is for vendor {:#06x}, the node has vendor {vendor:#06x}",
            declaration.vendor_id
        ));
    }
    if !declaration
        .product_ids
        .iter()
        .take(declaration.product_ids_count)
        .any(|covered| *covered == product)
    {
        return Err(format!("{CD} does not cover product {product:#06x}"));
    }
    let (vendor, product, whose) = if declaration.dac_origin_vid_pid_present {
        (
            declaration.dac_origin_vendor_id,
            declaration.dac_origin_product_id,
            "the certification declaration names as the origin of the certificates",
        )
    } else {
        (vendor, product, "the node has")
    };
    let ids = [
        (DAC, "vendor", dac.vendor_id().map_err(lacks(DAC))?, vendor),
        (
            DAC,
            "product",
            dac.product_id().map_err(lacks(DAC))?,
            product,
        ),
        (PAI, "vendor", pai.vendor_id().map_err(lacks(PAI))?, vendor),
        // An intermediate need not be bound to one product.
        (PAI, "product", pai.product_id().unwrap_or(product), product),
    ];
    for (certificate, kind, has, wanted) in ids {
        if has != wanted {
            return Err(format!(
                "{certificate} is for {kind} {has:#06x}, {whose} {kind} {wanted:#06x}"
            ));
        }
    }
    Ok(())
}

/// The attestation credentials a node runs with.
pub(crate) enum NodeAttestation {
    /// rs-matter's test credentials (vendor id `0xFFF1`, test PAA).
    Test(TestDeviceAttestation),
    /// Credentials from files.
    Files(FileAttestation),
}

impl NodeAttestation {
    /// Translates the facade's attestation choice.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidIdentity`] when the files cannot be used, see [`FileAttestation::new`].
    pub(crate) fn from_facade(attestation: Attestation) -> Result<Self, Error> {
        match attestation {
            Attestation::Test => Ok(Self::Test(TEST_DEV_ATT)),
            Attestation::Files {
                cd,
                pai,
                dac,
                dac_key,
            } => FileAttestation::new(cd, pai, dac, &dac_key).map(Self::Files),
            _ => Err(Error::Unsupported {
                operation: "this attestation kind",
            }),
        }
    }

    /// The credentials as rs-matter sees them.
    pub(crate) fn as_dyn(&self) -> &dyn DeviceAttestation {
        match self {
            Self::Test(test) => test,
            Self::Files(files) => files,
        }
    }

    /// The private key of the device attestation certificate, for the crypto back-end.
    pub(crate) fn private_key(&self) -> CanonPkcSecretKeyRef<'_> {
        match self {
            Self::Test(_) => DAC_PRIVKEY,
            Self::Files(files) => files.private_key.reference(),
        }
    }
}

/// Attestation credentials loaded from files by the product: the certification declaration,
/// the PAI and the DAC as DER, and the DAC's private key.
pub(crate) struct FileAttestation {
    cd: Vec<u8>,
    pai: Vec<u8>,
    dac: Vec<u8>,
    public_key: CanonPkcPublicKey,
    private_key: CanonPkcSecretKey,
}

impl FileAttestation {
    /// Builds the credentials.
    ///
    /// The key is accepted as the raw 32-byte P-256 scalar, or as DER (SEC1 `ECPrivateKey`,
    /// also when wrapped in PKCS#8), from which the scalar is taken. The public key is taken
    /// from the DAC's subject public key info. Nothing is logged.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidIdentity`] when the key or the certificate has none of the expected
    /// shapes; the message names the file, never its content.
    pub(crate) fn new(
        cd: Vec<u8>,
        pai: Vec<u8>,
        dac: Vec<u8>,
        dac_key: &Secret<Vec<u8>>,
    ) -> Result<Self, Error> {
        let scalar = private_scalar(dac_key.expose()).ok_or_else(|| Error::InvalidIdentity {
            reason: String::from(
                "the DAC private key is neither a raw 32-byte P-256 scalar nor a DER \
                 ECPrivateKey",
            ),
        })?;
        let point = public_point(&dac).ok_or_else(|| Error::InvalidIdentity {
            reason: String::from("the DAC does not carry an uncompressed P-256 public key"),
        })?;
        Ok(Self {
            cd,
            pai,
            dac,
            public_key: CanonPkcPublicKey::from(point),
            private_key: CanonPkcSecretKey::from(scalar),
        })
    }
}

impl DeviceAttestation for FileAttestation {
    fn cert_declaration(&self) -> &[u8] {
        &self.cd
    }

    fn pai(&self) -> &[u8] {
        &self.pai
    }

    fn dac(&self) -> &[u8] {
        &self.dac
    }

    fn dac_pub_key(&self) -> CanonPkcPublicKeyRef<'_> {
        self.public_key.reference()
    }

    fn dac_priv_key(&self) -> CanonPkcSecretKeyRef<'_> {
        self.private_key.reference()
    }
}

/// The P-256 private scalar of a key file: the raw 32 bytes, or the `privateKey` octet string
/// of a SEC1 `ECPrivateKey` (`version 1`, then `OCTET STRING` of 32 bytes), which PKCS#8 wraps
/// unchanged.
fn private_scalar(key: &[u8]) -> Option<[u8; PRIVATE_KEY_LEN]> {
    if let Ok(raw) = <[u8; PRIVATE_KEY_LEN]>::try_from(key) {
        return Some(raw);
    }
    // `INTEGER 1` (the ECPrivateKey version) followed by `OCTET STRING` of length 32.
    const MARKER: [u8; 5] = [0x02, 0x01, 0x01, 0x04, 0x20];
    let start = key.windows(MARKER.len()).position(|w| w == MARKER)? + MARKER.len();
    key.get(start..start + PRIVATE_KEY_LEN)
        .and_then(|scalar| scalar.try_into().ok())
}

/// The uncompressed P-256 public point of a DER certificate: the `BIT STRING` of the subject
/// public key info, which for P-256 is `03 42 00` followed by the 65-byte point.
fn public_point(certificate: &[u8]) -> Option<[u8; PUBLIC_KEY_LEN]> {
    const MARKER: [u8; 4] = [0x03, 0x42, 0x00, 0x04];
    let start = certificate
        .windows(MARKER.len())
        .position(|w| w == MARKER)?
        + MARKER.len()
        - 1;
    certificate
        .get(start..start + PUBLIC_KEY_LEN)
        .and_then(|point| point.try_into().ok())
}

#[cfg(test)]
mod tests {
    use matter_rs_engine::{Attestation, Error, ProductId, Secret, VendorId};
    use rs_matter::dm::clusters::dev_att::DeviceAttestation;
    use rs_matter::dm::devices::test::TEST_DEV_ATT;

    use crate::attestation_vectors::{Vector, vectors};

    use super::{NodeAttestation, check_attestation, private_scalar, public_point};

    #[test]
    fn test_credentials_are_rs_matters() {
        let attestation = NodeAttestation::from_facade(Attestation::Test).unwrap();
        assert_eq!(attestation.as_dyn().dac(), TEST_DEV_ATT.dac());
    }

    #[test]
    fn file_credentials_take_the_keys_from_the_test_set() {
        // The test DAC and a raw scalar reproduce rs-matter's own public key.
        let dac = TEST_DEV_ATT.dac().to_vec();
        let expected = TEST_DEV_ATT.dac_pub_key();
        let point = public_point(&dac).expect("the test DAC holds a P-256 key");
        assert_eq!(&point, expected.access());

        let mut der = vec![0x30, 0x77, 0x02, 0x01, 0x01, 0x04, 0x20];
        der.extend_from_slice(&[7_u8; 32]);
        der.extend_from_slice(&[0xA0, 0x0A]);
        assert_eq!(private_scalar(&der), Some([7_u8; 32]));
        assert_eq!(private_scalar(&[9_u8; 32]), Some([9_u8; 32]));
        assert_eq!(private_scalar(&[9_u8; 31]), None);

        let attestation = NodeAttestation::from_facade(Attestation::Files {
            cd: vec![1],
            pai: vec![2],
            dac: dac.clone(),
            dac_key: Secret::new(vec![7_u8; 32]),
        })
        .unwrap();
        assert_eq!(attestation.as_dyn().cert_declaration(), &[1]);
        assert_eq!(attestation.as_dyn().pai(), &[2]);
        assert_eq!(attestation.as_dyn().dac(), &dac[..]);
        assert_eq!(attestation.private_key().access(), &[7_u8; 32]);
    }

    #[test]
    fn unusable_files_are_rejected_without_their_content() {
        let Err(error) = NodeAttestation::from_facade(Attestation::Files {
            cd: vec![],
            pai: vec![],
            dac: vec![0xAB; 10],
            dac_key: Secret::new(vec![0xCD; 5]),
        }) else {
            panic!("unusable files were accepted");
        };
        match error {
            Error::InvalidIdentity { reason } => {
                assert!(reason.contains("private key"), "{reason}");
                assert!(!reason.contains("CD"), "{reason}");
            }
            other => panic!("unexpected error {other:?}"),
        }
    }

    const VENDOR: VendorId = VendorId::new(0xFFF1);

    fn refused(vendor: u16, product: u16, attestation: &Attestation) -> String {
        match check_attestation(VendorId::new(vendor), ProductId::new(product), attestation) {
            Err(Error::InvalidIdentity { reason }) => reason,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// Whatever a commissioner must accept, a node may be configured with: the check refuses
    /// no credentials the vectors of the SDK call valid. Those with ids of another product
    /// behind the declaration (`dac_origin_*`) are among them.
    #[test]
    fn every_valid_vector_is_accepted() {
        let mut accepted = 0;
        for entry in std::fs::read_dir(vectors()).expect("the vectors") {
            let path = entry.expect("a file").path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let vector = Vector::read(&path);
            if !vector.success {
                continue;
            }
            assert_eq!(
                check_attestation(
                    VENDOR,
                    ProductId::new(vector.product),
                    &vector.credentials()
                ),
                Ok(()),
                "{}",
                path.display()
            );
            accepted += 1;
        }
        assert!(accepted > 40, "only {accepted} vectors are valid ones");
    }

    #[test]
    fn credentials_that_do_not_belong_together_are_refused() {
        let own = Vector::load("struct_cd_version_number_match");
        let product = own.product;
        let other = Vector::load("struct_cd_cms_v3");
        let with = |change: &dyn Fn(&mut Vector)| {
            let mut vector = Vector::load("struct_cd_version_number_match");
            change(&mut vector);
            refused(0xFFF1, product, &vector.credentials())
        };

        assert_ne!(own.dac_key, other.dac_key);
        let reason = with(&|vector| vector.dac_key.clone_from(&other.dac_key));
        assert!(reason.contains("private key does not belong"), "{reason}");

        assert_ne!(own.pai, other.pai);
        let reason = with(&|vector| vector.pai.clone_from(&other.pai));
        assert!(reason.contains("was not issued by"), "{reason}");
        // A certificate changed after it was signed is not the one the intermediate issued.
        let reason = with(&|vector| *vector.dac.last_mut().expect("a certificate") ^= 1);
        assert!(reason.contains("was not issued by"), "{reason}");
    }

    #[test]
    fn credentials_of_another_product_are_refused() {
        let own = Vector::load("struct_cd_version_number_match").credentials();
        let reason = refused(0xFFF2, 0x8000, &own);
        assert!(
            reason.contains("declaration") && reason.contains("0xfff1"),
            "{reason}"
        );
        assert!(reason.contains("0xfff2"), "{reason}");
        let reason = refused(0xFFF1, 0x7FFF, &own);
        assert!(reason.contains("0x7fff"), "{reason}");

        // The declaration covers the node, the certificate is one of another vendor or product.
        for (vector, vendor, product, expected) in [
            (
                "struct_cd_dac_origin_vid_pid_present_vid_mismatch",
                0xFFF1,
                0x8000,
                "vendor 0xfff1",
            ),
            (
                "struct_cd_pid_array_count10_valid",
                0xFFF1,
                0x8001,
                "product 0x8000",
            ),
        ] {
            let reason = refused(vendor, product, &Vector::load(vector).credentials());
            assert!(
                reason.contains("(DAC) is for") && reason.contains(expected),
                "{reason}"
            );
        }
        // The certificate contradicts the intermediate that issued it.
        for vector in [
            "struct_dac_subject_vid_mismatch",
            "struct_dac_subject_pid_mismatch",
        ] {
            let vector = Vector::load(vector);
            let reason = refused(0xFFF1, vector.product, &vector.credentials());
            assert!(reason.contains("(DAC)"), "{reason}");
        }
    }

    /// Files that are none of what they should be are named, with a hint at the usual mistake,
    /// and nothing of the key is in the message.
    #[test]
    fn files_of_another_kind_are_named() {
        let with = |change: &dyn Fn(&mut Vector)| {
            let mut vector = Vector::load("struct_cd_version_number_match");
            change(&mut vector);
            let product = vector.product;
            refused(0xFFF1, product, &vector.credentials())
        };
        let pem = b"-----BEGIN SOMETHING-----\nQUJD\n".to_vec();
        for (reason, name) in [
            (with(&|vector| vector.dac.clone_from(&pem)), "(DAC)"),
            (with(&|vector| vector.pai.clone_from(&pem)), "(PAI)"),
            (
                with(&|vector| vector.dac_key.clone_from(&pem)),
                "private key",
            ),
            (
                with(&|vector| vector.declaration.clone_from(&pem)),
                "certification declaration",
            ),
        ] {
            assert!(reason.contains(name), "{reason}");
            assert!(reason.contains("PEM"), "{reason}");
            assert!(!reason.contains("QUJD"), "{reason}");
        }
        for reason in [
            with(&|vector| vector.dac.truncate(40)),
            with(&|vector| vector.pai.clear()),
            with(&|vector| vector.declaration.truncate(20)),
            // A key that is none: the scalar 0.
            with(&|vector| vector.dac_key = vec![0; 32]),
        ] {
            assert!(!reason.is_empty());
        }
    }

    #[test]
    fn test_credentials_need_no_check() {
        assert_eq!(
            check_attestation(VendorId::new(0x1234), ProductId::new(1), &Attestation::Test),
            Ok(())
        );
    }
}
