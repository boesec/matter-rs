//! From the terms of a configuration to the attestation policy of a commissioning.
//!
//! By default a device whose attestation has any finding is not commissioned. A configuration
//! can accept single kinds of findings, which is how development devices with test
//! certificates are let in. It names a kind by the kind's name in the engine facade
//! ([`AttestationFindingKind::name`]), for example `unknown-root` or
//! `test-declaration-signer`.
//!
//! Not every kind can be accepted. A finding that only says "this device was not certified
//! by an authority this controller trusts" is the operator's call. A finding that says the
//! proof itself is broken is not: an attestation that does not verify, does not answer the
//! controller's nonce or contradicts itself shows nothing about the device at all, and no
//! development device needs it accepted. Those kinds are refused when the configuration is
//! read ([`Error::FindingNeverAccepted`]), so that a switch for them cannot exist.

use alloc::string::String;
use alloc::vec::Vec;

use matter_rs_engine::{AttestationFindingKind, AttestationPolicy};

use crate::error::Error;

/// The kinds of findings a configuration may accept: those about whom the controller trusts,
/// not about whether the attestation holds together.
pub const ACCEPTABLE_FINDINGS: [AttestationFindingKind; 4] = [
    AttestationFindingKind::UnknownRoot,
    AttestationFindingKind::CertificateExpired,
    AttestationFindingKind::TestDeclarationSigner,
    AttestationFindingKind::UnknownDeclarationSigner,
];

/// Whether a configuration may accept findings of `kind`.
///
/// Kinds this version does not know yet are not acceptable until they are listed in
/// [`ACCEPTABLE_FINDINGS`].
#[must_use]
pub fn is_acceptable(kind: AttestationFindingKind) -> bool {
    ACCEPTABLE_FINDINGS.contains(&kind)
}

/// The finding kind a configuration term names.
///
/// # Errors
///
/// [`Error::UnknownFinding`] for a term that names no kind; the terms are matched exactly,
/// without trimming or case folding.
pub fn finding_kind(term: &str) -> Result<AttestationFindingKind, Error> {
    AttestationFindingKind::from_name(term).ok_or_else(|| Error::UnknownFinding {
        term: String::from(term),
    })
}

/// The attestation policy for the finding kinds a configuration accepts.
///
/// No term gives the policy that accepts nothing; a term named twice counts once.
///
/// # Errors
///
/// [`Error::UnknownFinding`] for the first term that names no kind,
/// [`Error::FindingNeverAccepted`] for the first term that names a kind no configuration may
/// accept. Either way there is no policy: a configuration with a mistake in it commissions
/// nothing.
pub fn attestation_policy<'a>(
    accept: impl IntoIterator<Item = &'a str>,
) -> Result<AttestationPolicy, Error> {
    let kinds = accept
        .into_iter()
        .map(|term| {
            let kind = finding_kind(term)?;
            if is_acceptable(kind) {
                Ok(kind)
            } else {
                Err(Error::FindingNeverAccepted(kind))
            }
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(AttestationPolicy::accepting(kinds))
}

#[cfg(test)]
mod tests {
    use alloc::string::String;
    use alloc::vec::Vec;

    use matter_rs_engine::{AttestationFindingKind, AttestationPolicy};
    use proptest::prelude::*;

    use super::{ACCEPTABLE_FINDINGS, attestation_policy, finding_kind, is_acceptable};
    use crate::error::Error;

    #[test]
    fn no_term_is_the_strict_policy() {
        assert_eq!(attestation_policy([]), Ok(AttestationPolicy::strict()));
    }

    #[test]
    fn terms_are_the_names_of_the_kinds() {
        let policy = attestation_policy(["unknown-root", "test-declaration-signer"]).unwrap();
        assert_eq!(
            policy.accepted().collect::<Vec<_>>(),
            [
                AttestationFindingKind::UnknownRoot,
                AttestationFindingKind::TestDeclarationSigner,
            ]
        );
        for kind in AttestationFindingKind::ALL {
            assert_eq!(finding_kind(kind.name()), Ok(kind));
        }
    }

    #[test]
    fn a_term_named_twice_counts_once() {
        assert_eq!(
            attestation_policy(["unknown-root", "unknown-root"]),
            attestation_policy(["unknown-root"])
        );
    }

    #[test]
    fn every_acceptable_kind_is_accepted_and_only_those() {
        let all = attestation_policy(ACCEPTABLE_FINDINGS.iter().map(|kind| kind.name())).unwrap();
        for kind in AttestationFindingKind::ALL {
            assert_eq!(all.accepts(kind), is_acceptable(kind), "{kind}");
        }
    }

    #[test]
    fn a_broken_proof_can_never_be_accepted() {
        for kind in [
            AttestationFindingKind::InvalidCertificateChain,
            AttestationFindingKind::CertificateIdMismatch,
            AttestationFindingKind::InvalidAttestationSignature,
            AttestationFindingKind::NonceMismatch,
            AttestationFindingKind::MalformedAttestation,
            AttestationFindingKind::InvalidDeclarationSignature,
            AttestationFindingKind::DeclarationIdMismatch,
        ] {
            assert!(!is_acceptable(kind), "{kind}");
            assert_eq!(
                attestation_policy(["unknown-root", kind.name()]),
                Err(Error::FindingNeverAccepted(kind)),
                "one refused term refuses the whole policy"
            );
        }
        // The two lists together are every kind: a new kind has to be put on one of them.
        assert_eq!(
            ACCEPTABLE_FINDINGS.len() + 7,
            AttestationFindingKind::ALL.len()
        );
    }

    #[test]
    fn unknown_terms_are_refused_by_name() {
        for term in ["unknown-paa", "Unknown-Root", " unknown-root", ""] {
            assert_eq!(
                attestation_policy(["unknown-root", term]),
                Err(Error::UnknownFinding {
                    term: String::from(term)
                })
            );
        }
    }

    proptest! {
        /// Any text as a term is answered, never a panic, and only a kind's own name names it.
        #[test]
        fn any_term_is_handled(term in ".*") {
            match finding_kind(&term) {
                Ok(kind) => prop_assert_eq!(kind.name(), term.as_str()),
                Err(error) => prop_assert_eq!(error, Error::UnknownFinding { term: term.clone() }),
            }
            if let Ok(policy) = attestation_policy([term.as_str()]) {
                prop_assert!(policy.accepted().all(is_acceptable));
            }
        }
    }
}
