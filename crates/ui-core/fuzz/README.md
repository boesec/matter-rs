# Fuzzing the web UI

This directory is a [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) crate. It has a
workspace of its own and is excluded from the main one, because it needs a nightly toolchain and
libFuzzer (Linux or macOS; on Windows use WSL).

The forms read two things they do not control: the schema the management API serves and the
configuration file as it is on disk, which anyone may have edited by hand. The controller page reads answers that carry what devices
reported.

| Target | What it feeds |
|---|---|
| `controller_answers` | A byte that picks the status code, and arbitrary bytes as the answer of the controller's routes. Reading it, following a commissioning with it and putting it into words must never panic. |
| `form_edit` | Three parts separated by NUL bytes: a file, a path into it and a typed value; the first byte picks the kind of edit. The forms are built for the file from the published configuration schema and the value is applied at the path. Neither may panic, and an edit that is accepted must leave a file that is still TOML. |
| `form_schema` | Arbitrary bytes as the JSON of the schema endpoint. Reading the schemas and building the forms of an empty file from them must never panic. |

## Run it locally

```sh
cargo install --locked cargo-fuzz        # once
rustup toolchain install nightly         # once
cd crates/ui-core
cargo +nightly fuzz run form_edit                            # until stopped
cargo +nightly fuzz run form_edit -- -max_total_time=60      # one minute
```

Corpus (`fuzz/corpus/`) and findings (`fuzz/artifacts/`) are git-ignored. A crash input may
contain anything; never commit it. Turn the finding into a regular test instead.
