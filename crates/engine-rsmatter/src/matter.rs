//! The node's `Matter` object: how many sessions its table holds, and where it is built.
//!
//! rs-matter keeps every session of a node in one table of a fixed size inside the `Matter`
//! object. A bridge has 64: Matter grants every fabric three sessions, and the node takes 16
//! fabrics (the features `max-sessions-64` and `max-fabrics-16` of the workspace manifest), so
//! 48 is the least, and the rest is room for handshakes and for sessions whose peer is gone.
//! rs-matter's default is 16, one for each fabric. A controller holds a session with every
//! device it subscribes to, and for a moment two when both sides open one, so the feature
//! `controller` selects the largest table the pinned rs-matter has, 256.
//!
//! A session carries 16 exchanges at the same time (the feature
//! `max-exchanges-per-session-16` of the workspace manifest), both directions together. The
//! specification asks for five, which is rs-matter's default, and Apple Home opens more at
//! once. A request beyond them waits for its retransmission.
//!
//! The same object holds the DNS-SD lookups of operational nodes that are in progress: one in
//! a bridge, which looks only for the subscribers it comes back to after a restart, and 16
//! with the feature `controller`, as many as the controller's interactions with devices that
//! can be in progress at the same time (`EXCHANGE_SLOTS` of the module `controller`). A
//! lookup of a device that is gone lasts five seconds; with one at a time every such device
//! held up the lookups of all the others for that long.

use rs_matter::Matter;
use rs_matter::dm::clusters::basic_info::BasicInfoConfig;
use rs_matter::dm::clusters::dev_att::DeviceAttestation;
use rs_matter::fabric::{MAX_FABRICS, MAX_GROUP_KEYS_PER_FABRIC};
use rs_matter::pairing::DevCommData;
use rs_matter::transport::network::mdns::MAX_MDNS_RESOLVES;
use rs_matter::transport::session::{MAX_EXCHANGES, MAX_SESSIONS};

/// How many sessions a node of this build holds at once.
const SESSION_CAPACITY: usize = if cfg!(feature = "controller") {
    256
} else {
    64
};

// Checked by every build, not only by the tests: the size comes from a Cargo feature of
// rs-matter, so a feature that got lost, or one enabled for a bridge by something else in the
// dependency graph, would change it silently.
const _: () = assert!(
    MAX_FABRICS == 16 && MAX_SESSIONS / MAX_FABRICS >= 3,
    "rs-matter has not the fabrics this build needs, or too few sessions for them"
);

const _: () = assert!(
    MAX_SESSIONS == SESSION_CAPACITY,
    "rs-matter's session table has not the size this build needs"
);

// As above.
const _: () = assert!(
    MAX_EXCHANGES == 16,
    "rs-matter has not the number of exchanges for a session this build needs"
);

/// How many group key sets every fabric of a node of this build has room for, besides the
/// fabric's own key. The controller has a key set for each of its groups; a bridge keeps the
/// ones its administrators write, and pays for no more.
const GROUP_KEY_CAPACITY: usize = match (cfg!(feature = "groups"), cfg!(feature = "controller")) {
    (false, _) => 1,
    (true, false) => 5,
    (true, true) => 32,
};

// As above.
const _: () = assert!(
    MAX_GROUP_KEYS_PER_FABRIC == GROUP_KEY_CAPACITY,
    "rs-matter has not the number of group key sets for a fabric this build needs"
);

/// How many DNS-SD lookups of operational nodes a node of this build has in progress at once.
pub(crate) const LOOKUP_CAPACITY: usize = if cfg!(feature = "controller") { 16 } else { 1 };

// As above: the number comes from a Cargo feature of rs-matter.
const _: () = assert!(
    MAX_MDNS_RESOLVES == LOOKUP_CAPACITY,
    "rs-matter has not the number of DNS-SD lookups at the same time this build needs"
);

/// The node's `Matter` object as its owner holds it: on the heap, because its session table
/// alone takes most of a hundred kilobytes in a bridge and three times that with the
/// controller, and the group tables of every fabric come on top.
pub(crate) type OwnedMatter<'a> = Box<Matter<'a>>;

/// Creates the node's `Matter` object, in place on the heap: it never exists on the stack.
pub(crate) fn new_matter<'a>(
    info: &'a BasicInfoConfig<'a>,
    commissioning: DevCommData<'a>,
    attestation: &'a dyn DeviceAttestation,
    port: u16,
) -> OwnedMatter<'a> {
    use rs_matter::utils::init::InPlaceInit;

    let Ok(matter) = Box::init(Matter::init(info, commissioning, attestation, port));
    matter
}

#[cfg(test)]
mod tests {
    use std::thread;

    use rs_matter::Matter;
    use rs_matter::crypto::test_only_crypto;
    use rs_matter::dm::clusters::basic_info::CapabilityMinima;
    use rs_matter::dm::devices::test::{TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
    use rs_matter::error::ErrorCode;
    use rs_matter::transport::session::ReservedSession;

    use super::{OwnedMatter, new_matter};

    /// The sessions a node must hold at once: 256 with the controller, 64 without. Written out
    /// here and not taken from the constant under test.
    #[cfg(feature = "controller")]
    const EXPECTED: usize = 256;
    #[cfg(not(feature = "controller"))]
    const EXPECTED: usize = 64;

    fn node() -> OwnedMatter<'static> {
        new_matter(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 5540)
    }

    /// Opens sessions, none of which may give way to another, until the table refuses one, and
    /// returns how many it took.
    fn fill(matter: &Matter<'_>) -> usize {
        let mut held = Vec::new();
        loop {
            match ReservedSession::reserve_now(matter.transport(), test_only_crypto()) {
                Ok(session) => held.push(session),
                Err(error) => {
                    assert_eq!(error.code(), ErrorCode::NoSpaceSessions);
                    let counted = matter.with_state(|state| state.sessions.iter().count());
                    assert_eq!(counted, held.len());
                    return counted;
                }
            }
        }
    }

    #[test]
    fn a_node_holds_as_many_sessions_as_its_build_is_meant_to() {
        assert_eq!(fill(&node()), EXPECTED);
    }

    /// Every fabric is told its share of the session table, over the 16 fabrics.
    #[test]
    fn the_share_of_a_fabric_follows_the_capacity() {
        assert_eq!(
            usize::from(CapabilityMinima::new().case_sessions_per_fabric),
            EXPECTED / 16
        );
    }

    /// The object is built and its table filled on a stack that is smaller than the object
    /// itself, in every build, debug builds included.
    #[test]
    fn the_session_table_is_never_on_the_stack() {
        const STACK: usize = 112 * 1024;
        const { assert!(size_of::<Matter<'static>>() > STACK) };
        let filled = thread::Builder::new()
            .stack_size(STACK)
            .spawn(|| fill(&node()))
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(filled, EXPECTED);
    }
}
