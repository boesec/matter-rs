//! Everything the service can put where the helper looks, on a real file system: links,
//! FIFOs, directories, huge files, files that change while they are read, and a directory
//! that is replaced. The helper runs as root on an installed system; here the same code
//! runs as the user of the tests on directories of its own, which is enough to see what it
//! opens and what it refuses.

#![cfg(target_os = "linux")]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileExt, MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use matter_rs_update_image::sign::{SecretKey, describe, seal};
use matter_rs_update_image::{Architecture, Trust, verify_image};
use matter_rs_updater::intake::{DropBox, UNSAFE_FILE};
use matter_rs_updater::real::{ALIVE, Layout, MAX_OFFER_LEN, OFFER, RealSystem};
use matter_rs_updater::{Alive, Journal, Phase, Refusal, System};

/// A private key of the tests. Its digits are public: it signs nothing anyone trusts.
const TEST_KEY: &str = "00000000000000000000000000000000000000000000000000000000000000a1";

/// A directory of one test, removed when the test ends.
struct Scratch {
    root: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        // Without a link on the way: the helper refuses a path that has one.
        let base = fs::canonicalize(std::env::temp_dir()).expect("a temporary directory");
        let root = base.join(format!(
            "matter-rs-updater-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("state/self-update")).expect("directories");
        Self { root }
    }

    fn layout(&self) -> Layout {
        Layout {
            state: self.root.join("state"),
            home: self.root.join("helper"),
            ..Layout::system()
        }
    }

    fn system(&self) -> RealSystem {
        RealSystem::new(self.layout())
    }

    fn offers(&self) -> PathBuf {
        self.root.join("state/self-update")
    }

    fn offer(&self) -> PathBuf {
        self.offers().join(OFFER)
    }

    fn staged(&self) -> PathBuf {
        self.root.join("helper/work/staged")
    }

    fn open(&self) -> DropBox {
        DropBox::open(&self.root.join("state"), "self-update")
            .expect("no refusal")
            .expect("the directory")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A signed image around `package`.
fn image(package: &[u8]) -> Vec<u8> {
    let key = SecretKey::from_hex(TEST_KEY).expect("a test key");
    let manifest = describe(
        package,
        "1.2.4",
        1_002_005,
        Architecture::Amd64,
        1,
        "2027-01-05T10:00:00Z",
    );
    let mut payload = seal(&manifest, &[&key]).expect("an envelope");
    payload.extend_from_slice(package);
    let total = 16 + payload.len();
    let mut file = Vec::with_capacity(total);
    file.extend_from_slice(&0x1BEE_F11E_u32.to_le_bytes());
    file.extend_from_slice(&(total as u64).to_le_bytes());
    file.extend_from_slice(&0_u32.to_le_bytes());
    file.extend_from_slice(&payload);
    file
}

fn verifies(bytes: &[u8]) -> bool {
    let keys = [SecretKey::from_hex(TEST_KEY).expect("a test key").public()];
    verify_image(&mut &*bytes, bytes.len() as u64, &Trust::new(&keys, &[])).is_ok()
}

fn assert_unsafe(result: Result<Option<u64>, Refusal>, says: &str) {
    let refusal = result.expect_err("refused");
    assert_eq!(refusal.name, UNSAFE_FILE, "{refusal:?}");
    assert!(refusal.detail.contains(says), "{refusal:?}");
}

/// Runs `work` and fails if it has not ended after ten seconds: a helper that blocks on a
/// file of the service is held for ever.
fn within_ten_seconds<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, wait) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(work());
    });
    wait.recv_timeout(Duration::from_secs(10))
        .expect("the helper blocked on a file of the service")
}

#[test]
fn a_plain_file_is_copied_into_the_helpers_directory_and_removed() {
    let scratch = Scratch::new();
    let genuine = image(b"a package");
    fs::write(scratch.offer(), &genuine).expect("an offer");
    let mut system = scratch.system();

    assert_eq!(system.stage_offer(), Ok(Some(genuine.len() as u64)));
    assert_eq!(fs::read(scratch.staged()).expect("the copy"), genuine);
    let (mut reader, length) = system.staged().expect("the copy");
    let mut read = Vec::new();
    reader.read_to_end(&mut read).expect("readable");
    assert_eq!((read, length), (genuine.clone(), genuine.len() as u64));

    // Only root gets into the directory of the copy; everyone may read the status.
    let mode = |path: &str| fs::metadata(scratch.root.join(path)).expect(path).mode() & 0o7777;
    assert_eq!(mode("helper"), 0o711);
    assert_eq!(mode("helper/work"), 0o700);
    assert_eq!(mode("helper/work/staged"), 0o600);
    system.write_status("{}\n");
    assert_eq!(mode("helper/status.json"), 0o644);

    system.remove_offer();
    assert!(!scratch.offer().exists());
    // No offer: nothing to do, and no refusal.
    assert_eq!(system.stage_offer(), Ok(None));
    fs::remove_dir(scratch.offers()).expect("empty");
    assert_eq!(system.stage_offer(), Ok(None));
}

#[test]
fn a_symbolic_link_is_refused_even_when_it_points_to_a_good_image() {
    let scratch = Scratch::new();
    let elsewhere = scratch.root.join("elsewhere.ota");
    fs::write(&elsewhere, image(b"a package")).expect("a file");
    symlink(&elsewhere, scratch.offer()).expect("a link");
    let mut system = scratch.system();

    assert_unsafe(system.stage_offer(), "symbolic link");
    assert!(!scratch.staged().exists());

    // A link that points nowhere, and one to a file only root may read.
    for target in ["/nonexistent/file", "/etc/shadow"] {
        fs::remove_file(scratch.offer()).expect("the link");
        symlink(target, scratch.offer()).expect("a link");
        assert_unsafe(system.stage_offer(), "symbolic link");
    }

    // Removing the offer removes the link, not what it points to.
    fs::remove_file(scratch.offer()).expect("the link");
    symlink(&elsewhere, scratch.offer()).expect("a link");
    system.remove_offer();
    assert!(fs::symlink_metadata(scratch.offer()).is_err());
    assert!(elsewhere.exists());
}

#[test]
fn a_hard_link_is_refused() {
    let scratch = Scratch::new();
    let other = scratch.root.join("file-of-someone-else");
    fs::write(&other, image(b"a package")).expect("a file");
    fs::hard_link(&other, scratch.offer()).expect("a hard link");
    let mut system = scratch.system();

    assert_unsafe(system.stage_offer(), "more than one name");
    assert!(!scratch.staged().exists());
    system.remove_offer();
    assert!(!scratch.offer().exists());
    assert_eq!(fs::read(&other).expect("still there"), image(b"a package"));
}

#[test]
fn a_fifo_is_refused_without_waiting_for_a_writer() {
    let scratch = Scratch::new();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        scratch.offer(),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .expect("a FIFO");
    let mut system = scratch.system();
    let (result, system) = within_ten_seconds(move || (system.stage_offer(), system));
    assert_unsafe(result, "not a regular file");

    let mut system = system;
    within_ten_seconds(move || system.remove_offer());
    assert!(fs::symlink_metadata(scratch.offer()).is_err());
}

#[test]
fn a_directory_is_refused_and_moved_out_of_the_way() {
    let scratch = Scratch::new();
    fs::create_dir(scratch.offer()).expect("a directory");
    let mut system = scratch.system();
    assert_unsafe(system.stage_offer(), "not a regular file");
    system.remove_offer();
    assert!(!scratch.offer().exists(), "an empty directory is removed");

    // With content it is not walked through as root; it loses its name.
    fs::create_dir(scratch.offer()).expect("a directory");
    fs::write(scratch.offer().join("inside"), b"x").expect("a file");
    assert_unsafe(system.stage_offer(), "not a regular file");
    system.remove_offer();
    assert!(!scratch.offer().exists(), "the name is free again");
    let left: Vec<_> = fs::read_dir(scratch.offers())
        .expect("the directory")
        .map(|entry| entry.expect("an entry").file_name())
        .collect();
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].to_string_lossy().starts_with("offer.ota.refused-"));
}

#[test]
fn a_huge_file_is_refused_by_its_size_and_an_empty_one_too() {
    let scratch = Scratch::new();
    let mut system = scratch.system();

    // A terabyte that takes no space: refused before a byte is read.
    let file = File::create(scratch.offer()).expect("a file");
    file.set_len(1 << 40).expect("sparse");
    let (result, mut system) = within_ten_seconds(move || (system.stage_offer(), system));
    assert_unsafe(result, "more than the");
    assert!(!scratch.staged().exists());

    // One byte too many.
    file.set_len(MAX_OFFER_LEN + 1).expect("sparse");
    assert_unsafe(system.stage_offer(), "more than the");

    file.set_len(0).expect("empty");
    assert_unsafe(system.stage_offer(), "empty");
    assert!(!scratch.staged().exists());
}

/// A sink that changes the file it is filled from when the first bytes arrive.
struct Meddler<F: FnMut()> {
    copy: Vec<u8>,
    meddle: Option<F>,
}

impl<F: FnMut()> Write for Meddler<F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(mut meddle) = self.meddle.take() {
            meddle();
        }
        self.copy.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_file_that_grows_or_shrinks_while_it_is_read_is_refused() {
    let scratch = Scratch::new();
    // Longer than what is read at a time, so that the change falls into the copy.
    let genuine = image(&vec![7_u8; 300_000]);

    fs::write(scratch.offer(), &genuine).expect("an offer");
    let offer = scratch.offer();
    let mut sink = Meddler {
        copy: Vec::new(),
        meddle: Some(move || {
            let mut file = OpenOptions::new()
                .append(true)
                .open(&offer)
                .expect("the offer");
            file.write_all(b"and more").expect("appended");
        }),
    };
    assert_unsafe(
        scratch.open().copy_to(OFFER, MAX_OFFER_LEN, &mut sink),
        "grew",
    );

    fs::write(scratch.offer(), &genuine).expect("an offer");
    let offer = scratch.offer();
    let mut sink = Meddler {
        copy: Vec::new(),
        meddle: Some(move || {
            let file = OpenOptions::new()
                .write(true)
                .open(&offer)
                .expect("the offer");
            file.set_len(100_000).expect("cut");
        }),
    };
    assert_unsafe(
        scratch.open().copy_to(OFFER, MAX_OFFER_LEN, &mut sink),
        "shrank",
    );
}

#[test]
fn a_file_rewritten_while_it_is_read_gives_a_copy_that_does_not_verify() {
    let scratch = Scratch::new();
    let genuine = image(&vec![7_u8; 300_000]);
    assert!(verifies(&genuine));
    fs::write(scratch.offer(), &genuine).expect("an offer");

    // The same length, other bytes at the end: put there after the copy began.
    let offer = scratch.offer();
    let mut sink = Meddler {
        copy: Vec::new(),
        meddle: Some(move || {
            let file = OpenOptions::new()
                .write(true)
                .open(&offer)
                .expect("the offer");
            file.write_all_at(&[0xEE; 1000], 250_000)
                .expect("rewritten");
        }),
    };
    let copied = scratch.open().copy_to(OFFER, MAX_OFFER_LEN, &mut sink);
    assert_eq!(copied, Ok(Some(genuine.len() as u64)));
    assert_eq!(sink.copy.len(), genuine.len());
    // The file was a good image when it was opened and is none now. The helper never
    // judges the file: the copy is what it verifies, and the copy has the change.
    assert_ne!(sink.copy, genuine);
    assert!(!verifies(&sink.copy));
}

#[test]
fn whatever_a_writer_does_meanwhile_a_copy_that_verifies_is_the_signed_image() {
    let scratch = Scratch::new();
    let genuine = image(&vec![7_u8; 200_000]);
    let forged = {
        let mut bytes = genuine.clone();
        for byte in &mut bytes[150_000..] {
            *byte = 0xEE;
        }
        bytes
    };
    fs::write(scratch.offer(), &genuine).expect("an offer");

    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (stop, offer) = (Arc::clone(&stop), scratch.offer());
        let (genuine, forged) = (genuine.clone(), forged.clone());
        std::thread::spawn(move || {
            let file = OpenOptions::new()
                .write(true)
                .open(&offer)
                .expect("the offer");
            let mut turn = 0_u32;
            while !stop.load(Ordering::Relaxed) {
                let bytes = if turn.is_multiple_of(2) {
                    &forged
                } else {
                    &genuine
                };
                file.write_all_at(bytes, 0).expect("rewritten");
                if turn.is_multiple_of(7) {
                    file.set_len(genuine.len() as u64 + 5).expect("grown");
                    file.set_len(genuine.len() as u64).expect("cut");
                }
                turn = turn.wrapping_add(1);
            }
        })
    };

    let mut system = scratch.system();
    let (mut verified, mut refused) = (0_u32, 0_u32);
    for _ in 0..300 {
        match system.stage_offer() {
            Ok(Some(_)) => {
                let copy = fs::read(scratch.staged()).expect("the copy");
                if verifies(&copy) {
                    assert_eq!(
                        copy, genuine,
                        "a copy verified that is not the signed image"
                    );
                    verified += 1;
                }
            }
            Ok(None) => panic!("the offer is there"),
            Err(refusal) => {
                assert_eq!(refusal.name, UNSAFE_FILE, "{refusal:?}");
                refused += 1;
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().expect("the writer");
    // Nothing is asserted about how often each case occurred: that is the race itself.
    eprintln!("{verified} copies verified, {refused} offers refused, of 300");
}

#[test]
fn a_link_in_place_of_the_directory_is_refused_and_removed() {
    let scratch = Scratch::new();
    let elsewhere = scratch.root.join("elsewhere");
    fs::create_dir(&elsewhere).expect("a directory");
    fs::write(elsewhere.join(OFFER), image(b"a package")).expect("an offer");
    fs::remove_dir(scratch.offers()).expect("empty");
    symlink(&elsewhere, scratch.offers()).expect("a link");
    let mut system = scratch.system();

    assert_unsafe(system.stage_offer(), "symbolic link");
    assert!(!scratch.staged().exists());
    // The link is gone, so the path of an offer leads nowhere and the helper is not started
    // for it again; what the link pointed to is untouched.
    assert!(fs::symlink_metadata(scratch.offers()).is_err());
    assert!(elsewhere.join(OFFER).exists());
    assert_eq!(system.stage_offer(), Ok(None));

    // A file where the directory belongs.
    fs::write(scratch.offers(), b"not a directory").expect("a file");
    assert_unsafe(system.stage_offer(), "not a directory");
    assert!(fs::symlink_metadata(scratch.offers()).is_err());
}

#[test]
fn a_directory_replaced_after_it_was_opened_is_never_looked_into() {
    let scratch = Scratch::new();
    let genuine = image(b"a package");
    fs::write(scratch.offer(), &genuine).expect("an offer");
    let opened = scratch.open();

    // The service moves its directory away and puts a link to another one in its place,
    // with a file of the same name in it.
    let elsewhere = scratch.root.join("elsewhere");
    fs::create_dir(&elsewhere).expect("a directory");
    fs::write(elsewhere.join(OFFER), b"the file of the other directory").expect("a file");
    fs::rename(scratch.offers(), scratch.root.join("state/moved-away")).expect("moved");
    symlink(&elsewhere, scratch.offers()).expect("a link");

    // The helper still holds the directory it opened: it reads the file in that one.
    let mut copy = Vec::new();
    assert_eq!(
        opened.copy_to(OFFER, MAX_OFFER_LEN, &mut copy),
        Ok(Some(genuine.len() as u64))
    );
    assert_eq!(copy, genuine);
    // And removes it there, not where the path leads now.
    opened.remove(OFFER);
    assert!(!scratch.root.join("state/moved-away").join(OFFER).exists());
    assert_eq!(
        fs::read(elsewhere.join(OFFER)).expect("untouched"),
        b"the file of the other directory"
    );

    // Opened anew, the link is what is found, and refused.
    let mut system = scratch.system();
    assert_unsafe(system.stage_offer(), "symbolic link");
    assert!(elsewhere.join(OFFER).exists());
}

#[test]
fn a_link_on_the_way_to_the_directory_of_the_service_is_refused() {
    let scratch = Scratch::new();
    fs::write(scratch.offer(), image(b"a package")).expect("an offer");
    let linked = scratch.root.join("linked-state");
    symlink(scratch.root.join("state"), &linked).expect("a link");
    let refusal = DropBox::open(&linked, "self-update").expect_err("refused");
    assert_eq!(refusal.name, UNSAFE_FILE);

    // A name that leads out of the directory is not followed either.
    let outside = scratch.open().copy_to(
        "../../state/self-update/offer.ota",
        1 << 20,
        &mut Vec::new(),
    );
    assert_unsafe(outside, "leads out");
}

#[test]
fn the_sign_of_life_is_read_as_carefully_as_an_offer() {
    let scratch = Scratch::new();
    let mut system = scratch.system();
    let alive = Alive {
        nonce: "0".repeat(32),
        version: "1.2.4".to_owned(),
    };
    let path = scratch.offers().join(ALIVE);
    assert_eq!(system.alive(), None);

    fs::write(&path, alive.to_bytes()).expect("a sign of life");
    assert_eq!(system.alive(), Some(alive.clone()));

    // A link to a good one, a FIFO, a long file, bytes that are no text: no sign of life.
    let elsewhere = scratch.root.join("alive-elsewhere");
    fs::rename(&path, &elsewhere).expect("moved");
    symlink(&elsewhere, &path).expect("a link");
    assert_eq!(system.alive(), None);
    system.clear_alive();
    assert!(fs::symlink_metadata(&path).is_err());
    assert!(elsewhere.exists());

    rustix::fs::mknodat(
        rustix::fs::CWD,
        &path,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .expect("a FIFO");
    let (read, mut system) = within_ten_seconds(move || (system.alive(), system));
    assert_eq!(read, None);
    system.clear_alive();

    fs::write(&path, [alive.to_bytes(), vec![b'\n'; 600]].concat()).expect("a long file");
    assert_eq!(system.alive(), None);
    fs::write(&path, [0xff, 0xfe, 0x00]).expect("bytes");
    assert_eq!(system.alive(), None);
}

#[test]
fn the_journal_is_replaced_as_a_whole_and_readable_by_root_only() {
    let scratch = Scratch::new();
    let mut system = scratch.system();
    assert_eq!(system.read_journal().expect("readable"), None);

    let mut journal = Journal {
        phase: Phase::Staged,
        nonce: "0".repeat(32),
        from: "1.2.3".to_owned(),
        to: "1.2.4".to_owned(),
        reason: None,
    };
    for phase in Phase::ALL {
        journal.phase = phase;
        system.write_journal(&journal.to_bytes()).expect("written");
        let read = system.read_journal().expect("readable").expect("a journal");
        assert_eq!(Journal::parse(&read), Some(journal.clone()));
        // No temporary file is left beside it.
        let names: Vec<_> = fs::read_dir(scratch.root.join("helper"))
            .expect("the directory")
            .map(|entry| entry.expect("an entry").file_name())
            .filter(|name| name != "work")
            .collect();
        assert_eq!(names, ["journal"]);
    }
    let mode = fs::metadata(scratch.root.join("helper/journal"))
        .expect("it")
        .mode()
        & 0o7777;
    assert_eq!(mode, 0o600);

    // A journal that is too long is read only as far as it takes to see that.
    fs::write(scratch.root.join("helper/journal"), vec![b'x'; 1 << 20]).expect("a long file");
    let read = system.read_journal().expect("readable").expect("a journal");
    assert!(read.len() < 2_000);
    assert_eq!(Journal::parse(&read), None);

    system.remove_journal();
    assert_eq!(system.read_journal().expect("readable"), None);
}

#[test]
fn the_files_of_an_update_are_removed_together() {
    let scratch = Scratch::new();
    fs::write(scratch.offer(), image(b"a package")).expect("an offer");
    let mut system = scratch.system();
    system.stage_offer().expect("staged");

    let mut sink = system.package_sink().expect("a sink");
    sink.write_all(b"a package").expect("written");
    // Not kept: the package never gets the name that is installed.
    drop(sink);
    assert!(!scratch.root.join("helper/work/update.deb").exists());
    assert!(!scratch.root.join("helper/work/update.deb.part").exists());

    let mut sink = system.package_sink().expect("a sink");
    sink.write_all(b"a package").expect("written");
    sink.keep().expect("kept");
    assert_eq!(
        fs::read(scratch.root.join("helper/work/update.deb")).expect("the package"),
        b"a package"
    );

    system.clear_work();
    let left = fs::read_dir(scratch.root.join("helper/work"))
        .expect("the directory")
        .count();
    assert_eq!(left, 0);
    assert!(system.staged().is_err());
    assert!(is_missing(&scratch.staged()));
}

fn is_missing(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}
