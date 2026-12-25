# Fuzzing the control socket

A [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) crate with a workspace of its own. How
the fuzz crates are run, locally and in CI, is described in
[`crates/config/fuzz/README.md`](../../config/fuzz/README.md).

| Target | What it feeds |
|---|---|
| `control_lines` | Arbitrary bytes as a line of the control socket: as a request to the service and as an answer to the command line. |

The binary is no library, so the target includes the file with the parsers,
`src/control/protocol.rs`, as it is; that file depends on nothing else of the service. The
target may not panic: a line that cannot be used is an error. A line that is read is written and
read again, which has to give the same request, and the `Debug` output of a request must not
show its pairing code.

```sh
cd crates/matter-rs
cargo +nightly fuzz run control_lines -- -max_total_time=60
```
