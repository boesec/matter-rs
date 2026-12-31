//! The helper that installs an update of matter-rs: `matter-rs-update`.
//!
//! The service runs as a user of its own and has no right to change its program. When it has
//! received an update image it puts the file into a directory of its own and does nothing
//! more. This helper, a separate program run as root by a unit of its own, takes the file,
//! verifies it, installs the package in it with the package manager, watches whether the new
//! version starts, and installs the version before again when it does not.
//!
//! # Whom the helper trusts
//!
//! Only two things: the public keys compiled into it
//! ([`RELEASE_KEYS`](matter_rs_update_image::RELEASE_KEYS)), and what belongs to root on the
//! machine (the database of the package manager, the installed files, its own directory).
//! There is no option, variable or file that makes a helper trust another key.
//!
//! # Threat model
//!
//! **A provider on the network** can offer any bytes: an unsigned file, an old release, a
//! release for another architecture, a huge file. Nothing of that is installed: the manifest
//! is signed, it states size and digest of the package, the architecture and the version, and
//! the version must be newer than the installed one, which is read from the database of the
//! package manager. It can withhold updates; nothing here prevents that.
//!
//! **The service, taken over** (its user, not root), can write anything where the helper
//! looks: a symbolic link, a hard link to a file it cannot read, a FIFO, a directory, a huge
//! or growing file, a file it changes while the helper reads, and it can replace the directory
//! itself. The helper treats every such file as hostile (module `intake`): it opens through
//! directory handles without following any link, takes a regular file with a single name and
//! a bounded size only, copies it into a directory only root can enter, and verifies **the
//! copy**; everything after reads the copy. No byte is handed to the package manager, and
//! nothing is unpacked, before signature and digest held.
//!
//! What a service that was taken over still can do, and what is accepted:
//!
//! - **Have a genuine newer release installed, and skip the confirmation.** The confirmation
//!   of an update (by the administrator or an ecosystem) is asked for by the service, so a
//!   service that was taken over does not ask. What it gets is a release we signed that is
//!   newer than the installed one, never anything else and never an older one.
//! - **Withhold the sign of life.** The new version tells the helper that it runs by writing
//!   a file. A service that was taken over can leave that out (or stop itself): the helper
//!   then goes back to the version before and marks the new one as failed, so a genuine
//!   release is not installed until the administrator runs `matter-rs-update forget-failed`.
//!   It could withhold updates anyway, by never passing a file on.
//! - **Pretend to be alive.** A broken new version that still writes the sign of life stays
//!   installed. It harms only itself.
//! - **Keep the helper busy** with files that are refused. Every refusal takes a few seconds
//!   and is logged.
//!
//! It can never run code as root, never have anything installed that we did not sign, and
//! never go back to an older release.
//!
//! **The new program is never run as root**, not for the check of the configuration before
//! the installation either: that runs as the user of the service in a unit of its own. What
//! does run as root from the new package are its maintainer scripts, by the package manager,
//! and the self-test of its helper, both after the signature held; the signature is what
//! makes them ours.
//!
//! **A local user** gets nothing: the helper has no socket, no bus name and no setuid bit;
//! its status file is readable by everyone and holds no secret.
//!
//! **A stolen signing key** signs anything. Two keys exist from the start so that the stolen
//! one can be taken out of use by a release signed with the other.
//!
//! # A power loss
//!
//! Every step that changes something is written to a [`journal`] first (temporary file,
//! sync, rename, sync of the directory). The helper is started again while the journal
//! exists and goes on from the step it names; see [`machine`]. At the end the installed
//! version is the one before or the new one, working, and never something in between.
//!
//! # State of the service
//!
//! Going back installs the program of the version before. The stored state of the service
//! (fabrics, counters, sessions) is never put back: an older copy of it would bring back a
//! removed administrator and repeat message counters. Instead an image names the oldest
//! version that can still read what the new one stores
//! ([`rollback_floor`](matter_rs_update_image::Manifest::rollback_floor)), and an installation
//! older than that does not take the update.
//!
//! # Layout
//!
//! [`machine`] is the sequence of steps and knows no file and no program: it works on a
//! [`System`]. The real one (`real`, Linux only) runs `dpkg` and `systemctl`; the tests use
//! one that can lose power after every step. `cli` (Linux only) is the commands of the
//! program.
//!
//! # Two programs
//!
//! `matter-rs-update` is the helper. It trusts the release keys, and it is the same program
//! whatever features the crate is built with.
//!
//! The installation itself is tested in a container with a real package manager, with
//! images signed by a key made for that run. The helper of a release cannot be made to
//! trust such a key, so those tests use a second program, `matter-rs-update-test-build`,
//! which exists only with the feature `insecure-test-build`: it also trusts the one public
//! key its build was given at compile time, waits for shorter times and can be stopped at a
//! step. It says "TEST BUILD" in its version, its log and its status file, and no package
//! is ever built from it.

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

pub mod alive;
#[cfg(target_os = "linux")]
pub mod cli;
#[cfg(target_os = "linux")]
pub mod intake;
pub mod journal;
pub mod machine;
#[cfg(target_os = "linux")]
pub mod real;
pub mod status;
pub mod system;
pub mod text;
pub mod tools;

pub use alive::Alive;
pub use journal::{Journal, Phase};
pub use machine::{Helper, Outcome, Timing, run};
pub use status::{Finished, Status};
pub use system::{
    Ineligible, InstallOutcome, Installation, PackageFields, PackageSink, PackageState, Refusal,
    Service, System, Which,
};
