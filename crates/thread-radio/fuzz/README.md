# Fuzzing the settings of the Thread radio

A [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) crate with a workspace of its own. How
the fuzz crates are run, locally and in CI, is described in
[`crates/config/fuzz/README.md`](../../config/fuzz/README.md).

| Target | What it feeds |
|---|---|
| `agent_arguments` | Arbitrary text as the serial device, the interface names and the speed of a `[thread.radio]` table. Settings that are accepted must become exactly five arguments of the border router agent, none of which can be read as an option or as two arguments. |
| `default_route` | Arbitrary bytes as the route tables the kernel prints (`/proc/net/ipv6_route`, `/proc/net/route`). What is found must be a name an interface can have. |

Neither may panic; what cannot be used is an error or nothing.

```sh
cd crates/thread-radio
cargo +nightly fuzz run agent_arguments -- -max_total_time=60
```
