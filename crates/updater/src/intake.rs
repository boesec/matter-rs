//! Taking a file out of the directory of the service.
//!
//! The directory belongs to the user of the service, and so does everything in it. A
//! service that was taken over can put anything there and change it at any moment, and the
//! helper reads it as root. So nothing here goes by a path twice:
//!
//! - The directory is opened once, with `openat2` and `RESOLVE_NO_SYMLINKS`, below a
//!   directory the service cannot replace, and everything after works on that handle. A
//!   link in its place is refused and removed; a directory swapped in later is never seen.
//! - A file is opened below that handle without following a link and without blocking (a
//!   FIFO would otherwise hold the helper for ever), and then judged by what was opened,
//!   not by its name: a regular file, with one name (a hard link could be a file of someone
//!   else), not empty and not larger than the caller allows. A sparse file of terabytes is
//!   refused by its size before a byte is read.
//! - Exactly as many bytes are copied as the file had when it was opened. A file that
//!   grows or shrinks meanwhile is refused. One that is rewritten in place gives a copy of
//!   mixed content, which is why the caller verifies the copy and never the file.
//!
//! A kernel without `openat2` (before Linux 5.6) is refused as a whole: there is no way to
//! do the same there, and the helper does not fall back to less.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::path::Path;

use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;

use crate::system::Refusal;

/// The name of every refusal of this module.
pub const UNSAFE_FILE: &str = "unsafe file";

/// How much is copied at a time.
const PIECE: usize = 64 * 1024;

/// The directory of the service the helper takes files from, opened.
#[derive(Debug)]
pub struct DropBox {
    directory: OwnedFd,
}

/// Flags for opening a directory: nothing is followed, nothing is created.
fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// No link is followed anywhere on the way, and the way does not lead out.
fn below() -> ResolveFlags {
    ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS
}

fn refusal(detail: impl Into<String>) -> Refusal {
    Refusal::new(UNSAFE_FILE, detail)
}

/// A refusal for an error of `openat2`, which also says when the kernel has no `openat2`.
fn open_refusal(what: &str, error: Errno) -> Refusal {
    match error {
        Errno::NOSYS => Refusal::new(
            "helper failed",
            "this kernel has no openat2; the helper needs Linux 5.6 or newer",
        ),
        Errno::LOOP => refusal(format!("{what} is a symbolic link")),
        Errno::NOTDIR => refusal(format!("{what} is not a directory, or not in one")),
        Errno::XDEV => refusal(format!("{what} leads out of its directory")),
        other => refusal(format!("{what} cannot be opened: {other}")),
    }
}

impl DropBox {
    /// Opens the directory `name` in `base`. `base` is a directory the service cannot
    /// replace (its parent belongs to root); `name` is one the service can. `Ok(None)` when
    /// there is no such directory.
    ///
    /// # Errors
    ///
    /// When `name` is a link or not a directory; it is removed then, so that a path below
    /// it no longer leads anywhere. And when `base` cannot be opened without following a
    /// link.
    pub fn open(base: &Path, name: &str) -> Result<Option<Self>, Refusal> {
        let base = match rustix::fs::openat2(
            CWD,
            base,
            directory_flags(),
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        ) {
            Ok(base) => base,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(open_refusal("the directory of the service", error)),
        };
        match rustix::fs::openat2(&base, name, directory_flags(), Mode::empty(), below()) {
            Ok(directory) => Ok(Some(Self { directory })),
            Err(Errno::NOENT) => Ok(None),
            Err(error @ (Errno::LOOP | Errno::NOTDIR)) => {
                // A link or a file where the directory belongs. The kernel reports both
                // alike when a directory is asked for; the name itself tells them apart.
                let is_link = rustix::fs::statat(&base, name, AtFlags::SYMLINK_NOFOLLOW)
                    .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Symlink);
                // Removing the name removes the link, never what it points to.
                let _ = rustix::fs::unlinkat(&base, name, AtFlags::empty());
                Err(open_refusal(
                    "the directory of offers",
                    if is_link { Errno::LOOP } else { error },
                ))
            }
            Err(error) => Err(open_refusal("the directory of offers", error)),
        }
    }

    /// Opens the file `name` in the directory and judges what was opened.
    fn open_file(&self, name: &str, max: u64) -> Result<Option<(File, u64)>, Refusal> {
        let flags =
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY;
        let file = match rustix::fs::openat2(&self.directory, name, flags, Mode::empty(), below()) {
            Ok(file) => file,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(open_refusal("the file", error)),
        };
        let stat = rustix::fs::fstat(&file)
            .map_err(|error| refusal(format!("the file cannot be examined: {error}")))?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(refusal("not a regular file"));
        }
        if stat.st_nlink != 1 {
            return Err(refusal("the file has more than one name (a hard link)"));
        }
        let length = u64::try_from(stat.st_size).unwrap_or(u64::MAX);
        if length == 0 {
            return Err(refusal("the file is empty"));
        }
        if length > max {
            return Err(refusal(format!(
                "the file has {length} bytes, more than the {max} allowed"
            )));
        }
        Ok(Some((File::from(file), length)))
    }

    /// Copies the file `name` to `sink`: exactly the bytes it had when it was opened.
    /// `Ok(None)` when there is no such file, otherwise the number of bytes.
    ///
    /// # Errors
    ///
    /// When what has that name is not a regular file with a single name and between 1 and
    /// `max` bytes, when it grew or shrank while it was read, or when `sink` fails.
    pub fn copy_to(
        &self,
        name: &str,
        max: u64,
        sink: &mut dyn Write,
    ) -> Result<Option<u64>, Refusal> {
        let Some((file, length)) = self.open_file(name, max)? else {
            return Ok(None);
        };
        // One byte more than expected is asked for: a file that grew gives it.
        let mut reader = file.take(length.saturating_add(1));
        let mut piece = vec![0_u8; PIECE];
        let mut copied = 0_u64;
        loop {
            let read = match reader.read(&mut piece) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(refusal(format!(
                        "the file cannot be read: {}",
                        error.kind()
                    )));
                }
            };
            copied += read as u64;
            if copied > length {
                return Err(refusal("the file grew while it was read"));
            }
            sink.write_all(&piece[..read]).map_err(|error| {
                Refusal::new(
                    "helper failed",
                    format!("the copy cannot be written: {}", error.kind()),
                )
            })?;
        }
        if copied != length {
            return Err(refusal("the file shrank while it was read"));
        }
        Ok(Some(length))
    }

    /// The bytes of the small file `name`, `None` when there is none that can be taken:
    /// for a file whose absence and whose refusal mean the same.
    #[must_use]
    pub fn read(&self, name: &str, max: u64) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        self.copy_to(name, max, &mut bytes).ok()??;
        Some(bytes)
    }

    /// Removes whatever has the name `name` in the directory: a file, a link (never what it
    /// points to), a FIFO, an empty directory. A directory with content is moved aside
    /// under another name instead of being walked through.
    pub fn remove(&self, name: &str) {
        match rustix::fs::unlinkat(&self.directory, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => return,
            Err(_) => {}
        }
        match rustix::fs::unlinkat(&self.directory, name, AtFlags::REMOVEDIR) {
            Ok(()) | Err(Errno::NOENT) => return,
            Err(_) => {}
        }
        for attempt in 0..16_u32 {
            let aside = format!("{name}.refused-{}-{attempt}", std::process::id());
            if rustix::fs::renameat(&self.directory, name, &self.directory, &aside).is_ok() {
                return;
            }
        }
    }
}
