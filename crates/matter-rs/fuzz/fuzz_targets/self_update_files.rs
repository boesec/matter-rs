//! Feeds arbitrary bytes to what the service reads for an update of itself: the status file of
//! the update helper, the record of an update that was handed over, a downloaded image, and
//! the request and result files of the command line. None of them may panic. A request or a
//! result that is read is written and read again as the same one, and no request is served
//! outside its time. A record that is read is written and read again as the same one and
//! never shows its token; a status never shows its nonce; and no bytes pass the check of an
//! image without a signature of a key that is trusted.
//!
//! Run with `cargo fuzz run self_update_files` from `crates/matter-rs` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;
use matter_rs_update_image::TrustedKey;

/// The readers of the binary, included as the files they are: the binary is no library. They
/// are beside each other here as they are there, so that one finds the other.
#[allow(dead_code, reason = "the target uses the readers, not what the service does with them")]
#[path = "../../src/self_update/files.rs"]
mod files;
#[allow(dead_code, reason = "the target uses the readers, not what the service does with them")]
#[path = "../../src/self_update/helper.rs"]
mod helper;
#[allow(dead_code, reason = "the target uses the readers, not what the service does with them")]
#[path = "../../src/self_update/image.rs"]
mod image;
#[allow(dead_code, reason = "the target uses the readers, not what the service does with them")]
#[path = "../../src/self_update/wire.rs"]
mod wire;

/// A key nobody has the other half of: the generator of the curve. The fuzzer has no way to
/// sign with it, so an image that passes has found a hole.
const KEY: [u8; 65] = [
    0x04, 0x6B, 0x17, 0xD1, 0xF2, 0xE1, 0x2C, 0x42, 0x47, 0xF8, 0xBC, 0xE6, 0xE5, 0x63, 0xA4,
    0x40, 0xF2, 0x77, 0x03, 0x7D, 0x81, 0x2D, 0xEB, 0x33, 0xA0, 0xF4, 0xA1, 0x39, 0x45, 0xD8,
    0x98, 0xC2, 0x96, 0x4F, 0xE3, 0x42, 0xE2, 0xFE, 0x1A, 0x7F, 0x9B, 0x8E, 0xE7, 0xEB, 0x4A,
    0x7C, 0x0F, 0x9E, 0x16, 0x2B, 0xCE, 0x33, 0x57, 0x6B, 0x31, 0x5E, 0xCE, 0xCB, 0xB6, 0x40,
    0x68, 0x37, 0xBF, 0x51, 0xF5,
];

fuzz_target!(|data: &[u8]| {
    helper::check_status_promises(data);
    files::check_record_promises(data);
    image::check_image_promises(data, &TrustedKey::from_sec1(KEY));
    wire::check_wire_promises(data);
});
