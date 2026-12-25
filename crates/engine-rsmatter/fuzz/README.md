# Fuzzing the device attestation check

A [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) crate with a workspace of its own. How
the fuzz crates are run, locally and in CI, is described in
[`crates/config/fuzz/README.md`](../../config/fuzz/README.md).

| Target | What it feeds |
|---|---|
| `attestation_response` | Arbitrary bytes as the answers of a device that is being commissioned: the device attestation certificate, the intermediate certificate, the attestation elements with the Certification Declaration, and the signature. The check must name findings and never panic. |

```sh
cd crates/engine-rsmatter
cargo +nightly fuzz run attestation_response -- -max_total_time=60
```
