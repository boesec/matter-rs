#!/usr/bin/env bash
# Local quality gate. Runs the same checks as the CI workflow (.github/workflows/ci.yml):
# format check, clippy with warnings as errors, tests, a type check of the fuzz crates, the
# no_std tier on a bare-metal target, the two feature sets of the binary, single crates without
# the binary's features, and cargo-deny. The minimal feature set of the binary is also linted and
# tested here.
#
# Usage: ./scripts/check.sh [--host-network]
#
# On Linux every test binary runs in a network of its own (scripts/own-network.sh), so that the
# traffic of the LAN and of other test runs does not reach the nodes the tests start. Where the
# system does not allow that, and with --host-network, they run on the network of the host. The
# script says which of the two it does.
#
# Every step runs even if an earlier one fails; the script exits with 1 if any step failed.

set -uo pipefail

cd "$(dirname "$0")/.."

host_network=false
for argument in "$@"; do
    case "$argument" in
    --host-network) host_network=true ;;
    *)
        echo "usage: ./scripts/check.sh [--host-network]" >&2
        exit 2
        ;;
    esac
done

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

# Cargo hands every test binary to the runner that this variable names. It is set for the test
# steps only: the other steps may need the network of the host, to fetch crates for example.
runner=()
if $host_network; then
    test_network="the network of the host (--host-network)"
elif ! ./scripts/own-network.sh --probe 2>/dev/null; then
    test_network="the network of the host (this system allows no network of their own)"
else
    host=$("$cargo" -vV | sed -n 's/^host: //p')
    variable="CARGO_TARGET_$(echo "$host" | tr 'a-z.-' 'A-Z__')_RUNNER"
    if [ -n "${!variable:-}" ]; then
        test_network="whatever the runner in $variable gives them"
    else
        test_network="a network of its own for each test binary"
        runner=("$variable=$PWD/scripts/own-network.sh")
    fi
fi
echo "The tests run on: $test_network"

failed=()

# Runs cargo's tests, on the network chosen above.
run_tests() {
    local name=$1
    shift
    echo
    echo "==> cargo $*"
    if ! env ${runner[@]+"${runner[@]}"} "$cargo" "$@"; then
        echo "FAILED: $name"
        failed+=("$name")
    fi
}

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
run_tests test test --workspace --all-features
# The fuzz crates are workspaces of their own and need nightly to run, but a type check works on
# the pinned toolchain: an API change that breaks a fuzz target fails here, not only in CI's
# fuzz workflow.
run fuzz-adapter-mqtt check --manifest-path crates/adapter-mqtt/fuzz/Cargo.toml --bins
run fuzz-adapter-process check --manifest-path crates/adapter-process/fuzz/Cargo.toml --bins
run fuzz-config check --manifest-path crates/config/fuzz/Cargo.toml --bins
run fuzz-ui-core check --manifest-path crates/ui-core/fuzz/Cargo.toml --bins
run fuzz-paa check --manifest-path crates/paa/fuzz/Cargo.toml --bins
run fuzz-engine-rsmatter check --manifest-path crates/engine-rsmatter/fuzz/Cargo.toml --bins
run fuzz-controller check --manifest-path crates/controller/fuzz/Cargo.toml --bins
# This one includes source files of the binary, so a feature that a file names and the fuzz
# crate does not declare shows up as a warning.
run fuzz-matter-rs check --config "build.warnings='deny'" \
    --manifest-path crates/matter-rs/fuzz/Cargo.toml --bins
run fuzz-ble-proxy check --manifest-path crates/ble-proxy/fuzz/Cargo.toml --bins
run fuzz-thread-radio check --manifest-path crates/thread-radio/fuzz/Cargo.toml --bins
run fuzz-update-image check --manifest-path crates/update-image/fuzz/Cargo.toml --bins
run fuzz-updater check --manifest-path crates/updater/fuzz/Cargo.toml --bins
# The no_std tier must build without the standard library; the target comes from
# rust-toolchain.toml and needs no linker for `cargo check`. Warnings fail these two steps
# through cargo's `build.warnings`, which unlike RUSTFLAGS rebuilds nothing when it changes.
run no_std check --config "build.warnings='deny'" -p matter-rs-engine -p matter-rs-adapter-api \
    -p matter-rs-bridge -p matter-rs-controller --no-default-features --target thumbv7em-none-eabihf
# The controlled-device part of the adapter contract is a separate feature; it must build without std too.
run no_std-controller check --config "build.warnings='deny'" -p matter-rs-adapter-api --no-default-features \
    --features role-controller --target thumbv7em-none-eabihf
# A minimal build of the binary selects only its own features; the default build is the one
# that ships. The minimal build is linted and its own tests run: the configuration, the binary's
# unit tests, the command line and the optional parts it leaves out (JSON logging, schema
# export), which must be refused clearly. Tests that need an optional feature are gated on it.
run role-bridge-clippy clippy -p matter-rs -p matter-rs-config --no-default-features \
    --features role-bridge --all-targets -- -D warnings
run_tests role-bridge-test test -p matter-rs -p matter-rs-config --no-default-features \
    --features role-bridge
# The bridge with programs, the bridge whose devices come from the process adapter and not
# from MQTT, is a build of its own: it is linted here, tests included. Its tests run with
# every feature in the workspace test run above.
run bridge-with-programs-clippy clippy -p matter-rs -p matter-rs-config --no-default-features \
    --features role-bridge,adapter-process --all-targets -- -D warnings
# The workspace test run builds the engine with its controller, because it turns every
# feature on. A bridge build has none: fewer sessions, a smaller timer queue and no
# controller code. The engine's tests run in that build here.
# Warnings fail it: code that only the controller uses must not be dead in this build.
run_tests engine-bridge-test test --config "build.warnings='deny'" -p matter-rs-engine-rsmatter
run default-build check -p matter-rs
# The controller is a feature of the binary that the default build leaves out. The scenarios of
# the service run a second time in controller mode: that mode is the bridge and more, so each of
# them has to pass in it unchanged.
MATTER_RS_TEST_MODE=controller run_tests controller-mode-test test -p matter-rs --all-features \
    --test service
# The minimal controller, the controller without any adapter or other optional part, is a build
# of its own: its tests run in it, the service scenarios in controller mode.
run minimal-controller-clippy clippy -p matter-rs -p matter-rs-config --no-default-features \
    --features role-controller --all-targets -- -D warnings
MATTER_RS_TEST_MODE=controller run_tests minimal-controller-test test -p matter-rs \
    -p matter-rs-config --no-default-features --features role-controller
# The controller with Bluetooth and nothing else optional is a build of its own: it is linted
# here, tests included. Its tests run with every feature in the workspace test run above; the
# builds before this one are the ones without Bluetooth.
run controller-bluetooth-clippy clippy -p matter-rs -p matter-rs-config --no-default-features \
    --features role-controller,ble --all-targets -- -D warnings
# The node that sets up the Wi-Fi of its machine, with nothing else optional but what the
# feature brings (Bluetooth and the controller), is a build of its own: it is linted, and its
# tests run in it. The build before this one is the one with Bluetooth that leaves the network
# of the machine alone, and it refuses the key.
run host-wifi-clippy clippy -p matter-rs -p matter-rs-config --no-default-features \
    --features host-wifi --all-targets -- -D warnings
MATTER_RS_TEST_MODE=controller run_tests host-wifi-test test -p matter-rs \
    -p matter-rs-config --no-default-features --features host-wifi
# The controller that is lent a radio by another machine and has none of its own is a build
# without the Bluetooth of the system: it is linted, and its tests run in it, because some of
# them are about what that build lacks.
run controller-lent-radio-clippy clippy -p matter-rs -p matter-rs-config --no-default-features \
    --features role-controller,ble-proxy --all-targets -- -D warnings
MATTER_RS_TEST_MODE=controller run_tests controller-lent-radio-test test -p matter-rs \
    -p matter-rs-config --no-default-features --features role-controller,ble-proxy
# The controller with Thread networks and nothing else optional is a build of its own: it is
# linted, and its tests run in it. The builds before this one are the ones without Thread
# networks, and some of their tests are about what they lack. The controller crate with its
# Thread networks must build without the standard library like the rest of it.
run controller-thread-clippy clippy -p matter-rs -p matter-rs-config --no-default-features \
    --features role-controller,thread --all-targets -- -D warnings
MATTER_RS_TEST_MODE=controller run_tests controller-thread-test test -p matter-rs \
    -p matter-rs-config --no-default-features --features role-controller,thread
run no_std-thread check --config "build.warnings='deny'" -p matter-rs-controller \
    --no-default-features --features thread --target thumbv7em-none-eabihf
# The controller with a Thread radio of the machine and nothing else optional: the build before
# this one is the one without the radio, and some of its tests are about what it lacks.
run controller-thread-radio-clippy clippy -p matter-rs -p matter-rs-config \
    --no-default-features --features role-controller,thread-radio --all-targets -- -D warnings
MATTER_RS_TEST_MODE=controller run_tests controller-thread-radio-test test -p matter-rs \
    -p matter-rs-config --no-default-features --features role-controller,thread-radio
# The bridge that takes updates of itself and nothing else optional: the updates of the service
# without a controller beside them, whose turn they would share, and without the management
# API, which is one of the two ways to them.
run self-update-clippy clippy -p matter-rs -p matter-rs-config --no-default-features \
    --features role-bridge,self-update --all-targets -- -D warnings
run_tests self-update-test test -p matter-rs -p matter-rs-config --no-default-features \
    --features role-bridge,self-update
# Somebody who takes a single crate builds it without the features the binary turns on. The
# configuration with the MQTT adapter and no role, the MQTT adapter with its configuration types
# only and the adapter contract with its default features are linted, tests included. The
# adapter contract without std has its test binaries linked, which needs an implementation of
# the critical section. Nothing runs here: the tests run in the workspace test run above. One
# command per crate, because in a shared one the features of one crate's dependencies would
# reach the others.
run single-crate-engine clippy -p matter-rs-engine --no-default-features --all-targets \
    -- -D warnings
run single-crate-config clippy -p matter-rs-config --no-default-features --features adapter-mqtt \
    --all-targets -- -D warnings
run single-crate-adapter-mqtt clippy -p matter-rs-adapter-mqtt --no-default-features \
    --all-targets -- -D warnings
run single-crate-adapter-api clippy -p matter-rs-adapter-api --all-targets -- -D warnings
run single-crate-adapter-api-no-std build --config "build.warnings='deny'" \
    -p matter-rs-adapter-api --no-default-features --tests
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
