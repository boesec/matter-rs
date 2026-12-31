# Fuzzing the reader and verifier of update images

A [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) crate with a workspace of its own. How
the fuzz crates are run, locally and in CI, is described in
[`crates/config/fuzz/README.md`](../../config/fuzz/README.md).

| Target | What it feeds |
|---|---|
| `update_image` | Arbitrary bytes as an image file, as a payload, as a manifest, as the tail of a payload whose manifest is validly signed, and as a signature under a valid manifest. |

It may not panic. It may not accept anything under a key nobody has the private part of, and
under a key whose private part the target knows it may accept only the image the target signed
itself, byte for byte.

```sh
cd crates/update-image
cargo +nightly fuzz run update_image -- -max_total_time=60
```
