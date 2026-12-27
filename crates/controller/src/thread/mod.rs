//! Thread networks (Cargo feature `thread`): what the controller needs to put a device on
//! a Thread network that exists.
//!
//! The controller has no radio and no Thread stack, and forms no network. It keeps the
//! datasets of the networks its operator imported ([`ThreadNetworks`]) and hands the right
//! one to a device while it commissions it, reads what may be shown of a dataset
//! ([`Dataset`], [`DatasetInfo`]), reads the border routers that announce themselves on the
//! local network ([`meshcop`]) and says, where it can be found out, why a device that
//! joined its network is not reached ([`reach`]).
//!
//! A dataset holds the key of its network. Nothing here formats one: the `Debug` output of
//! every type shows `[REDACTED]` in its place, no error carries an octet of it, and the
//! record of the networks is the only place it is written to.
//!
//! Every reader of this module takes what somebody else wrote: the operator's text, the
//! stored record, packets from the local network, a file of the system. Each returns what
//! it could read or an error and never panics; the fuzz target `thread_readers` feeds them
//! arbitrary bytes.

pub mod dataset;
pub mod meshcop;
pub mod reach;
mod store;

pub use dataset::{Channel, Dataset, DatasetError, DatasetInfo, MAX_DATASET_LEN};
pub use meshcop::{BorderRouter, Browse, Prefix};
pub use reach::{Hint, Route};
pub use store::{
    Imported, MAX_NAME_LEN, MAX_NETWORKS, NETWORKS_KEY, Network, ThreadError, ThreadNetworks,
    check_name,
};

/// What the fuzz target does with arbitrary bytes: every reader of this module gets them.
#[doc(hidden)]
pub fn fuzz_readers(data: &[u8]) {
    dataset::fuzz_dataset(data);
    store::fuzz_networks(data);
    meshcop::fuzz_packets(data);
    if let Ok(text) = core::str::from_utf8(data) {
        let _ = reach::parse_ipv6_routes(text);
    }
}
