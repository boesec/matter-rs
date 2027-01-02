//! Engine implementation of matter-rs on rs-matter (layer 1).
//!
//! This is the only crate of the workspace that may depend on rs-matter; a workspace test
//! enforces that. It implements the engine facade over rs-matter and hides everything about it:
//! no rs-matter type appears in its public API, and rs-matter's errors are translated into the
//! facade's errors or into this crate's own [`Error`].
//!
//! The crate needs the standard library (threads, sockets, files). A microcontroller engine is a
//! separate engine implementation crate, not a feature of this one.
//!
//! # How it works
//!
//! [`Engine::start`](matter_rs_engine::Engine::start) spawns one OS thread per node. That thread owns everything
//! rs-matter needs (the `Matter` object, the interaction model, the responders, the sockets, the
//! endpoint table) and drives rs-matter's futures with a single-threaded executor, exactly as
//! rs-matter's own examples do. rs-matter's futures are not `Send`, so nothing of them ever
//! leaves the thread. The product reaches the node through the [`Running`] handle:
//!
//! - every method queues a request for the engine thread and returns a `Send` future that
//!   completes when the thread has applied it;
//! - [`Running::next_event`] pulls from an event queue the engine thread fills;
//! - [`Running::respond`] delivers the product's answer to a command or a write into a shared
//!   table the engine thread waits on.
//!
//! The engine thread runs a service loop next to rs-matter's jobs (transport, mDNS, exchange
//! responders, interaction model) that drains the requests. After every poll of these futures
//! the thread compares the commissioning window and the fabric table with its last snapshot and
//! reports changes as [`Event::CommissioningChanged`], [`Event::FabricAdded`] and
//! [`Event::FabricRemoved`]: a change is reported by the poll that made it, so the event is
//! queued, and the new state readable, before the thread sleeps again. rs-matter has no
//! notification to wait on for these; comparing on a timer instead would report a completed
//! commissioning up to a timer period after the commissioner has its answer.
//! [`Running::stop`] emits the shut-down event, keeps the interaction model running for half a
//! second so that subscribers receive it and deferred persistence can flush, tells every peer
//! that its session is closed, then ends the thread; [`Event::Stopped`] is the last event.
//!
//! # Timers
//!
//! rs-matter sleeps on embassy's timers, and so does this crate. Under std all timers of a
//! process are kept in one queue of a fixed size (`embassy-time-queue-utils`): 64 entries by
//! default and 128 in a build with the feature `controller`, which selects the queue's Cargo
//! feature `generic-queue-128`. The queue has one entry for every waker that sleeps on a
//! timer, and an entry stays until its time has come, even when whoever asked for it is
//! gone. A queue that is full does not refuse a timer: it pushes another entry out and wakes
//! its task early, which asks again and pushes out the next, so the tasks wake each other
//! without end and their threads spin. The number of wakers that sleep on timers therefore
//! has a fixed bound here, which does not depend on what the product asks for:
//!
//! - **A node needs one entry.** Everything the engine thread runs for the node (transport,
//!   mDNS, responders, interaction model, the service loop) is polled with the thread's one
//!   waker, and the queue keeps the earliest time for a waker.
//! - **A controller needs at most 21 more, 22 in all.** The liveness of all subscriptions is
//!   watched by one job on the thread's waker, which sleeps until the earliest deadline: a
//!   subscription has no timer of its own. What talks to a device runs in one of a fixed
//!   number of slots, each with one waker for its whole life: 16 for interactions (reads,
//!   writes, commands, subscribe requests, removing the fabric from a device; subscribe
//!   requests take at most 12 of them, so that a command never waits behind subscriptions
//!   only) and 4 for commissionings and discoveries. A request beyond that waits for its
//!   turn in the order of arrival, without a timer; it can be given up while it waits, by
//!   dropping its future, and is then never carried out. A device that does not answer
//!   holds its slot until its own timeout and no longer. The turns of a node and the queue
//!   of the absent nodes ("Many devices" below) are waits of that kind and add no entry: the
//!   1.5 seconds after which a lookup is given up are counted in the slot it is given up in.
//!   The one firmware update that can be in progress waits for its device on a timer of its
//!   own: one entry ("Firmware updates" below).
//!
//! So 200 subscriptions, or 200 requests at the same moment after a power cut, need the same
//! 22 entries as one. That is a sixth of the queue of a controller build, and a bridge build
//! needs one entry of its 64; the rest is room for further nodes in the same process, as in
//! this crate's tests.
//!
//! # The rs-matter pin and how to upgrade it
//!
//! The workspace manifest pins `rs-matter` and `rs-matter-macros` to one git revision of the
//! fork <https://github.com/boesec/rs-matter>: the head of its branch `matter-rs`, named by the
//! `rev` of the `rs-matter` entry in the workspace `Cargo.toml`. That is
//! `a6785099f09055d57bb6185b69c4f67f34b3daf3` of 2026-12-22 of
//! <https://github.com/project-chip/rs-matter>, 0.5.1 plus the unreleased changes up to that
//! commit, with the fork's own changes merged on top. "Why a fork" below lists
//! them. Since the split of rs-matter into micro crates (`rs-matter-tlv`,
//! `rs-matter-dm-core`, `rs-matter-im`, `rs-matter-node`, `rs-matter-stack` and the
//! others), the `rs-matter` crate is a facade that
//! re-exports them under the paths this crate has always used; the micro crates are not named
//! in any manifest of this workspace and follow the `rs-matter` entry of the lockfile, so they
//! can never be at another revision. The default features `os`, `rustcrypto` and `log` are
//! enabled and nothing else: in particular not `send-sync`, which upstream marks as work in
//! progress, and not `groups`, `case-resumption` or a `large-buffers-*` feature. The workspace
//! adds `persistent-subscriptions`; "Restarts" below says what it does and why the other one
//! stays off. It also adds `max-changed-attrs-256`, see the upgrade to `399761c` below, and
//! `max-fabrics-16` with `max-sessions-64`, see "Fabrics" below.
//! The feature `controller` of this crate adds `max-sessions-256` and
//! `max-mdns-resolves-16`; the feature `groups` adds rs-matter's `groups` with its largest
//! tables, see "Groups" below. `cargo deny` allows the fork as the only git source.
//!
//! **Why a fork.** rs-matter keeps all sessions of a node in one table: 16 by default and 64
//! with its largest feature. A controller needs a session with every device for its
//! subscription, and for a moment two when both sides open one, as after a power cut; the
//! node's other fabrics share the table, and when it is full, live sessions are evicted and
//! their subscriptions lost (reported upstream with 50 devices:
//! <https://github.com/project-chip/rs-matter/issues/721>). The branch
//! `feat/max-sessions-256` adds the
//! Cargo features `max-sessions-128` and `max-sessions-256` and changes nothing for a build
//! that does not select them. A build with `controller` has 256 sessions, one without 64;
//! the module `matter` asserts both at compile time. The branch `feat/parallel-mdns-resolve`
//! does the same for the DNS-SD lookups of operational nodes, of which upstream has one in
//! progress at a time: a build with `controller` has 16, one without keeps one, asserted at
//! the same place. "Many devices" below says what that is for.
//!
//! The fork carries fixes besides. Every change is one branch from the upstream revision,
//! ready to be offered upstream on its own, and `matter-rs` merges them all:
//!
//! | Branch | Change |
//! |---|---|
//! | `feat/max-sessions-256` | The Cargo features `max-sessions-128` and `max-sessions-256` |
//! | `fix/redact-secret-command-fields` | Payloads that can contain secrets are logged only with the feature `log-tlv-payload` |
//! | `fix/cd-empty-authorized-paa-list` | An empty list of authorized roots in a certification declaration authorizes no root |
//! | `fix/cd-digest-algorithms` | A certification declaration must name SHA-256 as its one digest algorithm |
//! | `fix/dac-path-length` | A device attestation certificate must not limit a path length |
//! | `fix/dac-pai-extended-key-usage` | A critical extended key usage extension is no reason to refuse a certificate |
//! | `feat/vid-pid-common-name-fallback` | Vendor and product ids are also read from the common name of a certificate |
//! | `feat/parallel-mdns-resolve` | The Cargo features `max-mdns-resolves-2` to `max-mdns-resolves-32`: several DNS-SD lookups of operational nodes at the same time |
//! | `fix/unsolicited-close-session` | A `CloseSession` that a peer sends in an exchange of its own removes the session |
//! | `fix/slow-subscriber-timeouts` | A report that its subscriber answers without acknowledging it first is not given up when the retransmissions ran out |
//! | `feat/concurrent-reports` | `InteractionModel::run_with_reporters`: reports to several subscribers at the same time, each stamped with its own time; the table of changed attributes is purged while reports are under way |
//! | `fix/changed-attrs-recovery` | A wildcard in the table of changed attributes leaves it once every subscription has reported it; the Cargo features `max-changed-attrs-32` to `max-changed-attrs-256` |
//! | `fix/repeat-resolve-query` | The DNS-SD query of a lookup that is not answered is repeated after about 1 and 3 seconds |
//! | `fix/resolve-answer-sender` | A node that does not answer at any address it announces is also tried at the link-local address its DNS-SD answer came from |
//! | `fix/persist-fabric-label` | The label that `UpdateFabricLabel` sets is stored; a label that is too long no longer empties the one before it |
//! | `fix/persist-during-report` | The stored record of a subscription stays when another subscription comes or goes while a report to its subscriber is under way |
//! | `feat/case-fallback-address` | An address of a peer that stays silent holds up the next one for about a second, not for all retransmissions: those go to the next address as well |
//! | `fix/mdns-frees-receive-buffer` | An mDNS query during an announcement no longer holds up the receiving of Matter messages until the announcement is over |
//! | `feat/group-message-privacy` | Group messages with header privacy (the P flag) are read: the Matter SDK and matter.js send every group message that way |
//! | `feat/group-table-100-endpoints` | A command or a write for a group reaches every member, however many there are; the Cargo features `max-group-endpoints-per-fabric-8` to `-128` |
//! | `feat/group-send-privacy` (on `feat/group-message-privacy`) | A group message the node sends has header privacy, as those of the Matter SDK and matter.js have; `Exchange::initiate_group_with` has the choice |
//! | `fix/fabric-record-does-not-fit` | A change to a fabric that makes its record outgrow the storage buffer is refused and taken back, instead of answered with success and lost at the next restart |
//! | `feat/group-keys-per-fabric-32` | The Cargo features `max-group-keys-per-fabric-8` to `-32` |
//! | `fix/fail-safe-of-another-fabric` | Only the fabric that armed the fail-safe ends it, the commands that need it answer `FAILSAFE_REQUIRED` to the others, and `CSRRequest` can be repeated until a certificate is added |
//! | `fix/certificate-domain-component` | A certificate with a domain component in a name verifies |
//! | `fix/root-certificate-validity` | A new root certificate is taken outside its validity period |
//! | `fix/noc-chain-validity` (on the one before) | `AddNOC` and `UpdateNOC` take certificates outside their validity periods, and an intermediate certificate with the key of its root; the reason of a refused chain is logged at `info` |
//! | `fix/case-validity` (on the one before) | CASE takes certificates outside their validity periods, as initiator and as responder, and logs at `info` which one and by how many seconds; every other check of the chain stays |
//! | `fix/acl-event-of-add-noc` | The access control event of `AddNOC` names the administrator that sent it over CASE |
//! | `fix/fail-safe-expiry-breadcrumb` | The end of a fail-safe reports `Breadcrumb` and moves the data version |
//! | `fix/fail-safe-of-lost-pase-link` (on `fix/fail-safe-of-another-fabric` and `fix/fail-safe-expiry-breadcrumb`) | `Matter::link_lost`: the fail-safe a commissioner armed over Bluetooth ends with its link, unless it can go on over the network; it cannot when `ConnectNetwork` failed and `NetCtl::may_have_network` says no |
//! | `fix/close-session-ends-fail-safe` (on `fix/fail-safe-of-lost-pase-link` and `fix/unsolicited-close-session`) | A `CloseSession` for the passcode session that armed the fail-safe ends it at once, also after `AddNOC`, so the next commissioner can start |
//! | `fix/pase-of-lost-link` (on `fix/close-session-ends-fail-safe`) | A passcode handshake ends at once with its Bluetooth link and counts as one failed attempt; one that is refused because of another counts for nothing and leaves that one alone |
//! | `feat/connect-network-retries` | `NetCtl::should_retry_connect`: a controller can have `ConnectNetwork` answer its first failure instead of repeating it for up to 7.5 seconds |
//! | `fix/mdns-unreadable-query` | An mDNS query that cannot be read is skipped and logged once at `debug`, no longer once per service as a warning |
//! | `fix/exchange-overflow-keeps-session` | A request that finds all exchanges of its session in use no longer closes the session: it is dropped, and served when the peer sends it again, also when more than 32 other messages came in between |
//! | `fix/pase-busy-status` | A device that is busy and one that refuses the passcode are told apart when a passcode session is established |
//! | `fix/zbus-6` | The D-Bus client is zbus 6.9, which goes on reading after a message with an unknown header field (<https://rustsec.org/advisories/RUSTSEC-2026-0724>) |
//! | `feat/log-refused-commissioning-commands` | A refused command of the commissioning clusters is logged at `info`, without its payload |
//!
//! The pin goes back to upstream with the first upgrade to a revision that has all of them.
//!
//! To upgrade:
//!
//! 1. Read upstream's `CHANGELOG.md` from the pinned revision to the new one and note every
//!    line marked breaking; the APIs this crate uses are listed under "What this crate uses"
//!    below. Read the description of every pull request that moves code as well.
//!    Move the commit of every fork branch that upstream does not have yet onto the new
//!    revision and merge them into a new collecting branch; no pinned commit is ever
//!    rewritten. As soon as upstream has all of them, change the URL of both crates and of
//!    `allow-git` in `deny.toml` back to upstream and delete "Why a fork".
//! 2. Change the `rev` of the three crates in the workspace manifest and run `cargo update -p
//!    rs-matter -p rs-matter-macros`: the lockfile entries of the micro crates follow (or
//!    delete every `rs-matter*` lockfile entry and let cargo resolve).
//! 3. Run the quality gate (`scripts/check.ps1` or `scripts/check.sh`): the unit tests of this
//!    crate pin the TLV mapping, the metadata shapes and the pairing codes; the contract tests
//!    start real nodes. `cargo deny check` reports a new licence or advisory, which is a
//!    decision of the project owner, never a silent exception.
//! 4. Run the local interop scenario (`tests/interop-local/`) against the matter.js shell on
//!    Windows and Linux, and the interop harness with the engine example as the device under
//!    test on CI.
//! 5. Audit rs-matter's log statements at the new revision for the passcode, the pairing code
//!    and the QR text (see "Secrets" below) and extend the list of upgrades below.
//! 6. Switch to a crates.io release when one appears that contains what the pin was chosen
//!    for.
//!
//! What this crate uses of rs-matter: `Matter` (construction with a `DevCommData`, startup,
//! factory reset, `remove_fabric`, the commissioning window, `comm_window_state`,
//! `has_fabrics`, `mdns_services`, `with_state` for the fabric table and the clock `Rtc`),
//! `TimeSyncHandler` behind a handler of our own, `InteractionModel`
//! (construction over a `ByteBuffers` pool, startup, factory reset, `run`,
//! `open_basic_comm_window`, `close_comm_window`, `bump_configuration_version`,
//! `emit_shut_down`, `notify_endpoint_changed`, `notify_attr_changed`, the
//! `AttrChangeNotifier`, `EventEmitter` and `HandlerContext` traits), `MatterBuffers`,
//! `DefaultResponder` for its handlers and `Responder` with the `ExchangeHandler` trait to run
//! them behind a handler of our own, `BusySecureChannel`, `Exchange` (the received message,
//! `send_with`), the Secure Channel's opcodes and status reports, `Fabrics::get_by_dest_id`,
//! the `AsyncHandler`,
//! `Metadata`, `Node`, `Endpoint` and `Cluster` types with the generated `FULL_CLUSTER`
//! constants, the handler error `DmError` with `ImStatusErrorCode`, `EthSysHandlerBuilder` and
//! `root_endpoint!`, `KvBlobStore` with its `PersistError`, the TLV reader and writer with
//! their `TlvError`, `BasicCommData`'s pairing code and `QrPayload`,
//! `DeviceAttestation` and the test credentials, `BuiltinMdns` and the async-io UDP adapter;
//! for the controller's attestation check the certificate types `DacCert`, `PaiCert` and
//! `PaaCert`, `CmsSignedData`, `CertificationElements` with `DeviceInfoForAttestation`,
//! `lookup_cd_signing_key` and `is_test_cd_key`, `ecdsa_der_to_raw`, the generated clients of
//! the General Commissioning and Operational Credentials clusters, and
//! `Session::get_att_challenge`;
//! the contract tests also use `FabricPersist`, the certificate generators of `onboard` and
//! the test-only crypto to mint a fabric into the storage.
//!
//! ## Upgrades so far
//!
//! **`14baec0` (2026-10-31) to `af3e49a` (2026-11-26).** 43 upstream commits. The breaking
//! changes this crate met, and what was done about them:
//!
//! - The crate split (upstream #634, #636): every path this crate uses still resolves through
//!   the `rs-matter` facade; nothing was renamed here. `EVENT_DATA_TAG` moved from
//!   `im::events` to `dm`, `MatterBuffers` from `transport::exchange` to `transport`.
//! - The system cluster handlers take the `Matter` when built (#634):
//!   `EthSysHandlerBuilder::build(&matter, rand)`.
//! - `QrPayload::new_from_basic_info` is gone (#634); `QrPayload::new` takes the vendor and
//!   product ids and the serial number directly, which is what the pairing code computation
//!   does now.
//! - `Matter::new` takes a `DevCommData` (#659): the setup credentials of the identity become
//!   `DevCommData::Passcode` or, for a node that has only the verifier of its passcode,
//!   `DevCommData::Verifier` at the one place the commissioning data is built.
//! - The Interaction Model takes a `ByteBuffers` pool instead of `Buffers<IMBuffer>` (#678);
//!   `MatterBuffers` implements it, with 9 UDP-sized buffers by default and no large ones
//!   because no `large-buffers-*` feature is enabled.
//! - The TLV crate reports its own `TlvError` (#679): the `ToTLV` implementation and the TLV
//!   write helpers of this crate return it, and the places that answer rs-matter's global
//!   error convert it with `?` or `map_err`.
//! - `Matter::remove_fabric` is public (#681) and replaces the hand-rolled removal this crate
//!   had: it removes the fabric's sessions and persisted record, withdraws the operational mDNS
//!   record, drops a trusted root staged in the fail-safe and emits the `Leave` event, so the
//!   former limit that the mDNS record stayed until the next change is gone.
//!
//! Behaviour that changed underneath without a code change here: an empty `unique_id` makes
//! rs-matter serve a random, persisted one (#669); the default `MaxPathsPerInvoke` is 1 again
//! (#690); the max interval granted to a subscription is capped at 120 s by default (#642);
//! opening a commissioning window fails with `Busy` while the fail-safe is armed (#690); on
//! Windows the UDP adapter ignores the connection reset a receive reports after a send to a
//! closed port (#635); session state is one enum with a `Defunct` state (#648); an ICD in LIT
//! mode advertises no session idle interval (#644, not relevant to this always-on node). The
//! `paste` advisory ignore and the MPL-2.0 exceptions of `deny.toml` are still needed at this
//! revision: `pinned-init` still depends on `paste`, and the code generator still on
//! `nom-supreme`.
//!
//! **`af3e49a` (2026-11-26) to `a678509` (2026-12-22).** 31 upstream commits, with the releases
//! 0.5.0 and 0.5.1 among them. Upstream is replacing its one global error type with an error
//! type per crate; that is what broke the build here:
//!
//! - A handler returns `DmError` (#703), whose code is either a TLV code or
//!   `DmErrorCode::Status` with the status for the client. The handler of this crate, the
//!   table's path errors and the status of a product's response build that status directly.
//!   Before, a status travelled as one of the global error codes, and a status without such a
//!   code reached the client as `Failure`; now every failure status of the facade that
//!   rs-matter knows reaches the client as it is (`UnsupportedWrite`, `Timeout`,
//!   `AccessRestricted` and the others that had no code). Only `PersistFailReject` and
//!   `PersistFailAccept`, which rs-matter does not have, still become `Failure`.
//! - `IMStatusCode` is `ImStatusCode` (#708), an enum of `Success` and
//!   `Error(ImStatusErrorCode)`; a failure is an `ImStatusErrorCode`.
//! - The replies of a read and of a command and the closure that writes an event's data return
//!   the TLV crate's `TlvError` (#703, #709), as does the decoding of a write's or a command's
//!   data into a facade value here.
//! - `KvBlobStore` returns `PersistError` (#713): the store over the facade's storage reports
//!   a failed back-end as `PersistErrorCode::Io` and a value larger than the scratch buffer as
//!   `BufferTooSmall`, the codes the global ones were converted to before.
//! - The crypto and pairing crates report `CryptoError` and `PairingError` (#682); both
//!   convert to the global error, which is what the two call sites here do.
//! - The closures of the client's request builders return the TLV error (#701, #709); only
//!   the in-memory controller of the access tests builds requests.
//!
//! Behaviour that changed underneath without a code change here:
//!
//! - A reliable message over UDP that no exchange takes in time is dropped without an
//!   acknowledgement, so that its sender retransmits it, instead of occupying the one receive
//!   buffer and holding up every other message, among them the acknowledgements busy handlers
//!   wait for; retransmissions get a random jitter (#723). This is the stall a node met when
//!   more requests or reports arrived at once than it has exchange handlers. It is not tested
//!   in this crate: the outcome differs from the old one only in how long the answers take,
//!   which a test here could assert with a time limit alone, and upstream's own
//!   `rs-matter/tests/mrp.rs` covers the transport at the pinned revision.
//! - Four security issues are fixed in 0.5.0 (upstream's security advisories; #650, #689).
//! - When the subscription table is full, a new subscription takes the place of the oldest one
//!   of a fabric that has at least two more than its share, and a subscriber that replaces its
//!   subscriptions over a new session aborts a report still in flight over the old one (#696).
//!   The table still holds 15 subscriptions, now defined as three per fabric (#691).
//! - Without the `groups` feature, Group Key Management keeps one group key set besides the
//!   IPK and one group key map entry per fabric (#696).
//! - Basic Information, General Diagnostics and the other system clusters declare only the
//!   events they emit (#691); General Diagnostics serves `ActiveHardwareFaults`, empty (#710).
//! - `AddNOC` and `UpdateNOC` answer a certificate that verifies but cannot be read with
//!   `FAILURE` instead of `NOT_FOUND` (#716); a CASE responder answers a Sigma3 with a
//!   signature of the wrong length with `INVALID_PARAMETER` instead of dropping the exchange
//!   (#682).
//! - Log levels: a failed attribute or command path and an invalid request are logged at
//!   debug level unless the node itself failed, a failed CASE or PASE handshake as a warning
//!   (#702).
//! - embassy-sync 0.9 (#718): locking one of rs-matter's blocking mutexes again from within
//!   its own `lock` panics. This crate takes rs-matter's state only through `with_state` and
//!   never nests it.
//! - Several nodes in one process can share one built-in mDNS responder (`SharedBuiltinMdns`,
//!   #722), and a node can be given a handler for the reports of its own subscriptions (#726).
//!   Neither is used yet; both are what a controller next to the bridge needs.
//!
//! The report that ends exactly at the end of a message (see "Nodes with many endpoints") is
//! not fixed upstream, so the tail room stays. The `paste` advisory ignore and the MPL-2.0
//! exceptions of `deny.toml` are still needed: `pinned-init` still depends on `paste`, and
//! the code generator still on `nom-supreme`, which brings `brownstone` and `indent_write`.
//! No new exception was needed; `mutex-traits` (MIT or Apache-2.0) is the one new crate, and
//! `x509-cert`, `spki`, `flagset` and `base64ct` left the dependency graph.
//!
//! **`a678509` (2026-12-22) to the fork's `f2b6144` (2026-12-25).** No upstream change, only the
//! two features (see "Why a fork"). With 256 sessions the `Matter` object takes 142 656 bytes
//! instead of 27 456, so a build with `controller` creates it in place on the heap: two of
//! them, with the copies a debug build makes of a value, overflowed the 2 MiB stack of a test
//! thread. `pinned-init`, which rs-matter's initializers come from, is named in the manifest
//! for that. What rs-matter derives from the table size: the CASE sessions a fabric is
//! guaranteed (`CapabilityMinima` in Basic Information, 51 instead of 3) and the handshakes that
//! initiators can share at once.
//!
//! **`f2b6144` (2026-12-25) to the fork's `f5ab82f` (2026-12-26).** No upstream change; the pin
//! moved from the branch of the session features to the collecting branch with the fork's six
//! other changes (see "Why a fork"). What they meant here:
//!
//! - rs-matter's parsers now refuse a certificate that limits a path length or has a malformed
//!   id in its common name, and a declaration over another digest, before this crate looks at
//!   them. The attestation check names the reason first and then parses, so that the finding
//!   still says why; the findings about the declaration's signer no longer come with it.
//! - `CertificationElements` has a field `authorized_paa_list_present`. The check clears it
//!   together with the count when the root of the chain is unknown; otherwise a device whose
//!   only finding is the unknown root would also count as one its declaration does not cover.
//! - The identity protection key is no longer in rs-matter's `debug` and `trace` lines (see
//!   "Secrets").
//!
//! **`f5ab82f` (2026-12-26) to the fork's `da5f5c2` (2026-12-26).** No upstream change; two
//! more changes of the fork (see "Why a fork"). What they meant here:
//!
//! - A node of this crate that is told `CloseSession` by a peer that stops now drops the
//!   session at once. Before, the message was dropped as one without an exchange, and the
//!   controller found out with its next request (see "Restarts").
//! - No `max-mdns-resolves-*` feature was selected with the upgrade, so one DNS-SD lookup
//!   ran at a time as before; `Matter` is 24 bytes larger in every build. The feature
//!   `controller` selects `max-mdns-resolves-16` since, which adds 2 280 bytes to the
//!   `Matter` of a controller build (152 for each further lookup at that revision) and nothing to a bridge.
//!
//! **The fork's `da5f5c2` to its `26c4515` (2026-12-26).** No upstream change; two more
//! changes of the fork, both for a subscriber that is slow with a long report. A controller
//! that works through a report of a node with many endpoints before it answers does not
//! acknowledge the last part on its own: its answer, the status response, carries the
//! acknowledgement, seconds later. What the changes meant here:
//!
//! - rs-matter gave such a report up when its retransmissions ran out, after 5.5 to 6.9
//!   seconds at the default intervals, closed the session, and refused the answer that came
//!   a moment later as a message it did not expect (`InvalidOpcode`). Such a subscriber
//!   never got its subscription. The pinned revision goes on waiting for the answer, as the
//!   C++ SDK and matter.js do: for the time rs-matter gives a peer to answer any message
//!   (30 seconds and the peer's own retransmissions, about 4 seconds), then the exchange
//!   fails as before. It logs "Not acknowledged by the peer; waiting for its answer" at
//!   `info` when it does. This holds only for a message that is sent inside an exchange and
//!   is answered by a message of the peer, which the sender says with
//!   `Exchange::expect_answer`; the Interaction Model says it for the parts of a report. The
//!   first message of an exchange, and one that only an acknowledgement follows, are given
//!   up with the last retransmission as before, so a subscriber that is gone still costs a
//!   report no more than the retransmissions (the report is the first message of its
//!   exchange), and one that vanishes in the middle of a report at most about 45 seconds
//!   at the default intervals: its retransmissions, up to 11.5 seconds, and that wait.
//! - rs-matter reported to one subscriber after the other, so the others waited for a slow
//!   one, and it stamped every report of a round with the time the round began, so a
//!   subscription with a short maximum interval could expire right after a report that had
//!   just arrived. The node now runs `InteractionModel::run_with_reporters` with four
//!   reporters, each report is stamped when it is sent, and the buffer pool has one buffer
//!   for each reporter (12 instead of 9 buffers of a UDP message each). `run` still has one
//!   reporter.
//!
//! **The fork's `26c4515` to its `399761c` (2026-12-26).** No upstream change. `26c4515`
//! made a bridge with many devices send full reports to all its subscribers without end, as
//! soon as one of them was slow. rs-matter remembers which attributes changed in a table
//! (`ChangedAttrs`, 16 entries) and removes an entry when every subscription has reported
//! it. When the table is full it merges entries into a whole cluster, a whole endpoint and
//! at last "everything", and a subscription then reports all of that. Three things came
//! together, and the pinned revision changes each:
//!
//! - The table was only purged while no report was under way. With one reporter that was
//!   between any two reports. With four reporters and a subscriber that takes 12 to 15
//!   seconds for a report, one is under way nearly always, so nothing was removed, and with
//!   some dozen devices changing the table was full within seconds. Now a report under way
//!   counts with what its subscription had seen when it began, which is what the
//!   subscription keeps if the report fails, and a priming report with the state its
//!   subscription was accepted at. A change that a failed report did not deliver is
//!   reported by the retry as before.
//! - A change that an entry for "everything" covered made that entry new again, so every
//!   single change of a value caused a full report to every subscriber, and the entry never
//!   left the table while values kept changing. This is upstream's behaviour and does not
//!   need several reporters, only one overflow. Now such a change gets an entry of its own
//!   while there is room, and the wide entry is removed when everybody has reported it.
//! - 16 entries are few for a bridge: the table has to hold what changes while the slowest
//!   subscriber takes two of its reports. The workspace selects `max-changed-attrs-256`
//!   for every build: 6 144 bytes instead of 384 in the Interaction Model's state (24 bytes
//!   an entry). The module `node` asserts the size at compile time. With more than 256
//!   attributes changing in that time the table still overflows, into the clusters and
//!   endpoints with the most changes first, and recovers as described.
//!
//! **The fork's `399761c` to its `752cffc` (2026-12-26).** No upstream change; one more change
//! of the fork. A lookup sent one multicast query and waited five seconds for the answer, so
//! one lost packet, which multicast over Wi-Fi does not repeat, made a node that is there
//! "not found". After a restart that cost the subscription of a subscriber, which is given up
//! with its first failed report (see "Restarts"). The query is now repeated 1 second after
//! the first one and 2 seconds after that (RFC 6762 section 5.2) while there is no answer, so
//! a lookup sends three queries at most. The five seconds are as before, and so is the size
//! of `Matter`. A lookup that is given up within its first second, as the controller does
//! with a device it knows nothing about (see "Many devices"), still sends one.
//!
//! **The fork's `752cffc` to its `e421c4d` (2026-12-26).** No upstream change; one more change
//! of the fork. A peer can announce only an address at which it does not answer Matter
//! messages, while its DNS-SD answer, and its own messages, come from its link-local one.
//! rs-matter tried the announced address, had no other, and failed with `TxTimeout`. It now
//! tries the address the answer came from after all announced ones. What to know about it:
//!
//! - **A silent announced address holds up the next one for 9 to 12 seconds** (until
//!   `f59ccdd`, see below): the first
//!   message is sent six times at the default intervals of a peer that advertises none
//!   (9.2 to 11.6 seconds, with the random share), and only then the next address is tried.
//!   That holds for every address of the list, as before. A peer that answers nowhere now
//!   takes that much longer to be given up, if the address of its answer counts.
//! - An answer may come from a proxy, such as a Thread border router. So its address counts
//!   only if it is link-local, and if the peer announces no link-local address, but one with
//!   the prefix (/64) of an address of this node's interface. The node takes the addresses of
//!   its interface once, when it starts: after a change of the prefix the rule finds none in
//!   common, and the peer is tried at its announced addresses only, as before.
//! - It is used for CASE, which proves who answers, and not for commissioning.
//! - `Matter` is larger by 32 bytes for every lookup it has room for: 32 in a bridge build,
//!   512 in a build with `controller`.
//!
//! **The fork's `e421c4d` to its `8cdd66e` (2026-12-26).** No upstream change; one more change
//! of the fork, for the label an administrator gives its fabric. It was changed in memory only,
//! so a node listed the administrator without its name after a restart, unless something else
//! had stored the fabric meanwhile. It is now stored with the command; while the fabric is being
//! added or updated, `CommissioningComplete` stores it with the rest. A store that fails is
//! logged, and the command succeeds all the same, as with the other changes to a fabric. A label
//! longer than 32 bytes is refused, as before, but no longer empties the one before it. No API
//! this crate uses changed, and no log line was added.
//!
//! **The fork's `8cdd66e` to its `aed1792` (2026-12-26).** No upstream change; one more change
//! of the fork, for the stored subscriptions. They are written whenever one of them comes or
//! goes, and a subscription whose report was under way at that moment was not among them: its
//! record was removed, and the next start did not come back to that subscriber, unless the
//! records had been written once more in between. The start itself led there: one controller
//! takes seconds for its long first report, and another one is given up meanwhile. Now that
//! record stays, and goes only with its subscription. Records keep their place among the keys
//! instead of moving up, so there may be free keys between them, and a start looks at all of
//! them. An older pin stops at the first free key, so after a downgrade the subscribers behind
//! it are not resumed. No API this crate uses changed, and no log line was added.
//!
//! **The fork's `aed1792` to its `f59ccdd` (2026-12-26).** No upstream change; one more change
//! of the fork, for a peer with several addresses. They were tried one after the other, each
//! with all six transmissions of the first message, so an address that stayed silent held up
//! the next one for 9 to 12 seconds (see `e421c4d` above). Now the first message is sent to
//! the next address as well, from the first retransmission that is due a second or more after
//! it was first sent: with the default intervals the second one, after 1.1 to 1.4 seconds.
//! What to know about it:
//!
//! - **It is not a second handshake.** Both addresses get the same message of the same
//!   unsecured session, which a peer finds by the node id in the message and not by the
//!   address. A peer that receives it at both takes the second for a retransmission. So there
//!   is no further session, exchange or buffer on either side, and nothing to end when one
//!   address has answered. The session goes on at the address the answer came from; rs-matter
//!   logs `CASE to … was answered from …` at `info` then.
//! - The first address keeps all its transmissions, and if both stay silent, the next one
//!   still gets an attempt of its own. A peer that answers nowhere is given up as late as
//!   before.
//! - A single lost packet does not bring in the next address: the first retransmission comes
//!   earlier than a second.
//! - If packets to the first address arrive only after the handshake at the second one is
//!   over, the peer takes them for a new handshake, which nobody answers. It gives that up
//!   after its own retransmissions; the session stays. A device that handles one handshake at
//!   a time answers other controllers with "busy" for those seconds.
//! - Only for CASE over UDP, and for two addresses at a time: the one whose turn it is and
//!   the next. The address an answer came from (see `e421c4d`) is the last of them.
//!
//! **The fork's `f59ccdd` to its `cb26a9d` (2026-12-27).** No upstream change; one more change
//! of the fork, in the built-in mDNS responder. It kept the only receive buffer while it waited
//! to answer a query, and an announcement kept it waiting from its first packet to its last,
//! random delays included. Every fabric is one more service to announce, so with five of them
//! Matter messages waited up to 1.5 seconds after a start, when all controllers come back, and
//! up to a second whenever the services changed. Now the socket is locked for one packet at a
//! time and no buffer is held during a delay: the same messages wait for up to 0.25 seconds
//! after a start (measured on a desktop machine), which are taken to be the handshakes of all
//! controllers on one thread. A query that asks for the types of all services along with
//! something else is answered without the random delay. No API this crate uses changed; the
//! log lines that moved name services and addresses only, at `trace`.
//! - `Matter` is larger by 80 bytes, and every open exchange by 32. No API this crate uses
//!   changed. Two log lines were added, both with addresses only.
//!
//! **The fork's `606ddcd` to its `32f59a7` (2026-12-27).** No upstream change; six more changes
//! of the fork, all on the way of an administrator that adds a further fabric over the session it
//! already has. What they mean here:
//!
//! - One ecosystem can no longer end the pairing that another has under way.
//! - A root certificate is no longer refused for a domain component in its name, or because the
//!   clock of the one that made it is ahead of ours. The certificates of `AddNOC` still are when
//!   they are not valid yet and the node has a reliable time.
//! - The log says at its default level what a commissioner was refused: cluster, command and
//!   status, never the payload.
//! - `FailSafe::add_trusted_root_cert` lost its time argument. This crate does not call it.
//!
//! **The fork's `0626b86` to its `e5ded39` (2026-12-27).** No upstream change; one more change
//! of the fork, for a peer that opens more exchanges in a session than there is room for. That
//! closed the session. No API this crate uses changed; the feature
//! `max-exchanges-per-session-16`, which upstream has, is selected with it. "Many requests of
//! one peer" below says what both mean here.
//!
//! **The fork's `e5ded39` to its `984d3b6` (2026-12-27).** No upstream change; two more changes
//! of the fork. CASE no longer refuses certificates outside their validity period, which needs
//! nothing here. And zbus 6.9 instead of 5, for builds with the feature `ble`: with zbus 5 a
//! program on the same machine could end the D-Bus connection with one message. What that
//! means here:
//!
//! - `zvariant` and `zbus_names` are part of zbus now; `Value` is called `Variant`.
//! - A connection lends its executor no more. The background tasks of the Bluetooth radio run
//!   on `zruntime`, the runtime zbus runs its connections on, which this crate names
//!   for that: a thread zbus starts, as before, whatever runtime polls the radio.
//! - The streams of a connection end when it closes, and with them a Bluetooth link. The radio
//!   connects anew at its next use, so a restart of the bus needs none of the program.
//!
//! (zbus 6.11 since 2026-12-30, for RUSTSEC-2026-0740: up to 6.9 one message of a program on the
//! same machine could end the connection or use up memory. `zruntime` goes with it, to 0.3.)
//!
//! **The fork's `984d3b6` to its `55615b1` (2026-12-27).** No upstream change; one more change of
//! the fork. Establishing a passcode session fails with `Busy` for a device that is busy with
//! another commissioner and with the new `PasscodeMismatch` for one with another passcode,
//! where both were `Invalid`. The controller comes back to the first and spares the second,
//! see `controller/commission.rs`.
//!
//! # Node bring-up
//!
//! [`NodeIdentity`] becomes rs-matter's basic information (vendor and product ids and names,
//! software version, serial number, unique id; the product name is also the mDNS device name)
//! and its commissioning data. The commissionable DNS-SD record also carries the device type
//! of the bridge (`DT=14`, Aggregator) and the pairing hint `PH=33` (power cycle, device
//! manual): rs-matter always writes the `PH` key, and a zero value is invalid. The passcode or
//! its verifier is exposed only where the commissioning data is built and checked, and appears
//! in no log line. A node with a verifier has no pairing code to give. The configured node label is put
//! into Basic Information at start unless an administrator wrote one that rs-matter persisted.
//! rs-matter declares every optional attribute of Basic Information and answers an empty text
//! for what is not set; this crate takes the manufacturing date, the part number, the product
//! URL and label and the serial number off the cluster when the identity does not have them.
//! Hardware version and text are mandatory in Matter: without a value they are 0 and empty.
//!
//! [`Attestation::Test`] uses rs-matter's test credentials (vendor id `0xFFF1`, the test PAA,
//! which ecosystems report as untrusted but accept for development). [`Attestation::Files`]
//! takes the certification declaration, the PAI and the DAC as DER and the DAC's P-256 private
//! key as its raw 32 bytes or as a DER `ECPrivateKey` (also inside PKCS#8).
//! [`check_attestation`] tells before a start whether they belong together and to the vendor and
//! product of the node; the start makes the same check.
//!
//! [`NetworkConfig`] decides the sockets: an IPv6 socket with `IPV6_V6ONLY` off when both
//! families are enabled (Windows defaults it to on, which would drop every IPv4 datagram), an
//! IPv4 socket for IPv4 only, an IPv6-only socket for IPv6 only, bound to every address on the
//! configured port. The interface, named or chosen (first non-loopback interface with IPv4 and
//! a link-local IPv6 address, then first with IPv4, then first with any address), decides what
//! the built-in mDNS responder announces on port 5353: its IPv4 address and every IPv6 address
//! (the link-local one first; a commissioner whose own host has no routable IPv6 address can
//! reach the node over IPv6 only there), or IPv4 only when the interface has no IPv6, without warnings. The responder runs on every
//! platform; Avahi or Bonjour are not used.
//!
//! Of the IPv6 addresses, temporary, deprecated, tentative and duplicate ones are left out while
//! there are others of the same reach (Linux only: elsewhere the system's list does not tell them
//! apart and all are announced). An IPv4 address of the link-local range is announced only when
//! the interface has no other.
//!
//! The addresses are read again every ten seconds, and a change is announced as soon as a second
//! reading two seconds later confirms it: a new prefix from the provider, a new lease, a global
//! address that comes only after the start. The mDNS responder starts anew for that, with a socket
//! of its own; sessions, subscriptions and lookups under way go on. Nothing is sent to withdraw the
//! old addresses. The new records of a family replace the old ones in every cache (the cache-flush
//! bit); when a family has no address left, its old records run out after 120 seconds. While the
//! interface has no address at all, the node waits and announces itself again when there is one. It
//! stays with the interface it chose; only when none is configured and the chosen one has been
//! without an address for five minutes, another one is taken, until the first is back.
//!
//! # Storage
//!
//! rs-matter's blobs (fabrics, basic-information settings, counters, the events epoch) are
//! stored through the facade's [`Storage`] under `engine/rsmatter/<key>` with rs-matter's
//! numeric key in decimal, plus an index of the stored keys under `engine/rsmatter/index` that
//! the factory reset uses to remove them all. They therefore live in the same directory as the
//! product's keys, with the permissions the directory storage sets. The scratch buffer size is
//! rs-matter's default (4096 bytes per blob).
//!
//! # Restarts
//!
//! A node that restarts has lost its sessions, and its peers cannot see that. A message on a
//! session the receiver does not know cannot be authenticated, the protocol defines no answer
//! to it, and rs-matter, the C++ SDK and matter.js all drop it. A controller that still holds
//! its session sends its next command into the void and learns it when the retransmissions
//! have run out: 6 to 8 seconds with the controller of this crate, 10 to 13 seconds with the
//! C++ SDK, which then reports the command as failed and does not send it again. Two things
//! keep the first command after a restart from being that message.
//!
//! - **A node that stops says so.** [`Running::stop`] sends the Secure Channel status report
//!   `CloseSession` on every CASE and PASE session, each in an exchange of its own, as the
//!   specification asks. The message is sent once and not acknowledged, so a peer that is
//!   gone costs nothing; all of it ends after half a second at the latest. A peer that
//!   receives it drops the session and sets up a new one for its next message. This also
//!   reaches the devices the node's controller holds sessions with.
//! - **A node that starts comes back to its subscribers.** With rs-matter's feature
//!   `persistent-subscriptions` every accepted subscription is stored when it is accepted,
//!   and removed when it ends: one record per subscription under rs-matter's keys 2048 to
//!   2062 (`engine/rsmatter/2048` and following). A record holds the fabric index and the
//!   node id of the subscriber, the subscription id, the two intervals and the subscribe
//!   request as it was received, that is the paths. It holds no key and no session. At
//!   start the node resumes each of them: it finds the subscriber over DNS-SD, sets up a
//!   CASE session of its own and sends a full report under the subscription id the
//!   subscriber knows. The subscriber then has a session the node knows, and uses it: the
//!   C++ SDK and matter.js move to the newest session of a peer. In the in-process tests the
//!   report is there half a second after the start. A subscriber that is not found within
//!   five seconds, in which it is asked for up to three times, or does not answer, is given
//!   up at once and its record removed. One that is found and answers at the second address
//!   tried, which can be the one its DNS-SD answer came from, gets its report 9 to 12
//!   seconds later, as long as the first address is waited for. The node
//!   reports to four subscribers at the same time, so the others do not wait for it unless
//!   four are being waited for. Records of a
//!   removed fabric are removed with it, a factory reset removes all, and a record that
//!   cannot be read is skipped.
//!
//! **A commissioned node is silent until its endpoints are there.** The product adds the
//! endpoints after the start, one by one, and a report or an answer in between would show a
//! node that has lost some of them. So a node that starts with a fabric other than its own
//! controller's runs none of rs-matter's network jobs (transport, mDNS, responders,
//! interaction model) until the product calls [`Running::endpoints_ready`]: it announces
//! nothing, resumes no subscription and takes no datagram from its socket. What a controller
//! sends meanwhile stays in the socket's buffer and is answered as soon as the node is
//! released, without waiting for a retransmission. Requests of the product are handled all the
//! while. Holding back only the resumption would leave out a controller that connects by
//! itself, and starting the engine later is not possible, because endpoints are added to a
//! running node. With the feature `controller` the node's own controller reaches no device
//! until then either: what it is asked for runs and may time out. The engine sets no time
//! limit; the supervisor of `matter-rs-adapter-api` does.
//!
//! What is left: a node that was killed says nothing, and a controller that held a session
//! without a subscription is not known to the node that comes back. Its first command is
//! lost as described above.
//!
//! rs-matter's feature `case-resumption` stays off. It lets a peer set up a session again
//! without the two signatures and the certificate checks of a full CASE handshake, and for
//! that it stores the shared secret of every session in the state. In the in-process tests
//! of this crate the DNS-SD lookup and the full handshake together take about a quarter of a
//! second (unoptimized build, desktop processor), and the lookup is not saved by a
//! resumption: what a controller waits for after a restart is its retransmissions, not the
//! handshake. So no session and no key of a session is ever stored.
//!
//! # Endpoints and values
//!
//! The node has the root endpoint (rs-matter's system clusters), the aggregator and the
//! product's endpoints. Every endpoint description becomes rs-matter metadata: the device
//! types, and one cluster per described cluster plus the Descriptor cluster, which the engine
//! serves itself (`DeviceTypeList`, `ServerList`, an empty `ClientList`, `PartsList` with the
//! direct parts of a composed endpoint or, on the aggregator, every product endpoint, and
//! `TagList` with the semantic tags of an endpoint described with tags). An endpoint with tags
//! gets rs-matter's Descriptor metadata that lists `TagList` and sets the `TagList` feature
//! (`CLUSTER_TAG_LIST`); an endpoint without tags gets the plain one and never advertises an
//! empty `TagList`. rs-matter borrows the metadata for the node's lifetime, so it is leaked
//! once per distinct shape (the ids of a cluster, the cluster list of an endpoint, a device
//! type list) and reused; the leak is bounded by the number of shapes the product uses, not by
//! the number of endpoints added over time.
//!
//! For clusters rs-matter ships generated metadata for (the lighting, sensor, switch, label,
//! power, bridged-device and several other clusters), the described attributes, commands and
//! events carry rs-matter's access rules and qualities: a client's write to a read-only
//! attribute is refused by rs-matter before it reaches the product, and a command's response
//! command id is known. For other clusters every attribute is readable and writable by an
//! operator, a list-valued initial value marks an array attribute, commands need operate
//! privilege, and the product decides on every write.
//!
//! One handler serves every endpoint but the root. Reads are answered from the value map (the
//! global attributes from the cluster metadata); array attributes follow rs-matter's chunked
//! read protocol. A write becomes [`Event::WriteRequested`], a command [`Event::CommandInvoked`];
//! the handler waits for the product's [`Running::respond`] for at most the response timeout
//! ([`DEFAULT_RESPONSE_TIMEOUT`], configurable), then answers `Failure` to the client. A
//! [`Status::Success`] on a write stores the value and reports it to subscribers; every other
//! status leaves it unchanged. A command response with a payload is encoded as the response
//! command when rs-matter's metadata knows its id; otherwise the status alone is sent and a
//! warning logged. Statuses without an rs-matter error code (`UnsupportedWrite`,
//! `UnsupportedRead`, `Timeout`, `PathsExhausted` and a few more) reach the client as
//! `Failure`.
//!
//! [`Running::set_attribute`] and [`Running::set_attributes`] update the value map and tell the
//! interaction model of the attributes whose value changed, for which it bumps the cluster's data
//! version and reports to subscribers. rs-matter takes every such call for a change and compares
//! nothing, so the comparison is made here, against the value map the reads are answered from.
//! After a write that the product accepts, rs-matter makes the call itself: a client that writes
//! the value an attribute has already is reported to the subscribers, unlike in the C++ SDK. No
//! attribute is known that must be reported without a change: the quality "quieter reporting" of
//! the specification only leaves reports out, and the C++ SDK, whose attribute store can force a
//! report, forces none for a value that stays the same
//! (`src/app/cluster-building-blocks/QuieterReporting.h` and `src/app/util/attribute-table.cpp`
//! in <https://github.com/project-chip/connectedhomeip>);
//! [`Running::emit_event`] goes to rs-matter's event queue with `Info` priority;
//! [`Running::set_reachable`] does both for the Bridged Device Basic Information cluster.
//! Adding or removing an endpoint tells the interaction model that the added or removed
//! endpoints changed as a whole (every cluster's data version is bumped, every attribute is
//! reported to subscribers) and that the Descriptor `PartsList` of the parents up to the
//! aggregator, of the aggregator and of the root changed (that one attribute is reported and
//! only the Descriptor's data version moves), then bumps `BasicInformation::ConfigurationVersion`,
//! which rs-matter persists and reports. This is what the reference SDK does when an endpoint is
//! enabled or disabled; an endpoint-wide notification of the root would re-report every system
//! cluster to every subscriber on every bridged add or removal.
//!
//! # Groups
//!
//! With the Cargo feature `groups` the node takes part in Matter's group communication; without
//! it nothing of it is built, [`Capabilities::groups`](matter_rs_engine::Capabilities::groups) is `None` and an endpoint described with
//! `groups` is refused as unsupported.
//!
//! - **The cluster.** An endpoint whose description sets `groups` gets the Groups cluster
//!   (revision 4, group names supported) next to the clusters the product lists. The engine
//!   answers all of it with rs-matter's `GroupsHandler`; the product never sees a command or an
//!   attribute of it, and listing the cluster itself is an invalid description. `AddGroupIfIdentifying`
//!   looks at the endpoint's `IdentifyTime` as the product last reported it.
//! - **The tables.** Memberships and group names live in rs-matter's fabric record, with the
//!   group key sets and the group key map that Group Key Management on the root endpoint
//!   serves. rs-matter stores the record whenever one of them changes and removes all of it
//!   with the fabric. A membership belongs to an endpoint id: it survives a restart and the
//!   time an endpoint is not there, and comes back with the endpoint. A fabric record written
//!   by a build without the feature loads with empty tables.
//! - **Limits.** They are Cargo features of rs-matter, and this crate selects the largest
//!   there are for the groups: 32 for a fabric, and **128 endpoints in one group**.
//!   [`Capabilities::groups`](matter_rs_engine::Capabilities::groups) names the first and the last; an `AddGroup` beyond one of them
//!   answers `ResourceExhausted`. A fabric keeps five group key sets, and **32 with
//!   `controller`** as well: the controller gives every group a key of its own, so its
//!   groups end where the key sets do (`CONTROLLER_GROUPS`). The number is one for the
//!   node, so the fabrics of the ecosystems have it too. The table of a fabric takes 12 KB of
//!   the node's memory whether it is used or not, 193 KB for the 16 fabrics; with
//!   `controller` 14 KB and 231 KB. rs-matter stores a fabric as one record. Its groups take
//!   up to 14 KB of it, 17 KB with `controller`, and the feature selects `kv-blob-store-32768`
//!   as the buffer for it. A test fills every table of a fabric and restarts the node.
//! - **Back to a build with five key sets.** Such a build reads a fabric with up to five of
//!   them. It leaves the record of one with more alone and starts without that fabric, which
//!   is there again after the next update. The controller sets its own fabric up once more
//!   then, from its certificate authority: its devices stay, and its first five groups work
//!   (`tests/vectors/state-five-groups.txt` is a state of such a build, which this one reads).
//! - **Header privacy.** The controllers built on the Matter SDK and matter.js send every
//!   group message with the privacy flag: the message counter and the node ids of the header
//!   are obfuscated with a key derived from the group key. rs-matter uncovers them with
//!   every group key the node has until one fits, which costs two key derivations for a key
//!   that does not fit, about 2 microseconds on a desktop processor, and 0.4 milliseconds
//!   for a message that fits none of the 240 keys a full node can have; with `controller` a
//!   node with every table full has 1536, for which that computes to 2.6 milliseconds. Such a
//!   message is dropped like any other that cannot be read.
//! - **Sending.** With `controller` as well, the node sends commands to the groups of the
//!   controller's fabric ([`matter_rs_engine::ControllerRunning::invoke_group`]). The key of a
//!   group is given once ([`matter_rs_engine::ControllerRunning::set_group_key`]) and lives
//!   where every group key of a fabric lives, in the fabric's record: it is there after a
//!   restart and gone with the fabric. A key the record has no room for is refused and leaves
//!   everything as it was. The message goes out with header privacy, to the group's multicast
//!   address and port 5540, on the interface the node serves (`IPV6_MULTICAST_IF` on the
//!   Matter socket, which is what chooses the interface of a multicast of site scope on
//!   Linux), with the node's own group counter, which rs-matter stores ahead so that a
//!   receiver takes the first message after a restart. "Sent" means handed to the node's
//!   network side: a group message has no answer, and rs-matter only logs a datagram the
//!   system refuses. A node without an IPv6 interface answers `NetworkUnavailable` before
//!   anything is sent. Sending needs no membership: the node joins no address for it.
//! - **Multicast.** A group has an IPv6 multicast address made of the fabric id and the group
//!   id. rs-matter tells the module `multicast` which addresses the node's groups have; it
//!   joins them on the Matter socket, on the interface the node serves, and joins them again
//!   on another interface when the node moves there. A join that the system refuses is logged
//!   and tried again with the next change: the node never stops over it.
//! - **The port.** Controllers send group messages to port 5540 whatever port a node uses
//!   (the Matter specification gives multicast no other). A node on another port serves the
//!   cluster and keeps its tables but receives no group message; the engine says so once in
//!   the log, when the first group address is joined.
//! - **Commands.** A command for a group is expanded by rs-matter to the members that have
//!   the cluster and the command, checked against the access control entries of the group,
//!   and handed to the product as one [`matter_rs_engine::Event::CommandInvoked`] per member.
//!   rs-matter handles the members one after the other, and a group message has no answer, so
//!   the engine does not wait for the product: all members' events are queued at once, and the
//!   product's answer to each is taken and dropped (the last 1024 such answers are expected;
//!   an answer to an older one is `UnknownCorrelation`). A device whose adapter answers late
//!   therefore delays no other member and nothing else on the node. Writes to a group are
//!   rare and are not treated specially: they wait for the product like any write.
//! - **Secrets.** Epoch keys and the operational group keys derived from them are key
//!   material as "Secrets" below describes it; a test captures the log at the most verbose
//!   level while a key set is written, used and stored, and finds no byte of the key.
//!
//! The tests of the module `groups_on_rsmatter` run all of this in one process, with a second
//! rs-matter node as the controller and real group messages over an in-memory network.
//! Sending is tested over the network: the controller suite with several lights on ports of
//! their own, to which a relay on port 5540 hands every group message (one host has that port
//! once), and the test `group_command` with one light on port 5540 and nothing in between.
//!
//! # Dynamic endpoints at this revision
//!
//! rs-matter's node metadata may change at run time: path expansion re-reads it at every step
//! and recovers by id when it changed in between, and `PartsList` is computed from it at read
//! time. What this crate has shown end to end:
//!
//! - **Adding endpoints before commissioning** and serving them afterwards: the local interop
//!   scenario commissions the example node with the matter.js shell, reads the aggregator's
//!   `PartsList`, reads and toggles the light and writes its label.
//! - **Restart with persisted state**: the fabric survives in the storage, the controller
//!   reconnects without re-commissioning, the product adds its endpoints again and restores its
//!   own values.
//! - **Adding and removing while running**, with chip-tool as the client (the engine example
//!   as the device under test of the interop harness, scenarios `test_engine_*`): an endpoint
//!   added while commissioned is read, listed in the aggregator's and the root's `PartsList`,
//!   and `ConfigurationVersion` has increased (`test_engine_runtime_added_endpoint_is_served`);
//!   a controller with a wildcard subscription receives a report with the attributes of an
//!   endpoint added after it subscribed (`test_engine_wildcard_subscription_sees_added_endpoint`);
//!   after a removal a read answers `UnsupportedEndpoint`, `PartsList` no longer lists the
//!   endpoint, and a concrete-path subscription to it receives that status in its next report
//!   and stays alive (`test_engine_removed_endpoint_is_unsupported`). The connectedhomeip
//!   scripts `TC_BRBINFO_2_1` and `TC_DeviceBasicComposition` (with `TC_DESC_2_1`, `TC_DESC_2_2`
//!   and `TC_IDM_10_1`) pass against the node (`test_engine_python_conformance`).
//! - **Notification of the ancestors** is attribute-level (see "Endpoints and values"): shown
//!   in process through a real interaction model over this crate's data model, where an add
//!   bumps on the root exactly the Descriptor's and Basic Information's data versions
//!   (`interaction_model_bumps_only_the_descriptor_on_ancestors_and_root`).
//! - **Shape stability**: an endpoint id keeps its shape while present (a second description
//!   under the same id is a duplicate), and may come back with any shape after a removal
//!   (`re_add_same_id_while_present_is_duplicate`,
//!   `re_add_with_different_shape_after_remove_is_fine`). rs-matter's path expansion recovers
//!   by endpoint id, the re-added endpoint gets fresh data versions and the configuration
//!   version is bumped, so an expansion that straddles the change skips or repeats an item at
//!   worst.
//!
//! What stays open, and lies in rs-matter rather than in this crate:
//!
//! - A concrete-path subscription to a removed endpoint receives `UnsupportedEndpoint` in
//!   **every** report, keep-alives included, because the path expander returns the status of a
//!   non-wildcard path before the report filter is consulted; the reference SDK reports a dirty
//!   path that no longer resolves once. A deviation in frequency, not in content.
//! - A subscription whose report fails to reach its subscriber is retried with a back-off
//!   until its maximum interval has elapsed (see the findings below); the reference SDK drops
//!   it at the first failure.
//! - rs-matter has no ready-made `Metadata` for a lock-guarded dynamic node, its bridge example
//!   is not conformant (`UniqueID`), and its test suite has no bridge device under test; none of
//!   this is needed by this crate, which serves its own metadata and Descriptor.
//!
//! # Findings from the client-driven scenarios
//!
//! Four observations from the first harness runs, each with its verdict:
//!
//! - **The PASE session is gone after commissioning.** rs-matter's behaviour, as the
//!   specification requires, not this crate's: the General Commissioning handler removes the
//!   node's PASE sessions when `CommissioningComplete` succeeds, marking the one the command
//!   came over as expired so that the response still goes out
//!   (`rs-matter-dm/src/clusters/gen_comm.rs`, `handle_commissioning_complete`, at the pin;
//!   its comment quotes the rule). The reference SDK does the same
//!   (`src/app/server/CommissioningWindowManager.cpp`, `ExpireAllPASESessions` on the
//!   commissioning-complete event). The Python test framework keeps using its PASE session when
//!   it commissioned the node in the same process; against this node the next interaction fails
//!   with "not connected", against the reference SDK a subscription over PASE is refused with
//!   `UnsupportedAccess`, which the framework's composition test tolerates with a comment
//!   (`src/python_testing/TC_DeviceBasicComposition.py`). The harness therefore runs the
//!   composition script over CASE. Nothing to fix here.
//! - **Subscription reports are retried after a subscriber vanished.** rs-matter's design, not
//!   this crate's, and not changeable from here: when a report fails (the MRP gives up after
//!   its retransmissions, "Too many retransmissions. Giving up", `rs-matter-transport/src/mrp.rs`),
//!   a non-ICD node keeps the subscription and retries with an exponential back-off of 2, 4,
//!   8 … seconds capped at the maximum interval, without advancing its watermarks, until the
//!   maximum interval has elapsed since the last successful report, when the subscription
//!   expires (`rs-matter-im/src/lib.rs`, `process_subscriptions`; `rs-matter-im/src/subscriptions.rs`,
//!   `ReportContext::set_keep_retry`, `Subscription::is_expired`, `retry_backoff_secs`). Only an
//!   ICD drops at the first failure (`set_drop_failed`). The noise is therefore bounded by the
//!   subscription's maximum interval (120 seconds at most with rs-matter's default cap): about
//!   six attempts, each with the MRP's retransmissions. The reference SDK closes the read handler
//!   at the first unacknowledged report (`src/app/ReadHandler.cpp`, `OnResponseTimeout`). The
//!   interaction model offers no choice to the application; a switch to drop on the first
//!   failure would be an upstream change.
//! - **General Commissioning attribute `0x000C` answers `UnsupportedAttribute`.** Correct by the
//!   data model: in revision 2 of the cluster (data model 1.6,
//!   `data_model/1.6/clusters/GeneralCommissioningCluster.xml`) attribute `0x000C` is
//!   `IsCommissioningWithoutPower`, provisional and optional; it is not one of the terms and
//!   conditions attributes (`0x0005` to `0x0009`), which are mandatory only with the `TC`
//!   feature that this node does not advertise. rs-matter's handler serves the required
//!   attributes only (`rs-matter-dm/src/clusters/gen_comm.rs`, `with!(required)`), so a read
//!   of an optional, unsupported attribute is answered `UnsupportedAttribute` as the
//!   Interaction Model prescribes. Nothing to do.
//! - **The Python framework removes other administrators' fabrics.** Framework behaviour: its
//!   cleanup removes every fabric that was not in the baseline it captured at setup
//!   (`remove_extra_fabrics`, on by default, in the framework's `matter_testing.py`), which
//!   after its own commissioning is every other fabric, chip-tool's included. The harness runs
//!   the framework scripts last on this node for that reason; nothing for the engine.
//!
//! # The controller
//!
//! With the feature `controller` the engine also offers the controller side of the facade
//! (`Engine::controller`, `ControllerEngine::start_controller`). It is not a second node: the
//! controller is **one more fabric on the node the engine runs**, with the node's UDP port,
//! its mDNS responder and its session table. The node is then commissioned into other
//! ecosystems as a bridge and commissions devices itself at the same time.
//!
//! - **The fabric.** At the first start the controller creates a certificate authority (a root
//!   and an intermediate key, with rs-matter's `NocGenerator`), an identity protection key and
//!   its own operational certificate, and installs the fabric in the node's fabric table. All
//!   of it is kept in the product's storage under `engine/controller/`; a later start finds it
//!   and is the same controller. The directory storage of the facade writes every file for
//!   the owner only. The two keys of the certificate authority are what a backup must
//!   contain: without them no further device can join the fabric.
//! - **Hidden from the bridge.** Everything the facade says about the node as a bridge leaves
//!   the controller's fabric out: the fabric list and count, `commissioned`, the fabric
//!   events, and `remove_fabric` does not know its index. A node without another fabric is
//!   one that nobody has paired: it opens the basic window at its start. On the wire the
//!   fabric is an ordinary one: an administrator that reads the Operational Credentials
//!   cluster without the fabric filter sees it, and it takes one of the node's fabric slots
//!   (`Capabilities::max_fabrics` is one less with the feature).
//! - **Discovery.** The controller sends its DNS-SD queries through the node's responder and
//!   reads what arrives on the responder's socket; it never lists the node it runs on as a
//!   commissionable device.
//! - **Commissioning** runs rs-matter's commissioner (`rs_matter::onboard`) over PASE and
//!   finishes over CASE. A commissioning that is cancelled or fails before the device is
//!   looked for under its new identity disarms the device's fail-safe, so the device is
//!   commissionable again at once; a later failure leaves the fail-safe to expire (60
//!   seconds). A cancel does not interrupt an exchange on the passcode session, because
//!   rs-matter closes a session whose exchange is dropped unacknowledged and the fail-safe
//!   can only be disarmed over that session: the cancel takes effect when the steps over the
//!   passcode session have ended, after five seconds at the latest.
//! - **Attestation** is the controller's own check, made on the passcode session before
//!   rs-matter's commissioner is given the device (rs-matter's commissioner at the pinned
//!   revision can only accept or skip the device's attestation): the fail-safe is armed, the
//!   device is asked for its attestation certificates and for an attestation signed over a
//!   fresh nonce, and the answers are checked against the trust roots the controller was
//!   started with. Everything that is wrong is reported as a finding, and the policy of the
//!   commissioning decides; the default policy accepts no finding. A device that is refused
//!   gets nothing of the fabric and is told to roll back at once. The engine ships no trust
//!   root: `AttestationTrust::additional_roots` carries all of them, `built_in_roots`
//!   selects nothing, and a controller without roots finds `unknown-root` on every device.
//!   Certificates are checked against the system time, but never against a time before
//!   this crate was built, so a board without a clock does not find every device's
//!   certificate not yet valid. Revocation is not checked. The certificate and declaration
//!   parsers, the declaration signing keys of the Connectivity Standards Alliance and the
//!   signature primitives are rs-matter's (`rs_matter::cert::x509`, `rs_matter::attest`).
//!   Where its parser judges differently from the reference SDK, the check adjusts: a device
//!   or intermediate certificate with its vendor and product id only in the text of its
//!   common name (the fallback encoding of the specification), or with an extended key
//!   usage, is read from a copy in the form the parser knows, while every signature is
//!   checked over the bytes the device sent; and a few requirements the parser does not
//!   enforce are checked on top. `paa_key_id` is the check a product applies to a root
//!   certificate before it hands it to the controller.
//! - **Interaction.** Read, write, invoke and subscribe open a CASE session to the device on
//!   demand, at the address DNS-SD gives for its operational name, and reuse it. The reports
//!   of the controller's subscriptions arrive through rs-matter's report handler of the
//!   node's Interaction Model; `RsMatterEngine::with_controller_subscriptions` bounds how
//!   many subscriptions the controller holds (`DEFAULT_CONTROLLER_SUBSCRIPTIONS`, 64).
//! - **Tasks.** Every operation of the controller is a task on the engine's thread, next to
//!   rs-matter's own jobs, so a commissioning, a subscription and a read run at the same time
//!   and each can be cancelled alone.
//! - **Many devices.** What keeps one device from holding up the others when the controller
//!   has a hundred of them is described below.
//! - **Factory reset** removes the controller's fabric and its certificate authority with
//!   everything else and ends the controller; the devices it commissioned keep a fabric
//!   nobody can use any more and must be reset themselves.
//!
//! **Memory**, measured on x86-64 Linux with the release builds of the examples (the example
//! node with and without `--controller`, the controller probe with two example nodes
//! commissioned, each read and toggled five times): starting the controller raises the heap
//! peak of a node from 80 748 to 81 484 bytes and its resident set from 5 868 to 5 880 kB;
//! the probe's resident set is 5 980 kB after its start and 6 168 kB with the two devices
//! and their sessions. The controller's state lives on the engine thread like rs-matter's
//! own; a subscription costs heap only while it exists.
//!
//! The session table takes 464 bytes a session, whether it is used or not, but a page of it
//! becomes resident only when a session is first put there. The idle example node with
//! `--controller`, built with 16, 64 and 256 sessions (median of five runs each, five seconds
//! after its start): resident set 5 944, 5 868 and 5 956 kB, so no difference beyond the
//! scatter between runs; heap peak, with the whole table counted, 106 125, 129 165 and 221 325
//! bytes. A full table of 256 adds at most 111 KiB to the resident set over a full one of 16.
//!
//! ## Many devices
//!
//! After a start the controller has no session, and the product asks for the subscriptions
//! of all devices at once. After a power cut the devices do the same from their side. Four
//! things were looked at for that moment, each with a measurement.
//!
//! - **Lookups.** A session begins with the DNS-SD lookup of the device, and the lookup of
//!   a device that is gone lasts five seconds. Upstream has one lookup in progress at a
//!   time, so every absent device held up the first contact with all devices behind it. A
//!   controller build has 16 (see "Why a fork"), as many as it has interactions in progress.
//! - **Absent devices.** With 16 lookups the slots are the limit: subscriptions take twelve,
//!   and a dozen absent devices hold them all for five seconds. A subscription whose device
//!   is not found within 1.5 seconds, in which its question is repeated once, therefore gives its slot up, and is established from a
//!   queue of the absent devices instead, of which four are in progress at a time and in
//!   which the lookup has its whole five seconds and asks up to three times. The product
//!   sees nothing of it but the
//!   answer, which for an absent device comes later than before. A device counts as absent
//!   until a subscription on it is established or it announces itself over DNS-SD, as a
//!   device does that is switched on; the announcement also takes its waiting subscription
//!   out of the queue. So devices that are absent hold up those that are there for 1.5
//!   seconds for every eight of them when nothing is known yet, and not at all once they are
//!   known as absent. The constants, the reasons and what the rule does not cover are at
//!   `ABSENT_SLOTS` in the module `controller`.
//! - **One device.** The specification asks a device for five exchanges in a session, both
//!   directions together, and many have no more. More than that at the same moment fail or
//!   cost the session, depending on the device, and with the session the subscriptions on it. The
//!   controller has three interactions in progress with one device at most; further ones wait
//!   for their device in the order they were asked for (`NODE_SLOTS`). That a session of this
//!   node carries 16 changes nothing here: what a device carries is the device's limit,
//!   whatever the controller could.
//! - **Sessions.** The table of 256 is full when 128 devices have restarted while the
//!   controller went on: the session from before, which is dead, and the one the device
//!   opened, for each. A further session then takes the place of the one that was used
//!   longest ago, which is a dead one, because rs-matter gives up the sessions of a fabric
//!   that holds more than its share first and of those the least recently used. After a
//!   start of the controller there is one session for a device, and up to 16 handshakes
//!   besides. Nothing was changed.
//! - **Reports of an earlier run.** A controller that stops tells its devices, which close
//!   the session and keep the subscription. A device with something to report sends it over
//!   the next session it has with the controller, and that is the one the controller opens
//!   for its new subscription. The report handler used to wait up to two seconds for any
//!   report that came while a subscription was being established on its node, in case it
//!   belonged to that one; and a report that is waited for lies in the one buffer through
//!   which the node receives everything, so for those two seconds no device was heard. The
//!   handler now waits only for a report with the id the device named in the priming of
//!   the subscription that is being established, and refuses any other at once.
//!
//! Measured in process with nodes of this engine (unoptimized build, desktop processor),
//! the subscriptions asked for at once and those of the absent devices first:
//!
//! | | One lookup at a time | 16 lookups | 16 lookups and the queue of the absent |
//! |---|---|---|---|
//! | 3 lights behind 40 absent devices, until the lights are subscribed | 200.4 s | 15.3 s | 4.8 s |
//!
//! and 24 commands to one light at the same moment: five carried out, 19 failed and the
//! subscription lost before; all carried out in 0.2 s and the subscription kept with the
//! turns of a node. The tests are `reconnect_on_rsmatter` (real nodes) and the load tests
//! of the controller's state (128 simulated devices, 60 of them absent).
//!
//! The service with 50 simulated devices, each a process of its own (optimized build, the
//! same desktop), all of them there: subscribed to all again 22 seconds after its restart
//! while reports of the earlier run were waited for, three devices having failed their
//! first attempt behind them, and 3 seconds after it since. With 20 of the 50 stopped, the
//! other 30 are subscribed again after 3 seconds as well.
//!
//! The number of responders was never what held devices up after a restart: that was the wait
//! above, and the report upstream that led to the larger session table has 50 devices back in
//! under six seconds with four responders and in under eight with 64
//! (<https://github.com/project-chip/rs-matter/issues/721>). The node has more for another
//! reason, see "Session starts" and "Many requests of one peer" below.
//!
//! # Firmware updates
//!
//! With the feature `controller` the node gives firmware updates to the devices of its
//! controller (`ControllerRunning::update`, module `controller::update`). A device fetches
//! an update itself; the controller tells it that this node has one and is then the provider
//! the device asks. rs-matter has the OTA Software Update Provider cluster and BDX; what is
//! decided here is what they answer.
//!
//! - **One update at a time**, for one node and one version. A second one is refused with
//!   `Error::UpdateInProgress`. The provider cluster answers the question of that node, for
//!   the product and from the version the engine read from it, with the image; every other
//!   question it gets is answered with "not available", and every transfer but the one of
//!   that image to that node is refused. The image is fetched under a name and with a token
//!   that are random for every update.
//! - **The cluster is listed while the controller is started.** The root endpoint lists the
//!   provider cluster (`0x0029`) from the start of the controller to its stop, and the
//!   configuration version goes up both times. No device type is added: devices are told
//!   where to ask (`AnnounceOTAProvider`, reason `UpdateAvailable`), they do not look for a
//!   provider. `DefaultOTAProviders` on the device is neither read nor written, so what other
//!   administrators wrote there stays, and no device asks this node by itself.
//! - **Access.** A device may invoke commands on this node only with an entry in the access
//!   control list of the controller's fabric. For the time of its update it has one: operate,
//!   over CASE, for its node id, on the provider cluster of the root endpoint and nothing
//!   else. The entry is kept in memory and is removed when the update ends, whatever its end,
//!   and at every start of the controller, should one have reached the storage with the
//!   fabric. There is one exception: an update that ended because the controller saw the new
//!   version leaves the device its entry until it has said so itself, for ten minutes at most.
//!   A device that watches its new version first says it a minute or two later. All it gets
//!   meanwhile is "not available"; the next update that ends like this, forgetting the
//!   device, the loss of the fabric and the stop of the controller end it early. A device without it is not answered "not available" but refused by the node's
//!   access control, as for every other cluster.
//! - **Checks before anything is offered.** The engine reads the file once in full, in
//!   pieces of at most `MAX_READ_LEN` bytes: the header (the facade's own reader,
//!   `ImageHeader`), the size, the digest of the payload the header states (SHA-256, from
//!   rs-matter's crypto; a header with another algorithm is refused as unsupported) and,
//!   when the request carries one, the digest of the whole file. The header
//!   is compared with the vendor id, the product id and the software version the device
//!   answers at that moment, and with the version that was asked for. A device without the
//!   requestor cluster, one that says that no update is possible, and one that is at work
//!   on an update of its own end the update before the device is told anything.
//! - **Memory does not depend on the image.** The image is read from its source block by
//!   block as the device asks for them; nothing of it is kept. A transfer holds one of the
//!   node's responders, and one buffer of the size of a block.
//! - **Waiting.** The device has a time for each step (`UpdateTiming`). When it is over the
//!   device is asked for its `UpdateState`: one that says it is still at it gets the time
//!   once more, while extensions are left, and the product is told (`UpdateDelayed`). A
//!   device that began the transfer and went silent ends as `TransferBroken` with what was
//!   confirmed, not as no answer.
//! - **After "apply".** The update cannot be cancelled any more. The engine takes the
//!   device's own notification (`NotifyUpdateApplied`), reads the software version every
//!   five seconds, and watches General Diagnostics' `RebootCount`: a device that started
//!   again and runs another version than the one asked for ends as `NotApplied` without
//!   waiting for the time to run out. A device that is not back when the time is over ends
//!   as no answer in the step `Applying`.
//! - **A stop in between.** The engine keeps nothing about an update: a controller that
//!   stops, a node that stops and a fabric that is lost end it as `Interrupted`, and after
//!   a restart of the process nothing is known of it. The device may have the image by
//!   then; what it runs is read from it.
//!
//! The in-process tests run the update cases of the controller suite against a node of this
//! engine that takes updates with rs-matter's own OTA requestor (`controller::update_device`,
//! test builds only); the interop harness runs an update against a matter.js device.
//!
//! # Updates of the node itself
//!
//! With the feature `self-update`, a node whose engine was told so
//! (`RsMatterEngine::taking_updates`) is an OTA requestor: it takes updates of its own
//! software from a provider on one of its fabrics (`Running::self_update`, module
//! `self_update`). rs-matter has the OTA Software Update Requestor cluster with its registry
//! of providers, the questions to a provider and the download over BDX; the engine joins
//! them to the facade and decides nothing. When a provider is asked, whether an image is
//! installed and how is the product's, and so is every check of what an image contains
//! beyond the header of the Matter image file.
//!
//! - **Off means off.** A build without the feature contains nothing of it. In a build with
//!   it, a node that was not told to take updates has the handler of the cluster in its
//!   chain, because the chain is a type, and nothing else: its root endpoint lists neither
//!   the cluster (`0x002A`) nor the device type (`0x0012`), a request for the cluster is
//!   answered "unsupported cluster", the handler passes nothing on to rs-matter's, not even
//!   the start of the node, so nothing is read from or written to the storage, and its job
//!   never wakes. The tests read both lists of such a node over the wire.
//! - **Switching.** rs-matter's requestor notes the version the node runs at every start
//!   (`RUNNING_VERSION_KEY`); that record is how a node knows at its start whether it took
//!   updates at its last one. A node that takes updates now and did not before, or the other
//!   way round, counts that in its configuration version. One that takes none any more
//!   removes the record and the default providers (`OTA_PROVIDERS_KEY`): they belong to
//!   fabrics, and while the requestor is not at work nothing would take them away with
//!   their fabric, so that a later fabric with the same index would find a provider it
//!   never named. A node that is told to take updates again therefore knows no provider,
//!   and emits no `VersionApplied` for what changed while it took none.
//! - **One conversation at a time.** The calls of the product wait in the node and are
//!   taken one after the other by the job of the handler, on the engine thread. A call
//!   whose future the product dropped is abandoned, also in the middle of a download. A
//!   question waits 90 seconds for its answer, the session it needs included, a download
//!   five minutes for its next block.
//! - **What an answer is.** An offer is one only when it has a version newer than the
//!   node's, a token of 8 to 32 bytes and an image the node fetches over BDX from the
//!   provider it asked; an image elsewhere (another node, HTTPS) is `Refused`, and so is a
//!   provider that answers the question with an Interaction Model status, for instance
//!   because the node has no access. A provider that is not reached, or goes silent, is
//!   `Error::ProviderUnreachable`. A provider that takes the question about applying no
//!   more has nothing to be applied: `Discard`. The notification that an image is applied
//!   is sent once; when it does not arrive the product is told and nothing is repeated.
//! - **The image.** It goes to the sink of the product block by block (1024 bytes), through
//!   the facade's check of the header, the version, the size and the digest of the payload
//!   (SHA-256 from rs-matter's crypto); nothing of it is kept. A provider that states a size beyond the limit of the
//!   product is not asked for a single block.
//! - **The state.** `UpdateState`, `UpdateStateProgress` and the events of the cluster are
//!   what the product reports (`SelfUpdate::report_state`), through rs-matter's `OtaUpdate`;
//!   the progress is counted by the engine while the product reports a download.
//!   rs-matter's public interface has no way to give `TimeOut` as the reason of a return to
//!   idle: it is reported as `Failure`.
//! - **With the controller.** A node with both features lists the provider cluster while
//!   its controller is started and the requestor cluster when it takes updates; they do
//!   not know of each other.
//!
//! The in-process tests run the cases of the engine suite with the controller of this
//! engine, on a node of its own, as the provider (`self_update_on_rsmatter`).
//!
//! # The node on Bluetooth
//!
//! A node of this engine is on the network before anybody commissions it, and a
//! commissioner finds it there by DNS-SD. With the feature `ble-advertise` and a beacon
//! ([`RsMatterEngine::with_beacon`], see [`ble`]) it is also found by radio: while a
//! commissioning window is open the node advertises the Matter service over Bluetooth LE and
//! serves a commissioner over rs-matter's Bluetooth Transport Protocol in the peripheral
//! role. Off by default, and a node that is given no beacon is what it is without the
//! feature, byte for byte in its pairing codes.
//!
//! **Advertising follows the window.** After every poll of the node's jobs the engine
//! thread compares the commissioning window with the one it saw before, the same look that
//! reports [`Event::CommissioningChanged`](matter_rs_engine::Event). Whatever opened or
//! closed the window is seen there: the product, the start of a node that is on no fabric,
//! another administrator over Matter (whose window has a discriminator of its own, which
//! is the one advertised), the timeout, a commissioning that completed, and rs-matter
//! closing the window after twenty passcode handshakes that failed. When the node stops,
//! it takes itself off the air before it says goodbye on the network.
//! [`Running::bluetooth_advertising`](matter_rs_engine::Running::bluetooth_advertising) says
//! what the node does: `Off`, `Idle` (no window), `Advertising`, `Connected` or
//! `Unavailable` with the reason.
//!
//! **The node stays a node on Ethernet.** Its Network Commissioning cluster is the one for
//! Ethernet as before, so a commissioner has no network to hand over. The QR code names
//! Bluetooth beside the IP network ([`pairing_info_with_bluetooth`]) while the host has no
//! network, which is while the node is advertised: a commissioner built on the SDK goes
//! by what the code names and looks over Bluetooth first, where a node on a network is not
//! to be found. So the code [`Running::pairing_info`](matter_rs_engine::Running::pairing_info)
//! gives follows the network of the host, and a code that was read before the host got its
//! network still pairs, over the network, with a commissioner that looks there as well. The
//! manual code has no room for any of that. The passcode session runs over Bluetooth when the commissioner chooses
//! that; rs-matter answers every message on the transport it came in on, so the
//! commissioner decides when to go on over the network.
//!
//! **What commissioners do with a node on Ethernet they met over Bluetooth**, read in their
//! sources on 2026-12-28:
//!
//! - The controller of this crate asks the node for its networks, sees Ethernet, gives it
//!   none, finds it by DNS-SD and completes over the network. Tested between two nodes of
//!   this crate, in memory and through the Bluetooth service of Linux.
//! - matter.js does the same: its network steps run only when the passcode session is on
//!   Bluetooth, are satisfied by an Ethernet interface without credentials, and are
//!   followed by a reconnect over the network, where the commissioning is completed
//!   ([`ControllerCommissioningFlow.ts`](https://github.com/matter-js/matter.js/blob/60174f9c1b596022081ebac96f426913ea25595e/packages/protocol/src/peer/ControllerCommissioningFlow.ts),
//!   `#validateNetwork` and `#reconnectWithDevice`).
//! - The commissioner of the Matter SDK (connectedhomeip) does **not**. It decides from the
//!   transport alone that a device met over Bluetooth needs a network
//!   ([`AutoCommissioner.cpp`](https://github.com/project-chip/connectedhomeip/blob/7d9f8b4f6f545453845355e50f747ef0d9fa2531/src/controller/AutoCommissioner.cpp),
//!   `mNeedsNetworkSetup = mNeedsNetworkSetup || (transportType == Transport::Type::kBle)`),
//!   and when the device then has neither a Wi-Fi nor a Thread endpoint, it logs "Network
//!   setup is needed, but commissionee does not support any network types we know about"
//!   and ends the commissioning with `CHIP_ERROR_INCORRECT_STATE` after the node has got
//!   its operational certificate (`GetNextCommissioningStageNetworkSetup` in the same
//!   file); it does not try again over the network. Its setup-code pairing looks over
//!   Bluetooth and over DNS-SD at the same time when the code names both and prefers what
//!   it hears over Bluetooth
//!   ([`SetUpCodePairer.cpp`](https://github.com/project-chip/connectedhomeip/blob/7d9f8b4f6f545453845355e50f747ef0d9fa2531/src/controller/SetUpCodePairer.cpp)). chip-tool's
//!   `pairing code` without network credentials looks on the network only
//!   ([`PairingCommand.cpp`](https://github.com/project-chip/connectedhomeip/blob/7d9f8b4f6f545453845355e50f747ef0d9fa2531/examples/chip-tool/commands/pairing/PairingCommand.cpp)),
//!   so it is not affected; `pairing code-wifi` and `ble-wifi` are. The SDK has no test of
//!   an Ethernet device over Bluetooth.
//!
//! So a commissioner built on that SDK that hears the node over Bluetooth first may fail
//! where it would have succeeded on the network, and whether the ecosystems' commissioners
//! behave like the SDK's cannot be read from its repository. That is why the setting is off
//! by default and a decision for each installation.
//!
//! **Guessing and idling.** The passcode is protected by rs-matter's count of handshakes
//! that failed, which belongs to the window and not to a transport: attempts over Bluetooth
//! and over the network add up to the twenty after which the window is closed, and one
//! handshake runs at a time, whatever it came over. A handshake that is abandoned is
//! counted when rs-matter gives up waiting for its end. The Bluetooth side serves one
//! commissioner at a time. It disconnects one that has set up no transport session after
//! 30 seconds, one whose transport session stopped acknowledging (rs-matter's 30 seconds),
//! and one that has no Matter session a minute after it subscribed. Nothing of what a
//! commissioner sends is logged, and the node logs neither its passcode nor a pairing code.
//!
//! **A radio that is not there.** A beacon that cannot advertise is named in the state
//! (`no-adapter`, `adapter-off`, `adapter-busy`, `service-unreachable`, `access-denied`,
//! `not-supported`, `failed`), logged once for each reason and asked again every ten seconds
//! while the window is open; one that goes away while the node advertises ends what is on
//! the air and is treated the same. Nothing else of the node waits for it. A radio lent by
//! another machine does not advertise; the name for that is
//! [`BluetoothFault::RemoteRadio`](matter_rs_engine::BluetoothFault). A product whose only
//! radio is a lent one tells the engine so ([`RsMatterEngine::without_beacon`]), and the
//! node's state then reads `Unavailable` with that reason instead of `Off`.
//!
//! **One adapter for both sides.** [`ble::BluezRadio`] is the controller's radio and the
//! node's beacon at once, on one connection to the Bluetooth service. The service is asked
//! for each thing as it is needed and decides what the adapter can do at once: with the
//! mock of the test suite a node advertises while its controller scans with the same
//! adapter and commissions a device through it. What the service refuses is named
//! (`adapter-busy` for an adapter that advertises as much as it can) and leaves nothing
//! registered. The beacon changes nothing of the adapter: it registers its own service and
//! advertisement and removes exactly those. The controller's scan still switches the
//! adapter on when it finds it off, as before.
//!
//! **Limits.** A commissioner that connects to the adapter and never touches the Matter
//! service is the Bluetooth service's business and not seen here. The Matter sessions of a
//! commissioner that was disconnected are left to rs-matter's own expiry. rs-matter's
//! transport holds one Bluetooth session for each side, so the node serves one commissioner
//! over Bluetooth while its controller commissions one device over it. The advertisement
//! goes out at the interval the Bluetooth service chooses; the faster interval the
//! specification asks for during the first 30 seconds is not requested.
//!
//! **Cost**, measured on x86-64 Linux with the release build of the example node, stripped,
//! idle with an open window, six seconds after its start (three runs each). The binary
//! grows from 4 559 232 to 7 487 760 bytes with the feature, and beside the controller's
//! radio (`ble`, which links the D-Bus client already) from 6 260 216 to 8 940 048 bytes:
//! 2.7 to 2.9 MB, nearly all of it the D-Bus client and the objects it serves. A node built
//! with the feature and given no beacon has a resident set of 6.6 to 6.8 MB where the build
//! without it has 5.5 MB, and a heap peak 48 bytes higher (198 578 bytes). While it
//! advertises, with the connection to the Bluetooth service and its thread, the resident
//! set is 8.1 to 8.2 MB and the heap peak 289 435 bytes. A build without the feature
//! contains none of it: no D-Bus client is linked and no name of the Bluetooth service is
//! in the binary.
//!
//! # The Wi-Fi of the host
//!
//! A node whose host is on no network is found by nobody over DNS-SD. With the feature
//! `host-wifi` and a backend for the network service of the host
//! ([`RsMatterEngine::with_host_wifi`], the contract is
//! [`HostWifi`](matter_rs_engine::HostWifi)) such a node starts all the same, is found by
//! radio (feature `ble-advertise`) and is handed a Wi-Fi network by the commissioner that
//! pairs it, as any Wi-Fi device is. Off by default; a build without the feature has
//! rs-matter's Ethernet handlers on its root endpoint, and a node that is given no backend
//! is a node on Ethernet in a build with it, attribute for attribute.
//!
//! **What the node is follows the network of the host.** The node describes itself as a
//! node on Wi-Fi (Network Commissioning with the Wi-Fi feature, no Ethernet diagnostics)
//! exactly when it has a backend that can do its work and the host has no network, is on
//! a trial, or is on a network a commissioner gave it. Otherwise it is a node on Ethernet.
//! Whether the host has a network is judged by the interfaces the node may use
//! (`[network]`), looked at every ten seconds, every two while there is none, and at once
//! after the backend did something. A change of kind is told to subscribers as a change
//! of the root endpoint. The node advertises over Bluetooth only while a commissioning
//! window is open and the host has no network; a commissioner that is being served keeps
//! its link when the network arrives.
//!
//! **One network, and the password stays out of rs-matter.** The node holds one network.
//! What `AddOrUpdateWiFiNetwork` carries is decoded into a
//! [`WifiCredentials`](matter_rs_engine::WifiCredentials), whose password is a secret, and
//! kept in the memory of the engine until the fail-safe ends; rs-matter's own list is
//! handed a placeholder. The store holds the name of the network only, and only once a
//! commissioning completed. `ConnectNetwork` is one attempt of the backend: rs-matter
//! answers a join that failed at once and does not repeat it, and a commissioner that sends the
//! command again gets a new join.
//!
//! **The fail-safe decides.** A join is a trial of the backend. When the commissioning
//! completes, the trial is committed; when the fail-safe runs out or the commissioner
//! disarms it, the trial is taken back and the host is on what it was on before. What the
//! fail-safe asks for is queued and done before the next command is looked at, so calls of
//! the backend never overlap. When the last fabric is removed, the list of the node is
//! emptied and the connection of the host stays: the host would otherwise be cut off from
//! whoever administers it.
//!
//! **`NetworkManager`** (feature `host-wifi-nm`, Linux): [`NetworkManagerWifi`] is the
//! backend for hosts whose network is run by `NetworkManager`, over D-Bus. It makes one
//! connection profile of its own, recognised by a fixed identifier and the name
//! `matter-rs-wifi`, and changes no other. rs-matter's own `NetworkManager` code
//! (`rs-matter-dm/src/networks/wifi/nm.rs`) is not used: its profile has a random
//! identifier and is removed when the object is dropped, it is written to disk before the
//! join is known to work, the connection the host was on is not restored, every failure is
//! reported as a wrong password, and together with rs-matter's Wi-Fi list the password
//! would be written to the store of the node.
//!
//! **`wpa_supplicant`** (feature `host-wifi-wpa`, Linux): [`WpaSupplicantWifi`] is the
//! backend for hosts whose Wi-Fi `wpa_supplicant` runs by itself, over its D-Bus
//! interface. Its networks carry a mark of their own (`id_str="matter-rs-wifi"`), and no
//! other network is changed or removed. A trial lives in the memory of `wpa_supplicant`
//! only; its configuration file is written when a commissioning completed. It assigns no
//! address: the DHCP client that serves the interface does. Hosts it cannot set up
//! soundly are named and left alone: a `wpa_supplicant` without D-Bus interface, without
//! a configuration file it may write, or one that does not have the interface, and hosts
//! run by `iwd` or `ConnMan`.
//!
//! **Both** (the two features together): [`AutoWifi`] works through `NetworkManager`
//! where that manages the Wi-Fi interface and through `wpa_supplicant` otherwise, and
//! never through both.
//!
//! **What it costs** (the example `onoff_node`, x86-64, `release-small`): 2 975 952 bytes
//! without the features, 3 200 more than before the node could start without a network;
//! 3 114 576 with `host-wifi` and no backend; 4 121 280 with `host-wifi-nm`, most of it the
//! D-Bus client; and 4 604 608 beside `ble-advertise` (4 297 280), which links that client
//! already, so the backend and the Wi-Fi side of the node together are 307 328 bytes there.
//! The second backend and the choice between the two add 185 984 bytes to the service
//! with the features of the release packages (x86-64, musl, `release`: 24 626 120).
//!
//! # Session starts
//!
//! rs-matter answers every exchange a peer opens with one of a fixed number of handlers, and
//! a handler stays with its exchange until the peer has acknowledged the last message or its
//! retransmissions have run out (five and a half to seven seconds for a peer without a
//! session). A request that finds no handler free is dropped for its sender to retransmit. A
//! session start is the one request anybody on the network can make. With rs-matter's own
//! composition and four handlers, senders that started a CASE session for a fabric the node is
//! not on and never acknowledged the refusal kept the node from answering anybody: measured
//! with 20 devices beside one controller that reads and commands ten times a second each, on
//! a desktop in two network namespaces, three runs of 30 s for every rate (bad = failed or
//! over one second):
//!
//! | Starts per second | Bad before | Longest before | Bad after | Longest after |
//! |---|---|---|---|---|
//! | none | 0 of 1800 | 62 ms | 0 of 1800 | 15 ms |
//! | 0.5, never acknowledged | 9 of 1193 | 16.4 s | 0 of 1784 | 15 ms |
//! | 1 | 29 of 662 | 11.8 s | 0 of 1782 | 17 ms |
//! | 2 | 25 of 232 | 7.8 s | 0 of 1782 | 19 ms |
//! | 5 | 15 of 66 | 18.9 s | 0 of 1784 | 25 ms |
//! | 20 | 14 of 17 | 18.9 s | 0 of 1784 | 16 ms |
//! | 50 | 12 of 12 | 13.1 s | 0 of 1784 | 18 ms |
//! | 5, acknowledged | 0 of 1782 | 49 ms | 0 of 1782 | 15 ms |
//! | 20, acknowledged | 0 of 1786 | 45 ms | 0 of 1782 | 15 ms |
//! | 50, acknowledged | 15 of 1284 | 6.3 s | 0 of 1782 | 15 ms |
//!
//! "After" is the door in front of rs-matter's handlers (module `respond`):
//!
//! - A CASE start that names none of the node's fabrics is refused there, with the status
//!   rs-matter would give (`NoSharedTrustRoots`), in one message that acknowledges the start
//!   and asks for no acknowledgement. Nobody waits for it: when it is lost, the sender, whose
//!   start is then not acknowledged either, repeats the start and is refused again. Every
//!   other status report of a session start asks for an acknowledgement in rs-matter and in
//!   the reference implementation; the receivers we know (connectedhomeip, matter.js,
//!   rs-matter) take a status report as it comes. No session is reserved for such a start,
//!   so it pushes no real session out of a full table either. A start that resumes a session
//!   or cannot be read goes on to rs-matter unchanged.
//! - Of the starts that go on to rs-matter (CASE for a fabric of the node, PASE), four are
//!   under way at a time; one more is answered `Busy` with rs-matter's `BusySecureChannel`,
//!   which asks the sender to come again after half a second. connectedhomeip answers the
//!   same while it is at a session start, one at a time
//!   (<https://github.com/project-chip/connectedhomeip/blob/master/src/protocols/secure_channel/CASEServer.cpp>).
//!   Before, the fifth start at the same moment was dropped and retransmitted. The four other
//!   responders never see a session start, so peers with a session are answered
//!   whatever arrives from those without one. A start for a fabric of the node that is given
//!   up after the node's answer holds its place for the retransmissions of that answer, and
//!   for more than half a minute when the answer was acknowledged and nothing followed.
//! - A commissioning start holds one place at most, as before: rs-matter goes on with one
//!   PASE session at a time and answers the others `Busy` itself.
//!
//! # Many requests of one peer
//!
//! A controller that shows a bridge with many devices asks for all of them at the same moment.
//! Apple Home was seen to have six requests under way in one session. A session of rs-matter
//! carries five exchanges by default, and it answered the sixth by closing the session, which
//! ended the five.
//!
//! - A session carries 16 exchanges (`max-exchanges-per-session-16`), the most rs-matter has.
//! - A request beyond them is dropped as if the network had lost it (the fork's
//!   `fix/exchange-overflow-keeps-session`): it is not acknowledged, so the peer sends it
//!   again after 300 ms and more, a few times in all, and gets in when one has ended. The log
//!   warns once. The reference implementation drops such a request too. A request over Bluetooth is not
//!   sent again: it is lost, and its sender finds out when its own time is over.
//! - One peer has 16 requests under way at most, over all its sessions (`PEER_REQUESTS` in the
//!   module `respond`). Only a peer with several sessions can ask for more: those requests get
//!   the status `Busy` in one message that asks for no acknowledgement. When that message is
//!   lost, the peer hears no more of the request than an acknowledgement.
//! - The node has 24 responders: 16 for one peer, four for session starts and four that
//!   neither of them ever gets. So a peer that disappears in the middle of its requests, which
//!   holds a responder for each of them until the retransmissions of the answers have run
//!   out, leaves the others theirs. Two such peers at the same moment can still hold them all.
//!
//! The size of the `Matter` object, in which every session has its places:
//!
//! | Exchanges in a session | 64 sessions (bridge) | 256 sessions (controller) |
//! |---|---|---|
//! | 5 | 76.5 KB | 179.1 KB |
//! | 8 | 89.9 KB | 232.4 KB |
//! | 16 | 118.6 KB | 347.1 KB |
//!
//! Two of them on the stack, with the copies a debug build makes of a value, overflowed a test
//! thread of a bridge build, so every build creates the object in place on the heap now, not
//! only one with `controller` or `groups`.
//! The 16 more responders and their 32 buffers of the Interaction Model's pool take about
//! 100 KB when all of them are at work. The service in controller mode, at rest, has 1.26 MB of
//! memory of its own instead of 1.11 MB, beside 8 MB and more of its program file.
//!
//! # Limits of this implementation
//!
//! - An enhanced commissioning window cannot be opened locally; rs-matter offers no API for a
//!   locally generated verifier. [`Capabilities::enhanced_window`] is `false` and
//!   [`Running::open_commissioning_window`] with [`Window::Enhanced`] is
//!   [`matter_rs_engine::Error::Unsupported`]. A window opened by an administrator over the
//!   network is reported with its real kind.
//! - A basic window's timeout is clamped to rs-matter's range (3 to 15 minutes).
//! - Device type ids must fit 16 bits (rs-matter's `DeviceType`); the Descriptor cluster must
//!   not be described, the engine serves it.
//! - Writes of single list elements (chunked list writes) are refused with `InvalidAction`;
//!   whole-list writes reach the product.
//! - Reports go to four subscribers at the same time. A fifth waits until one of them has
//!   answered or was given up, which is about 45 seconds in the worst case (see the upgrade to
//!   `26c4515`); a subscription whose maximum interval is shorter can be lost in that time.
//! - The node remembers 256 changed attributes that are not reported to every subscriber
//!   yet. Beyond that, subscribers get whole clusters or endpoints, and at last everything,
//!   once (see the upgrade to `399761c`).
//! - With the feature `groups`, a group has at most 128 endpoints of this node and a fabric
//!   at most 32 groups and 5 group key sets, 32 with `controller` as well (see "Groups").
//! - 16 fabrics and 48 subscriptions are compile-time limits, and so are 64 sessions and one
//!   DNS-SD lookup of an operational node at a time, or 256 and 16 with the feature
//!   `controller` (see "Fabrics" below). The endpoint capacity is a run-time number ([`RsMatterEngine::with_endpoint_capacity`],
//!   [`DEFAULT_ENDPOINT_CAPACITY`] when it is not set): it bounds what the product may add and
//!   reserves no memory, an endpoint costs memory only once it exists. An add beyond it fails
//!   with [`matter_rs_engine::Error::CapacityExceeded`] and leaves the node as it was.
//!
//! # Fabrics
//!
//! A node takes 16 fabrics. rs-matter's default is five, the least the specification allows,
//! and that is soon used up: every ecosystem takes a place, the controller's own fabric takes
//! one, and an iPhone was seen to begin a second fabric over the operational session of its
//! first. What follows from the number:
//!
//! - **Subscriptions.** rs-matter makes room for three on each fabric, 48. A fabric may have
//!   more while there is room; when the table is full, one with more than its share gives way.
//! - **Sessions.** Matter grants each fabric three. A build without the controller has 64,
//!   four for each; rs-matter's default of 16 would be one. With the controller it is 16 of
//!   256 for each. Until the table is full a fabric may have any number.
//! - **A full table** takes `AddTrustedRootCertificate` and answers `AddNOC` with the status
//!   `TableFull`, as the specification has it. `CommissionedFabrics` equal to
//!   `SupportedFabrics` tells a commissioner before.
//! - **Stored state.** No key depends on the number: fabrics are stored under their index (1
//!   to 254), subscriptions from a fixed key on, one key each, in a range for 2048 of them. The
//!   state of a build with five fabrics is a state of this one
//!   (`tests/vectors/state-five-fabrics.txt` is one).
//! - **Back to a build with five.** Such a build loads the five fabrics with the lowest indices
//!   and leaves the records of the others alone, so they are there again after the next update.
//!   Until then their ecosystems do not reach the node, and it takes no new fabric.
//!
//! # The node's time
//!
//! The clock of the host is the time of the node, from its start on. rs-matter by itself knows
//! only what an administrator told it with `SetUTCTime`, and the time it was built at before
//! that. It has no hook for a clock, so the engine thread sets rs-matter's time from the clock of
//! the host before every poll of the node: what is judged by the time, such as the validity
//! periods of certificates in CASE, is judged by the clock of the host at that moment, and a
//! correction of that clock is followed.
//!
//! - A clock before the time rs-matter was built at (`FIRMWARE_BUILD_MATTER_US`) is not used: a
//!   board without a battery has such a clock until it reached a time server. Until then the
//!   node is as rs-matter has it: `UTCTime` is null, and an administrator can set the time.
//!   Once the clock is plausible it takes over, and the subscribers of the Time
//!   Synchronization cluster are told. A clock that becomes implausible leaves the node with
//!   the time it had.
//! - `SetUTCTime` does not move a node that has its time from the host. It is answered with
//!   `Failure` and the cluster's status `TimeNotAccepted`, which the specification has for a
//!   node that does not take the time it is given (Matter Core Specification, 11.17.9.1). It
//!   only wants the time taken by a node that has none.
//! - `Granularity` is `MinutesGranularity` and `TimeSource` is `Unknown` ("uses an unlisted time
//!   source"): whether the clock of the host is synchronised, and with what, is not known here,
//!   and this is the least a node can say that has a time.
//! - The clock of the host is only read, never set.
//!
//! The reference SDK does much the same on Linux, read at its revision `7d9f8b4`. Its time is
//! the clock of the system wherever it needs one, if that is not before the year 2000
//! ([`SystemTimeSupport.cpp`][chip-clock]); in CASE it falls back to the last known good time
//! otherwise ([`CASESession.cpp`][chip-case], `SetEffectiveTime`). When the server is ready the
//! cluster takes the system as its source and calls it `MixedNTP` with
//! `MillisecondsGranularity`, which is an assumption, as it says itself
//! ([`DefaultTimeSyncDelegate.cpp`][chip-source]). `SetUTCTime` is where it differs: a time that
//! is at least as exact as the node's own is written to the clock of the *system* with
//! `settimeofday`; a process without the right to do so answers `TimeNotAccepted`
//! ([`TimeSynchronizationCluster.cpp`][chip-cluster], `UpdateUTCTime` and the handler of the
//! command). Its commissioner goes on whatever the answer is
//! ([`CHIPDeviceController.cpp`][chip-commissioner], `OnSetUTCError`).
//!
//! [chip-clock]: https://github.com/project-chip/connectedhomeip/blob/7d9f8b4f6f545453845355e50f747ef0d9fa2531/src/platform/Linux/SystemTimeSupport.cpp#L53
//! [chip-case]: https://github.com/project-chip/connectedhomeip/blob/7d9f8b4f6f545453845355e50f747ef0d9fa2531/src/protocols/secure_channel/CASESession.cpp#L2277
//! [chip-source]: https://github.com/project-chip/connectedhomeip/blob/7d9f8b4f6f545453845355e50f747ef0d9fa2531/src/app/clusters/time-synchronization-server/DefaultTimeSyncDelegate.cpp#L42
//! [chip-cluster]: https://github.com/project-chip/connectedhomeip/blob/7d9f8b4f6f545453845355e50f747ef0d9fa2531/src/app/clusters/time-synchronization-server/TimeSynchronizationCluster.cpp#L74
//! [chip-commissioner]: https://github.com/project-chip/connectedhomeip/blob/7d9f8b4f6f545453845355e50f747ef0d9fa2531/src/controller/CHIPDeviceController.cpp#L3389
//!
//! # Nodes with many endpoints
//!
//! Shown with 250 bridged devices on 350 endpoints against chip-tool and the matter.js shell
//! (the interop scenarios `test_scale_*`), and with 1000 devices on 1400 endpoints against the
//! matter.js shell alone. What a large node meets in rs-matter at the pinned revision:
//!
//! - **A report that ends exactly at the end of a message fails.** rs-matter reserves bytes
//!   for the end of a report message, but closes the attribute report array (and writes an
//!   empty event report array) before it releases that reserve. A report whose last attribute
//!   leaves fewer than four free bytes is abandoned with `NoSpace`, the subscription is
//!   dropped, and the same request fails again while the node's content is the same. A
//!   wildcard read of a few dozen endpoints meets this by layout alone. The handler of this
//!   crate therefore answers `NoSpace` itself when an attribute would end within the last bytes
//!   of a message (`REPORT_TAIL_ROOM` in `handler.rs`), which makes rs-matter start a new
//!   chunk. The attributes rs-matter's own handlers serve on endpoint 0 are not covered; they
//!   are reported first, the endpoints of this crate follow in the same request.
//! - **More than 16 pending changes are reported coarsely.** rs-matter remembers at most 16
//!   changed attributes; beyond that it widens them to whole endpoints and then to the whole
//!   node. A burst of changes on many endpoints therefore makes every subscriber receive the
//!   node once in full (about 210 messages for 350 endpoints). Nothing is lost.
//! - **A subscription request is kept in 256 bytes.** rs-matter drops the data version filters
//!   of a larger request (the controller then receives everything once) and refuses a request
//!   whose paths alone do not fit; by the sizes in rs-matter that is the case from roughly a
//!   dozen concrete attribute paths on (computed, not measured). Wildcard subscriptions are not
//!   affected.
//! - **Events are kept in three ring buffers of 1152 bytes**, one per priority; older events
//!   are overwritten. The size is a compile-time constant of this crate, derived from the
//!   encoded size of a Switch event: the debug and the info ring together hold the quadruple
//!   presses of four switches pressed at the same time (48 events), so a client that reads
//!   events without a subscription still finds the first of them. rs-matter's default is 256
//!   bytes per ring. At an upgrade of the pin, check that the test of the event size still
//!   measures 48 bytes.
//!
//! At an upgrade of the pin, check whether the first item is fixed upstream (the `end_container`
//! calls in `report_attributes` and `report_events` of `rs-matter-im` against the `expand` in
//! `end_reply`) and remove the tail room if so.
//!
//! # Secrets
//!
//! No log line of this crate contains the passcode, the pairing code or key material. rs-matter's
//! log statements are audited at every pinned revision (last at `cb26a9d`): the only ones that
//! print the pairing code or the QR text are `Matter::print_standard_qr_text`,
//! `print_standard_qr_code` and `print_standard_nfc_ndef`, which this crate never calls; the
//! commissioning data's `Debug` output is rs-matter's redacting `CryptoSensitive` wrapper.
//!
//! Upstream logs the fields of every command at `debug` and the unencrypted content of messages
//! at `trace`, among them a fabric's identity protection key in `AddNOC`. The pinned revision
//! hides such payloads at every level, unless its feature `log-tlv-payload` is enabled, which
//! this crate never does. Cargo unifies features, so another crate of a build could still
//! enable it: a product that must not have the key in its log keeps rs-matter's log targets at
//! `info` all the same. The pairing code of a device, its passcode and the private keys of the
//! controller's certificate authority are never logged. A test over the captured log of a
//! commissioning, all levels included, checks this and the identity protection key.
//!
//! [`Running::pairing_info`] and
//! [`pairing_info_for`] compute the codes with rs-matter's own payload and manual-code
//! functions and return them as [`Secret`]s; the `pairing-info` command of the service binary
//! is the one place that shows them.
//!
//! [`Running`]: matter_rs_engine::Running
//! [`Running::endpoints_ready`]: matter_rs_engine::Running::endpoints_ready
//! [`Running::next_event`]: matter_rs_engine::Running::next_event
//! [`Running::respond`]: matter_rs_engine::Running::respond
//! [`Running::stop`]: matter_rs_engine::Running::stop
//! [`Running::set_attribute`]: matter_rs_engine::Running::set_attribute
//! [`Running::set_attributes`]: matter_rs_engine::Running::set_attributes
//! [`Running::emit_event`]: matter_rs_engine::Running::emit_event
//! [`Running::set_reachable`]: matter_rs_engine::Running::set_reachable
//! [`Running::remove_fabric`]: matter_rs_engine::Running::remove_fabric
//! [`Running::open_commissioning_window`]: matter_rs_engine::Running::open_commissioning_window
//! [`Running::pairing_info`]: matter_rs_engine::Running::pairing_info
//! [`Event::CommissioningChanged`]: matter_rs_engine::Event::CommissioningChanged
//! [`Event::FabricAdded`]: matter_rs_engine::Event::FabricAdded
//! [`Event::FabricRemoved`]: matter_rs_engine::Event::FabricRemoved
//! [`Event::Stopped`]: matter_rs_engine::Event::Stopped
//! [`Event::WriteRequested`]: matter_rs_engine::Event::WriteRequested
//! [`Event::CommandInvoked`]: matter_rs_engine::Event::CommandInvoked
//! [`NodeIdentity`]: matter_rs_engine::NodeIdentity
//! [`NetworkConfig`]: matter_rs_engine::NetworkConfig
//! [`Attestation::Test`]: matter_rs_engine::Attestation::Test
//! [`Attestation::Files`]: matter_rs_engine::Attestation::Files
//! [`Storage`]: matter_rs_engine::Storage
//! [`Status::Success`]: matter_rs_engine::Status::Success
//! [`Capabilities::enhanced_window`]: matter_rs_engine::Capabilities::enhanced_window
//! [`Window::Enhanced`]: matter_rs_engine::Window::Enhanced
//! [`Secret`]: matter_rs_engine::Secret

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

// rs-matter's timers run on embassy-time; under std its driver and the timer queue are separate
// crates that must be linked into every binary. Naming them here keeps them in the link even
// though no code of this crate calls them.
use embassy_time as _;
use embassy_time_queue_utils as _;

#[cfg(test)]
mod access_on_rsmatter;
mod addresses;
#[cfg(test)]
mod addresses_on_rsmatter;
#[cfg(feature = "ble-advertise")]
mod advertise;
#[cfg(all(test, feature = "ble-advertise"))]
mod advertise_on_rsmatter;
mod attestation;
#[cfg(all(test, feature = "controller"))]
mod attestation_on_rsmatter;
#[cfg(test)]
mod attestation_vectors;
#[cfg(all(test, feature = "ble-advertise"))]
mod beacon_fake;
#[cfg(any(feature = "ble-transport", feature = "ble-advertise"))]
pub mod ble;
#[cfg(all(test, feature = "ble-transport"))]
mod ble_fake;
#[cfg(all(test, feature = "ble-transport"))]
mod ble_on_rsmatter;
#[cfg(all(test, feature = "controller"))]
mod busy_on_rsmatter;
mod certificate;
mod changes;
mod channel;
mod clock;
#[cfg(all(test, feature = "controller"))]
mod clock_on_rsmatter;
#[cfg(test)]
mod contract_on_rsmatter;
#[cfg(feature = "controller")]
mod controller;
#[cfg(all(test, feature = "controller"))]
mod controller_on_rsmatter;
#[cfg(all(test, feature = "controller"))]
mod electrical_on_rsmatter;
mod engine;
mod error;
mod events;
#[cfg(test)]
mod exchanges_on_rsmatter;
#[cfg(test)]
mod fabrics_on_rsmatter;
#[cfg(test)]
mod flood;
#[cfg(test)]
mod flood_on_rsmatter;
#[cfg(all(test, feature = "controller", feature = "groups"))]
mod group_send_on_rsmatter;
#[cfg(all(test, feature = "groups"))]
mod groups_on_rsmatter;
mod handler;
#[cfg(all(test, feature = "controller"))]
mod handshakes_on_rsmatter;
mod hold;
#[cfg(feature = "host-wifi")]
mod host_wifi;
#[cfg(all(
    feature = "host-wifi-nm",
    feature = "host-wifi-wpa",
    target_os = "linux"
))]
mod host_wifi_auto;
#[cfg(all(
    any(feature = "host-wifi-nm", feature = "host-wifi-wpa"),
    target_os = "linux"
))]
mod host_wifi_dbus;
#[cfg(all(feature = "host-wifi-nm", target_os = "linux"))]
mod host_wifi_nm;
#[cfg(all(
    test,
    feature = "host-wifi",
    feature = "ble-advertise",
    feature = "ble-transport"
))]
mod host_wifi_on_rsmatter;
#[cfg(all(feature = "host-wifi-wpa", target_os = "linux"))]
mod host_wifi_wpa;
#[cfg(any(feature = "ble-advertise", feature = "host-wifi"))]
mod hostnet;
mod matter;
#[cfg(feature = "groups")]
mod multicast;
mod network;
#[cfg(all(test, feature = "controller"))]
mod network_kind_on_rsmatter;
mod node;
mod pairing;
mod receive;
#[cfg(all(test, feature = "controller"))]
mod reconnect_on_rsmatter;
mod respond;
#[cfg(all(test, feature = "controller"))]
mod restart_on_rsmatter;
#[cfg(feature = "self-update")]
mod self_update;
#[cfg(all(test, feature = "self-update", feature = "controller"))]
mod self_update_on_rsmatter;
mod sorted;
#[cfg(all(test, feature = "controller"))]
mod stop_on_rsmatter;
mod store;
mod table;
#[cfg(feature = "controller")]
mod tasks;
mod tlv;
#[cfg(all(test, feature = "controller"))]
mod unchanged_on_rsmatter;
#[cfg(all(test, feature = "controller"))]
mod window_on_rsmatter;

pub use attestation::check_attestation;
#[cfg(feature = "controller")]
pub use controller::DEFAULT_CONTROLLER_SUBSCRIPTIONS;
#[cfg(feature = "controller")]
pub use controller::admin::fuzz_fabrics_list;
#[cfg(feature = "controller")]
pub use controller::attestation::{
    KEY_ID_LEN, NotATrustRoot, fuzz_attestation_response, paa_key_id,
};
#[cfg(all(feature = "controller", feature = "groups"))]
pub use controller::groups::CONTROLLER_GROUPS;
pub use engine::{DEFAULT_ENDPOINT_CAPACITY, DEFAULT_RESPONSE_TIMEOUT, RsMatterEngine};
pub use error::{Error, RsMatterError};
#[cfg(all(
    feature = "host-wifi-nm",
    feature = "host-wifi-wpa",
    target_os = "linux"
))]
pub use host_wifi_auto::AutoWifi;
#[cfg(all(feature = "host-wifi-nm", target_os = "linux"))]
pub use host_wifi_nm::NetworkManagerWifi;
#[cfg(all(feature = "host-wifi-wpa", target_os = "linux"))]
pub use host_wifi_wpa::WpaSupplicantWifi;
#[doc(hidden)]
pub use node::fuzz_stored_subscriptions;
#[cfg(feature = "ble-advertise")]
pub use pairing::pairing_info_with_bluetooth;
pub use pairing::{check_setup_credentials, pairing_info_for};
#[doc(hidden)]
pub use respond::fuzz_session_start;
#[cfg(feature = "self-update")]
pub use self_update::OwnUpdates;
