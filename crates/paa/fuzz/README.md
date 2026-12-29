# Fuzzing the readers of the ledger's answers and of attestation roots

A [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) crate with a workspace of its own. How
the fuzz crates are run, locally and in CI, is described in
[`crates/config/fuzz/README.md`](../../config/fuzz/README.md).

| Target | What it feeds |
|---|---|
| `dcl_root_list` | Arbitrary bytes as the ledger's list of approved root certificates. |
| `dcl_certificates` | Arbitrary bytes as the ledger's answer for one certificate entry, with the PEM inside it. |
| `pem_certificates` | Arbitrary bytes as a PEM file of the trust directory. |
| `dcl_software_versions` | Arbitrary bytes as the ledger's list of the software versions of a product. |
| `dcl_software_version` | Arbitrary bytes as the ledger's answer for one software version, with the address of its update file. |

None of them may panic; what cannot be read is an error or is left out.

```sh
cd crates/paa
cargo +nightly fuzz run dcl_root_list -- -max_total_time=60
```
