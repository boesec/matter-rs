//! `main.conf` on the disk: read whole, and replaced in one step.
//!
//! The new content goes into a file of its own next to the old one, which then takes its
//! name. A program that reads the file, and a machine that loses its power, sees the old
//! content or the new one and never a part. The owner, the group and the mode are those of
//! the old file. A symbolic link stays one: the file it points to is replaced.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _, fchown};
use std::path::{Path, PathBuf};

/// More than any `main.conf`; a larger file is something else.
const LARGEST: u64 = 1024 * 1024;

/// Whose the file is and who may read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Access {
    owner: u32,
    group: u32,
    mode: u32,
}

/// The file as it was read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Found {
    /// The file itself, behind any symbolic link.
    path: PathBuf,
    /// Its content.
    pub(crate) bytes: Vec<u8>,
    access: Access,
}

/// Reads the file; `None` when there is none.
///
/// # Errors
///
/// A sentence that names the file: it is no ordinary file, it cannot be read, it is a link
/// to nothing.
pub(crate) fn read(path: &Path) -> Result<Option<Found>, String> {
    let target = match fs::canonicalize(path) {
        Ok(target) => target,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return if fs::symlink_metadata(path).is_ok() {
                Err(format!(
                    "{} is a symbolic link to a file that does not exist",
                    path.display()
                ))
            } else {
                Ok(None)
            };
        }
        Err(error) => return Err(cannot("read", path, &error)),
    };
    // Looked at before it is opened: opening a pipe would wait for a writer.
    let metadata = fs::metadata(&target).map_err(|error| cannot("read", path, &error))?;
    if !metadata.is_file() {
        return Err(format!("{} is no ordinary file", path.display()));
    }
    let mut bytes = Vec::new();
    File::open(&target)
        .and_then(|file| file.take(LARGEST + 1).read_to_end(&mut bytes))
        .map_err(|error| cannot("read", path, &error))?;
    if bytes.len() as u64 > LARGEST {
        return Err(format!(
            "{} is larger than a configuration file of BlueZ can be",
            path.display()
        ));
    }
    Ok(Some(Found {
        path: target,
        bytes,
        access: Access {
            owner: metadata.uid(),
            group: metadata.gid(),
            mode: metadata.mode() & 0o7777,
        },
    }))
}

impl Found {
    /// Where the copy of the file is kept: next to it.
    pub(crate) fn copy_path(&self) -> PathBuf {
        with_suffix(&self.path, ".before-matter-rs")
    }

    /// Keeps a copy of the file as it is, instead of an earlier copy.
    pub(crate) fn keep_copy(&self) -> Result<PathBuf, String> {
        let copy = self.copy_path();
        put(&copy, &self.bytes, Some(self.access))?;
        Ok(copy)
    }

    /// Replaces the content.
    pub(crate) fn replace(&self, bytes: &[u8]) -> Result<(), String> {
        put(&self.path, bytes, Some(self.access))
    }

    /// Deletes the file.
    pub(crate) fn delete(&self) -> Result<(), String> {
        fs::remove_file(&self.path).map_err(|error| cannot("delete", &self.path, &error))
    }
}

/// Makes the file, which everybody may read, as the package `bluez` does.
pub(crate) fn make(path: &Path, bytes: &[u8]) -> Result<(), String> {
    put(path, bytes, None)
}

fn put(path: &Path, bytes: &[u8], access: Option<Access>) -> Result<(), String> {
    let new = with_suffix(path, ".matter-rs-new");
    let written = write(&new, bytes, access).and_then(|()| fs::rename(&new, path));
    if let Err(error) = written {
        // What is left of the new file is of no use; the old one was not touched.
        let _ = fs::remove_file(&new);
        return Err(cannot("write", path, &error));
    }
    // The name is on the disk once the directory is. The file is in place either way.
    if let Some(directory) = path.parent() {
        let _ = File::open(directory).and_then(|directory| directory.sync_all());
    }
    Ok(())
}

fn write(path: &Path, bytes: &[u8], access: Option<Access>) -> io::Result<()> {
    // Left over from a run that was cut off.
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    if let Some(access) = access {
        fchown(&file, Some(access.owner), Some(access.group))?;
    }
    file.set_permissions(Permissions::from_mode(
        access.map_or(0o644, |access| access.mode),
    ))?;
    file.sync_all()
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    PathBuf::from(name)
}

fn cannot(what: &str, path: &Path, error: &io::Error) -> String {
    format!("cannot {what} {}: {error}", path.display())
}
