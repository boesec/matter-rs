# Fuzzing the service binary

A [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) crate with a workspace of its own. How
the fuzz crates are run, locally and in CI, is described in
[`crates/config/fuzz/README.md`](../../config/fuzz/README.md).

| Target | What it feeds |
|---|---|
| `control_lines` | Arbitrary bytes as a line of the control socket: as a request to the service and as an answer to the command line. |
| `bluez_conf` | Arbitrary bytes as `main.conf`, the configuration file of BlueZ that `matter-rs bluetooth` changes. |
| `self_update_files` | Arbitrary bytes as what the service reads for an update of itself: the status file of the update helper, the record of an update that was handed over, a downloaded image, and the request and result files of `matter-rs self-update`. |

The binary is no library, so each target includes the file with its parser as it is,
`src/control/protocol.rs`, `src/bluetooth_setup/conf.rs` and four files of `src/self_update/`;
these files depend on nothing else of the service.

`self_update_files` may not panic. A record that is read is written and read again as the same
one and never shows its token, a status never shows its nonce, every text of it is cut, and no
input passes the check of an image, which needs a signature of a key that is trusted. A request
or a result of the command line that is read is written and read again as the same one, and no
request is served outside its time.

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
