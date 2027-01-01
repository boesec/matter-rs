//! `cargo xtask update-image` and `cargo xtask update-key`: the release tooling of the signed
//! update image (`matter-rs-update-image`).
//!
//! A private key reaches this program in exactly two ways: `update-key new` makes one and
//! writes it to a file, and `update-image build` reads one from an environment variable. It is
//! never taken from an argument (arguments are visible to every user of the machine), never
//! printed and never part of an error message.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args, Subcommand, ValueEnum};
use matter_rs_engine::update::ImageHeader;
use matter_rs_engine::{ProductId, VendorId};
use matter_rs_update_image::sign::{SecretKey, describe, seal};
use matter_rs_update_image::{
    Architecture, Fault, Trust, TrustedKey, Verified, package_version_of, sha256,
    software_version_of, verify_image,
};

/// The environment variable `update-image build` reads the private key from: 64 hexadecimal
/// digits, as `update-key new` writes them.
pub(crate) const KEY_VARIABLE: &str = "MATTER_RS_UPDATE_SIGNING_KEY";

/// A second key to sign with as well, while the signing key is being changed.
pub(crate) const SECOND_KEY_VARIABLE: &str = "MATTER_RS_UPDATE_SIGNING_KEY_2";

/// The vendor id and the product id in the header of an image: those of the starter
/// configuration, which a provider compares with what the node reports.
const VENDOR_ID: u16 = 0xFFF1;
const PRODUCT_ID: u16 = 0x8001;

/// SHA-256 in IANA's registry of hash functions, as the header of an image names it.
const DIGEST_SHA256: u8 = 1;

#[derive(Debug, Subcommand)]
pub(crate) enum ImageTask {
    /// Wrap a package into a signed update image. The private key is read from the
    /// environment variable `MATTER_RS_UPDATE_SIGNING_KEY` (and a second one, to sign with
    /// as well, from `MATTER_RS_UPDATE_SIGNING_KEY_2`); without it nothing is written.
    Build(BuildArgs),
    /// Check an update image: its signature against the release keys of this source, its
    /// manifest and its package. Exit code 1 when it is refused.
    Verify(VerifyArgs),
}

#[derive(Debug, Args)]
pub(crate) struct BuildArgs {
    /// The package file (.deb) the image carries.
    #[arg(long, value_name = "PATH")]
    package: PathBuf,
    /// The architecture the package is built for: amd64, arm64 or armhf.
    #[arg(long, value_name = "ARCH")]
    arch: String,
    /// The version of the release, as in the workspace manifest (1.2.3, 1.2.3-rc1).
    #[arg(long, value_name = "VERSION")]
    version: String,
    /// The lowest version an installation can go back to after this update; an older
    /// installation does not take the image.
    #[arg(long, value_name = "VERSION")]
    rollback_floor: String,
    /// When the image was built, as text [default: the time in `SOURCE_DATE_EPOCH`, or now, in UTC].
    #[arg(long, value_name = "TEXT")]
    built: Option<String>,
    /// The image file to write.
    #[arg(long, value_name = "PATH")]
    out: PathBuf,
}

#[derive(Debug, Args)]
pub(crate) struct VerifyArgs {
    /// The image file.
    image: PathBuf,
    /// Check against the public key in this file instead of the release keys (a `.public`
    /// file of `update-key new`); may be given more than once. For dry runs and tests: what
    /// passes this way is not a release.
    #[arg(long, value_name = "PATH")]
    test_key: Vec<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum KeyTask {
    /// Make a key pair for signing update images and write it into a directory outside of
    /// any git repository: the private key into a file only its owner can read, the public
    /// key beside it. Nothing is overwritten, and the private key is not shown.
    New(NewKeyArgs),
}

#[derive(Debug, Args)]
pub(crate) struct NewKeyArgs {
    /// The directory the two files are written into; created when missing.
    directory: PathBuf,
    /// What the key is for: `signing` is the key the release workflow signs with, `recovery`
    /// is the second release key, which is kept offline and never given to any service.
    #[arg(long, value_enum, default_value_t = KeyRole::Signing)]
    role: KeyRole,
}

/// What a release key is for. Both kinds are release keys to an installation; they differ in
/// where their private part is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum KeyRole {
    /// The key the release workflow signs every release with.
    Signing,
    /// The key that is kept offline, for the day the signing key is lost or has to go.
    Recovery,
}

impl KeyRole {
    const fn name(self) -> &'static str {
        match self {
            Self::Signing => "signing",
            Self::Recovery => "recovery",
        }
    }
}

/// Runs `update-image`.
pub(crate) fn image(task: &ImageTask) -> Result<(), String> {
    match task {
        ImageTask::Build(args) => {
            let keys = keys_from_environment()?;
            let built = match &args.built {
                Some(text) => text.clone(),
                None => utc_text(build_time()?),
            };
            let summary = build(args, &built, &keys)?;
            println!("{summary}");
            Ok(())
        }
        ImageTask::Verify(args) => {
            let summary = verify(args)?;
            println!("{summary}");
            Ok(())
        }
    }
}

/// Runs `update-key`.
pub(crate) fn key(task: &KeyTask) -> Result<(), String> {
    match task {
        KeyTask::New(args) => {
            let made = new_key(&args.directory, args.role)?;
            println!("{made}");
            Ok(())
        }
    }
}

/// The keys of the environment: the first is required, the second optional.
fn keys_from_environment() -> Result<Vec<SecretKey>, String> {
    let mut keys = Vec::new();
    for (variable, required) in [(KEY_VARIABLE, true), (SECOND_KEY_VARIABLE, false)] {
        // The text of the variable is wiped when it goes out of scope.
        let text = matter_rs_update_image::sign::Zeroizing::new(
            std::env::var(variable).unwrap_or_default(),
        );
        if text.trim().is_empty() {
            if required {
                return Err(format!(
                    "no signing key: the environment variable {variable} is not set. No image \
                     is written, because an image without a signature is no update image"
                ));
            }
            continue;
        }
        // The error names the variable and never its content.
        let key = SecretKey::from_hex(text.trim())
            .map_err(|error| format!("the environment variable {variable} holds {error}"))?;
        keys.push(key);
    }
    Ok(keys)
}

/// The time an image is said to be built at: `SOURCE_DATE_EPOCH` when it is set, so that a
/// build can be repeated, otherwise now.
fn build_time() -> Result<u64, String> {
    match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(text) => text
            .trim()
            .parse()
            .map_err(|_| String::from("SOURCE_DATE_EPOCH is not a number of seconds")),
        Err(_) => Ok(SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|since| since.as_secs())
            .unwrap_or_default()),
    }
}

/// Seconds since 1970 as `2027-01-15T08:00:00Z`.
fn utc_text(seconds: u64) -> String {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // The civil date of a day number, after Howard Hinnant's `civil_from_days`
    // (<https://howardhinnant.github.io/date_algorithms.html>), for days from 1970 on.
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

/// Builds the image of `args`, signed with `keys`, and says what was written.
fn build(args: &BuildArgs, built: &str, keys: &[SecretKey]) -> Result<String, String> {
    let arch = Architecture::from_debian(&args.arch).ok_or_else(|| {
        format!(
            "{} is no architecture an image can be for (amd64, arm64, armhf)",
            args.arch
        )
    })?;
    let software_version = software_version_of(&args.version)
        .ok_or_else(|| format!("{} is no version of a release", args.version))?;
    let rollback_floor = software_version_of(&args.rollback_floor)
        .ok_or_else(|| format!("{} is no version of a release", args.rollback_floor))?;
    if rollback_floor > software_version {
        return Err(format!(
            "the lowest version to go back to ({}) is newer than the release itself ({}): \
             nobody could install this image",
            args.rollback_floor, args.version
        ));
    }
    // The package manager's spelling of a pre-release, as the package is built with.
    let package_version = package_version_of(&args.version);
    let package =
        fs::read(&args.package).map_err(|error| format!("{}: {error}", args.package.display()))?;
    if package.is_empty() {
        return Err(format!("{}: the package is empty", args.package.display()));
    }

    let manifest = describe(
        &package,
        &package_version,
        software_version,
        arch,
        rollback_floor,
        built,
    );
    let signers: Vec<&SecretKey> = keys.iter().collect();
    let envelope = seal(&manifest, &signers).map_err(|fault| fault.to_string())?;
    let header = ImageHeader {
        vendor_id: VendorId::new(VENDOR_ID),
        product_id: ProductId::new(PRODUCT_ID),
        software_version,
        software_version_string: args.version.clone(),
        payload_size: (envelope.len() + package.len()) as u64,
        min_applicable_version: None,
        max_applicable_version: None,
        release_notes_url: None,
        digest_algorithm: DIGEST_SHA256,
        digest: sha256(&[&envelope, &package]).to_vec(),
        // Both follow from the encoding.
        payload_offset: 0,
        total_size: 0,
    };
    let mut file = header.to_bytes();
    file.extend_from_slice(&envelope);
    file.extend_from_slice(&package);

    // What was built must pass the check an installation makes, with the keys it was signed
    // with; a file that does not is not written.
    let publics: Vec<TrustedKey> = keys.iter().map(SecretKey::public).collect();
    let verified = verify_image(
        &mut file.as_slice(),
        file.len() as u64,
        &Trust::new(&publics, &[]),
    )
    .map_err(|fault| format!("the image that was built does not verify: {fault}"))?;
    fs::write(&args.out, &file).map_err(|error| format!("{}: {error}", args.out.display()))?;

    let release = Trust::release();
    let mut summary = format!(
        "wrote {} ({} bytes)\n{}",
        args.out.display(),
        file.len(),
        describe_verified(&verified)
    );
    for id in &verified.signed_by {
        let known = release.keys().iter().any(|key| key.id() == *id) && !release.is_revoked(*id);
        summary.push_str(if known {
            "\n  this key is a release key of this source"
        } else {
            "\n  NOT a release key of this source: no official build accepts this signature"
        });
    }
    Ok(summary)
}

/// What an accepted image is, for a person.
fn describe_verified(verified: &Verified) -> String {
    let manifest = &verified.manifest;
    let keys: Vec<String> = verified.signed_by.iter().map(ToString::to_string).collect();
    format!(
        "  package version {}, software version {}, {}\n  can be undone to software version {} \
         and newer\n  package of {} bytes at offset {}\n  built {}\n  signed with key {}",
        manifest.version,
        manifest.software_version,
        manifest.arch,
        manifest.rollback_floor,
        manifest.package_size,
        verified.package_offset,
        manifest.built,
        keys.join(", "),
    )
}

/// Checks the image of `args` and says what it is.
fn verify(args: &VerifyArgs) -> Result<String, String> {
    let mut test_keys = Vec::new();
    for path in &args.test_key {
        test_keys.push(read_public_key(path)?);
    }
    let trust = if test_keys.is_empty() {
        let release = Trust::release();
        if release.is_empty() {
            return Err(String::from(
                "this source has no release key yet, so no image can be accepted as a release \
                 (a dry run names its key with --test-key)",
            ));
        }
        release
    } else {
        Trust::new(&test_keys, &[])
    };
    let file = fs::File::open(&args.image)
        .map_err(|error| format!("{}: {error}", args.image.display()))?;
    let len = file
        .metadata()
        .map_err(|error| format!("{}: {error}", args.image.display()))?
        .len();
    let mut reader = std::io::BufReader::new(file);
    let verified = verify_image(&mut reader, len, &trust)
        .map_err(|fault: Fault| format!("{}: refused: {fault}", args.image.display()))?;
    let verdict = if test_keys.is_empty() {
        "accepted as a release"
    } else {
        "accepted under a TEST key given on the command line: this is NOT a release"
    };
    Ok(format!(
        "{}: {verdict}\n{}",
        args.image.display(),
        describe_verified(&verified)
    ))
}

/// The public key of a `.public` file: its first line that is no comment, 130 hexadecimal
/// digits.
fn read_public_key(path: &Path) -> Result<TrustedKey, String> {
    let text = fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .and_then(TrustedKey::from_hex)
        .filter(TrustedKey::is_valid)
        .ok_or_else(|| format!("{}: no public key in it", path.display()))
}

/// The git repository `directory` is in, if any: the nearest ancestor (or the directory
/// itself) that has a `.git` entry.
fn repository_of(directory: &Path) -> Option<&Path> {
    directory
        .ancestors()
        .find(|ancestor| ancestor.join(".git").symlink_metadata().is_ok())
}

/// Makes a key pair in `directory` and says where it is and what to do with it. The text
/// holds the public key and never the private one.
fn new_key(directory: &Path, role: KeyRole) -> Result<String, String> {
    let shown = directory.display();
    let created = !directory.exists();
    if created {
        fs::create_dir_all(directory).map_err(|error| format!("{shown}: {error}"))?;
    }
    let directory = directory
        .canonicalize()
        .map_err(|error| format!("{shown}: {error}"))?;
    if !directory.is_dir() {
        return Err(format!("{shown}: not a directory"));
    }
    if let Some(repository) = repository_of(&directory) {
        if created {
            // Only what was made here, and only when it is still empty.
            let _ = fs::remove_dir(&directory);
        }
        return Err(format!(
            "{shown} is inside the git repository {}: a private key must never be where it \
             can be committed. Choose a directory outside of every repository",
            repository.display()
        ));
    }
    if created {
        restrict_directory(&directory)?;
    }

    let key = SecretKey::generate().map_err(|error| error.to_string())?;
    let public = key.public();
    let id = public.id();
    let name = role.name();
    let secret_path = directory.join(format!("matter-rs-update-{name}-key-{id}.secret"));
    let public_path = directory.join(format!("matter-rs-update-{name}-key-{id}.public"));
    let source_line = source_line(&public);

    {
        let mut file = create_private(&secret_path)?;
        let digits = key.to_hex();
        file.write_all(digits.as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.sync_all())
            .map_err(|error| format!("{}: {error}", secret_path.display()))?;
    }
    let public_text = format!(
        "# Public key for signing matter-rs update images: the {name} key, key id {id}.\n\
         # The line for RELEASE_KEYS in crates/update-image/src/keys.rs:\n\
         #   {source_line}\n\
         {}\n",
        public.to_hex()
    );
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&public_path)
        .map_err(|error| format!("{}: {error}", public_path.display()))?;
    file.write_all(public_text.as_bytes())
        .map_err(|error| format!("{}: {error}", public_path.display()))?;

    let keeping = match role {
        KeyRole::Signing => format!(
            "This is the SIGNING key: the release workflow signs every release with it.\n\
             Give it to the workflow as the secret UPDATE_SIGNING_KEY of the environment\n\
             `release`, once that environment is limited to the tags `v*` (doc/self-update.md):\n\
             \x20 gh secret set UPDATE_SIGNING_KEY --env release < {}\n\
             Never as a secret of the repository, which every workflow run could read.\n\
             Keep a copy somewhere safe and offline. Never commit it, paste it into a chat\n\
             or pass it as an argument.",
            secret_path.display()
        ),
        KeyRole::Recovery => String::from(
            "This is the RECOVERY key. It NEVER goes to GitHub or to any other service, and\n\
             onto no machine that is online more than it has to be: move the file to offline\n\
             storage now and keep a second copy in another place. It signs a release by hand\n\
             on the day the signing key is lost or has to be replaced, and is of no use to\n\
             anybody until then.",
        ),
    };
    Ok(format!(
        "made the {name} key, key id {id}\n\
         \x20 private key: {}\n\
         \x20 public key:  {}\n\
         \n\
         The private key is in no other place.\n\
         {keeping}\n\
         \n\
         The public key goes into the source, into RELEASE_KEYS in\n\
         crates/update-image/src/keys.rs:\n\
         \x20 {source_line}",
        secret_path.display(),
        public_path.display(),
    ))
}

/// The line that makes `key` a release key in the source.
fn source_line(key: &TrustedKey) -> String {
    let bytes: Vec<String> = key
        .sec1()
        .iter()
        .map(|byte| format!("0x{byte:02x}"))
        .collect();
    format!("TrustedKey::from_sec1([{}]),", bytes.join(", "))
}

/// Creates the file of a private key: it must not exist, and only its owner can read it.
fn create_private(path: &Path) -> Result<fs::File, String> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .open(path)
        .map_err(|error| format!("{}: {error}", path.display()))
}

/// Closes a directory made here to everybody but its owner.
#[cfg(unix)]
fn restrict_directory(directory: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("{}: {error}", directory.display()))
}

/// Where the system has no such modes, the directory is left as it was made.
#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps, reason = "the same signature as on Unix")]
fn restrict_directory(_directory: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    use matter_rs_engine::update::{DeviceFirmware, ImageHeader};
    use matter_rs_engine::{ProductId, VendorId};
    use matter_rs_update_image::sign::SecretKey;
    use matter_rs_update_image::{Architecture, Trust, software_version_of, verify_image};

    use super::{
        BuildArgs, KeyRole, VerifyArgs, build, read_public_key, repository_of, utc_text, verify,
    };

    /// A signing key in `directory`, as most tests need one.
    fn new_key(directory: &Path) -> Result<String, String> {
        super::new_key(directory, KeyRole::Signing)
    }

    /// A key for these tests only: its digits are public.
    const TEST_KEY: &str = "00000000000000000000000000000000000000000000000000000000000000c3";

    /// A directory of its own for a test, outside of every repository, removed at the end.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "matter-rs-xtask-{name}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("a scratch directory");
            assert!(
                repository_of(&path.canonicalize().expect("a path")).is_none(),
                "the temporary directory of this system is inside a git repository"
            );
            Self(path)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn build_args(scratch: &Scratch, version: &str, floor: &str) -> BuildArgs {
        let package = scratch.path("package.deb");
        fs::write(&package, b"not a package: bytes for a test").expect("a package");
        BuildArgs {
            package,
            arch: "arm64".into(),
            version: version.into(),
            rollback_floor: floor.into(),
            built: None,
            out: scratch.path("image.ota"),
        }
    }

    fn entries(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(directory)
            .expect("a directory")
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn seconds_become_a_date() {
        assert_eq!(utc_text(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_text(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc_text(1_800_000_000), "2027-01-15T08:00:00Z");
        assert_eq!(
            utc_text(1_800_000_000 + 86_399 - 8 * 3_600),
            "2027-01-15T23:59:59Z"
        );
    }

    #[test]
    fn a_built_image_is_a_matter_image_with_our_signed_payload() {
        let scratch = Scratch::new("build");
        let args = build_args(&scratch, "1.2.3-rc1", "1.1.0");
        let key = SecretKey::from_hex(TEST_KEY).expect("a key");
        let summary = build(&args, "2027-01-15T08:00:00Z", &[key]).expect("an image");
        assert!(summary.contains("NOT a release key"), "{summary}");
        assert!(
            !summary.contains(TEST_KEY) && !summary.contains("c3\n"),
            "{summary}"
        );

        let file = fs::read(&args.out).expect("the image");
        // A provider reads the header: the product of the starter configuration, the number
        // and the text of the release, and the digest of the payload.
        let header = ImageHeader::parse(&file).expect("a Matter OTA header");
        assert_eq!(header.total_size, file.len() as u64);
        assert_eq!(header.software_version, 1_002_004);
        assert_eq!(header.software_version_string, "1.2.3-rc1");
        let payload = &file[usize::try_from(header.payload_offset).expect("small")..];
        assert_eq!(header.digest, matter_rs_update_image::sha256(&[payload]));
        let installed = DeviceFirmware {
            vendor_id: VendorId::new(0xFFF1),
            product_id: ProductId::new(0x8001),
            software_version: 1_002_003,
        };
        assert_eq!(header.check(&installed, 1_002_004), Ok(()));

        // An installation reads the payload.
        let public = [SecretKey::from_hex(TEST_KEY).expect("a key").public()];
        let verified = verify_image(
            &mut file.as_slice(),
            file.len() as u64,
            &Trust::new(&public, &[]),
        )
        .expect("accepted");
        assert_eq!(verified.manifest.version, "1.2.3~rc1");
        assert_eq!(verified.manifest.software_version, 1_002_004);
        assert_eq!(verified.manifest.arch, Architecture::Arm64);
        assert_eq!(
            verified.manifest.rollback_floor,
            software_version_of("1.1.0").expect("a version")
        );
        assert_eq!(verified.manifest.built, "2027-01-15T08:00:00Z");
        assert_eq!(
            &file[usize::try_from(verified.package_offset).expect("small")..],
            b"not a package: bytes for a test"
        );
    }

    #[test]
    fn nothing_is_written_for_what_is_no_release() {
        let scratch = Scratch::new("refuse");
        let key = || vec![SecretKey::from_hex(TEST_KEY).expect("a key")];
        let good = || build_args(&scratch, "1.2.3", "1.2.0");
        let cases = [
            (
                BuildArgs {
                    arch: "mips".into(),
                    ..good()
                },
                "no architecture",
            ),
            (
                BuildArgs {
                    version: "one".into(),
                    ..good()
                },
                "no version",
            ),
            (
                BuildArgs {
                    rollback_floor: "x".into(),
                    ..good()
                },
                "no version",
            ),
            (
                BuildArgs {
                    rollback_floor: "1.2.4".into(),
                    ..good()
                },
                "newer than the release",
            ),
            (
                BuildArgs {
                    package: scratch.path("missing.deb"),
                    ..good()
                },
                "missing.deb",
            ),
        ];
        for (args, expected) in cases {
            let error = build(&args, "now", &key()).expect_err("refused");
            assert!(error.contains(expected), "{error}");
            assert!(!args.out.exists());
        }
        let error = build(&good(), "now", &[]).expect_err("no key, no image");
        assert!(error.contains("no signature"), "{error}");
        let error = build(&good(), "not a\ntime", &key()).expect_err("refused");
        assert!(error.contains("build time"), "{error}");
        fs::write(scratch.path("package.deb"), b"").expect("an empty file");
        let empty = BuildArgs {
            package: scratch.path("package.deb"),
            ..good()
        };
        // `good()` wrote the package again, so write the empty one after it.
        fs::write(&empty.package, b"").expect("an empty file");
        assert!(
            build(&empty, "now", &key())
                .expect_err("refused")
                .contains("empty")
        );
        assert!(!scratch.path("image.ota").exists());
    }

    #[test]
    fn a_new_key_pair_signs_an_image_its_public_file_verifies() {
        let scratch = Scratch::new("key");
        let directory = scratch.path("keys");
        let said = new_key(&directory).expect("a key pair");
        let names = entries(&directory);
        assert_eq!(names.len(), 2, "{names:?}");
        let public_path = directory.join(
            names
                .iter()
                .find(|name| name.ends_with(".public"))
                .expect("public"),
        );
        let secret_path = directory.join(
            names
                .iter()
                .find(|name| name.ends_with(".secret"))
                .expect("secret"),
        );

        // The private key is 64 digits in its file, and nowhere in what is printed or in the
        // public file.
        let secret = fs::read_to_string(&secret_path).expect("the private key");
        assert_eq!(secret.len(), 65);
        assert!(secret.ends_with('\n'));
        let digits = secret.trim();
        assert!(!said.contains(digits), "the private key was printed");
        assert!(
            !fs::read_to_string(&public_path)
                .expect("public")
                .contains(digits)
        );
        assert!(said.contains("UPDATE_SIGNING_KEY"));

        // The pair belongs together, and the line for the source names the same key.
        let key = SecretKey::from_hex(digits).expect("a key");
        let public = read_public_key(&public_path).expect("a public key");
        assert_eq!(key.public(), public);
        assert!(said.contains(&format!("key id {}", public.id())));
        assert!(said.contains(&super::source_line(&public)));
        assert!(
            names
                .iter()
                .all(|name| name.contains(&public.id().to_string()))
        );

        // An image signed with it passes with its public file, and not as a release.
        let args = build_args(&scratch, "0.3.0", "0.3.0");
        build(&args, "now", &[key]).expect("an image");
        let with_key = VerifyArgs {
            image: args.out.clone(),
            test_key: vec![public_path],
        };
        let verdict = verify(&with_key).expect("accepted");
        assert!(verdict.contains("NOT a release"), "{verdict}");
        let as_release = VerifyArgs {
            image: args.out.clone(),
            test_key: vec![],
        };
        assert!(
            verify(&as_release).is_err(),
            "a key made in a test is no release key"
        );

        // Another key does not verify it, and a changed image is refused.
        let other = scratch.path("other");
        new_key(&other).expect("a key pair");
        let other_public = other.join(
            entries(&other)
                .into_iter()
                .find(|name| name.ends_with(".public"))
                .expect("public"),
        );
        let error = verify(&VerifyArgs {
            image: args.out.clone(),
            test_key: vec![other_public],
        })
        .expect_err("refused");
        assert!(error.contains("unknown key"), "{error}");
        let mut bytes = fs::read(&args.out).expect("the image");
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        fs::write(&args.out, bytes).expect("written");
        let error = verify(&with_key).expect_err("refused");
        assert!(error.contains("digest mismatch"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn the_private_key_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = Scratch::new("mode");
        let directory = scratch.path("keys");
        new_key(&directory).expect("a key pair");
        let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode(&directory), 0o700);
        for name in entries(&directory) {
            if name.ends_with(".secret") {
                assert_eq!(mode(&directory.join(&name)), 0o600, "{name}");
            }
        }
    }

    #[test]
    fn no_key_is_made_inside_a_git_repository() {
        let scratch = Scratch::new("repository");
        // A repository: a directory with a `.git` entry, as a checkout has (a directory) or
        // a worktree (a file).
        for (name, as_file) in [("checkout", false), ("worktree", true)] {
            let repository = scratch.path(name);
            fs::create_dir_all(&repository).expect("a directory");
            if as_file {
                fs::write(repository.join(".git"), "gitdir: elsewhere\n").expect("a file");
            } else {
                fs::create_dir(repository.join(".git")).expect("a directory");
            }
            for inside in [repository.clone(), repository.join("deep/down/keys")] {
                let error = new_key(&inside).expect_err("refused");
                assert!(error.contains("inside the git repository"), "{error}");
            }
            assert!(
                !repository.join("deep/down/keys").exists(),
                "the directory was left behind"
            );
            let left = entries(&repository);
            assert!(
                left.iter().all(|name| !name.contains("update-key")),
                "{left:?}"
            );
        }
        // The checkout these tests were compiled in is one, when it is a git checkout at all.
        let root = crate::test_root();
        if root.join(".git").exists() {
            assert!(new_key(&root.join("target")).is_err());
        }
    }

    #[test]
    fn the_two_kinds_of_key_are_told_apart_by_name_and_by_what_is_said() {
        let scratch = Scratch::new("roles");
        let directory = scratch.path("keys");
        let signing = super::new_key(&directory, KeyRole::Signing).expect("a key pair");
        let recovery = super::new_key(&directory, KeyRole::Recovery).expect("a key pair");
        assert!(
            signing.contains("SIGNING key")
                && signing.contains("gh secret set UPDATE_SIGNING_KEY --env release < "),
            "{signing}"
        );
        assert!(recovery.contains("RECOVERY key") && recovery.contains("NEVER goes to GitHub"));
        assert!(!recovery.contains("gh secret set"), "{recovery}");
        let names = entries(&directory);
        assert_eq!(
            names
                .iter()
                .filter(|name| name.contains("-signing-key-"))
                .count(),
            2
        );
        assert_eq!(
            names
                .iter()
                .filter(|name| name.contains("-recovery-key-"))
                .count(),
            2
        );
        for name in names.iter().filter(|name| name.ends_with(".public")) {
            let text = fs::read_to_string(directory.join(name)).expect("public");
            let role = if name.contains("recovery") {
                "recovery"
            } else {
                "signing"
            };
            assert!(text.contains(&format!("the {role} key")), "{text}");
            assert!(read_public_key(&directory.join(name)).is_ok());
        }
    }

    #[test]
    fn a_second_key_goes_beside_the_first_and_nothing_is_overwritten() {
        let scratch = Scratch::new("twice");
        let directory = scratch.path("keys");
        new_key(&directory).expect("a key pair");
        let first = entries(&directory);
        let contents: Vec<Vec<u8>> = first
            .iter()
            .map(|name| fs::read(directory.join(name)).expect("read"))
            .collect();
        new_key(&directory).expect("a second key pair");
        let both = entries(&directory);
        assert_eq!(both.len(), 4, "{both:?}");
        for (name, content) in first.iter().zip(contents) {
            assert_eq!(
                fs::read(directory.join(name)).expect("read"),
                content,
                "{name} changed"
            );
        }
        // A file that is in the way is kept, and the making fails.
        let file = super::create_private(&directory.join(&first[0]));
        assert!(file.is_err(), "an existing file was opened for writing");
        // A path that is a file is no directory to write into.
        let error = new_key(&directory.join(&first[0])).expect_err("refused");
        assert!(error.contains("not a directory"), "{error}");
    }
}
