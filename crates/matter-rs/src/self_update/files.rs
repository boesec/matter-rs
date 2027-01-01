//! The files of an update of the service itself, in `self-update` of the state directory.
//!
//! | File | Written by | Content |
//! |---|---|---|
//! | `offer.part` | the service | the image while it is downloaded and checked |
//! | `offer.ota` | the service, by renaming `offer.part` | the image, handed over: the helper takes and removes it |
//! | `alive` | the service, by renaming `alive.new` | the sign of life of a new version, for the helper |
//! | `pending.json` | the service | what the service has to know after its restart: who offered the update, by which token, and which version |
//!
//! The helper starts when `offer.ota` appears and reads it as hostile bytes; it must never
//! see half a file, so the image is written under another name and renamed when it is
//! complete, synced and checked. The same goes for the sign of life.
//!
//! `pending.json` holds the update token of the provider, which is a secret here: the file
//! is for the user of the service alone, in a directory for that user alone, and the token
//! is in no log and no answer. What is read back from the directory is external input like
//! any other file: bounded, tolerant, and a record that is not whole is no record.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use matter_rs_engine::{
    BoxFuture, EndpointId, FabricIndex, FabricInfo, ImageSink, ImageWriteError, NodeId, Secret,
    UpdateProvider,
};
use serde_json::{Value, json};

use super::helper::read_limited;

/// The directory of the files, in the state directory.
pub(crate) const DIR: &str = "self-update";
/// The image, handed over.
pub(crate) const OFFER: &str = "offer.ota";
/// The image while it is not.
pub(crate) const PART: &str = "offer.part";
/// The sign of life.
pub(crate) const ALIVE: &str = "alive";
/// The sign of life while it is written.
const ALIVE_NEW: &str = "alive.new";
/// What the service keeps across its restart.
pub(crate) const PENDING: &str = "pending.json";
/// The record while it is written.
const PENDING_NEW: &str = "pending.json.new";

/// The longest record that is read back.
pub(crate) const MAX_PENDING_LEN: u64 = 4096;

/// The format of the record.
const FORMAT: u64 = 1;

/// What tells a fabric from another one that got its index later: fabric indexes are used
/// again once a fabric is removed, the fabric id an administrator chose, its vendor id and
/// the node id it gave this node are not the same by chance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FabricIdentity {
    /// The fabric id.
    pub(crate) fabric_id: u64,
    /// The vendor id of the fabric's administrator.
    pub(crate) vendor_id: u16,
    /// The node id of this node in the fabric.
    pub(crate) node_id: u64,
}

impl FabricIdentity {
    /// The identity of a fabric of the node.
    pub(crate) const fn of(fabric: &FabricInfo) -> Self {
        Self {
            fabric_id: fabric.fabric_id,
            vendor_id: fabric.vendor_id.raw(),
            node_id: fabric.node_id,
        }
    }

    /// The identity of the fabric with `index` among `fabrics`, when the node is on it.
    pub(crate) fn find(fabrics: &[FabricInfo], index: FabricIndex) -> Option<Self> {
        fabrics
            .iter()
            .find(|fabric| fabric.index == index)
            .map(Self::of)
    }
}

/// An update that was handed over to be installed: what the provider is told once the new
/// version runs, and what tells whether it is still the same provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pending {
    /// Who offered the update.
    pub(crate) provider: UpdateProvider,
    /// The fabric of the provider as it was then.
    pub(crate) fabric: FabricIdentity,
    /// The token of the offer. Never shown.
    pub(crate) token: Secret<Vec<u8>>,
    /// The software version of the image, the number.
    pub(crate) version: u32,
    /// The version of the image as the helper names it.
    pub(crate) version_text: String,
    /// When the image was handed over, in seconds since 1970.
    pub(crate) handed_over: u64,
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

impl Pending {
    fn to_json(&self) -> Value {
        json!({
            "format": FORMAT,
            "version": self.version,
            "version_text": self.version_text,
            "token": hex(self.token.expose()),
            "handed_over": self.handed_over,
            "provider": {
                "fabric_index": self.provider.fabric.raw(),
                "node": self.provider.node.raw(),
                "endpoint": self.provider.endpoint.raw(),
            },
            "fabric": {
                "fabric_id": self.fabric.fabric_id,
                "vendor_id": self.fabric.vendor_id,
                "node_id": self.fabric.node_id,
            },
        })
    }

    /// Reads the bytes of a record. `None` for anything that is not a whole record of the
    /// format this version writes: a record with a member missing tells nobody anything.
    pub(crate) fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() as u64 > MAX_PENDING_LEN {
            return None;
        }
        let value: Value = serde_json::from_slice(bytes).ok()?;
        if value["format"].as_u64()? != FORMAT {
            return None;
        }
        let (provider, fabric) = (&value["provider"], &value["fabric"]);
        let fabric_index = u8::try_from(provider["fabric_index"].as_u64()?).ok()?;
        // A token is 8 to 32 bytes; anything else was not written by the service.
        let token =
            unhex(value["token"].as_str()?).filter(|token| (8..=32).contains(&token.len()))?;
        let version_text = value["version_text"].as_str()?;
        if version_text.is_empty() || version_text.len() > 64 {
            return None;
        }
        Some(Self {
            provider: UpdateProvider {
                fabric: (fabric_index != 0).then(|| FabricIndex::new(fabric_index))?,
                node: NodeId::new(provider["node"].as_u64()?),
                endpoint: EndpointId::new(u16::try_from(provider["endpoint"].as_u64()?).ok()?),
            },
            fabric: FabricIdentity {
                fabric_id: fabric["fabric_id"].as_u64()?,
                vendor_id: u16::try_from(fabric["vendor_id"].as_u64()?).ok()?,
                node_id: fabric["node_id"].as_u64()?,
            },
            token: Secret::new(token),
            version: u32::try_from(value["version"].as_u64()?).ok()?,
            version_text: version_text.to_owned(),
            handed_over: value["handed_over"].as_u64()?,
        })
    }
}

/// What holds for every file at the name of the record, whatever its bytes: it is a record
/// or it is none, a record is written and read again as the same one, and its `Debug`
/// output does not show its token.
///
/// # Panics
///
/// When it does not hold.
#[cfg_attr(
    not(all(test, target_os = "linux")),
    allow(
        dead_code,
        reason = "the entry of the fuzz target, which includes this file"
    )
)]
pub(crate) fn check_record_promises(bytes: &[u8]) {
    let Some(pending) = Pending::parse(bytes) else {
        return;
    };
    let written = pending.to_json().to_string();
    assert!(
        written.len() as u64 <= MAX_PENDING_LEN,
        "a record fits its limit"
    );
    assert_eq!(
        Pending::parse(written.as_bytes()).as_ref(),
        Some(&pending),
        "a record is read as it was written"
    );
    let shown = format!("{pending:?}");
    let token = hex(pending.token.expose());
    assert!(
        !shown.contains(&token) && !shown.contains(&format!("{:?}", pending.token.expose())),
        "the token is not shown"
    );
}

/// The directory of the files.
#[derive(Debug, Clone)]
pub(crate) struct Spool {
    dir: PathBuf,
}

/// Removes what is at `path`, whatever it is but a directory; nothing there is fine.
fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Opens a new file for the user of the service alone. What is at the name already is
/// removed first (a link is removed, not followed), and creating fails rather than opens
/// when a name is there again.
fn create_new(path: &Path) -> io::Result<fs::File> {
    remove(path)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

impl Spool {
    /// The files of the service with this state directory. Nothing is touched.
    pub(crate) fn in_state_dir(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join(DIR),
        }
    }

    /// The path of one of the files.
    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Makes the directory, for the user of the service alone, when it is not there. One
    /// that is there stays as it is: the package may have made it.
    ///
    /// # Errors
    ///
    /// The directory cannot be made, or there is something else at its name.
    pub(crate) fn prepare(&self) -> io::Result<()> {
        match fs::symlink_metadata(&self.dir) {
            Ok(metadata) if metadata.is_dir() => return Ok(()),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "there is something at its name that is no directory",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            fs::DirBuilder::new().mode(0o700).create(&self.dir)
        }
        #[cfg(not(unix))]
        fs::DirBuilder::new().create(&self.dir)
    }

    /// Syncs the directory, so that a rename in it survives a power loss.
    fn sync_dir(&self) {
        // Not every system lets a directory be opened; the rename is done either way.
        if let Ok(dir) = fs::File::open(&self.dir) {
            let _ = dir.sync_all();
        }
    }

    /// Writes `bytes` to `name` by way of `beside`: written, synced and then renamed, so
    /// that nobody ever reads half of it.
    fn write_beside(&self, name: &str, beside: &str, bytes: &[u8]) -> io::Result<()> {
        let temporary = self.path(beside);
        let written = create_new(&temporary).and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        });
        let renamed = written.and_then(|()| fs::rename(&temporary, self.path(name)));
        if renamed.is_err() {
            let _ = remove(&temporary);
        }
        self.sync_dir();
        renamed
    }

    /// A new, empty file for an image that is about to be downloaded.
    ///
    /// # Errors
    ///
    /// The file cannot be created.
    pub(crate) fn begin_image(&self) -> io::Result<FileSink> {
        self.prepare()?;
        create_new(&self.path(PART)).map(|file| FileSink { file })
    }

    /// Throws the image away that is not handed over.
    pub(crate) fn discard_image(&self) {
        let _ = remove(&self.path(PART));
    }

    /// Hands the downloaded image over: it gets the name the helper waits for.
    ///
    /// # Errors
    ///
    /// The file cannot be synced or renamed; it is then not handed over.
    pub(crate) fn hand_over(&self) -> io::Result<()> {
        let part = self.path(PART);
        fs::File::open(&part)?.sync_all()?;
        fs::rename(&part, self.path(OFFER))?;
        self.sync_dir();
        Ok(())
    }

    /// Takes back an image the helper has not taken. Whether there was one to take back:
    /// `false` means the helper has it.
    pub(crate) fn withdraw(&self) -> bool {
        let removed = fs::remove_file(self.path(OFFER)).is_ok();
        self.sync_dir();
        removed
    }

    /// Whether an image is waiting for the helper.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn is_offered(&self) -> bool {
        fs::symlink_metadata(self.path(OFFER)).is_ok()
    }

    /// Writes the sign of life: the answer to the attempt with `nonce` by `version`.
    ///
    /// # Errors
    ///
    /// The file cannot be written.
    pub(crate) fn write_alive(&self, nonce: &str, version: &str) -> io::Result<()> {
        self.prepare()?;
        self.write_beside(
            ALIVE,
            ALIVE_NEW,
            format!("nonce={nonce}\nversion={version}\n").as_bytes(),
        )
    }

    /// Writes down the update that is about to be handed over.
    ///
    /// # Errors
    ///
    /// The file cannot be written; nothing must be handed over then.
    pub(crate) fn write_pending(&self, pending: &Pending) -> io::Result<()> {
        self.prepare()?;
        self.write_beside(
            PENDING,
            PENDING_NEW,
            format!("{}\n", pending.to_json()).as_bytes(),
        )
    }

    /// The update that was handed over, if the record of one is there and whole.
    pub(crate) fn read_pending(&self) -> Option<Pending> {
        let bytes = read_limited(&self.path(PENDING), MAX_PENDING_LEN).ok()??;
        Pending::parse(&bytes)
    }

    /// Forgets the update that was handed over.
    pub(crate) fn forget_pending(&self) {
        let _ = remove(&self.path(PENDING));
        self.sync_dir();
    }

    /// Removes what an earlier run left half done: an image that was never handed over and
    /// files that were never renamed.
    pub(crate) fn clear_leftovers(&self) {
        for name in [PART, ALIVE_NEW, PENDING_NEW] {
            let _ = remove(&self.path(name));
        }
    }
}

/// The file an image is downloaded into.
#[derive(Debug)]
pub(crate) struct FileSink {
    file: fs::File,
}

impl ImageSink for FileSink {
    fn write<'a>(&'a mut self, piece: &'a [u8]) -> BoxFuture<'a, Result<(), ImageWriteError>> {
        // The engine calls from its own thread and waits; a piece is a kilobyte or so and
        // goes to the page cache.
        let written = self
            .file
            .write_all(piece)
            .map_err(|error| ImageWriteError(error.to_string()));
        Box::pin(std::future::ready(written))
    }
}

// On Linux only, like the update helper these files are for.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use matter_rs_engine::{EndpointId, FabricIndex, NodeId, Secret, UpdateProvider};
    use serde_json::json;

    use super::{ALIVE, FabricIdentity, MAX_PENDING_LEN, OFFER, PART, PENDING, Pending, Spool};
    use crate::self_update::tests::Scratch;

    fn pending() -> Pending {
        Pending {
            provider: UpdateProvider {
                fabric: FabricIndex::new(2),
                node: NodeId::new(u64::MAX - 1),
                endpoint: EndpointId::new(0),
            },
            fabric: FabricIdentity {
                fabric_id: 0x11AA,
                vendor_id: 0x6006,
                node_id: 5,
            },
            token: Secret::new(vec![0xA5; 16]),
            version: 1_002_005,
            version_text: String::from("1.2.4"),
            handed_over: 1_798_761_600,
        }
    }

    #[test]
    fn a_record_is_read_back_as_it_was_written() {
        let scratch = Scratch::new("pending");
        let spool = Spool::in_state_dir(scratch.path());
        assert_eq!(spool.read_pending(), None);
        spool.write_pending(&pending()).unwrap();
        assert_eq!(spool.read_pending(), Some(pending()));
        spool.forget_pending();
        assert_eq!(spool.read_pending(), None);
        assert!(!spool.path(PENDING).exists());
    }

    #[test]
    fn the_promises_hold_for_records_and_for_what_is_none() {
        for bytes in [
            pending().to_json().to_string().into_bytes(),
            br#"{"format":1}"#.to_vec(),
            b"\xff\xfe".to_vec(),
            Vec::new(),
            vec![b'['; 5000],
        ] {
            super::check_record_promises(&bytes);
        }
    }

    #[test]
    fn the_token_is_in_no_debug_output() {
        let text = format!("{:?}", pending());
        assert!(!text.contains("a5a5") && !text.contains("165"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn the_files_are_for_the_user_of_the_service_alone() {
        use std::os::unix::fs::PermissionsExt as _;

        let scratch = Scratch::new("modes");
        let spool = Spool::in_state_dir(scratch.path());
        spool.write_pending(&pending()).unwrap();
        drop(spool.begin_image().unwrap());
        spool
            .write_alive("000102030405060708090a0b0c0d0e0f", "1.2.4")
            .unwrap();
        let mode = |path: &std::path::Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&scratch.path().join(super::DIR)), 0o700);
        for name in [PENDING, PART, ALIVE] {
            assert_eq!(mode(&spool.path(name)), 0o600, "{name}");
        }
    }

    #[test]
    fn what_is_no_whole_record_is_no_record() {
        for bytes in [&b""[..], b"{", b"[]", b"null", b"\xff", b"{}"] {
            assert_eq!(Pending::parse(bytes), None, "{bytes:?}");
        }
        let good = pending().to_json();
        assert_eq!(Pending::parse(good.to_string().as_bytes()), Some(pending()));
        for (path, value) in [
            (&["format"][..], json!(2)),
            (&["format"], json!("1")),
            (&["version"], json!(u64::from(u32::MAX) + 1)),
            (&["version"], json!(null)),
            (&["version_text"], json!("")),
            (&["version_text"], json!("x".repeat(65))),
            (&["version_text"], json!(7)),
            (&["token"], json!("a5")),
            (&["token"], json!("zz".repeat(8))),
            (&["token"], json!("a5".repeat(33))),
            (&["token"], json!("a5a5a5a5a5a5a5a5a")),
            (
                &["token"],
                json!("\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}"),
            ),
            (&["handed_over"], json!(-1)),
            (&["provider"], json!(null)),
            (&["provider", "fabric_index"], json!(0)),
            (&["provider", "fabric_index"], json!(256)),
            (&["provider", "node"], json!("7")),
            (&["provider", "endpoint"], json!(65_536)),
            (&["fabric"], json!([])),
            (&["fabric", "fabric_id"], json!(1.5)),
            (&["fabric", "vendor_id"], json!(65_536)),
            (&["fabric", "node_id"], json!(null)),
        ] {
            let mut bad = good.clone();
            match path {
                [member] => bad[*member] = value,
                [outer, member] => bad[*outer][*member] = value,
                _ => unreachable!(),
            }
            assert_eq!(Pending::parse(bad.to_string().as_bytes()), None, "{bad}");
        }
        // A member nobody knows is skipped.
        let mut more = good;
        more["later"] = json!({"anything": [1, 2, 3]});
        assert_eq!(Pending::parse(more.to_string().as_bytes()), Some(pending()));
    }

    #[cfg(unix)]
    #[test]
    fn a_record_that_is_no_regular_file_or_too_long_is_not_read() {
        let scratch = Scratch::new("pending-hostile");
        let spool = Spool::in_state_dir(scratch.path());
        spool.prepare().unwrap();
        let path = spool.path(PENDING);

        let elsewhere = scratch.path().join("elsewhere");
        std::fs::write(&elsewhere, pending().to_json().to_string()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        assert_eq!(spool.read_pending(), None, "a link is not followed");
        // Writing replaces the link and leaves what it pointed to alone.
        let before = std::fs::read(&elsewhere).unwrap();
        spool.write_pending(&pending()).unwrap();
        assert!(!path.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&elsewhere).unwrap(), before);
        assert_eq!(spool.read_pending(), Some(pending()));

        let mut long = pending().to_json().to_string();
        long.push_str(&" ".repeat(usize::try_from(MAX_PENDING_LEN).unwrap()));
        std::fs::write(&path, long).unwrap();
        assert_eq!(spool.read_pending(), None, "too long");

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(spool.read_pending(), None, "a directory");
    }

    /// The helper starts when the offer appears: it must be whole then, and never be there
    /// before.
    #[test]
    fn an_image_has_the_name_the_helper_waits_for_only_once_it_is_handed_over() {
        use matter_rs_engine::ImageSink as _;

        let scratch = Scratch::new("offer");
        let spool = Spool::in_state_dir(scratch.path());
        let mut sink = spool.begin_image().unwrap();
        for piece in [&b"first "[..], b"second"] {
            let written = sink.write(piece);
            assert!(
                std::pin::pin!(written)
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                    .is_ready()
            );
            assert!(!spool.is_offered());
        }
        drop(sink);
        assert!(spool.path(PART).exists());
        spool.hand_over().unwrap();
        assert!(spool.is_offered());
        assert!(!spool.path(PART).exists());
        assert_eq!(std::fs::read(spool.path(OFFER)).unwrap(), b"first second");

        assert!(spool.withdraw(), "the helper has not taken it");
        assert!(!spool.is_offered());
        assert!(!spool.withdraw(), "there is nothing to take back");

        // Nothing to hand over: nothing appears.
        assert!(spool.hand_over().is_err());
        assert!(!spool.is_offered());
    }

    #[test]
    fn a_new_image_replaces_what_was_left_of_the_one_before() {
        let scratch = Scratch::new("offer-again");
        let spool = Spool::in_state_dir(scratch.path());
        spool.prepare().unwrap();
        std::fs::write(spool.path(PART), b"left behind").unwrap();
        drop(spool.begin_image().unwrap());
        assert_eq!(std::fs::read(spool.path(PART)).unwrap(), b"");
        spool.discard_image();
        assert!(!spool.path(PART).exists());
        spool.discard_image();
    }

    #[test]
    fn the_sign_of_life_is_the_text_the_helper_reads() {
        let scratch = Scratch::new("alive");
        let spool = Spool::in_state_dir(scratch.path());
        spool
            .write_alive("000102030405060708090a0b0c0d0e0f", "1.2.4")
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(spool.path(ALIVE)).unwrap(),
            "nonce=000102030405060708090a0b0c0d0e0f\nversion=1.2.4\n"
        );
        // Written beside and renamed: nothing else is left in the directory.
        let names: Vec<_> = std::fs::read_dir(scratch.path().join(super::DIR))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [ALIVE]);
        // The next attempt replaces it.
        spool
            .write_alive("ffffffffffffffffffffffffffffffff", "1.2.5")
            .unwrap();
        assert!(
            std::fs::read_to_string(spool.path(ALIVE))
                .unwrap()
                .starts_with("nonce=ffff")
        );
    }

    #[test]
    fn something_in_place_of_the_directory_is_not_written_into() {
        let scratch = Scratch::new("no-dir");
        std::fs::write(scratch.path().join(super::DIR), b"a file").unwrap();
        let spool = Spool::in_state_dir(scratch.path());
        assert!(spool.prepare().is_err());
        assert!(spool.begin_image().is_err());
        assert!(spool.write_pending(&pending()).is_err());
        assert!(
            spool
                .write_alive("000102030405060708090a0b0c0d0e0f", "1.2.4")
                .is_err()
        );
    }
}
