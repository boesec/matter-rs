# Fuzzing the service binary

A [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) crate with a workspace of its own. How
the fuzz crates are run, locally and in CI, is described in
[`crates/config/fuzz/README.md`](../../config/fuzz/README.md).

| Target | What it feeds |
|---|---|
| `control_lines` | Arbitrary bytes as a line of the control socket: as a request to the service and as an answer to the command line. |
| `bluez_conf` | Arbitrary bytes as `main.conf`, the configuration file of BlueZ that `matter-rs bluetooth` changes. |

The binary is no library, so each target includes the file with its parser as it is,
`src/control/protocol.rs` and `src/bluetooth_setup/conf.rs`; these files depend on nothing else of
the service.

`control_lines` may not panic: a line that cannot be used is an error. A line that is read is written and
read again, which has to give the same request, and the `Debug` output of a request must not
show its pairing code.

`bluez_conf` may not panic either. A file that is read is written back byte for byte; after a
setup both settings count, every other key counts as before, a second setup changes nothing, and
taking it back gives the file as it was.

```sh
cd crates/matter-rs
cargo +nightly fuzz run control_lines -- -max_total_time=60
```
