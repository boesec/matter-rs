//! Feeds arbitrary bytes, in pieces of arbitrary sizes, to the check every engine runs an
//! image through that a node fetches for itself: what a provider sends in a transfer. The
//! first twelve bytes are what the node is and runs, the version it was offered and how the
//! rest is cut into pieces; the rest is the file. The check must end every input with a
//! name and never panic, and what it releases for the sink must be the file, in order, and
//! never more than the product allows.
//!
//! Run with `cargo fuzz run image_check` from `crates/engine-rsmatter` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;
use matter_rs_engine::{DeviceFirmware, FetchEnd, ImageCheck, ProductId, VendorId};

fuzz_target!(|data: &[u8]| {
    let Some((settings, file)) = data.split_first_chunk::<12>() else {
        return;
    };
    let node = DeviceFirmware {
        vendor_id: VendorId::new(u16::from_le_bytes([settings[0], settings[1]])),
        product_id: ProductId::new(u16::from_le_bytes([settings[2], settings[3]])),
        software_version: u32::from_le_bytes([settings[4], settings[5], settings[6], settings[7]]),
    };
    let offered = node
        .software_version
        .wrapping_add(u32::from(settings[8]));
    let piece = usize::from(settings[9]) + 1;
    // A limit around the size of the file, so that both sides of it are reached.
    let limit = (file.len() as u64 + u64::from(settings[10])).saturating_sub(u64::from(settings[11]));

    let mut check = ImageCheck::new(node, offered, limit);
    let mut released = Vec::new();
    for piece in file.chunks(piece) {
        match check.take(piece) {
            Ok(part) => {
                released.extend_from_slice(&part.start);
                released.extend_from_slice(part.payload);
            }
            Err(end) => {
                assert!(!matches!(end, FetchEnd::Fetched(_)), "fetched before the end");
                assert!(released.len() as u64 <= limit, "more than the limit was released");
                assert!(file.starts_with(&released), "what was released is not the file");
                return;
            }
        }
        assert!(check.taken() <= limit, "more than the limit was taken");
    }
    assert!(released.len() as u64 <= limit, "more than the limit was released");
    assert!(file.starts_with(&released), "what was released is not the file");
    // No digest of 32 zero bytes is the digest of a payload anybody can find.
    let end = check.finish(&[0; 32]);
    assert!(!matches!(end, FetchEnd::Fetched(_)), "fetched with another digest");
});
