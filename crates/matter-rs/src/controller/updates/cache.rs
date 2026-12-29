//! The service's own copy of the image that is being installed.
//!
//! The engine reads an image twice, once to check it and once as the device fetches it, so
//! nobody else may change the file in between. An image is therefore never offered from
//! where it was found: it is copied, from the operator's folder or from the download, into
//! a folder of the service's own inside the state directory, and offered from there.
//!
//! - The folder is made for the service's user alone (mode 0700 on Unix) and its file is
//!   written for that user alone (0600).
//! - The file has a fixed name. Nothing of an address, of a ledger's answer or of a file
//!   name in the operator's folder is part of a path here.
//! - It holds one image at a time: there is one update at a time. It is emptied before an
//!   image is copied, after the update however it ended, and when the service starts, so
//!   that what a crash left behind does not stay.
//! - A copy is given up when it grows past the size it was said to have, and it is complete
//!   only when it has exactly that size. What the folder holds, with the new copy, stays
//!   within the configured limit.

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

/// The name of the folder in the state directory. The dot keeps it apart from the keys of
/// the storage, which have none.
pub(crate) const CACHE_DIR: &str = "update-image.cache";

/// The name of the copy while it is written.
const PARTIAL: &str = "image.part";

/// The name of the complete copy.
const COMPLETE: &str = "image.ota";

/// The folder of the service's own copies.
#[derive(Debug, Clone)]
pub(super) struct Cache {
    dir: PathBuf,
    /// The most bytes the folder may hold.
    max_size: u64,
}

/// A copy that is being written.
pub(super) struct Partial {
    file: File,
    path: PathBuf,
    complete: PathBuf,
    /// The size the complete copy must have.
    expected: u64,
    written: u64,
}

impl Cache {
    pub(super) fn new(dir: PathBuf, max_size: u64) -> Self {
        Self { dir, max_size }
    }

    /// Makes the folder, for the service's user alone, and empties it.
    pub(super) fn prepare(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))?;
        }
        self.clear()
    }

    /// Removes what the folder holds. A folder that does not exist holds nothing.
    pub(super) fn clear(&self) -> io::Result<()> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let mut first = Ok(());
        for entry in entries {
            let path = entry?.path();
            // A link is removed, not followed; a directory is none of ours and is said.
            let removed = match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_dir() => Err(io::Error::other(format!(
                    "{} is a directory, which the service did not put there",
                    path.display()
                ))),
                _ => std::fs::remove_file(&path),
            };
            if let Err(error) = removed
                && first.is_ok()
            {
                first = Err(error);
            }
        }
        first
    }

    /// How many bytes the folder holds.
    fn used(&self) -> io::Result<u64> {
        let mut used = 0_u64;
        for entry in std::fs::read_dir(&self.dir)? {
            used = used.saturating_add(entry?.metadata()?.len());
        }
        Ok(used)
    }

    /// Begins the copy of an image of `expected` bytes, in an emptied folder.
    pub(super) fn begin(&self, expected: u64) -> io::Result<Partial> {
        self.prepare()?;
        let used = self.used()?;
        if used.saturating_add(expected) > self.max_size {
            return Err(io::Error::other(format!(
                "the image of {expected} bytes does not fit into the service's folder for \
                 update files, which holds {used} bytes and may hold {} \
                 (`controller.updates.max_cache_size`)",
                self.max_size
            )));
        }
        let path = self.dir.join(PARTIAL);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        Ok(Partial {
            file: options.open(&path)?,
            path,
            complete: self.dir.join(COMPLETE),
            expected,
            written: 0,
        })
    }
}

impl Partial {
    /// Appends a piece. A copy that would grow past its size is refused.
    pub(super) fn write(&mut self, piece: &[u8]) -> io::Result<()> {
        let written = self.written.saturating_add(piece.len() as u64);
        if written > self.expected {
            return Err(io::Error::other(format!(
                "the file is larger than the {} bytes it was said to have",
                self.expected
            )));
        }
        self.file.write_all(piece)?;
        self.written = written;
        Ok(())
    }

    /// Appends the content of the file at `source`, up to the size of the copy and one byte
    /// more, which makes a source that is larger a failure.
    pub(super) fn copy_from(&mut self, source: &Path) -> io::Result<()> {
        let mut source = File::open(source)?.take(self.expected.saturating_add(1));
        let mut buffer = vec![0_u8; 64 * 1024];
        loop {
            let read = source.read(&mut buffer)?;
            if read == 0 {
                return Ok(());
            }
            self.write(&buffer[..read])?;
        }
    }

    /// Ends the copy: it is complete only with exactly the size it was said to have. The
    /// path of the complete copy.
    pub(super) fn finish(mut self) -> io::Result<PathBuf> {
        if self.written != self.expected {
            return Err(io::Error::other(format!(
                "the file has {} bytes, not the {} bytes it was said to have",
                self.written, self.expected
            )));
        }
        self.file.flush()?;
        self.file.sync_all()?;
        std::fs::rename(&self.path, &self.complete)?;
        Ok(self.complete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(name: &str, max_size: u64) -> (Cache, PathBuf) {
        let dir = std::env::temp_dir()
            .join(format!(
                "matter-rs-update-cache-{}-{name}",
                std::process::id()
            ))
            .join(CACHE_DIR);
        let _ = std::fs::remove_dir_all(&dir);
        (Cache::new(dir.clone(), max_size), dir)
    }

    #[test]
    fn a_copy_is_complete_only_with_the_size_it_was_said_to_have() {
        let (cache, dir) = cache("size", 1000);
        let mut partial = cache.begin(10).unwrap();
        partial.write(b"12345").unwrap();
        assert!(dir.join(PARTIAL).is_file());
        // Too short.
        let error = partial.finish().unwrap_err().to_string();
        assert!(error.contains("has 5 bytes, not the 10 bytes"), "{error}");

        // Too long: refused with the piece that passes the size.
        let mut partial = cache.begin(10).unwrap();
        partial.write(b"1234567890").unwrap();
        let error = partial.write(b"1").unwrap_err().to_string();
        assert!(error.contains("larger than the 10 bytes"), "{error}");

        // Exact.
        let mut partial = cache.begin(10).unwrap();
        partial.write(b"12345").unwrap();
        partial.write(b"67890").unwrap();
        let path = partial.finish().unwrap();
        assert_eq!(path, dir.join(COMPLETE));
        assert_eq!(std::fs::read(&path).unwrap(), b"1234567890");
        assert!(!dir.join(PARTIAL).exists());
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_folder_is_emptied_before_a_copy_and_holds_no_more_than_its_limit() {
        let (cache, dir) = cache("limit", 100);
        cache.prepare().unwrap();
        // What a crash left behind.
        std::fs::write(dir.join(PARTIAL), vec![0; 90]).unwrap();
        std::fs::write(dir.join(COMPLETE), vec![0; 90]).unwrap();
        std::fs::write(dir.join("something-else"), vec![0; 90]).unwrap();

        let partial = cache.begin(100).unwrap();
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [PARTIAL]);
        drop(partial);

        let error = cache.begin(101).map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("does not fit"), "{error}");
        assert!(error.contains("max_cache_size"), "{error}");

        cache.clear().unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        // Clearing a folder that is not there is nothing.
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
        cache.clear().unwrap();
    }

    #[test]
    fn a_source_is_copied_up_to_its_size_and_a_larger_one_is_refused() {
        let (cache, dir) = cache("copy", 1000);
        let source = dir.parent().unwrap().join("source.ota");
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::fs::write(&source, b"0123456789").unwrap();

        let mut partial = cache.begin(10).unwrap();
        partial.copy_from(&source).unwrap();
        let path = partial.finish().unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"0123456789");
        // The source is as it was.
        assert_eq!(std::fs::read(&source).unwrap(), b"0123456789");

        // The source grew since it was looked at.
        let mut partial = cache.begin(9).unwrap();
        assert!(partial.copy_from(&source).is_err());
        // The source shrank.
        let mut partial = cache.begin(11).unwrap();
        partial.copy_from(&source).unwrap();
        assert!(partial.finish().is_err());
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_folder_and_the_copy_are_for_the_services_user_alone() {
        use std::os::unix::fs::PermissionsExt as _;

        let (cache, dir) = cache("modes", 1000);
        // A folder that exists with other rights is put right.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut partial = cache.begin(3).unwrap();
        partial.write(b"abc").unwrap();
        let path = partial.finish().unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&path), 0o600);
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_the_folder_is_removed_and_not_followed() {
        let (cache, dir) = cache("link", 1000);
        cache.prepare().unwrap();
        let outside = dir.parent().unwrap().join("outside");
        std::fs::write(&outside, b"keep").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join(PARTIAL)).unwrap();

        // The copy is a new file of its own, not a write through the link.
        let mut partial = cache.begin(3).unwrap();
        partial.write(b"new").unwrap();
        partial.finish().unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }
}
