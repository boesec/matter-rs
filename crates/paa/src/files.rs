//! Certificate files: the configured directory and the cache.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;

use crate::KeyId;

/// The largest certificate file that is read. An attestation authority is well below a
/// kilobyte; a PEM bundle of every production root is below this.
const MAX_FILE: u64 = 1024 * 1024;

/// The DER of every certificate in PEM text. What is not a readable certificate section is
/// left out.
pub(crate) fn pem_certificates(pem: &[u8]) -> Vec<Vec<u8>> {
    CertificateDer::pem_slice_iter(pem)
        .filter_map(Result::ok)
        .map(|der| der.as_ref().to_vec())
        .collect()
}

/// Entry point of the fuzz target for PEM text: any bytes, no panic.
#[doc(hidden)]
pub fn fuzz_pem(pem: &[u8]) {
    let _ = pem_certificates(pem);
}

/// The certificates of a directory, in the order of the file names, each with where it comes
/// from: `*.der` holds one certificate, `*.pem` one or more. Other files and sub-directories
/// are ignored; what cannot be read is skipped with a warning.
pub(crate) fn read_dir(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            log::warn!(
                "attestation roots: the directory {} cannot be read: {error}",
                dir.display()
            );
            return Vec::new();
        }
    };
    let mut paths: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    paths.sort();

    let mut certificates = Vec::new();
    for path in paths {
        let extension = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        let pem = match extension.as_deref() {
            Some("der") => false,
            Some("pem") => true,
            _ => continue,
        };
        let origin = path.display().to_string();
        let bytes = match read_bounded(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                log::warn!("attestation roots: {origin} is skipped: {error}");
                continue;
            }
        };
        if pem {
            let found = pem_certificates(&bytes);
            if found.is_empty() {
                log::warn!("attestation roots: {origin} is skipped: no certificate in it");
            }
            certificates.extend(found.into_iter().map(|der| (origin.clone(), der)));
        } else {
            certificates.push((origin, bytes));
        }
    }
    certificates
}

fn read_bounded(path: &Path) -> io::Result<Vec<u8>> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    if meta.len() > MAX_FILE {
        return Err(io::Error::other(format!("larger than {MAX_FILE} bytes")));
    }
    fs::read(path)
}

/// Replaces the directory `dir` by one that holds `<key identifier>.der` for every root.
///
/// The new content is written next to it first and then moved into place, so a failure while
/// writing leaves the old directory as it was.
pub(crate) fn replace_dir(dir: &Path, roots: &BTreeMap<KeyId, Vec<u8>>) -> io::Result<()> {
    let sibling = |suffix: &str| {
        let mut name = dir.file_name().unwrap_or_default().to_os_string();
        name.push(suffix);
        dir.with_file_name(name)
    };
    let new = sibling(".new");
    let old = sibling(".old");
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }
    remove_dir(&new)?;
    remove_dir(&old)?;
    fs::create_dir(&new)?;
    for (id, der) in roots {
        let name: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
        fs::write(new.join(format!("{name}.der")), der)?;
    }
    let had_old = dir.exists();
    if had_old {
        fs::rename(dir, &old)?;
    }
    if let Err(error) = fs::rename(&new, dir) {
        if had_old {
            // Put the old cache back; if that fails too, the first error is the one to report.
            let _ = fs::rename(&old, dir);
        }
        return Err(error);
    }
    remove_dir(&old)
}

fn remove_dir(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
