# Fuzzing the readers of the node registry's records

A [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) crate with a workspace of its own. How
the fuzz crates are run, locally and in CI, is described in
[`crates/config/fuzz/README.md`](../../config/fuzz/README.md).

| Target | What it feeds |
|---|---|
| `registry_records` | Arbitrary bytes as each record the registry keeps in the storage: the list of nodes, a node's label, its structure record and its values record. |

It may not panic: a record that cannot be read is an error, and one that was read is read back
the same after it was written again.

```sh
cd crates/controller
cargo +nightly fuzz run registry_records -- -max_total_time=60
```
