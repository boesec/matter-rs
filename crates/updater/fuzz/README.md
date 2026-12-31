# Fuzzing the update helper

A [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) crate with a workspace of its own. How
the fuzz crates are run, locally and in CI, is described in
[`crates/config/fuzz/README.md`](../../config/fuzz/README.md).

| Target | What it feeds |
|---|---|
| `updater_readers` | Arbitrary bytes to every reader of the helper: its journal, the sign of life the service writes, the list of failed versions, and the output of `dpkg` and `systemctl`. |
| `updater_offer` | Arbitrary bytes as the offer of the service, through all steps of the helper on a machine made for the target. |

Neither may panic. A journal that is read must be written back as the same bytes. In
`updater_offer` the package manager may be asked to install only when the offer is the one image
the target signed itself, byte for byte.

```sh
cd crates/updater
cargo +nightly fuzz run updater_readers -- -max_total_time=60
cargo +nightly fuzz run updater_offer -- -max_total_time=60
```
