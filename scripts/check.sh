#!/usr/bin/env bash
# Local quality gate. Runs the same checks as the CI workflow (.github/workflows/ci.yml):
# format check, clippy with warnings as errors, tests, a type check of the fuzz crates, the
# no_std tier on a bare-metal target, the two feature sets of the binary, and cargo-deny. The minimal feature set of the binary is
# also linted and tested here.
#
# Usage: ./scripts/check.sh
# Every step runs even if an earlier one fails; the script exits with 1 if any step failed.

set -uo pipefail

cd "$(dirname "$0")/.."

# Prefer cargo from PATH; fall back to the rustup default location for shells started before
# the toolchain was installed.
if command -v cargo >/dev/null 2>&1; then
    cargo=cargo
elif [ -x "$HOME/.cargo/bin/cargo" ]; then
    cargo="$HOME/.cargo/bin/cargo"
else
    echo "cargo not found: install Rust through rustup (https://rustup.rs)." >&2
    exit 1
fi

failed=()

run() {
    local name=$1
    shift
    echo
    echo "==> cargo $*"
    if ! "$cargo" "$@"; then
        echo "FAILED: $name"
        failed+=("$name")
    fi
}

run fmt fmt --all --check
run clippy clippy --workspace --all-targets --all-features -- -D warnings
# Rustdoc with warnings as errors: a broken intra-doc link or any other doc warning fails the gate.
RUSTDOCFLAGS="-D warnings" run doc doc --workspace --no-deps --all-features
run test test --workspace --all-features
# The fuzz crates are workspaces of their own and need nightly to run, but a type check works on
# the pinned toolchain: an API change that breaks a fuzz target fails here, not only in CI's
# fuzz workflow.
run fuzz-adapter-mqtt check --manifest-path crates/adapter-mqtt/fuzz/Cargo.toml --bins
run fuzz-config check --manifest-path crates/config/fuzz/Cargo.toml --bins
run fuzz-ui-core check --manifest-path crates/ui-core/fuzz/Cargo.toml --bins
run fuzz-paa check --manifest-path crates/paa/fuzz/Cargo.toml --bins
run fuzz-engine-rsmatter check --manifest-path crates/engine-rsmatter/fuzz/Cargo.toml --bins
run fuzz-controller check --manifest-path crates/controller/fuzz/Cargo.toml --bins
run fuzz-matter-rs check --manifest-path crates/matter-rs/fuzz/Cargo.toml --bins
# The no_std tier must build without the standard library; the target comes from
# rust-toolchain.toml and needs no linker for `cargo check`.
run no_std check -p matter-rs-engine -p matter-rs-adapter-api -p matter-rs-bridge \
    -p matter-rs-controller --no-default-features --target thumbv7em-none-eabihf
# The controlled-device part of the adapter contract is a separate feature; it must build without std too.
run no_std-controller check -p matter-rs-adapter-api --no-default-features \
    --features role-controller --target thumbv7em-none-eabihf
# A minimal build of the binary selects only its own features; the default build is the one
# that ships. The minimal build is linted and its own tests run: the configuration, the binary's
# unit tests, the command line and the optional parts it leaves out (JSON logging, schema
# export), which must be refused clearly. Tests that need an optional feature are gated on it.
run role-bridge-clippy clippy -p matter-rs -p matter-rs-config --no-default-features \
    --features role-bridge --all-targets -- -D warnings
run role-bridge-test test -p matter-rs -p matter-rs-config --no-default-features \
    --features role-bridge
# The workspace test run builds the engine with its controller, because it turns every
# feature on. A bridge build has none: fewer sessions, a smaller timer queue and no
# controller code. The engine's tests run in that build here.
run engine-bridge-test test -p matter-rs-engine-rsmatter
run default-build check -p matter-rs
# The controller is a feature of the binary that the default build leaves out. It is linted on
# its own, and the scenarios of the service run a second time in controller mode: that mode is
# the bridge and more, so each of them has to pass in it unchanged.
run role-controller-clippy clippy -p matter-rs --no-default-features --features role-controller \
    --all-targets -- -D warnings
MATTER_RS_TEST_MODE=controller run controller-mode-test test -p matter-rs --all-features \
    --test service
run deny deny check
# The committed bundle of the web UI must be what the sources of the browser application
# build. Rebuilding it needs the `wasm-bindgen` command, which nothing else here needs: without
# it the step is skipped and CI (job `ui-bundle`) is the check.
if command -v wasm-bindgen >/dev/null 2>&1; then
    run ui-bundle xtask ui --check
else
    echo
    echo "==> cargo xtask ui --check: skipped, the wasm-bindgen command is not installed (CI checks the bundle)"
fi

echo
if [ ${#failed[@]} -gt 0 ]; then
    echo "Quality gate failed: ${failed[*]}"
    exit 1
fi
echo "Quality gate passed."
