//! The real machine: a Debian system with systemd.
//!
//! Every program is called by its full path, with an empty environment but a fixed `PATH`
//! for the maintainer scripts, the locale `C` and no terminal. What the service wrote is
//! taken through [`intake`](crate::intake); everything the helper writes is in its own
//! directory, which belongs to root:
//!
//! ```text
//! /var/lib/matter-rs-update/          0711
//!   status.json                       0644, for everyone
//!   journal, failed                   0600
//!   work/                             0700: staged, update.deb, rollback.deb
//!   preflight/                        0755, only while the new program checks the configuration
//! ```

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use matter_rs_update_image::{Architecture, PACKAGE};

use crate::alive::{Alive, MAX_ALIVE_LEN};
use crate::intake::DropBox;
use crate::journal::{MAX_JOURNAL_LEN, Phase};
use crate::system::{
    Ineligible, InstallOutcome, Installation, PackageFields, PackageSink, PackageState, Refusal,
    Service, System, Which,
};
use crate::text::is_version;
use crate::tools;

/// The largest offer the helper copies. A package of matter-rs has a few megabytes.
pub const MAX_OFFER_LEN: u64 = 128 * 1024 * 1024;

/// The name of an offer in the directory of offers.
pub const OFFER: &str = "offer.ota";

/// The name of the sign of life in the directory of offers.
pub const ALIVE: &str = "alive";

/// The unit of the service.
const SERVICE_UNIT: &str = "matter-rs.service";

/// How much of what the package manager printed is read back.
const MAX_SAID: u64 = 64 * 1024;

/// How long the new program may take to check the configuration.
const PREFLIGHT_SECONDS: u32 = 60;

/// Where everything is. [`Layout::system`] is the only one a helper uses; the tests of the
/// file handling make their own in a directory of theirs.
#[derive(Debug, Clone)]
pub struct Layout {
    /// The state directory of the service. Its parent belongs to root.
    pub state: PathBuf,
    /// The directory in it where the service puts an offer and its sign of life.
    pub offers: &'static str,
    /// The helper's own directory.
    pub home: PathBuf,
    /// The configuration the service runs with.
    pub config: PathBuf,
    /// The program of the service, as the package installs it.
    pub program: PathBuf,
    /// The helper, as the package installs it.
    pub helper: PathBuf,
    /// The user and group the service runs as.
    pub user: &'static str,
}

impl Layout {
    /// The places on an installed system.
    #[must_use]
    pub fn system() -> Self {
        Self {
            state: PathBuf::from("/var/lib/matter-rs"),
            offers: "self-update",
            home: PathBuf::from("/var/lib/matter-rs-update"),
            config: PathBuf::from("/etc/matter-rs/config.toml"),
            program: PathBuf::from("/usr/bin/matter-rs"),
            helper: PathBuf::from("/usr/lib/matter-rs/matter-rs-update"),
            user: "matter-rs",
        }
    }

    /// The status file.
    #[must_use]
    pub fn status(&self) -> PathBuf {
        self.home.join("status.json")
    }

    /// The list of failed versions.
    #[must_use]
    pub fn failed(&self) -> PathBuf {
        self.home.join("failed")
    }

    fn journal(&self) -> PathBuf {
        self.home.join("journal")
    }

    fn work(&self) -> PathBuf {
        self.home.join("work")
    }

    fn preflight(&self) -> PathBuf {
        self.home.join("preflight")
    }

    fn staged(&self) -> PathBuf {
        self.work().join("staged")
    }

    fn package(&self, which: Which) -> PathBuf {
        self.work().join(match which {
            Which::Update => "update.deb",
            Which::WayBack => "rollback.deb",
        })
    }
}

/// The machine the helper runs on.
#[derive(Debug)]
pub struct RealSystem {
    layout: Layout,
    started: Instant,
    /// Whether the helper stops at a step a test names; never in a release.
    #[cfg(feature = "insecure-test-build")]
    test_pause: bool,
}

impl RealSystem {
    /// The machine with its files at `layout`.
    #[must_use]
    pub fn new(layout: Layout) -> Self {
        Self {
            layout,
            started: Instant::now(),
            #[cfg(feature = "insecure-test-build")]
            test_pause: false,
        }
    }

    /// The same machine, on which the helper stops when the file `test-pause-at` in its
    /// directory names the phase its journal has just reached, so that a test can take the
    /// power away at that point. The file is removed first, so the helper goes on when it
    /// is started again.
    #[cfg(feature = "insecure-test-build")]
    #[must_use]
    pub fn with_test_pause(mut self) -> Self {
        self.test_pause = true;
        self
    }

    /// Makes the helper's directories, with their modes whatever the umask is.
    ///
    /// # Errors
    ///
    /// When they cannot be made, or something else has their names.
    pub fn prepare_home(&self) -> io::Result<()> {
        directory(&self.layout.home, 0o711)?;
        directory(&self.layout.work(), 0o700)
    }

    fn offers(&self) -> Result<Option<DropBox>, Refusal> {
        DropBox::open(&self.layout.state, self.layout.offers)
    }

    /// Runs a program and returns its exit status and what it printed, or `None` when it
    /// could not be started.
    fn ask(program: &str, arguments: &[&str]) -> Option<(Option<i32>, String)> {
        let output = command(program)
            .args(arguments)
            .stderr(Stdio::null())
            .output()
            .ok()?;
        Some((
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
        ))
    }

    /// Runs a program whose output goes to the log, and says whether it ended with 0.
    fn tell(program: &str, arguments: &[&str]) -> bool {
        command(program)
            .args(arguments)
            .status()
            .is_ok_and(|status| status.success())
    }

    fn query_state(&self) -> (PackageState, Option<String>) {
        let Some((Some(0), output)) = Self::ask(
            "/usr/bin/dpkg-query",
            &[
                "-W",
                "-f",
                "${db:Status-Abbrev}\t${Version}\t${Architecture}\n",
                PACKAGE,
            ],
        ) else {
            return (PackageState::Unfinished, None);
        };
        let (state, architecture) = tools::package_state(&output);
        (state, architecture.map(str::to_owned))
    }

    /// The way back: a package of the installed version, built from the installed files.
    fn repack(&self) -> Result<(), String> {
        let tree = self.layout.work().join("repack");
        let _ = fs::remove_dir_all(&tree);
        let said = |what: &str, error: &io::Error| format!("{what}: {}", error.kind());
        directory(&tree, 0o755).map_err(|error| said("the work directory", &error))?;
        let control = tree.join("DEBIAN");
        directory(&control, 0o755).map_err(|error| said("the work directory", &error))?;

        match Self::ask(
            "/usr/bin/dpkg-query",
            &["-W", "-f", "${Conffiles}", PACKAGE],
        ) {
            Some((Some(0), conffiles)) if conffiles.trim().is_empty() => {}
            Some((Some(0), _)) => {
                return Err("the installed package has configuration files of its own".into());
            }
            _ => return Err("the package manager does not answer".into()),
        }
        let Some((Some(0), listed)) = Self::ask("/usr/bin/dpkg-query", &["-L", PACKAGE]) else {
            return Err("the package manager does not list the files of the package".into());
        };
        let paths = tools::listed_paths(&listed)
            .ok_or("the list of files of the package has lines that are no paths")?;
        let mut left_out = 0_usize;
        for path in paths {
            if mirror(Path::new(path), &tree)? == Mirrored::LeftOut {
                left_out += 1;
            }
        }
        if left_out > 0 {
            eprintln!(
                "the way back is built without {left_out} paths of documentation that the \
                 package manager never installed here"
            );
        }

        let Some((Some(0), status)) = Self::ask("/usr/bin/dpkg-query", &["-s", PACKAGE]) else {
            return Err("the package manager does not describe the package".into());
        };
        let fields: String = status
            .lines()
            .filter(|line| !line.starts_with("Status:"))
            .flat_map(|line| [line, "\n"])
            .collect();
        write_new(&control.join("control"), fields.as_bytes(), 0o644)
            .map_err(|error| said("the control file", &error))?;
        for (script, mode) in [
            ("preinst", 0o755),
            ("postinst", 0o755),
            ("prerm", 0o755),
            ("postrm", 0o755),
            ("md5sums", 0o644),
            ("triggers", 0o644),
        ] {
            let source = PathBuf::from(format!("/var/lib/dpkg/info/{PACKAGE}.{script}"));
            match fs::read(&source) {
                Ok(bytes) => write_new(&control.join(script), &bytes, mode)
                    .map_err(|error| said("a maintainer script", &error))?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(said("a maintainer script", &error)),
            }
        }

        let target = self.layout.package(Which::WayBack);
        let part = target.with_extension("deb.part");
        let _ = fs::remove_file(&part);
        let built = Self::tell(
            "/usr/bin/dpkg-deb",
            &[
                "--root-owner-group",
                "--build",
                &tree.to_string_lossy(),
                &part.to_string_lossy(),
            ],
        );
        let _ = fs::remove_dir_all(&tree);
        if !built {
            return Err("dpkg-deb could not build the package".into());
        }
        durable_rename(&part, &target).map_err(|error| said("the package", &error))
    }

    /// Takes the program of the service out of the new package into a directory the user
    /// of the service can read.
    fn unpack_program(&self) -> Result<PathBuf, String> {
        let unpacked = self.layout.work().join("unpacked");
        let _ = fs::remove_dir_all(&unpacked);
        let extracted = Self::tell(
            "/usr/bin/dpkg-deb",
            &[
                "--extract",
                &self.layout.package(Which::Update).to_string_lossy(),
                &unpacked.to_string_lossy(),
            ],
        );
        let result = (|| {
            if !extracted {
                return Err("the package cannot be unpacked".to_owned());
            }
            let relative = self
                .layout
                .program
                .strip_prefix("/")
                .map_err(|_| "the path of the program".to_owned())?;
            let source = unpacked.join(relative);
            let is_file = fs::symlink_metadata(&source).is_ok_and(|meta| meta.is_file());
            if !is_file {
                return Err("the package has no program of the service".to_owned());
            }
            let home = self.layout.preflight();
            let _ = fs::remove_dir_all(&home);
            directory(&home, 0o755).map_err(|error| error.kind().to_string())?;
            let program = home.join("matter-rs");
            let bytes = fs::read(&source).map_err(|error| error.kind().to_string())?;
            write_new(&program, &bytes, 0o755).map_err(|error| error.kind().to_string())?;
            Ok(program)
        })();
        let _ = fs::remove_dir_all(&unpacked);
        result
    }
}

/// A command with nothing inherited but the standard streams.
fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .current_dir("/")
        .stdin(Stdio::null());
    command
}

/// Makes `path` a directory with `mode`. Something else of that name is an error; an
/// existing directory gets the mode.
fn directory(path: &Path, mode: u32) -> io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(path)?.is_dir() {
                return Err(io::Error::from(io::ErrorKind::NotADirectory));
            }
        }
        Err(error) => return Err(error),
    }
    fs::set_permissions(path, Permissions::from_mode(mode))
}

/// Writes a new file with `mode`, whatever the umask is. An existing file is replaced.
fn write_new(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let _ = fs::remove_file(path);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)?;
    file.write_all(bytes)?;
    file.set_permissions(Permissions::from_mode(mode))?;
    file.sync_all()
}

/// Makes the directory entry of `path` durable.
fn sync_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) => File::open(parent)?.sync_all(),
        None => Ok(()),
    }
}

/// Gives a file that is written and synced its final name, durably.
fn durable_rename(from: &Path, to: &Path) -> io::Result<()> {
    File::open(from)?.sync_all()?;
    fs::rename(from, to)?;
    sync_parent(to)
}

/// Replaces `path` by a file with `bytes` so that after a power loss it has the old or the
/// new content, never a part.
fn replace(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let mut name = path.as_os_str().to_owned();
    name.push(".new");
    let new = PathBuf::from(name);
    write_new(&new, bytes, mode)?;
    fs::rename(&new, path)?;
    sync_parent(path)
}

/// What became of one path of the installed package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mirrored {
    /// It is in the tree.
    Taken,
    /// It is not on the system and may be missing there; the way back goes without it.
    LeftOut,
}

/// Puts one path of the installed package into the tree the way back is built from.
/// Directories are made as directories, also where the system reaches them through a link
/// (`/lib` on a system with a merged `/usr`); only regular files of root are copied. A path
/// the package manager lists but never installed (see [`tools::may_be_missing`]) is left
/// out.
fn mirror(path: &Path, tree: &Path) -> Result<Mirrored, String> {
    let refuse = |what: &str| Err(format!("{}: {what}", path.display()));
    let Ok(relative) = path.strip_prefix("/") else {
        return refuse("not an absolute path");
    };
    if relative.as_os_str().is_empty() {
        return Ok(Mirrored::Taken);
    }
    let target = tree.join(relative);
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                && path.to_str().is_some_and(tools::may_be_missing) =>
        {
            return Ok(Mirrored::LeftOut);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return refuse("a file of the installed package is missing");
        }
        Err(error) => return refuse(&error.kind().to_string()),
    };
    let is_directory = meta.is_dir()
        || (meta.file_type().is_symlink() && fs::metadata(path).is_ok_and(|meta| meta.is_dir()));
    if is_directory {
        let mode = fs::metadata(path).map_or(0o755, |meta| meta.mode() & 0o7777);
        return fs::create_dir_all(&target)
            .and_then(|()| fs::set_permissions(&target, Permissions::from_mode(mode)))
            .map(|()| Mirrored::Taken)
            .map_err(|error| format!("{}: {}", path.display(), error.kind()));
    }
    if !meta.is_file() {
        return refuse("neither a regular file nor a directory");
    }
    if meta.uid() != 0 {
        return refuse("does not belong to root");
    }
    let copy = || -> io::Result<()> {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = fs::read(path)?;
        write_new(&target, &bytes, meta.mode() & 0o7777)
    };
    copy()
        .map(|()| Mirrored::Taken)
        .map_err(|error| format!("{}: {}", path.display(), error.kind()))
}

/// The package cut out of the image, under a name nothing installs until it is kept.
struct FileSink {
    file: Option<File>,
    part: PathBuf,
    target: PathBuf,
}

impl Write for FileSink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match &mut self.file {
            Some(file) => file.write(bytes),
            None => Err(io::Error::from(io::ErrorKind::BrokenPipe)),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.file {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

impl PackageSink for FileSink {
    fn keep(mut self: Box<Self>) -> io::Result<()> {
        let file = self
            .file
            .take()
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
        file.sync_all()?;
        drop(file);
        fs::rename(&self.part, &self.target)?;
        sync_parent(&self.target)
    }
}

impl Drop for FileSink {
    fn drop(&mut self) {
        if self.file.take().is_some() {
            let _ = fs::remove_file(&self.part);
        }
    }
}

impl System for RealSystem {
    fn installation(&mut self) -> Result<Installation, Ineligible> {
        if !Path::new("/run/systemd/system").is_dir() {
            return Err(Ineligible::NoSystemd);
        }
        let (PackageState::Installed(version), Some(architecture)) = self.query_state() else {
            return Err(Ineligible::NotFromPackage);
        };
        let program = self.layout.program.to_string_lossy().into_owned();
        let owner = Self::ask("/usr/bin/dpkg-query", &["-S", &program]);
        let ours = format!("{PACKAGE}: {program}");
        if !owner.is_some_and(|(status, output)| status == Some(0) && output.trim() == ours) {
            return Err(Ineligible::NotFromPackage);
        }
        let shown = Self::ask(
            "/usr/bin/systemctl",
            &["show", "-p", "ExecStart", SERVICE_UNIT],
        );
        let runs_program =
            shown.is_some_and(|(_, output)| tools::exec_start_paths(&output) == [program.as_str()]);
        if !runs_program {
            return Err(Ineligible::ChangedUnit);
        }
        let arch = Architecture::from_debian(&architecture).ok_or(Ineligible::Architecture)?;
        Ok(Installation { version, arch })
    }

    fn package_state(&mut self) -> PackageState {
        self.query_state().0
    }

    fn stage_offer(&mut self) -> Result<Option<u64>, Refusal> {
        let failed = |error: &io::Error| Refusal::new("helper failed", format!("{}", error.kind()));
        let Some(offers) = self.offers()? else {
            return Ok(None);
        };
        self.prepare_home().map_err(|error| failed(&error))?;
        // Whatever an earlier start left.
        self.clear_work();
        let part = self.layout.work().join("staged.part");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&part)
            .map_err(|error| failed(&error))?;
        let copied = offers.copy_to(OFFER, MAX_OFFER_LEN, &mut file);
        drop(file);
        match copied {
            Ok(Some(length)) => {
                durable_rename(&part, &self.layout.staged()).map_err(|error| failed(&error))?;
                Ok(Some(length))
            }
            other => {
                let _ = fs::remove_file(&part);
                other
            }
        }
    }

    fn remove_offer(&mut self) -> bool {
        // A link in place of the directory was removed when it was found.
        if let Ok(Some(offers)) = self.offers() {
            offers.remove(OFFER);
        }
        !self.offer_lies()
    }

    fn offer_lies(&mut self) -> bool {
        // By its path: nothing is opened, and who changes the way there changes only how
        // long the helper waits.
        let offer = self.layout.state.join(self.layout.offers).join(OFFER);
        fs::symlink_metadata(offer).is_ok()
    }

    fn staged(&mut self) -> io::Result<(Box<dyn Read>, u64)> {
        let file = File::open(self.layout.staged())?;
        let length = file.metadata()?.len();
        Ok((Box::new(file), length))
    }

    fn package_sink(&mut self) -> io::Result<Box<dyn PackageSink>> {
        let target = self.layout.package(Which::Update);
        let part = target.with_extension("deb.part");
        let _ = fs::remove_file(&part);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&part)?;
        Ok(Box::new(FileSink {
            file: Some(file),
            part,
            target,
        }))
    }

    fn package_fields(&mut self) -> Result<PackageFields, String> {
        let package = self.layout.package(Which::Update);
        let asked = Self::ask(
            "/usr/bin/dpkg-deb",
            &[
                "--field",
                &package.to_string_lossy(),
                "Package",
                "Version",
                "Architecture",
            ],
        );
        match asked {
            Some((Some(0), output)) => tools::package_fields(&output)
                .ok_or_else(|| "the package does not say what it is".to_owned()),
            _ => Err("the package manager cannot read the package".to_owned()),
        }
    }

    fn is_newer(&mut self, candidate: &str, installed: &str) -> bool {
        is_version(candidate)
            && is_version(installed)
            && Self::tell(
                "/usr/bin/dpkg",
                &["--compare-versions", candidate, "gt", installed],
            )
    }

    fn free_space(&mut self) -> io::Result<u64> {
        let mut least = u64::MAX;
        for place in [self.layout.home.as_path(), Path::new("/usr")] {
            let stat = rustix::fs::statvfs(place)?;
            least = least.min(stat.f_bavail.saturating_mul(stat.f_frsize));
        }
        Ok(least)
    }

    fn build_way_back(&mut self) -> Result<(), String> {
        self.repack()
    }

    fn preflight(&mut self) -> Result<(), String> {
        let program = self.unpack_program()?;
        let user = format!("User={}", self.layout.user);
        let group = format!("Group={}", self.layout.user);
        let limit = format!("RuntimeMaxSec={PREFLIGHT_SECONDS}");
        // A name of its own for every start: when the helper was stopped during this check
        // and is started again at once, the unit of the earlier start may still run, and a
        // fixed name would be taken.
        let name = format!(
            "matter-rs-update-preflight-{}",
            self.nonce().map_or_else(
                |_| format!(
                    "{}-{}",
                    std::process::id(),
                    self.started.elapsed().as_nanos()
                ),
                crate::text::nonce_text
            )
        );
        let unit = format!("--unit={name}");
        // A unit of its own, started by systemd: the new program runs as the user of the
        // service, never as root, and the helper needs no right to become that user.
        let status = command("/usr/bin/systemd-run")
            .args([
                "--quiet",
                "--wait",
                "--collect",
                &unit,
                "-p",
                &user,
                "-p",
                &group,
                "-p",
                "NoNewPrivileges=yes",
                "-p",
                "PrivateNetwork=yes",
                "-p",
                "ProtectSystem=strict",
                "-p",
                "ProtectHome=yes",
                "-p",
                "PrivateTmp=yes",
                "-p",
                "CapabilityBoundingSet=",
                "-p",
                &limit,
                "--",
            ])
            .arg(&program)
            .arg("validate")
            .arg(&self.layout.config)
            .status();
        let _ = fs::remove_dir_all(self.layout.preflight());
        match status {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(format!(
                "the new version does not accept the configuration ({status}); the log of \
                 the unit {name} says why"
            )),
            Err(error) => Err(format!("systemd-run cannot be started: {}", error.kind())),
        }
    }

    fn install(&mut self, which: Which) -> InstallOutcome {
        let package = self.layout.package(which);
        if !package.is_file() {
            return InstallOutcome::Failed("the package is not there".to_owned());
        }
        // What the package manager prints goes to a file, not to a pipe: a maintainer script
        // that leaves a process behind would keep a pipe open and the helper waiting.
        let said_path = self.layout.work().join("dpkg.log");
        let said = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&said_path)
            .and_then(|file| Ok((file.try_clone()?, file)));
        let Ok((out, err)) = said else {
            return InstallOutcome::Failed("the log of the package manager".to_owned());
        };
        let status = command("/usr/bin/dpkg")
            .arg("--install")
            .arg(&package)
            .stdout(out)
            .stderr(err)
            .status();
        let mut text = String::new();
        if let Ok(file) = File::open(&said_path) {
            let mut bytes = Vec::new();
            let _ = file.take(MAX_SAID).read_to_end(&mut bytes);
            text = String::from_utf8_lossy(&bytes).into_owned();
        }
        for line in text.lines() {
            eprintln!("dpkg: {line}");
        }
        match status {
            Ok(status) => tools::install_outcome(status.code(), &text),
            Err(error) => {
                InstallOutcome::Failed(format!("dpkg cannot be started: {}", error.kind()))
            }
        }
    }

    fn configure(&mut self) {
        let _ = Self::tell("/usr/bin/dpkg", &["--configure", PACKAGE]);
    }

    fn new_helper_works(&mut self) -> bool {
        command(&self.layout.helper.to_string_lossy())
            .arg("--self-test")
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn service(&mut self) -> Service {
        Self::ask(
            "/usr/bin/systemctl",
            &["show", "-p", "ActiveState", "-p", "MainPID", SERVICE_UNIT],
        )
        .map_or(
            Service {
                active: false,
                main_pid: 0,
            },
            |(_, output)| tools::service(&output),
        )
    }

    fn start_service(&mut self) {
        let _ = Self::tell("/usr/bin/systemctl", &["reset-failed", SERVICE_UNIT]);
        let _ = Self::tell("/usr/bin/systemctl", &["start", "--no-block", SERVICE_UNIT]);
    }

    fn alive(&mut self) -> Option<Alive> {
        let offers = self.offers().ok()??;
        Alive::parse(&offers.read(ALIVE, MAX_ALIVE_LEN)?)
    }

    fn clear_alive(&mut self) {
        if let Ok(Some(offers)) = self.offers() {
            offers.remove(ALIVE);
        }
    }

    fn read_journal(&mut self) -> io::Result<Option<Vec<u8>>> {
        let file = match File::open(self.layout.journal()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(MAX_JOURNAL_LEN as u64 + 1)
            .read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    }

    fn write_journal(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.prepare_home()?;
        replace(&self.layout.journal(), bytes, 0o600)
    }

    fn remove_journal(&mut self) {
        let journal = self.layout.journal();
        if fs::remove_file(&journal).is_ok() {
            let _ = sync_parent(&journal);
        }
    }

    fn read_failed(&mut self) -> Vec<u8> {
        File::open(self.layout.failed())
            .and_then(|file| {
                let mut bytes = Vec::new();
                file.take(MAX_SAID).read_to_end(&mut bytes)?;
                Ok(bytes)
            })
            .unwrap_or_default()
    }

    fn write_failed(&mut self, bytes: &[u8]) {
        if let Err(error) = self
            .prepare_home()
            .and_then(|()| replace(&self.layout.failed(), bytes, 0o600))
        {
            eprintln!(
                "the list of failed versions cannot be written: {}",
                error.kind()
            );
        }
    }

    fn write_status(&mut self, json: &str) {
        if let Err(error) = self
            .prepare_home()
            .and_then(|()| replace(&self.layout.status(), json.as_bytes(), 0o644))
        {
            eprintln!("the status file cannot be written: {}", error.kind());
        }
    }

    fn clear_work(&mut self) {
        let _ = fs::remove_dir_all(self.layout.work());
        let _ = fs::remove_dir_all(self.layout.preflight());
        let _ = directory(&self.layout.work(), 0o700);
    }

    fn nonce(&mut self) -> io::Result<[u8; 16]> {
        let mut bytes = [0_u8; 16];
        File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    fn now(&mut self) -> Duration {
        self.started.elapsed()
    }

    fn wall(&mut self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs())
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }

    #[cfg(not(feature = "insecure-test-build"))]
    fn checkpoint(&mut self, _phase: Phase) {}

    #[cfg(feature = "insecure-test-build")]
    fn checkpoint(&mut self, phase: Phase) {
        if !self.test_pause {
            return;
        }
        let hook = self.layout.home.join("test-pause-at");
        let wanted = fs::read_to_string(&hook).unwrap_or_default();
        if wanted.trim() == phase.name() {
            let _ = fs::remove_file(&hook);
            let _ = sync_parent(&hook);
            eprintln!("TEST BUILD: pausing at `{phase}`");
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
    }

    fn log(&mut self, line: &str) {
        eprintln!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::{Mirrored, mirror};

    #[test]
    fn a_missing_path_of_documentation_is_left_out_and_any_other_refuses_the_way_back() {
        let tree =
            std::env::temp_dir().join(format!("matter-rs-updater-mirror-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tree);
        fs::create_dir_all(&tree).expect("a directory");

        // What `path-exclude` in the configuration of dpkg keeps from being installed.
        for excluded in [
            "/usr/share/doc/matter-rs-no-such-package",
            "/usr/share/doc/matter-rs-no-such-package/copyright",
            "/usr/share/man/man1/matter-rs-no-such-page.1.gz",
            "/usr/share/locale/xx/LC_MESSAGES/matter-rs-no-such.mo",
            "/usr/share/lintian/overrides/matter-rs-no-such-package",
        ] {
            assert_eq!(
                mirror(Path::new(excluded), &tree),
                Ok(Mirrored::LeftOut),
                "{excluded}"
            );
        }
        // Nothing of them was made in the tree.
        assert_eq!(fs::read_dir(&tree).expect("the tree").count(), 0);

        // The program, a unit, anything else: without it the way back would not be one.
        for needed in [
            "/usr/bin/matter-rs-no-such-program",
            "/usr/lib/systemd/system/matter-rs-no-such.service",
            "/usr/share/matter-rs-no-such/file",
            "/usr/share/doc/../../bin/matter-rs-no-such-program",
        ] {
            let refused = mirror(Path::new(needed), &tree).expect_err(needed);
            assert!(refused.contains("is missing"), "{refused}");
        }

        // What is there is taken: a directory as a directory.
        assert_eq!(mirror(Path::new("/"), &tree), Ok(Mirrored::Taken));
        assert_eq!(mirror(Path::new("/usr/share"), &tree), Ok(Mirrored::Taken));
        assert!(tree.join("usr/share").is_dir());
        let _ = fs::remove_dir_all(&tree);
    }
}
