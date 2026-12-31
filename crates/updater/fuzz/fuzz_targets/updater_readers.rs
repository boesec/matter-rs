//! Feeds arbitrary bytes to every reader of the update helper. None of them may panic, and
//! what a reader accepts must be what its writer writes.

#![no_main]

use libfuzzer_sys::fuzz_target;
use matter_rs_updater::tools;
use matter_rs_updater::{Alive, InstallOutcome, Journal, PackageState};

fuzz_target!(|data: &[u8]| {
    // The helper's own journal: strict, so a journal that reads has exactly one encoding.
    if let Some(journal) = Journal::parse(data) {
        assert_eq!(journal.to_bytes(), data, "a journal with two encodings");
    }

    // The sign of life, written by the service.
    if let Some(alive) = Alive::parse(data) {
        let again = Alive::parse(&alive.to_bytes()).expect("what is written reads back");
        assert_eq!(again, alive);
    }

    // The list of failed versions: whatever is in the file, the list stays short and holds
    // versions only, and writing it back changes nothing.
    let failed = tools::failed_versions(data);
    assert!(failed.len() <= tools::MAX_FAILED);
    assert!(failed.iter().all(|version| matter_rs_updater::text::is_version(version)));
    assert_eq!(tools::failed_versions(&tools::failed_bytes(&failed)), failed);

    let _ = matter_rs_updater::text::key_values(data);

    // What other programs print.
    let text = String::from_utf8_lossy(data);
    if let (PackageState::Installed(version), architecture) = tools::package_state(&text) {
        assert!(matter_rs_updater::text::is_version(&version));
        assert!(architecture.is_some());
    }
    let _ = tools::package_fields(&text);
    let _ = tools::service(&text);
    let _ = tools::exec_start_paths(&text);
    if let Some(paths) = tools::listed_paths(&text) {
        assert!(paths.iter().all(|path| path.starts_with('/') && !path.contains("/../")));
    }
    let status = data.first().map(|byte| i32::from(*byte) - 1);
    match tools::install_outcome(status, &text) {
        InstallOutcome::Done => assert_eq!(status, Some(0)),
        InstallOutcome::Busy => assert_eq!(status, Some(2)),
        InstallOutcome::Failed(said) => assert!(!said.contains('\n')),
    }
    let line = matter_rs_updater::text::one_line(&text, 100);
    assert!(line.chars().count() <= 100 && line.chars().all(|c| c == ' ' || c.is_ascii_graphic()));
});
