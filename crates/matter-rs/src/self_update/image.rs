//! The service's own look at a downloaded image, before it is handed over.
//!
//! The helper decides whether an image is installed: it runs as root, holds the keys and
//! checks the signature, the version and everything else again, whatever the service says.
//! The service looks first all the same, because it is the one that can say *why* to the
//! provider and the operator at once, and because an image the helper is bound to refuse
//! should not cost a hand-over.
//!
//! What is checked here, in this order, each with the fixed name the log and the status
//! show (the names of the image format's own faults where there is one):
//!
//! 1. The file is a Matter OTA image as long as its prefix states, and its payload has the
//!    framing of an update of ours.
//! 2. Every signature of a release key of this build verifies. A build without release keys
//!    cannot judge a signature and leaves it to the helper; then at least one signature must
//!    be by a key the helper says it trusts (`unknown key`).
//! 3. The manifest: our product and package, the version the provider offered (the number of
//!    the Matter header, which the engine compared with the offer, must be the number the
//!    manifest states: `wrong version`), this machine's architecture, newer than what runs,
//!    a way back from it, and not a version that failed here before (`failed before`).
//! 4. The package is as long as the manifest states and has its digest.
//!
//! The file is the provider's: every byte of it is external input, and no input makes this
//! module panic.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use matter_rs_update_image::{
    Architecture, Envelope, Fault, Manifest, OTA_PREFIX_LEN, PackageCheck, Target, Trust,
    ota_payload_offset,
};

/// How much of a package is read at a time.
const PIECE: usize = 64 * 1024;

/// The architecture of this build as packages name it; `None` for a build there are no
/// packages for.
pub(crate) const fn this_architecture() -> Option<Architecture> {
    // The packages, and the helper that installs them, are for Linux.
    if !cfg!(target_os = "linux") {
        None
    } else if cfg!(target_arch = "x86_64") {
        Some(Architecture::Amd64)
    } else if cfg!(target_arch = "aarch64") {
        Some(Architecture::Arm64)
    } else if cfg!(target_arch = "arm") {
        Some(Architecture::Armhf)
    } else {
        None
    }
}

/// What an image is checked against.
#[derive(Debug, Clone)]
pub(crate) struct Expected<'a> {
    /// The software version the provider offered.
    pub(crate) offered: u32,
    /// The software version that runs.
    pub(crate) running: u32,
    /// The architecture of this build.
    pub(crate) arch: Architecture,
    /// The keys this build trusts.
    pub(crate) trust: Trust<'a>,
    /// The ids of the keys the helper says it trusts.
    pub(crate) helper_keys: &'a [String],
    /// The versions that failed here before.
    pub(crate) failed: &'a [String],
}

/// An image that may be handed over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Checked {
    /// The version of the package, as the helper names it.
    pub(crate) version_text: String,
}

/// Why an image is not handed over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refused {
    /// The fixed name of the reason.
    pub(crate) reason: &'static str,
    /// More about it, for a person.
    pub(crate) detail: String,
}

impl From<Fault> for Refused {
    fn from(fault: Fault) -> Self {
        Self {
            reason: fault.name(),
            detail: fault.to_string(),
        }
    }
}

impl From<io::Error> for Refused {
    fn from(error: io::Error) -> Self {
        Self {
            reason: "unreadable",
            detail: error.to_string(),
        }
    }
}

fn refused(reason: &'static str, detail: impl Into<String>) -> Refused {
    Refused {
        reason,
        detail: detail.into(),
    }
}

/// Checks the image file at `path`. It reads the whole file; call it where blocking is
/// allowed.
///
/// # Errors
///
/// Why the image is not handed over.
pub(crate) fn check(path: &Path, expected: &Expected<'_>) -> Result<Checked, Refused> {
    let file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    check_reader(file, len, expected)
}

/// Checks an image of `len` bytes that is read from `file`.
///
/// # Errors
///
/// Why the image is not handed over.
pub(crate) fn check_reader<R: Read + Seek>(
    mut file: R,
    len: u64,
    expected: &Expected<'_>,
) -> Result<Checked, Refused> {
    let mut prefix = [0_u8; OTA_PREFIX_LEN];
    file.read_exact(&mut prefix)
        .map_err(|_| Fault::NotAnImage {
            reason: "shorter than the prefix of an image",
        })?;
    let (offset, total) = ota_payload_offset(&prefix)?;
    if total != len {
        return Err(Fault::SizeMismatch {
            stated: total,
            actual: len,
        }
        .into());
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = io::BufReader::new(file);
    let envelope = Envelope::read(&mut reader)?;

    // The signatures, as far as this build can judge them.
    let manifest = match envelope.verify(&expected.trust) {
        Ok((manifest, _)) => manifest,
        Err(Fault::UnknownKey { ids }) => {
            let known = ids
                .iter()
                .any(|id| expected.helper_keys.contains(&id.to_string()));
            if !known {
                return Err(Fault::UnknownKey { ids }.into());
            }
            // Read without a signature this build could check: what is read decides only
            // whether the image goes on to the helper, which checks it.
            Manifest::parse(envelope.manifest_bytes())?
        }
        Err(fault) => return Err(fault.into()),
    };

    if manifest.software_version != expected.offered {
        return Err(refused(
            "wrong version",
            format!(
                "the image is version {} ({}), the provider offered {}",
                manifest.software_version, manifest.version, expected.offered
            ),
        ));
    }
    manifest.applies_to(&Target {
        arch: expected.arch,
        installed: expected.running,
    })?;
    if expected.failed.contains(&manifest.version) {
        return Err(refused(
            "failed before",
            format!(
                "version {} failed here before; `matter-rs-update forget-failed` lets it be \
                 tried again",
                manifest.version
            ),
        ));
    }

    let package = len
        .checked_sub(offset)
        .and_then(|payload| payload.checked_sub(envelope.len() as u64));
    if package != Some(manifest.package_size) {
        return Err(Fault::SizeMismatch {
            stated: manifest.package_size,
            actual: package.unwrap_or(0),
        }
        .into());
    }
    let mut check = PackageCheck::new();
    let mut piece = vec![0_u8; PIECE];
    loop {
        let read = match reader.read(&mut piece) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        let Some(read) = piece.get(..read) else {
            break;
        };
        check.update(read);
        if check.seen() > manifest.package_size {
            return Err(Fault::SizeMismatch {
                stated: manifest.package_size,
                actual: check.seen(),
            }
            .into());
        }
    }
    check.finish(&manifest)?;
    Ok(Checked {
        version_text: manifest.version,
    })
}

/// Checks `bytes` as an image the way a build without keys and a build with a key do, for
/// the fuzz target: no input makes the check panic, and none but a signed one passes a
/// build that has a key.
///
/// # Panics
///
/// When an image passes that no key of the build signed and no key of the helper is named
/// for.
#[cfg_attr(
    not(all(test, target_os = "linux")),
    allow(
        dead_code,
        reason = "the entry of the fuzz target, which includes this file"
    )
)]
pub(crate) fn check_image_promises(bytes: &[u8], key: &matter_rs_update_image::TrustedKey) {
    let keys = [*key];
    let mut expected = Expected {
        offered: 2,
        running: 1,
        arch: Architecture::Amd64,
        trust: Trust::new(&keys, &[]),
        helper_keys: &[],
        failed: &[],
    };
    let len = bytes.len() as u64;
    assert!(
        check_reader(io::Cursor::new(bytes), len, &expected).is_err(),
        "nothing passes without a signature of a key that is trusted"
    );
    expected.trust = Trust::new(&[], &[]);
    assert!(check_reader(io::Cursor::new(bytes), len, &expected).is_err());
}

// On Linux only, like the update helper these files are for.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::Cursor;

    use matter_rs_update_image::sign::SecretKey;
    use matter_rs_update_image::{Architecture, Trust, TrustedKey};

    use super::{Checked, Expected, check, check_reader};
    use crate::self_update::tests::{Scratch, image_around, number, package_of};

    const RUNS: &str = "1.0.0";
    const NEXT: &str = "1.1.0";

    fn image_for(key: &SecretKey, arch: Architecture, floor: u32) -> Vec<u8> {
        let package = package_of(NEXT);
        image_around(key, NEXT, number(NEXT), arch, floor, &package, &package)
    }

    fn good(key: &SecretKey) -> Vec<u8> {
        image_for(key, Architecture::Amd64, 1)
    }

    fn expected<'a>(keys: &'a [TrustedKey]) -> Expected<'a> {
        Expected {
            offered: number(NEXT),
            running: number(RUNS),
            arch: Architecture::Amd64,
            trust: Trust::new(keys, &[]),
            helper_keys: &[],
            failed: &[],
        }
    }

    fn reason(image: &[u8], expected: &Expected<'_>) -> &'static str {
        check_reader(Cursor::new(image), image.len() as u64, expected)
            .expect_err("a refusal")
            .reason
    }

    #[test]
    fn an_image_of_ours_for_this_machine_may_be_handed_over() {
        let key = SecretKey::generate().unwrap();
        let keys = [key.public()];
        let image = good(&key);
        let checked = Checked {
            version_text: String::from(NEXT),
        };
        assert_eq!(
            check_reader(Cursor::new(&image), image.len() as u64, &expected(&keys)),
            Ok(checked.clone())
        );
        // The same from a file, which is how the service reads it.
        let scratch = Scratch::new("image");
        let path = scratch.path().join("offer.part");
        std::fs::write(&path, &image).unwrap();
        assert_eq!(check(&path, &expected(&keys)), Ok(checked));
        assert_eq!(
            check(&scratch.path().join("missing"), &expected(&keys))
                .unwrap_err()
                .reason,
            "unreadable"
        );
    }

    #[test]
    fn a_build_without_keys_passes_on_only_what_the_helper_says_it_trusts() {
        let key = SecretKey::generate().unwrap();
        let image = good(&key);
        assert_eq!(reason(&image, &expected(&[])), "unknown key");

        let helper_keys = [key.public().id().to_string()];
        let passes = Expected {
            helper_keys: &helper_keys,
            ..expected(&[])
        };
        assert_eq!(
            check_reader(Cursor::new(&image), image.len() as u64, &passes)
                .unwrap()
                .version_text,
            NEXT
        );
        // Everything else is still looked at.
        let other_machine = image_around(
            &key,
            NEXT,
            number(NEXT),
            Architecture::Arm64,
            1,
            &package_of(NEXT),
            &package_of(NEXT),
        );
        assert_eq!(reason(&other_machine, &passes), "wrong architecture");

        // A build with keys does not fall back on what the helper says.
        let other = SecretKey::generate().unwrap();
        let keys = [other.public()];
        let falls_back = Expected {
            helper_keys: &helper_keys,
            ..expected(&keys)
        };
        assert_eq!(
            check_reader(Cursor::new(&image), image.len() as u64, &falls_back)
                .unwrap()
                .version_text,
            NEXT,
            "signed by a key the build does not know but the helper does: the helper decides"
        );
    }

    #[test]
    fn what_is_wrong_with_an_image_has_a_name() {
        let key = SecretKey::generate().unwrap();
        let keys = [key.public()];
        let expected = expected(&keys);
        let image = good(&key);

        // A signed description that was changed afterwards.
        let mut forged = image.clone();
        let at = forged
            .windows(8)
            .position(|window| window == b"version=")
            .expect("the description");
        forged[at + 8] ^= 1;
        assert_eq!(reason(&forged, &expected), "bad signature");

        let other = SecretKey::generate().unwrap();
        assert_eq!(reason(&good(&other), &expected), "unknown key");
        assert_eq!(
            reason(
                &image,
                &Expected {
                    offered: number(NEXT) + 1,
                    ..expected.clone()
                }
            ),
            "wrong version"
        );
        assert_eq!(
            reason(
                &image,
                &Expected {
                    running: number(NEXT),
                    ..expected.clone()
                }
            ),
            "not newer"
        );
        assert_eq!(
            reason(&image_for(&key, Architecture::Armhf, 1), &expected),
            "wrong architecture"
        );
        assert_eq!(
            reason(
                &image_for(&key, Architecture::Amd64, number(RUNS) + 1),
                &expected
            ),
            "no way back"
        );
        let failed = [String::from(NEXT)];
        assert_eq!(
            reason(
                &image,
                &Expected {
                    failed: &failed,
                    ..expected.clone()
                }
            ),
            "failed before"
        );

        // The package is not the one that was signed: another one, a longer one, a
        // shorter one.
        let package = package_of(NEXT);
        let around = |sent: &[u8]| {
            image_around(
                &key,
                NEXT,
                number(NEXT),
                Architecture::Amd64,
                1,
                &package,
                sent,
            )
        };
        let mut other_package = package.clone();
        other_package[0] ^= 0x80;
        assert_eq!(
            reason(&around(&other_package), &expected),
            "digest mismatch"
        );
        let mut longer = package.clone();
        longer.push(0);
        assert_eq!(reason(&around(&longer), &expected), "size mismatch");
        assert_eq!(
            reason(&around(&package[..2999]), &expected),
            "size mismatch"
        );
    }

    #[test]
    fn what_is_no_image_is_refused_without_a_panic() {
        let key = SecretKey::generate().unwrap();
        let keys = [key.public()];
        let expected = expected(&keys);
        let image = good(&key);
        assert_eq!(reason(b"", &expected), "not an image");
        assert_eq!(reason(b"short", &expected), "not an image");
        assert_eq!(reason(&[0xFF; 4096], &expected), "not an image");
        // A file that is not as long as it states, and one that states more than it has.
        assert_eq!(
            check_reader(Cursor::new(&image), image.len() as u64 - 1, &expected)
                .unwrap_err()
                .reason,
            "size mismatch"
        );
        // Cut anywhere, it is refused and nothing else.
        for len in (0..image.len()).step_by(97) {
            let cut = &image[..len];
            assert!(
                check_reader(Cursor::new(cut), len as u64, &expected).is_err(),
                "{len}"
            );
        }
        // What the fuzz target asks of every input holds for these.
        let other = SecretKey::generate().unwrap().public();
        for bytes in [image.as_slice(), b"", &[0xFF; 64]] {
            super::check_image_promises(bytes, &other);
        }
        // A Matter image that is no update of ours.
        let foreign = matter_rs_engine::testing::update::TestImage::new(
            matter_rs_engine::VendorId::new(0xFFF1),
            matter_rs_engine::ProductId::new(0x8001),
            number(NEXT),
        )
        .build();
        assert_eq!(reason(&foreign, &expected), "not an update of ours");
    }
}
