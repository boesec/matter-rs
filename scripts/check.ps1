# Local quality gate. Runs the same checks as the CI workflow (.github/workflows/ci.yml):
# format check, clippy with warnings as errors, tests, a type check of the fuzz crates, the
# no_std tier on a bare-metal target, the two feature sets of the binary, single crates without
# the binary's features, and cargo-deny. The minimal feature set of the binary is also linted and
# tested here.
#
# Usage: ./scripts/check.ps1
# Every step runs even if an earlier one fails; the script exits with 1 if any step failed.
# Works with Windows PowerShell 5.1 and PowerShell 7.
#
# One difference from check.sh: the tests always run on the network of the host. On Linux
# check.sh gives every test binary a network of its own, through network namespaces, which
# Windows does not have. On a LAN with much DNS-SD traffic the tests of the engine may
# therefore run into their time limits here.

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

# Prefer cargo from PATH; fall back to the rustup default location for shells started before
# the toolchain was installed.
$cargo = Get-Command cargo -ErrorAction SilentlyContinue
if ($null -ne $cargo) {
    $cargo = $cargo.Source
} else {
    $cargo = Join-Path $HOME '.cargo/bin/cargo.exe'
    if (-not (Test-Path $cargo)) {
        Write-Host 'cargo not found: install Rust through rustup (https://rustup.rs).'
        exit 1
    }
}

$steps = @(
    @{ Name = 'fmt';           Args = @('fmt', '--all', '--check') },
    @{ Name = 'clippy';        Args = @('clippy', '--workspace', '--all-targets', '--all-features', '--', '-D', 'warnings') },
    # Rustdoc with warnings as errors: a broken intra-doc link or any other doc warning fails the gate.
    @{ Name = 'doc';           Args = @('doc', '--workspace', '--no-deps', '--all-features'); RustdocFlags = '-D warnings' },
    @{ Name = 'test';          Args = @('test', '--workspace', '--all-features') },
    # The fuzz crates are workspaces of their own and need nightly to run, but a type check works
    # on the pinned toolchain: an API change that breaks a fuzz target fails here, not only in
    # CI's fuzz workflow.
    @{ Name = 'fuzz-adapter-mqtt'; Args = @('check', '--manifest-path', 'crates/adapter-mqtt/fuzz/Cargo.toml', '--bins') },
    @{ Name = 'fuzz-adapter-process'; Args = @('check', '--manifest-path', 'crates/adapter-process/fuzz/Cargo.toml', '--bins') },
    @{ Name = 'fuzz-config';       Args = @('check', '--manifest-path', 'crates/config/fuzz/Cargo.toml', '--bins') },
    @{ Name = 'fuzz-ui-core';      Args = @('check', '--manifest-path', 'crates/ui-core/fuzz/Cargo.toml', '--bins') },
    @{ Name = 'fuzz-paa';          Args = @('check', '--manifest-path', 'crates/paa/fuzz/Cargo.toml', '--bins') },
    @{ Name = 'fuzz-engine-rsmatter'; Args = @('check', '--manifest-path', 'crates/engine-rsmatter/fuzz/Cargo.toml', '--bins') },
    @{ Name = 'fuzz-controller';   Args = @('check', '--manifest-path', 'crates/controller/fuzz/Cargo.toml', '--bins') },
    @{ Name = 'fuzz-matter-rs';    Args = @('check', '--config', "build.warnings='deny'", '--manifest-path', 'crates/matter-rs/fuzz/Cargo.toml', '--bins') },
    @{ Name = 'fuzz-ble-proxy';    Args = @('check', '--manifest-path', 'crates/ble-proxy/fuzz/Cargo.toml', '--bins') },
    @{ Name = 'fuzz-thread-radio'; Args = @('check', '--manifest-path', 'crates/thread-radio/fuzz/Cargo.toml', '--bins') },
    @{ Name = 'fuzz-update-image'; Args = @('check', '--manifest-path', 'crates/update-image/fuzz/Cargo.toml', '--bins') },
    @{ Name = 'fuzz-updater';      Args = @('check', '--manifest-path', 'crates/updater/fuzz/Cargo.toml', '--bins') },
    # The no_std tier must build without the standard library; the target comes from
    # rust-toolchain.toml and needs no linker for `cargo check`. Warnings fail these two steps
    # through cargo's `build.warnings`, which unlike RUSTFLAGS rebuilds nothing when it changes.
    # The single quotes keep Windows PowerShell 5.1 from mangling the argument.
    @{ Name = 'no_std';        Args = @('check', '--config', "build.warnings='deny'", '-p', 'matter-rs-engine', '-p', 'matter-rs-adapter-api', '-p', 'matter-rs-bridge', '-p', 'matter-rs-controller', '--no-default-features', '--target', 'thumbv7em-none-eabihf') },
    # The controlled-device part of the adapter contract is a separate feature; it must build without std too.
    @{ Name = 'no_std-controller'; Args = @('check', '--config', "build.warnings='deny'", '-p', 'matter-rs-adapter-api', '--no-default-features', '--features', 'role-controller', '--target', 'thumbv7em-none-eabihf') },
    # A minimal build of the binary selects only its own features; the default build is the
    # one that ships. The minimal build is linted and its own tests run: the configuration, the
    # binary's unit tests, the command line and the optional parts it leaves out (JSON logging,
    # schema export), which must be refused clearly. Tests that need an optional feature are gated on it.
    @{ Name = 'role-bridge-clippy'; Args = @('clippy', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'role-bridge', '--all-targets', '--', '-D', 'warnings') },
    @{ Name = 'role-bridge-test';   Args = @('test', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'role-bridge') },
    # The bridge with programs, the bridge whose devices come from the process adapter and not
    # from MQTT, is a build of its own: it is linted here, tests included. Its tests run with
    # every feature in the workspace test run above.
    @{ Name = 'bridge-with-programs-clippy'; Args = @('clippy', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'role-bridge,adapter-process', '--all-targets', '--', '-D', 'warnings') },
    # The workspace test run builds the engine with its controller, because it turns every
    # feature on. A bridge build has none: fewer sessions, a smaller timer queue and no
    # controller code. The engine's tests run in that build here.
    @{ Name = 'engine-bridge-test'; Args = @('test', '--config', "build.warnings='deny'", '-p', 'matter-rs-engine-rsmatter') },
    @{ Name = 'default-build'; Args = @('check', '-p', 'matter-rs') },
    # The controller is a feature of the binary that the default build leaves out. The scenarios
    # of the service run a second time in controller mode: that mode is the bridge and more, so
    # each of them has to pass in it unchanged.
    @{ Name = 'controller-mode-test'; Args = @('test', '-p', 'matter-rs', '--all-features', '--test', 'service'); TestMode = 'controller' },
    # The minimal controller, the controller without any adapter or other optional part, is a
    # build of its own: its tests run in it, the service scenarios in controller mode.
    @{ Name = 'minimal-controller-clippy'; Args = @('clippy', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'role-controller', '--all-targets', '--', '-D', 'warnings') },
    @{ Name = 'minimal-controller-test';   Args = @('test', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'role-controller'); TestMode = 'controller' },
    # The controller with Bluetooth and nothing else optional is a build of its own: it is
    # linted here, tests included. Its tests run with every feature in the workspace test run.
    @{ Name = 'controller-bluetooth-clippy'; Args = @('clippy', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'role-controller,ble', '--all-targets', '--', '-D', 'warnings') },
    # The node that sets up the Wi-Fi of its machine, with nothing else optional but what the
    # feature brings (Bluetooth and the controller), is a build of its own: it is linted, and
    # its tests run in it.
    @{ Name = 'host-wifi-clippy'; Args = @('clippy', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'host-wifi', '--all-targets', '--', '-D', 'warnings') },
    @{ Name = 'host-wifi-test';   Args = @('test', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'host-wifi'); TestMode = 'controller' },
    # The controller that is lent a radio by another machine and has none of its own is a
    # build without the Bluetooth of the system: it is linted, and its tests run in it, because
    # some of them are about what that build lacks.
    @{ Name = 'controller-lent-radio-clippy'; Args = @('clippy', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'role-controller,ble-proxy', '--all-targets', '--', '-D', 'warnings') },
    @{ Name = 'controller-lent-radio-test';   Args = @('test', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'role-controller,ble-proxy'); TestMode = 'controller' },
    # The controller with Thread networks and nothing else optional is a build of its own: it
    # is linted, and its tests run in it. The builds before this one are the ones without
    # Thread networks. The controller crate with its Thread networks must build without the
    # standard library like the rest of it.
    @{ Name = 'controller-thread-clippy'; Args = @('clippy', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'role-controller,thread', '--all-targets', '--', '-D', 'warnings') },
    @{ Name = 'controller-thread-test';   Args = @('test', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'role-controller,thread'); TestMode = 'controller' },
    @{ Name = 'no_std-thread'; Args = @('check', '--config', "build.warnings='deny'", '-p', 'matter-rs-controller', '--no-default-features', '--features', 'thread', '--target', 'thumbv7em-none-eabihf') },
    # The controller with a Thread radio of the machine and nothing else optional: the build
    # before this one is the one without the radio.
    @{ Name = 'controller-thread-radio-clippy'; Args = @('clippy', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'role-controller,thread-radio', '--all-targets', '--', '-D', 'warnings') },
    @{ Name = 'controller-thread-radio-test';   Args = @('test', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'role-controller,thread-radio'); TestMode = 'controller' },
    # The bridge that takes updates of itself and nothing else optional: the updates of the
    # service without a controller beside them, whose turn they would share, and without the
    # management API, which is one of the two ways to them.
    @{ Name = 'self-update-clippy'; Args = @('clippy', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'role-bridge,self-update', '--all-targets', '--', '-D', 'warnings') },
    @{ Name = 'self-update-test';   Args = @('test', '-p', 'matter-rs', '-p', 'matter-rs-config', '--no-default-features', '--features', 'role-bridge,self-update') },
    # Somebody who takes a single crate builds it without the features the binary turns on. The
    # configuration with the MQTT adapter and no role, the MQTT adapter with its configuration
    # types only and the adapter contract with its default features are linted, tests included.
    # The adapter contract without std has its test binaries linked, which needs an
    # implementation of the critical section. Nothing runs here: the tests run in the workspace
    # test run above. One command per crate, because in a shared one the features of one crate's
    # dependencies would reach the others.
    @{ Name = 'single-crate-engine'; Args = @('clippy', '-p', 'matter-rs-engine', '--no-default-features', '--all-targets', '--', '-D', 'warnings') },
    @{ Name = 'single-crate-config'; Args = @('clippy', '-p', 'matter-rs-config', '--no-default-features', '--features', 'adapter-mqtt', '--all-targets', '--', '-D', 'warnings') },
    @{ Name = 'single-crate-adapter-mqtt'; Args = @('clippy', '-p', 'matter-rs-adapter-mqtt', '--no-default-features', '--all-targets', '--', '-D', 'warnings') },
    @{ Name = 'single-crate-adapter-api'; Args = @('clippy', '-p', 'matter-rs-adapter-api', '--all-targets', '--', '-D', 'warnings') },
    @{ Name = 'single-crate-adapter-api-no-std'; Args = @('build', '--config', "build.warnings='deny'", '-p', 'matter-rs-adapter-api', '--no-default-features', '--tests') },
    @{ Name = 'deny';          Args = @('deny', 'check') }
)

# The committed bundle of the web UI must be what the sources of the browser application
# build. Rebuilding it needs the `wasm-bindgen` command, which nothing else here needs: without
# it the step is skipped and CI (job `ui-bundle`) is the check. The comparison is byte for
# byte and the reference build is the one on Linux, so the step runs there only.
$skippedUiBundle = $null
if ($env:OS -eq 'Windows_NT') {
    $skippedUiBundle = 'the bundle is compared on Linux'
} elseif ($null -eq (Get-Command wasm-bindgen -ErrorAction SilentlyContinue)) {
    $skippedUiBundle = 'the wasm-bindgen command is not installed'
} else {
    $steps += @{ Name = 'ui-bundle'; Args = @('xtask', 'ui', '--check') }
}

$failed = @()
foreach ($step in $steps) {
    Write-Host ''
    Write-Host "==> cargo $($step.Args -join ' ')"
    # RUSTDOCFLAGS applies to the doc step only and is removed again afterwards.
    if ($step.ContainsKey('RustdocFlags')) { $env:RUSTDOCFLAGS = $step.RustdocFlags }
    # MATTER_RS_TEST_MODE likewise applies to the one step that names it.
    if ($step.ContainsKey('TestMode')) { $env:MATTER_RS_TEST_MODE = $step.TestMode }
    & $cargo @($step.Args)
    $exitCode = $LASTEXITCODE
    if ($step.ContainsKey('TestMode')) { Remove-Item Env:MATTER_RS_TEST_MODE -ErrorAction SilentlyContinue }
    if ($step.ContainsKey('RustdocFlags')) { Remove-Item Env:RUSTDOCFLAGS -ErrorAction SilentlyContinue }
    if ($exitCode -ne 0) {
        Write-Host "FAILED: $($step.Name) (exit code $exitCode)"
        $failed += $step.Name
    }
}

if ($null -ne $skippedUiBundle) {
    Write-Host ''
    Write-Host "==> cargo xtask ui --check: skipped, $skippedUiBundle (CI checks the bundle)"
}

Write-Host ''
if ($failed.Count -gt 0) {
    Write-Host "Quality gate failed: $($failed -join ', ')"
    exit 1
}
Write-Host 'Quality gate passed.'
exit 0
