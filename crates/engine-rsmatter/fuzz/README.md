# Fuzzing what the engine reads from devices and from its state

A [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) crate with a workspace of its own. How
the fuzz crates are run, locally and in CI, is described in
[`crates/config/fuzz/README.md`](../../config/fuzz/README.md).

| Target | What it feeds |
|---|---|
| `attestation_response` | Arbitrary bytes as the answers of a device that is being commissioned: the device attestation certificate, the intermediate certificate, the attestation elements with the Certification Declaration, and the signature. The check must name findings and never panic. |
| `fabrics_list` | Arbitrary bytes as the list of fabrics a device answers with when the controller asks which administrators it has. The reader must return usable entries or none and never panic. |
| `image_header` | Arbitrary bytes as the start of a firmware image file, with what a device says it is and runs. The facade's reader of the header must name a fault or return a header, which stands the checks against the device and reads the same once written out again, and never panic. |
| `session_start` | Arbitrary bytes as a message that opens an exchange with the node: protocol, opcode and payload. The reader must tell a session start from other messages, find the destination of a CASE start or leave it to the engine, and never panic. |
| `stored_subscriptions` | Arbitrary bytes as the records a node keeps of its subscriptions in its state. The node must start with every input, skip what it cannot read, and never panic. |

```sh
cd crates/engine-rsmatter
cargo +nightly fuzz run attestation_response -- -max_total_time=60
```
