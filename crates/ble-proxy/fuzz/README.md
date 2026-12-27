# Fuzzing the BLE proxy protocol

This directory is a [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) crate with a workspace
of its own, like the one of the configuration parser; see `crates/config/fuzz/README.md` for how
to run a fuzz crate locally and how CI runs it.

| Target | What it feeds |
|---|---|
| `proxy_frame` | Arbitrary bytes as the frames of a client of the BLE proxy protocol: first to the parsers of text and binary frames, whose results must stay within the bounds the protocol module names, then to a hub as one client's connection while a scan runs and connections are asked for. Nothing may panic, the hub stays within its limits, and nothing of the client is left when its connection is gone. |

```sh
cd crates/ble-proxy
cargo +nightly fuzz run proxy_frame -- -max_total_time=60
```
