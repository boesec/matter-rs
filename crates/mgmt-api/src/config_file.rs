//! The configuration file on disk: reading it and replacing it atomically.

use std::fs::{self, OpenOptions};
use std::hash::{BuildHasher, RandomState};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

/// The configuration file as it is on disk.
pub(crate) struct Current {
    /// Its content.
    pub(crate) bytes: Vec<u8>,
    /// Its Unix permission bits, where the platform has them.
    pub(crate) mode: Option<u32>,
}

/// Reads the configuration file.
pub(crate) fn read(path: &Path) -> io::Result<Current> {
    let bytes = fs::read(path)?;
    Ok(Current {
        bytes,
        mode: file_mode(path),
    })
}

#[cfg(unix)]
fn file_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .ok()
        .map(|metadata| metadata.permissions().mode())
}

#[cfg(not(unix))]
fn file_mode(_path: &Path) -> Option<u32> {
    None
}

/// The path of the backup that [`replace`] keeps of `path`: `<name>.bak` next to it.
pub(crate) fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bak");
    path.with_file_name(name)
}

/// A name for a temporary file next to `path`: hidden, and with a random part (every
/// `RandomState` hashes with a key of its own) so that two writers never share one. The file
/// is created with `create_new`, so a name that is taken after all is an error, not a file
/// written twice.
fn temporary_path(path: &Path, purpose: &str) -> PathBuf {
    let unique = RandomState::new().hash_one(std::process::id());
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    name.push(format!(".{unique:016x}.{purpose}"));
    path.with_file_name(name)
}

/// Creates `path` with `bytes` and flushes it to the disk. The file must not exist. On Unix it
/// ends up with exactly the permission bits `mode`, owner-only when there are none to copy,
/// because it holds secrets.
fn write_new(path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    let bits = mode.map_or(0o600, |mode| mode & 0o777);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Never more than the owner's share of the final bits while the content is written.
        options.mode(bits & 0o600);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    // The mode given at creation is masked by the umask of the process, so the bits are set
    // on the open file.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(bits))?;
    }
    file.sync_all()
}

/// Flushes a directory, so that a rename in it survives a power loss. Windows has no handle
/// to flush a directory through; there the file system journals the rename.
#[cfg(unix)]
fn sync_directory(directory: &Path) -> io::Result<()> {
    fs::File::open(directory)?.sync_all()
}

/// Replaces the configuration file at `path` by `text` and keeps `previous`, its content so
/// far, as `<name>.bak` next to it. Returns the path of the backup.
///
/// The new content is written to a temporary file in the same directory, flushed, and renamed
/// over the file, so at every moment the path holds either the old or the new content, never
/// a part of one. The backup is put in place the same way before the file is replaced.
pub(crate) fn replace(path: &Path, text: &str, previous: &Current) -> io::Result<PathBuf> {
    #[cfg(unix)]
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let backup = backup_path(path);
    let new_file = temporary_path(path, "new");
    let new_backup = temporary_path(path, "bak");

    let result = (|| {
        write_new(&new_file, text.as_bytes(), previous.mode)?;
        write_new(&new_backup, &previous.bytes, previous.mode)?;
        fs::rename(&new_backup, &backup)?;
        fs::rename(&new_file, path)?;
        #[cfg(unix)]
        sync_directory(&directory)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&new_file);
        let _ = fs::remove_file(&new_backup);
    }
    result.map(|()| backup)
}

/// Creates the file at `path` with `text`. The content is written to a temporary file in the
/// same directory, flushed, and renamed into place, so the path never holds a part of it. The
/// file is owner-only on Unix, like a configuration file that is written for the first time.
pub(crate) fn create(path: &Path, text: &str) -> io::Result<()> {
    #[cfg(unix)]
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let new_file = temporary_path(path, "new");
    let result = (|| {
        write_new(&new_file, text.as_bytes(), None)?;
        fs::rename(&new_file, path)?;
        #[cfg(unix)]
        sync_directory(&directory)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&new_file);
    }
    result
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::{backup_path, create, read, replace};

    fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("matter-rs-mgmt-file-{}-{name}", std::process::id()));
        if directory.exists() {
            fs::remove_dir_all(&directory).unwrap();
        }
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn names(directory: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn replace_writes_the_file_and_keeps_the_previous_one() {
        let directory = scratch("replace");
        let path = directory.join("config.toml");
        fs::write(&path, "first").unwrap();

        let backup = replace(&path, "second", &read(&path).unwrap()).unwrap();
        assert_eq!(backup, directory.join("config.toml.bak"));
        assert_eq!(backup, backup_path(&path));
        assert_eq!(fs::read_to_string(&path).unwrap(), "second");
        assert_eq!(fs::read_to_string(&backup).unwrap(), "first");

        // A second write replaces the backup; no temporary file stays behind.
        replace(&path, "third", &read(&path).unwrap()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "third");
        assert_eq!(fs::read_to_string(&backup).unwrap(), "second");
        assert_eq!(names(&directory), ["config.toml", "config.toml.bak"]);
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_failed_write_leaves_the_file_and_no_temporary_files() {
        let directory = scratch("failed");
        let path = directory.join("config.toml");
        fs::write(&path, "first").unwrap();
        let current = read(&path).unwrap();
        // The backup cannot be put in place: its name is taken by a directory that is not
        // empty.
        fs::create_dir_all(backup_path(&path).join("occupied")).unwrap();

        replace(&path, "second", &current).unwrap_err();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");
        assert_eq!(names(&directory), ["config.toml", "config.toml.bak"]);
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn create_writes_a_new_file_and_leaves_nothing_else() {
        let directory = scratch("create");
        let path = directory.join("devices.toml");
        create(&path, "first").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");
        assert_eq!(names(&directory), ["devices.toml"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // A directory that does not exist is an error, not a panic.
        create(&directory.join("missing/devices.toml"), "x").unwrap_err();
        let _ = fs::remove_dir_all(&directory);
    }

    #[cfg(unix)]
    #[test]
    fn the_new_file_and_the_backup_keep_the_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let directory = scratch("mode");
        let path = directory.join("config.toml");
        fs::write(&path, "first").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        let backup = replace(&path, "second", &read(&path).unwrap()).unwrap();
        for file in [&path, &backup] {
            let mode = fs::metadata(file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", file.display());
        }
        let _ = fs::remove_dir_all(&directory);
    }
}
