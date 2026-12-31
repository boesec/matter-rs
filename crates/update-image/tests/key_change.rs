//! How a change of the signing key goes: which installation accepts which image.
//!
//! An installation is its list of trusted keys and its list of revoked ones. A release is
//! signed with the old key, with both during the change, or with the new key alone.

mod support;

use matter_rs_update_image::{Fault, KeyId, Trust, TrustedKey, verify_payload};
use support::{PACKAGE, TEST_KEY_1, TEST_KEY_2, key, manifest, payload};

fn check(image: &[u8], keys: &[TrustedKey], revoked: &[KeyId]) -> Result<Vec<KeyId>, Fault> {
    verify_payload(&mut &*image, image.len() as u64, &Trust::new(keys, revoked))
        .map(|verified| verified.signed_by)
}

#[test]
fn every_installation_meets_every_release_of_a_key_change() {
    let old = key(TEST_KEY_1);
    let new = key(TEST_KEY_2);
    let (old_public, new_public) = (old.public(), new.public());
    let (old_id, new_id) = (old_public.id(), new_public.id());
    let manifest = manifest(PACKAGE);

    let by_old = payload(&manifest, PACKAGE, &[&old]);
    let by_both = payload(&manifest, PACKAGE, &[&old, &new]);
    let by_new = payload(&manifest, PACKAGE, &[&new]);

    // An installation from before the change knows the old key only.
    let before = [old_public];
    assert_eq!(check(&by_old, &before, &[]), Ok(vec![old_id]));
    assert_eq!(check(&by_both, &before, &[]), Ok(vec![old_id]));
    assert_eq!(
        check(&by_new, &before, &[]),
        Err(Fault::UnknownKey { ids: vec![new_id] }),
        "it cannot take a release signed with the new key alone, and is told which key"
    );

    // One from the change knows both.
    let during = [old_public, new_public];
    assert_eq!(check(&by_old, &during, &[]), Ok(vec![old_id]));
    assert_eq!(check(&by_both, &during, &[]), Ok(vec![old_id, new_id]));
    assert_eq!(check(&by_new, &during, &[]), Ok(vec![new_id]));

    // One from after the change knows the new key only.
    let after = [new_public];
    assert_eq!(
        check(&by_old, &after, &[]),
        Err(Fault::UnknownKey { ids: vec![old_id] })
    );
    assert_eq!(check(&by_both, &after, &[]), Ok(vec![new_id]));
    assert_eq!(check(&by_new, &after, &[]), Ok(vec![new_id]));

    // After a leak the old key is revoked, whether it is still listed or not: what it alone
    // signed is refused, what the new key signed too is accepted because of the new key.
    for keys in [&during[..], &after[..]] {
        let revoked = [old_id];
        let refused = check(&by_old, keys, &revoked).expect_err("the old key is revoked");
        if keys.len() == 2 {
            assert_eq!(refused, Fault::RevokedKey { id: old_id });
        } else {
            assert_eq!(refused, Fault::UnknownKey { ids: vec![old_id] });
        }
        assert_eq!(check(&by_both, keys, &revoked), Ok(vec![new_id]));
        assert_eq!(check(&by_new, keys, &revoked), Ok(vec![new_id]));
    }
}

#[test]
fn an_installation_without_keys_accepts_nothing() {
    let image = payload(&manifest(PACKAGE), PACKAGE, &[&key(TEST_KEY_1)]);
    assert!(matches!(
        check(&image, &[], &[]),
        Err(Fault::UnknownKey { .. })
    ));
    // The list an official build is given holds no test key.
    let release = Trust::release();
    assert!(matches!(
        verify_payload(&mut &*image, image.len() as u64, &release),
        Err(Fault::UnknownKey { .. } | Fault::RevokedKey { .. })
    ));
    for key in release.keys() {
        assert_ne!(key.id(), support::key(TEST_KEY_1).public().id());
        assert_ne!(key.id(), support::key(TEST_KEY_2).public().id());
    }
}

#[test]
fn a_revoked_key_does_not_count_even_with_a_broken_signature_beside_it() {
    let old = key(TEST_KEY_1);
    let new = key(TEST_KEY_2);
    let manifest = manifest(PACKAGE);
    let mut image = payload(&manifest, PACKAGE, &[&old, &new]);
    // Break the signature of the old key: 8 magic, 2 length, the manifest, 1 count, 8 id.
    let first_signature = 8 + 2 + manifest.to_bytes().expect("a manifest").len() + 1 + 8;
    image[first_signature + 5] ^= 1;
    let keys = [old.public(), new.public()];
    assert_eq!(
        check(&image, &keys, &[]),
        Err(Fault::BadSignature {
            id: old.public().id()
        }),
        "a broken signature of a trusted key refuses the image, whatever else signed it"
    );
    assert_eq!(
        check(&image, &keys, &[old.public().id()]),
        Ok(vec![new.public().id()]),
        "the signature of a revoked key is not looked at"
    );
}
