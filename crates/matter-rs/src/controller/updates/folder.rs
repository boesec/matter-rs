//! The operator's folder of update files (`controller.updates.dir`).
//!
//! The folder is only read. Every `*.ota` file directly in it is looked at: its header says
//! which product and version it is for. A file that cannot be read, is no image, is not as
//! long as its header says or is larger than the configured limit is named with the reason
//! and left out; the others are the images of the folder. A file whose name, size and time
//! of change are what the last look saw is not read again.
//!
//! Everything a file says is external input: the header is read by the engine facade's
//! reader, which is fuzzed, and a name goes into answers as text, never into a path.

use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use matter_rs_engine::ImageHeader;
use matter_rs_engine::update::{IMAGE_PREFIX_LEN, MAX_IMAGE_HEADER_LEN};

/// The most files of the folder that are looked at; the rest is named as left out.
pub(super) const MAX_FILES: usize = 1024;

/// The most files that are named as unusable.
const MAX_PROBLEMS: usize = 64;

/// An image file of the folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FolderImage {
    /// The name of the file, as text.
    pub(super) name: String,
    /// Where it is.
    pub(super) path: PathBuf,
    /// Its size in bytes.
    pub(super) size: u64,
    /// When it was last changed, where the file system says.
    modified: Option<SystemTime>,
    /// Its header.
    pub(super) header: ImageHeader,
}

/// What a look at the folder found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Scan {
    /// The images, by name.
    pub(super) images: Vec<FolderImage>,
    /// The files that are left out, by name, with the reason.
    pub(super) problems: Vec<(String, String)>,
    /// Why the folder itself could not be read.
    pub(super) error: Option<String>,
}

/// Whether a name is that of an update file.
fn is_image_name(name: &str) -> bool {
    name.len() > 4
        && name
            .get(name.len() - 4..)
            .is_some_and(|end| end.eq_ignore_ascii_case(".ota"))
}

/// Reads the header of the file at `path`, which is `size` bytes long.
fn read_header(path: &Path, size: u64) -> Result<ImageHeader, String> {
    let mut file = File::open(path).map_err(|error| format!("cannot be opened: {error}"))?;
    let mut start = Vec::new();
    file.by_ref()
        .take((IMAGE_PREFIX_LEN + MAX_IMAGE_HEADER_LEN) as u64)
        .read_to_end(&mut start)
        .map_err(|error| format!("cannot be read: {error}"))?;
    let header = ImageHeader::parse(&start).map_err(|fault| fault.to_string())?;
    header.check_size(size).map_err(|fault| fault.to_string())?;
    Ok(header)
}

/// Looks at the folder. `previous` is the last look: a file it saw unchanged is not read
/// again. A file of more than `max_size` bytes is left out.
pub(super) fn scan(dir: &Path, previous: &Scan, max_size: u64) -> Scan {
    let mut scan = Scan::default();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            scan.error = Some(format!("the folder cannot be read: {error}"));
            return scan;
        }
    };
    let mut files: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            )
        })
        .filter(|(name, _)| is_image_name(name))
        .collect();
    files.sort();
    let left_out = files.len().saturating_sub(MAX_FILES);
    files.truncate(MAX_FILES);

    let mut problem = |name: String, reason: String| {
        if scan.problems.len() < MAX_PROBLEMS {
            scan.problems.push((name, reason));
        }
    };
    let mut images = Vec::new();
    for (name, path) in files {
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                problem(name, format!("cannot be looked at: {error}"));
                continue;
            }
        };
        if !metadata.is_file() {
            continue;
        }
        let (size, modified) = (metadata.len(), metadata.modified().ok());
        if size > max_size {
            problem(
                name,
                format!(
                    "is {size} bytes, more than the limit of {max_size} bytes \
                     (`controller.updates.max_image_size`)"
                ),
            );
            continue;
        }
        let seen = previous.images.iter().find(|image| {
            image.name == name
                && image.size == size
                && image.modified.is_some()
                && image.modified == modified
        });
        let header = match seen {
            Some(image) => Ok(image.header.clone()),
            None => read_header(&path, size),
        };
        match header {
            Ok(header) => images.push(FolderImage {
                name,
                path,
                size,
                modified,
                header,
            }),
            Err(reason) => problem(name, reason),
        }
    }
    if left_out > 0 {
        problem(
            String::from("(more files)"),
            format!("{left_out} files beyond the first {MAX_FILES} are not looked at"),
        );
    }
    scan.images = images;
    scan
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use matter_rs_engine::testing::update::TestImage;
    use matter_rs_engine::{ProductId, VendorId};

    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "matter-rs-update-folder-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn image(version: u32) -> Vec<u8> {
        TestImage::new(VendorId::new(0xFFF1), ProductId::new(0x8001), version).build()
    }

    #[test]
    fn images_are_read_and_broken_files_are_named_and_skipped() {
        let dir = folder("read");
        std::fs::write(dir.join("light-2.ota"), image(2)).unwrap();
        std::fs::write(dir.join("LIGHT-3.OTA"), image(3)).unwrap();
        std::fs::write(dir.join("notes.txt"), b"not looked at").unwrap();
        std::fs::write(dir.join("garbage.ota"), b"this is no image at all").unwrap();
        std::fs::write(dir.join("empty.ota"), b"").unwrap();
        let mut cut = image(4);
        cut.truncate(cut.len() - 1);
        std::fs::write(dir.join("cut.ota"), cut).unwrap();
        std::fs::create_dir(dir.join("folder.ota")).unwrap();

        let scan = scan(&dir, &Scan::default(), 1_000_000);
        assert_eq!(scan.error, None);
        let found: Vec<(&str, u32)> = scan
            .images
            .iter()
            .map(|image| (image.name.as_str(), image.header.software_version))
            .collect();
        assert_eq!(found, [("LIGHT-3.OTA", 3), ("light-2.ota", 2)]);
        assert_eq!(scan.images[1].header.vendor_id, VendorId::new(0xFFF1));
        assert_eq!(scan.images[1].size, image(2).len() as u64);
        let problems: Vec<&str> = scan
            .problems
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(problems, ["cut.ota", "empty.ota", "garbage.ota"]);
        assert!(scan.problems[0].1.contains("bytes"), "{:?}", scan.problems);

        // Nothing in the folder was changed or deleted.
        assert_eq!(
            std::fs::read(dir.join("garbage.ota")).unwrap(),
            b"this is no image at all"
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 7);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn new_and_changed_files_are_noticed_by_the_next_look() {
        let dir = folder("changes");
        std::fs::write(dir.join("a.ota"), image(2)).unwrap();
        let first = scan(&dir, &Scan::default(), 1_000_000);
        assert_eq!(first.images.len(), 1);

        std::fs::write(dir.join("b.ota"), image(3)).unwrap();
        let second = scan(&dir, &first, 1_000_000);
        assert_eq!(second.images.len(), 2);
        assert_eq!(second.images[0], first.images[0]);

        // A file that was replaced by one of another size is read again.
        let larger = TestImage::new(VendorId::new(0xFFF1), ProductId::new(0x8001), 5)
            .with_payload(vec![7; 300])
            .build();
        std::fs::write(dir.join("a.ota"), larger).unwrap();
        let third = scan(&dir, &second, 1_000_000);
        assert_eq!(third.images[0].header.software_version, 5);

        std::fs::remove_file(dir.join("b.ota")).unwrap();
        assert_eq!(scan(&dir, &third, 1_000_000).images.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_over_the_limit_and_a_missing_folder_are_said() {
        let dir = folder("limit");
        let bytes = image(2);
        std::fs::write(dir.join("a.ota"), &bytes).unwrap();
        let scan_small = scan(&dir, &Scan::default(), bytes.len() as u64 - 1);
        assert!(scan_small.images.is_empty());
        assert!(scan_small.problems[0].1.contains("more than the limit"));
        assert_eq!(
            scan(&dir, &Scan::default(), bytes.len() as u64)
                .images
                .len(),
            1
        );
        std::fs::remove_dir_all(&dir).unwrap();

        let gone = scan(&dir, &Scan::default(), 1_000_000);
        assert!(gone.images.is_empty());
        assert!(gone.error.unwrap().starts_with("the folder cannot be read"));
    }

    #[test]
    fn only_names_that_end_in_ota_are_images() {
        for name in ["a.ota", "a.OTA", "a.b.Ota", "ä.ota"] {
            assert!(is_image_name(name), "{name}");
        }
        for name in [".ota", "ota", "a.ota.part", "a.bin", "", "aota", "ä"] {
            assert!(!is_image_name(name), "{name}");
        }
    }
}
