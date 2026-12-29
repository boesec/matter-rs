//! Feeds arbitrary bytes to the reader of the header of a firmware image file, as the start
//! of a file somebody put into the folder of images or a ledger pointed to: the first eight
//! bytes are what a device says it is and runs, the rest is the file. The reader must name a
//! fault or return a header for every input and never panic; a header it returns must stand
//! the checks against a device, and written out again it must read as the same header.
//!
//! Run with `cargo fuzz run image_header` from `crates/engine-rsmatter` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use libfuzzer_sys::fuzz_target;
use matter_rs_engine::{DeviceFirmware, ImageHeader, ProductId, VendorId};

fuzz_target!(|data: &[u8]| {
    let Some((device, file)) = data.split_first_chunk::<8>() else {
        return;
    };
    let device = DeviceFirmware {
        vendor_id: VendorId::new(u16::from_le_bytes([device[0], device[1]])),
        product_id: ProductId::new(u16::from_le_bytes([device[2], device[3]])),
        software_version: u32::from_le_bytes([device[4], device[5], device[6], device[7]]),
    };
    let Ok(header) = ImageHeader::parse(file) else {
        return;
    };
    let _ = header.applies_to(&device);
    let _ = header.check(&device, device.software_version.wrapping_add(1));
    let _ = header.check_size(file.len() as u64);
    let again = ImageHeader::parse(&header.to_bytes()).expect("a header that was read is written");
    assert_eq!(again.vendor_id, header.vendor_id);
    assert_eq!(again.product_id, header.product_id);
    assert_eq!(again.software_version, header.software_version);
    assert_eq!(again.software_version_string, header.software_version_string);
    assert_eq!(again.payload_size, header.payload_size);
    assert_eq!(again.min_applicable_version, header.min_applicable_version);
    assert_eq!(again.max_applicable_version, header.max_applicable_version);
    assert_eq!(again.release_notes_url, header.release_notes_url);
    assert_eq!(again.digest_algorithm, header.digest_algorithm);
    assert_eq!(again.digest, header.digest);
});
