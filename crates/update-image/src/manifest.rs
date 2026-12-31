//! The manifest: what an image is, in the words the signature covers.

use std::fmt;

use crate::MAX_MANIFEST_LEN;
use crate::fault::Fault;
use crate::keys::{decode_hex, encode_hex};

/// The format of the manifest this crate reads and writes.
pub const FORMAT: &str = "1";

/// The product every image of ours names.
pub const PRODUCT: &str = "matter-rs";

/// The package every image of ours carries.
pub const PACKAGE: &str = "matter-rs";

/// The longest version text.
const MAX_VERSION_LEN: usize = 64;

/// The longest build time text.
const MAX_BUILT_LEN: usize = 40;

/// The architecture a package is built for, by its Debian name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Architecture {
    /// `amd64`.
    Amd64,
    /// `arm64`.
    Arm64,
    /// `armhf`.
    Armhf,
}

impl Architecture {
    /// Every architecture an image can be for.
    pub const ALL: [Self; 3] = [Self::Amd64, Self::Arm64, Self::Armhf];

    /// The Debian name.
    #[must_use]
    pub const fn debian(self) -> &'static str {
        match self {
            Self::Amd64 => "amd64",
            Self::Arm64 => "arm64",
            Self::Armhf => "armhf",
        }
    }

    /// The architecture with this Debian name.
    #[must_use]
    pub fn from_debian(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|arch| arch.debian() == name)
    }
}

impl fmt::Display for Architecture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.debian())
    }
}

/// What an image is: the signed statement about the package it carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// The version of the package as the package manager knows it (`1.2.3`, `1.2.3~rc1`).
    pub version: String,
    /// The version as the number Matter compares; see
    /// [`software_version_of`](crate::software_version_of).
    pub software_version: u32,
    /// The architecture the package is built for.
    pub arch: Architecture,
    /// The lowest software version that can be installed again after this update: a version
    /// below it could not read what this one stores, so such an installation does not take
    /// the update.
    pub rollback_floor: u32,
    /// The length of the package in bytes.
    pub package_size: u64,
    /// The SHA-256 digest of the package.
    pub package_sha256: [u8; 32],
    /// When the image was built, as text; nothing depends on it.
    pub built: String,
}

/// What an image is to be installed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    /// The architecture of the installation.
    pub arch: Architecture,
    /// The software version that is installed.
    pub installed: u32,
}

impl Manifest {
    /// Whether the image is for `target`: the same architecture, a newer version, and a
    /// version installed that the update can be undone to.
    ///
    /// # Errors
    ///
    /// [`Fault::WrongArchitecture`], [`Fault::NotNewer`] (an image of the installed version
    /// is not newer either) or [`Fault::NoWayBack`].
    pub fn applies_to(&self, target: &Target) -> Result<(), Fault> {
        if self.arch != target.arch {
            return Err(Fault::WrongArchitecture);
        }
        if self.software_version <= target.installed {
            return Err(Fault::NotNewer {
                image: self.software_version,
                installed: target.installed,
            });
        }
        if target.installed < self.rollback_floor {
            return Err(Fault::NoWayBack {
                floor: self.rollback_floor,
                installed: target.installed,
            });
        }
        Ok(())
    }

    /// The manifest as the bytes that are signed: one `key=value` line per field, in a fixed
    /// order.
    ///
    /// # Errors
    ///
    /// [`Fault::BadManifest`] when a field holds what [`parse`](Self::parse) would refuse.
    pub fn to_bytes(&self) -> Result<Vec<u8>, Fault> {
        check_version(&self.version)?;
        check_built(&self.built)?;
        if self.software_version == 0 {
            return Err(bad("the software version is 0"));
        }
        let text = format!(
            "format={FORMAT}\nproduct={PRODUCT}\npackage={PACKAGE}\nversion={}\n\
             software_version={}\narch={}\nrollback_floor={}\npackage_size={}\n\
             package_sha256={}\nbuilt={}\n",
            self.version,
            self.software_version,
            self.arch,
            self.rollback_floor,
            self.package_size,
            encode_hex(&self.package_sha256),
            self.built,
        );
        Ok(text.into_bytes())
    }

    /// Reads a manifest. Call it only for bytes whose signature was verified: it says what
    /// the manifest states, not whether the statement is ours.
    ///
    /// A field this crate does not know is skipped, unless its name starts with `critical.`.
    ///
    /// # Errors
    ///
    /// [`Fault::BadManifest`] for bytes that are no manifest or lack a field,
    /// [`Fault::UnsupportedFormat`], [`Fault::CriticalField`], [`Fault::WrongProduct`].
    pub fn parse(bytes: &[u8]) -> Result<Self, Fault> {
        let fields = Fields::read(bytes)?;
        if fields.required("format")? != FORMAT {
            return Err(Fault::UnsupportedFormat);
        }
        if fields
            .pairs
            .iter()
            .any(|(key, _)| key.starts_with("critical.") && !KNOWN.contains(key))
        {
            return Err(Fault::CriticalField);
        }
        if fields.required("product")? != PRODUCT || fields.required("package")? != PACKAGE {
            return Err(Fault::WrongProduct);
        }
        let version = fields.required("version")?;
        check_version(version)?;
        let software_version = number(fields.required("software_version")?)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value != 0)
            .ok_or(bad("the software version is no number above 0"))?;
        let arch = Architecture::from_debian(fields.required("arch")?)
            .ok_or(bad("the architecture is not known"))?;
        let rollback_floor = number(fields.required("rollback_floor")?)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or(bad("the lowest version to go back to is no number"))?;
        let package_size = number(fields.required("package_size")?)
            .ok_or(bad("the size of the package is no number"))?;
        let mut package_sha256 = [0_u8; 32];
        decode_hex(fields.required("package_sha256")?, &mut package_sha256).ok_or(bad(
            "the digest of the package is not 64 hexadecimal digits",
        ))?;
        let built = fields.required("built")?;
        check_built(built)?;
        Ok(Self {
            version: version.to_owned(),
            software_version,
            arch,
            rollback_floor,
            package_size,
            package_sha256,
            built: built.to_owned(),
        })
    }
}

/// The fields this version reads.
const KNOWN: [&str; 10] = [
    "format",
    "product",
    "package",
    "version",
    "software_version",
    "arch",
    "rollback_floor",
    "package_size",
    "package_sha256",
    "built",
];

const fn bad(reason: &'static str) -> Fault {
    Fault::BadManifest { reason }
}

/// The lines of a manifest as pairs of key and value.
struct Fields<'a> {
    pairs: Vec<(&'a str, &'a str)>,
}

impl<'a> Fields<'a> {
    fn read(bytes: &'a [u8]) -> Result<Self, Fault> {
        if bytes.len() > MAX_MANIFEST_LEN {
            return Err(bad("longer than a manifest may be"));
        }
        if !bytes
            .iter()
            .all(|byte| *byte == b'\n' || (0x20..=0x7E).contains(byte))
        {
            return Err(bad("a byte that is no printable ASCII character"));
        }
        // All bytes are ASCII, so this cannot fail; it is checked all the same.
        let text = core::str::from_utf8(bytes).map_err(|_| bad("not text"))?;
        let body = text
            .strip_suffix('\n')
            .ok_or(bad("the last line is not ended"))?;
        let mut pairs: Vec<(&str, &str)> = Vec::new();
        for line in body.split('\n') {
            let (key, value) = line.split_once('=').ok_or(bad("a line without `=`"))?;
            let name_ok = !key.is_empty()
                && key.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || byte == b'_'
                        || byte == b'.'
                });
            if !name_ok {
                return Err(bad(
                    "a field name with other characters than a-z, 0-9, _ and .",
                ));
            }
            if pairs.iter().any(|(known, _)| *known == key) {
                return Err(bad("a field twice"));
            }
            pairs.push((key, value));
        }
        Ok(Self { pairs })
    }

    fn required(&self, key: &str) -> Result<&'a str, Fault> {
        self.pairs
            .iter()
            .find(|(known, _)| *known == key)
            .map(|(_, value)| *value)
            .ok_or(bad("a field is missing"))
    }
}

/// A decimal number as it is written exactly one way: digits only, no leading zero.
fn number(text: &str) -> Option<u64> {
    let canonical = !text.is_empty()
        && text.len() <= 20
        && text.bytes().all(|byte| byte.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'));
    if canonical { text.parse().ok() } else { None }
}

fn check_version(version: &str) -> Result<(), Fault> {
    let ok = !version.is_empty()
        && version.len() <= MAX_VERSION_LEN
        && version.as_bytes()[0].is_ascii_digit()
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'~' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(bad("the version is no version of a package"))
    }
}

fn check_built(built: &str) -> Result<(), Fault> {
    let ok = built.len() <= MAX_BUILT_LEN
        && built
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'.' | b'+' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(bad("the build time has characters it may not have"))
    }
}

#[cfg(test)]
mod tests {
    use super::{Architecture, Manifest, Target};
    use crate::fault::Fault;

    fn manifest() -> Manifest {
        Manifest {
            version: "1.2.3".into(),
            software_version: 1_002_004,
            arch: Architecture::Arm64,
            rollback_floor: 1_001_001,
            package_size: 5,
            package_sha256: [0xAB; 32],
            built: "2027-01-05T10:00:00Z".into(),
        }
    }

    fn text() -> String {
        String::from_utf8(manifest().to_bytes().expect("a manifest")).expect("text")
    }

    fn bad(text: &str) -> Fault {
        Manifest::parse(text.as_bytes()).expect_err("must be refused")
    }

    #[test]
    fn a_manifest_reads_back_what_was_written() {
        assert_eq!(Manifest::parse(text().as_bytes()), Ok(manifest()));
        for arch in Architecture::ALL {
            let written = Manifest { arch, ..manifest() };
            let bytes = written.to_bytes().expect("a manifest");
            assert_eq!(Manifest::parse(&bytes), Ok(written));
        }
    }

    #[test]
    fn the_order_of_the_fields_does_not_matter_to_the_reader() {
        let text = text();
        let mut lines: Vec<&str> = text.lines().collect();
        lines.reverse();
        let reversed = format!("{}\n", lines.join("\n"));
        assert_eq!(Manifest::parse(reversed.as_bytes()), Ok(manifest()));
    }

    #[test]
    fn an_unknown_field_is_skipped_and_a_critical_one_refuses() {
        let more = format!("{}later=some value = with more\n", text());
        assert_eq!(Manifest::parse(more.as_bytes()), Ok(manifest()));
        let critical = format!("{}critical.later=1\n", text());
        assert_eq!(bad(&critical), Fault::CriticalField);
    }

    #[test]
    fn another_format_is_refused_whatever_else_it_holds() {
        assert_eq!(bad("format=2\n"), Fault::UnsupportedFormat);
        assert_eq!(
            bad(&text().replace("format=1", "format=01")),
            Fault::UnsupportedFormat
        );
        assert_eq!(
            bad(&format!(
                "{}critical.x=1\n",
                text().replace("format=1", "format=2")
            )),
            Fault::UnsupportedFormat
        );
    }

    #[test]
    fn another_product_or_package_is_refused() {
        assert_eq!(
            bad(&text().replace("product=matter-rs", "product=other")),
            Fault::WrongProduct
        );
        assert_eq!(
            bad(&text().replace("package=matter-rs", "package=bash")),
            Fault::WrongProduct
        );
    }

    #[test]
    fn what_is_no_manifest_is_refused_with_a_reason() {
        let good = text();
        let cases = [
            String::new(),
            "\n".to_owned(),
            good.trim_end().to_owned(),
            format!("{good}\n"),
            format!("{good}format=1\n"),
            format!("{good}Upper=1\n"),
            format!("{good}=1\n"),
            format!("{good}no equals sign\n"),
            good.replace("arch=arm64", "arch=mips"),
            good.replace("software_version=1002004", "software_version=0"),
            good.replace("software_version=1002004", "software_version=+5"),
            good.replace("software_version=1002004", "software_version=05"),
            good.replace("software_version=1002004", "software_version=4294967296"),
            good.replace("rollback_floor=1001001", "rollback_floor=-1"),
            good.replace("package_size=5", "package_size=18446744073709551616"),
            good.replace("package_size=5", "package_size= 5"),
            good.replace("version=1.2.3", "version=v1.2.3"),
            good.replace("version=1.2.3", "version=1.2.3 beta"),
            good.replace("version=1.2.3", "version="),
            good.replace("built=2027-01-05T10:00:00Z", "built=a b"),
            good.replace(&"ab".repeat(32), &"ab".repeat(31)),
            good.replace(&"ab".repeat(32), &"zz".repeat(32)),
            good.replace("arch=arm64\n", ""),
            good.replace('\n', "\r\n"),
            good.replace("built=", "built=\u{e4}"),
            format!("{good}{}=1\n", "x".repeat(5000)),
        ];
        for case in cases {
            assert!(
                matches!(bad(&case), Fault::BadManifest { .. }),
                "{case:?} gave {:?}",
                bad(&case)
            );
        }
        assert!(matches!(
            Manifest::parse(&[b'f', 0, b'\n']),
            Err(Fault::BadManifest { .. })
        ));
    }

    #[test]
    fn a_manifest_that_could_not_be_read_back_is_not_written() {
        for wrong in [
            Manifest {
                version: "one".into(),
                ..manifest()
            },
            Manifest {
                version: "1.2\n3".into(),
                ..manifest()
            },
            Manifest {
                built: "now\nformat=2".into(),
                ..manifest()
            },
            Manifest {
                software_version: 0,
                ..manifest()
            },
        ] {
            assert!(
                matches!(wrong.to_bytes(), Err(Fault::BadManifest { .. })),
                "{wrong:?}"
            );
        }
    }

    #[test]
    fn an_image_is_for_the_same_architecture_and_an_older_version_only() {
        let image = manifest();
        let on = |arch, installed| image.applies_to(&Target { arch, installed });
        assert_eq!(on(Architecture::Arm64, 1_002_003), Ok(()));
        assert_eq!(on(Architecture::Arm64, 1_001_001), Ok(()));
        assert_eq!(
            on(Architecture::Amd64, 1_002_003),
            Err(Fault::WrongArchitecture)
        );
        assert_eq!(
            on(Architecture::Armhf, 1_002_003),
            Err(Fault::WrongArchitecture)
        );
        assert_eq!(
            on(Architecture::Arm64, 1_002_004),
            Err(Fault::NotNewer {
                image: 1_002_004,
                installed: 1_002_004
            })
        );
        assert_eq!(
            on(Architecture::Arm64, 2_000_001),
            Err(Fault::NotNewer {
                image: 1_002_004,
                installed: 2_000_001
            })
        );
        assert_eq!(
            on(Architecture::Arm64, 1_001_000),
            Err(Fault::NoWayBack {
                floor: 1_001_001,
                installed: 1_001_000
            })
        );
    }
}
