//! What must hold for every image: nothing but the bytes that were signed is accepted.

mod support;

use std::io::{self, Read};

use matter_rs_update_image::sign::{describe, seal};
use matter_rs_update_image::{
    Architecture, Envelope, Fault, MAX_ENVELOPE_LEN, Manifest, SIGNING_DOMAIN, Target, Trust,
    ota_payload_offset, verify_image,
};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use proptest::prelude::*;
use support::{
    PACKAGE, TEST_KEY_1, TEST_KEY_2, first_key, key, manifest, ota, payload, signed, verify,
};

/// Where the parts of the usual payload are.
struct Layout {
    manifest: std::ops::Range<usize>,
    key_id: std::ops::Range<usize>,
    signature: std::ops::Range<usize>,
    package: usize,
}

fn layout() -> Layout {
    let manifest_len = manifest(PACKAGE).to_bytes().expect("a manifest").len();
    let count = 10 + manifest_len;
    Layout {
        manifest: 10..count,
        key_id: count + 1..count + 9,
        signature: count + 9..count + 73,
        package: count + 73,
    }
}

#[test]
fn the_signed_image_is_accepted() {
    let image = signed();
    let verified = verify(&image, &first_key()).expect("accepted");
    assert_eq!(verified.manifest, manifest(PACKAGE));
    assert_eq!(verified.package_offset, layout().package as u64);
    assert_eq!(&image[layout().package..], PACKAGE);
}

#[test]
fn an_image_without_signature_is_never_accepted() {
    let image = signed();
    let layout = layout();
    // The count says none.
    let mut none = image[..layout.manifest.end].to_vec();
    none.push(0);
    none.extend_from_slice(PACKAGE);
    assert_eq!(
        verify(&none, &first_key()),
        Err(Fault::Malformed {
            reason: "no signature"
        })
    );
    // The signature is zeroes, or ones.
    for filler in [0x00, 0xFF] {
        let mut blank = image.clone();
        blank[layout.signature.clone()].fill(filler);
        assert_eq!(
            verify(&blank, &first_key()),
            Err(Fault::BadSignature {
                id: first_key()[0].id()
            })
        );
    }
    // No container at all: the bare package, and a package that begins like one.
    assert_eq!(verify(PACKAGE, &first_key()), Err(Fault::BadMagic));
    assert!(verify(b"MRSUPD\0\x01", &first_key()).is_err());
}

#[test]
fn every_flipped_bit_of_manifest_key_id_and_signature_refuses_the_image() {
    let image = signed();
    let layout = layout();
    // Every bit of the signature and of the key id, and one bit of every byte before them.
    let mut flips: Vec<(usize, u8)> = Vec::new();
    for at in layout.key_id.start..layout.signature.end {
        flips.extend((0..8).map(|bit| (at, 1_u8 << bit)));
    }
    for at in 0..layout.key_id.start {
        flips.push((at, 1 << (at % 8)));
    }
    for at in layout.package..image.len() {
        flips.push((at, 1 << (at % 8)));
    }
    for (at, mask) in flips {
        let mut broken = image.clone();
        broken[at] ^= mask;
        assert!(
            verify(&broken, &first_key()).is_err(),
            "byte {at} flipped with {mask:#04x} was accepted"
        );
    }
}

#[test]
fn a_cut_or_lengthened_image_is_refused_at_every_length() {
    let image = signed();
    for len in 0..image.len() {
        assert!(
            verify(&image[..len], &first_key()).is_err(),
            "cut to {len} bytes"
        );
    }
    let mut longer = image.clone();
    longer.push(0);
    assert_eq!(
        verify(&longer, &first_key()),
        Err(Fault::SizeMismatch {
            stated: PACKAGE.len() as u64,
            actual: PACKAGE.len() as u64 + 1
        })
    );
}

#[test]
fn a_swapped_package_is_refused() {
    let layout = layout();
    let mut swapped = signed();
    let other = b"another package of the same size";
    assert_eq!(other.len(), PACKAGE.len());
    swapped[layout.package..].copy_from_slice(other);
    assert_eq!(verify(&swapped, &first_key()), Err(Fault::DigestMismatch));
    // The manifest and signature of one release before the package of another.
    let honest = payload(&manifest(other), other, &[&key(TEST_KEY_1)]);
    let mut spliced = signed()[..layout.package].to_vec();
    spliced.extend_from_slice(&honest[layout.package..]);
    assert_eq!(verify(&spliced, &first_key()), Err(Fault::DigestMismatch));
}

#[test]
fn a_signature_of_another_key_or_for_another_purpose_is_refused() {
    let layout = layout();
    let id = first_key()[0].id();
    // Signed by the second key, under the id of the first.
    let mut forged = payload(&manifest(PACKAGE), PACKAGE, &[&key(TEST_KEY_2)]);
    forged[layout.key_id.clone()].copy_from_slice(id.bytes());
    assert_eq!(
        verify(&forged, &first_key()),
        Err(Fault::BadSignature { id })
    );

    // Signed by the right key, but the manifest alone, or under another domain text.
    let private = SigningKey::from_slice(&[&[0_u8; 31][..], &[0xA1]].concat()).expect("a key");
    let manifest_bytes = manifest(PACKAGE).to_bytes().expect("a manifest");
    let other_domain = [
        b"matter-rs self-update manifest v2\0".as_slice(),
        &manifest_bytes,
    ]
    .concat();
    let right = [SIGNING_DOMAIN, &manifest_bytes].concat();
    for (message, accepted) in [
        (&manifest_bytes, false),
        (&other_domain, false),
        (&right, true),
    ] {
        let signature: Signature = private.sign(message);
        let mut image = signed();
        image[layout.signature.clone()].copy_from_slice(&signature.normalize_s().to_bytes());
        assert_eq!(verify(&image, &first_key()).is_ok(), accepted);
    }
}

#[test]
fn a_manifest_is_not_read_before_its_signature_held() {
    // A format of the future, signed by nobody we trust: the answer is about the key.
    let mut image = signed();
    let layout = layout();
    image[layout.manifest.start + 7] = b'9';
    assert!(matches!(
        verify(&image, &[key(TEST_KEY_2).public()]),
        Err(Fault::UnknownKey { .. })
    ));
    assert!(matches!(
        verify(&image, &first_key()),
        Err(Fault::BadSignature { .. })
    ));
}

#[test]
fn signed_statements_we_cannot_follow_are_refused_by_name() {
    let signer = key(TEST_KEY_1);
    let sign_text = |text: String| {
        let private = SigningKey::from_slice(&[&[0_u8; 31][..], &[0xA1]].concat()).expect("a key");
        let signature: Signature = private.sign(&[SIGNING_DOMAIN, text.as_bytes()].concat());
        let mut image = b"MRSUPD\0\x01".to_vec();
        image.extend_from_slice(&u16::try_from(text.len()).expect("short").to_le_bytes());
        image.extend_from_slice(text.as_bytes());
        image.push(1);
        image.extend_from_slice(signer.public().id().bytes());
        image.extend_from_slice(&signature.normalize_s().to_bytes());
        image.extend_from_slice(PACKAGE);
        image
    };
    let text = String::from_utf8(manifest(PACKAGE).to_bytes().expect("a manifest")).expect("text");
    let check = |text: String| verify(&sign_text(text), &first_key());
    assert!(check(text.clone()).is_ok());
    assert!(check(format!("{text}note=more\n")).is_ok());
    assert_eq!(
        check(text.replace("format=1", "format=2")),
        Err(Fault::UnsupportedFormat)
    );
    assert_eq!(
        check(format!("{text}critical.must=1\n")),
        Err(Fault::CriticalField)
    );
    assert_eq!(
        check(text.replace("product=matter-rs", "product=x")),
        Err(Fault::WrongProduct)
    );
    assert_eq!(
        check(text.replace("package_size=32", "package_size=31")),
        Err(Fault::SizeMismatch {
            stated: 31,
            actual: 32
        })
    );
    assert!(matches!(
        check("hello\n".to_owned()),
        Err(Fault::BadManifest { .. })
    ));
}

#[test]
fn the_envelope_has_its_limits() {
    let signer = key(TEST_KEY_1);
    assert_eq!(MAX_ENVELOPE_LEN, 8 + 2 + 4096 + 1 + 4 * 72);
    // Too many signatures, and the same key twice.
    let manifest = manifest(PACKAGE);
    assert!(seal(&manifest, &[]).is_err());
    assert!(seal(&manifest, &[&signer, &signer]).is_err());
    let mut twice = seal(&manifest, &[&signer]).expect("an envelope");
    let entry = twice[twice.len() - 72..].to_vec();
    let count = twice.len() - 73;
    twice[count] = 2;
    twice.extend_from_slice(&entry);
    assert_eq!(
        Envelope::read(&mut &*twice),
        Err(Fault::Malformed {
            reason: "two signatures name the same key"
        })
    );
    let mut five = seal(&manifest, &[&signer]).expect("an envelope");
    five[count] = 5;
    assert_eq!(
        Envelope::read(&mut &*five),
        Err(Fault::Malformed {
            reason: "more signatures than an image may have"
        })
    );
    // A manifest longer than any may be is not even read.
    let mut long = b"MRSUPD\0\x01".to_vec();
    long.extend_from_slice(&4097_u16.to_le_bytes());
    assert_eq!(
        Envelope::read(&mut &*long),
        Err(Fault::Malformed {
            reason: "the manifest is longer than any may be"
        })
    );
    // What was read is written back the same.
    let envelope = seal(&manifest, &[&signer, &key(TEST_KEY_2)]).expect("an envelope");
    let read = Envelope::read(&mut &*envelope).expect("an envelope");
    assert_eq!(read.to_bytes(), envelope);
    assert_eq!(read.len(), envelope.len());
    assert_eq!(read.signatures().len(), 2);
}

#[test]
fn an_image_file_is_checked_from_its_first_byte() {
    let keys = first_key();
    let trust = Trust::new(&keys, &[]);
    let inner = signed();
    let header = [0x15, 0x24, 0x00, 0x01, 0x18];
    let file = ota(&header, &inner);
    let check = |file: &[u8], len: u64| verify_image(&mut &*file, len, &trust);
    let verified = check(&file, file.len() as u64).expect("accepted");
    assert_eq!(
        verified.package_offset,
        (16 + header.len() + layout().package) as u64
    );
    assert_eq!(ota_payload_offset(&file), Ok((21, file.len() as u64)));

    // The header is not signed and not read: other bytes there change nothing here.
    let other = ota(&[0xFF; 5], &inner);
    assert!(check(&other, other.len() as u64).is_ok());

    // The stated size must be the size of the file.
    assert!(matches!(
        check(&file, file.len() as u64 + 1),
        Err(Fault::SizeMismatch { .. })
    ));
    let mut longer = file.clone();
    longer.push(0);
    assert!(matches!(
        check(&longer, longer.len() as u64),
        Err(Fault::SizeMismatch { .. })
    ));
    // A file that states the longer size but has not grown its package is refused too.
    let mut restated = longer.clone();
    restated[4..12].copy_from_slice(&(longer.len() as u64).to_le_bytes());
    assert!(matches!(
        check(&restated, restated.len() as u64),
        Err(Fault::SizeMismatch { .. })
    ));

    // No image file.
    for (start, reason) in [
        (&b"short"[..], "shorter than the prefix of an image"),
        (
            &[0_u8; 16][..],
            "the file identifier is not that of an image",
        ),
    ] {
        assert_eq!(ota_payload_offset(start), Err(Fault::NotAnImage { reason }));
        assert_eq!(
            check(start, start.len() as u64),
            Err(Fault::NotAnImage { reason })
        );
    }
    let mut huge_header = file.clone();
    huge_header[12..16].copy_from_slice(&4097_u32.to_le_bytes());
    assert!(matches!(
        ota_payload_offset(&huge_header),
        Err(Fault::NotAnImage { .. })
    ));
    let mut header_past_end = file[..16].to_vec();
    header_past_end[4..12].copy_from_slice(&16_u64.to_le_bytes());
    assert!(matches!(
        ota_payload_offset(&header_past_end),
        Err(Fault::NotAnImage { .. })
    ));
    for len in 0..file.len() {
        assert!(
            check(&file[..len], len as u64).is_err(),
            "cut to {len} bytes"
        );
        assert!(
            check(&file[..len], file.len() as u64).is_err(),
            "cut to {len} bytes"
        );
    }
}

/// A reader that fails after some bytes.
struct Failing<'a>(&'a [u8]);

impl Read for Failing<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.0.is_empty() {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        let take = buffer.len().min(self.0.len()).min(7);
        buffer[..take].copy_from_slice(&self.0[..take]);
        self.0 = &self.0[take..];
        Ok(take)
    }
}

#[test]
fn a_source_that_fails_is_unreadable_wherever_it_fails() {
    let keys = first_key();
    let trust = Trust::new(&keys, &[]);
    let file = ota(&[0x15, 0x18], &signed());
    for len in 0..file.len() {
        assert_eq!(
            verify_image(&mut Failing(&file[..len]), file.len() as u64, &trust),
            Err(Fault::Unreadable {
                kind: io::ErrorKind::PermissionDenied
            }),
            "failing after {len} bytes"
        );
    }
}

fn architecture() -> impl Strategy<Value = Architecture> {
    prop::sample::select(Architecture::ALL.to_vec())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn any_flipped_bit_refuses_the_image(at in any::<prop::sample::Index>(), bit in 0_u8..8) {
        let mut image = signed();
        let at = at.index(image.len());
        image[at] ^= 1 << bit;
        prop_assert!(verify(&image, &first_key()).is_err(), "byte {} bit {}", at, bit);
    }

    #[test]
    fn any_package_and_manifest_is_accepted_as_signed_and_only_so(
        package in prop::collection::vec(any::<u8>(), 0..300),
        version in "[0-9][0-9a-z.+~-]{0,20}",
        software_version in 1_u32..,
        arch in architecture(),
        rollback_floor in any::<u32>(),
        built in "[0-9A-Za-z:.+-]{0,40}",
        change in any::<prop::sample::Index>(),
    ) {
        let manifest = describe(&package, &version, software_version, arch, rollback_floor, &built);
        prop_assert_eq!(Manifest::parse(&manifest.to_bytes().expect("a manifest")), Ok(manifest.clone()));
        let image = payload(&manifest, &package, &[&key(TEST_KEY_1)]);
        let verified = verify(&image, &first_key());
        prop_assert_eq!(verified.as_ref().map(|verified| &verified.manifest), Ok(&manifest));
        prop_assert!(verify(&image, &[key(TEST_KEY_2).public()]).is_err());
        let mut changed = image.clone();
        let at = change.index(changed.len());
        changed[at] = changed[at].wrapping_add(1);
        prop_assert!(verify(&changed, &first_key()).is_err());
    }

    #[test]
    fn arbitrary_bytes_are_refused_without_a_panic(bytes in prop::collection::vec(any::<u8>(), 0..600)) {
        prop_assert!(verify(&bytes, &first_key()).is_err());
        let _ = Manifest::parse(&bytes);
        let _ = ota_payload_offset(&bytes);
        let keys = first_key();
        prop_assert!(verify_image(&mut &*bytes, bytes.len() as u64, &Trust::new(&keys, &[])).is_err());
    }

    #[test]
    fn arbitrary_bytes_behind_our_magic_are_refused(tail in prop::collection::vec(any::<u8>(), 0..600)) {
        let image = [b"MRSUPD\0\x01".as_slice(), &tail].concat();
        prop_assert!(verify(&image, &first_key()).is_err());
    }

    #[test]
    fn an_image_is_never_for_its_own_or_a_newer_version(
        image in 1_u32.., installed in any::<u32>(), floor in any::<u32>(),
    ) {
        let manifest = Manifest { software_version: image, rollback_floor: floor, ..manifest(PACKAGE) };
        let result = manifest.applies_to(&Target { arch: Architecture::Amd64, installed });
        if installed >= image {
            prop_assert_eq!(result, Err(Fault::NotNewer { image, installed }));
        } else if installed < floor {
            prop_assert_eq!(result, Err(Fault::NoWayBack { floor, installed }));
        } else {
            prop_assert_eq!(result, Ok(()));
        }
    }
}
