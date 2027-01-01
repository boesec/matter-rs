//! Enforces the dependency rules between the workspace crates: lower layers never depend on
//! higher ones, and only the rs-matter engine implementation depends on rs-matter. The rule
//! table below is the one source of truth in code; the same table is printed in
//! `ARCHITECTURE.md`, and a sibling test keeps the two in step.
//!
//! A second kind of rule is about what a build contains: the HTTP stack of the management API
//! is resolved only with the feature `mgmt-api`, which is off by default
//! (`no_http_stack_without_feature`), and the controller role only with the feature
//! `role-controller`, which is off by default too (`controller_role_only_with_its_feature`),
//! and with it alone the HTTP client that fetches the attestation root certificates;
//! the controller contract of the facade comes with that role only
//! (`controller_contract_only_with_the_controller_role`); the web UI is part of a build only
//! with the feature `ui`, and then as one crate that embeds the built browser application
//! (`ui_only_with_its_feature`); the D-Bus client that reaches the Bluetooth service of the
//! system is part of a build only with the feature `ble` (`dbus_only_with_bluetooth`), and
//! the server for radios lent by other machines only with the feature `ble-proxy`, which
//! brings no D-Bus client (`lent_radios_only_with_their_feature`).
//!
//! The checker is pure (packages in, violations out) so that it can be tested with fabricated
//! violations: a test that only ever sees the real, correct workspace would not prove that it
//! fails when it should.

mod common;

use std::collections::BTreeSet;
use std::fmt;
use std::process::Command;

use common::{direct_dependencies, workspace_packages, workspace_root};

/// The only crate that may depend on rs-matter.
const ENGINE_RSMATTER: &str = "matter-rs-engine-rsmatter";

/// Prefix of every workspace crate. A dependency with this prefix is treated as a workspace crate
/// even when it does not exist yet, so a crate that is planned but not created is still ruled.
const WORKSPACE_PREFIX: &str = "matter-rs";

/// Direct dependencies allowed between workspace crates: for every crate, the workspace crates it
/// may name in `[dependencies]`, `[dev-dependencies]` or `[build-dependencies]`. Crates that do
/// not exist yet are listed so that the rule is in place when they come. The engine
/// implementation is reserved for the binary: only the service wires an engine in. The
/// development tasks (`xtask`) build and run the binaries as processes; the only workspace
/// crates they name are the update image, which they build and check, and the facade for the
/// header of a Matter OTA image. The update image itself depends on nothing here: a program
/// that installs updates is built from it alone, and the update helper (`updater`) is that
/// program: it runs as root and names nothing else. The Bluetooth proxy (`ble-proxy`) is named by the management API, which
/// serves its route, and by the binary, which makes it the engine's radio; the UI serves no
/// such route and does not name it. The logic of the web UI (`ui-core`) and its browser application (`ui-app`)
/// are compiled for the browser and depend on nothing of the service; the UI crate and the
/// binary name the logic for their tests only.
const RULES: &[(&str, &[&str])] = &[
    ("matter-rs-engine", &[]),
    ("matter-rs-update-image", &[]),
    ("matter-rs-updater", &["matter-rs-update-image"]),
    (
        "matter-rs-xtask",
        &["matter-rs-update-image", "matter-rs-engine"],
    ),
    (ENGINE_RSMATTER, &["matter-rs-engine"]),
    ("matter-rs-bridge", &["matter-rs-engine"]),
    ("matter-rs-controller", &["matter-rs-engine"]),
    ("matter-rs-paa", &["matter-rs-engine"]),
    ("matter-rs-ble-proxy", &["matter-rs-engine"]),
    ("matter-rs-thread-radio", &["matter-rs-engine"]),
    (
        "matter-rs-adapter-api",
        &[
            "matter-rs-engine",
            "matter-rs-bridge",
            "matter-rs-controller",
        ],
    ),
    (
        "matter-rs-adapter-mqtt",
        &[
            "matter-rs-adapter-api",
            "matter-rs-engine",
            "matter-rs-bridge",
            "matter-rs-controller",
        ],
    ),
    (
        "matter-rs-adapter-process",
        &[
            "matter-rs-adapter-api",
            "matter-rs-engine",
            "matter-rs-bridge",
        ],
    ),
    (
        "matter-rs-config",
        &[
            "matter-rs-adapter-api",
            "matter-rs-adapter-mqtt",
            "matter-rs-adapter-process",
            "matter-rs-engine",
            "matter-rs-bridge",
            "matter-rs-controller",
            "matter-rs-thread-radio",
        ],
    ),
    (
        "matter-rs-mgmt-api",
        &[
            "matter-rs-config",
            "matter-rs-ble-proxy",
            "matter-rs-adapter-api",
            "matter-rs-adapter-mqtt",
            "matter-rs-engine",
            "matter-rs-bridge",
            "matter-rs-controller",
        ],
    ),
    ("matter-rs-ui-core", &[]),
    ("matter-rs-ui-app", &["matter-rs-ui-core"]),
    (
        "matter-rs-ui",
        &[
            "matter-rs-ui-core",
            "matter-rs-mgmt-api",
            "matter-rs-config",
            "matter-rs-adapter-api",
            "matter-rs-adapter-mqtt",
            "matter-rs-engine",
            "matter-rs-bridge",
            "matter-rs-controller",
        ],
    ),
    (
        "matter-rs",
        &[
            "matter-rs-ui",
            "matter-rs-ui-core",
            "matter-rs-mgmt-api",
            "matter-rs-config",
            "matter-rs-adapter-api",
            "matter-rs-adapter-mqtt",
            "matter-rs-adapter-process",
            "matter-rs-engine",
            "matter-rs-engine-rsmatter",
            "matter-rs-bridge",
            "matter-rs-controller",
            "matter-rs-paa",
            "matter-rs-ble-proxy",
            "matter-rs-thread-radio",
            "matter-rs-update-image",
        ],
    ),
];

/// A package as the checker sees it: its name and the names of its direct dependencies.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Package {
    name: String,
    dependencies: Vec<String>,
}

impl Package {
    fn new(name: &str, dependencies: &[&str]) -> Self {
        Self {
            name: name.to_owned(),
            dependencies: dependencies.iter().map(|&dep| dep.to_owned()).collect(),
        }
    }
}

/// A broken rule.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Violation {
    /// A workspace crate has no row in the rule table.
    UnruledCrate { package: String },
    /// A crate depends on a workspace crate outside its allowed set.
    ForbiddenWorkspaceDependency { package: String, dependency: String },
    /// A crate other than the engine implementation depends on rs-matter.
    RsMatterOutsideEngine { package: String, dependency: String },
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnruledCrate { package } => {
                write!(f, "{package} has no row in the dependency rule table")
            }
            Self::ForbiddenWorkspaceDependency {
                package,
                dependency,
            } => write!(f, "{package} must not depend on {dependency}"),
            Self::RsMatterOutsideEngine {
                package,
                dependency,
            } => write!(
                f,
                "{package} depends on {dependency}; only {ENGINE_RSMATTER} may depend on rs-matter"
            ),
        }
    }
}

fn is_workspace_crate(name: &str) -> bool {
    name == WORKSPACE_PREFIX || name.starts_with(&format!("{WORKSPACE_PREFIX}-"))
}

fn is_rs_matter(name: &str) -> bool {
    name == "rs-matter" || name.starts_with("rs-matter-")
}

/// Checks the layering: every package is ruled, and every workspace dependency is allowed.
fn check_layering(packages: &[Package]) -> Vec<Violation> {
    let mut violations = Vec::new();
    for package in packages {
        let Some((_, allowed)) = RULES.iter().find(|(name, _)| *name == package.name) else {
            violations.push(Violation::UnruledCrate {
                package: package.name.clone(),
            });
            continue;
        };
        for dependency in &package.dependencies {
            if is_workspace_crate(dependency) && !allowed.contains(&dependency.as_str()) {
                violations.push(Violation::ForbiddenWorkspaceDependency {
                    package: package.name.clone(),
                    dependency: dependency.clone(),
                });
            }
        }
    }
    violations
}

/// Checks the isolation rule: only the engine implementation names rs-matter or an `rs-matter-*`
/// crate as a direct dependency.
fn check_rs_matter_isolation(packages: &[Package]) -> Vec<Violation> {
    packages
        .iter()
        .filter(|package| package.name != ENGINE_RSMATTER)
        .flat_map(|package| {
            package
                .dependencies
                .iter()
                .filter(|dependency| is_rs_matter(dependency))
                .map(|dependency| Violation::RsMatterOutsideEngine {
                    package: package.name.clone(),
                    dependency: dependency.clone(),
                })
        })
        .collect()
}

fn real_packages() -> Vec<Package> {
    workspace_packages()
        .iter()
        .map(|package| Package {
            name: package.name.clone(),
            dependencies: direct_dependencies(&package.manifest),
        })
        .collect()
}

fn assert_no_violations(violations: &[Violation]) {
    let report: Vec<String> = violations.iter().map(ToString::to_string).collect();
    assert!(
        violations.is_empty(),
        "dependency rules broken:\n{}",
        report.join("\n")
    );
}

#[test]
fn workspace_respects_layering() {
    let packages = real_packages();
    assert_no_violations(&check_layering(&packages));
    // Guard against a vacuous pass: the real workspace does have dependencies between its crates.
    let workspace_edges = packages
        .iter()
        .flat_map(|package| &package.dependencies)
        .filter(|dependency| is_workspace_crate(dependency))
        .count();
    assert!(
        workspace_edges > 0,
        "no workspace dependencies found; is the manifest reader broken?"
    );
}

#[test]
fn only_engine_rsmatter_may_depend_on_rs_matter() {
    assert_no_violations(&check_rs_matter_isolation(&real_packages()));
}

#[test]
fn rule_table_names_every_workspace_crate_exactly_once() {
    let mut ruled: Vec<&str> = RULES.iter().map(|(name, _)| *name).collect();
    ruled.sort_unstable();
    ruled.dedup();
    assert_eq!(ruled.len(), RULES.len(), "a crate appears twice in RULES");
    for (name, allowed) in RULES {
        assert!(
            is_workspace_crate(name),
            "{name} is not a workspace crate name"
        );
        for dependency in *allowed {
            assert!(
                RULES.iter().any(|(ruled, _)| ruled == dependency),
                "{name} may depend on {dependency}, which has no row of its own"
            );
            assert_ne!(name, dependency, "{name} may not depend on itself");
        }
    }
}

#[test]
fn checker_accepts_a_correct_workspace() {
    let packages = vec![
        Package::new("matter-rs-engine", &["thiserror"]),
        Package::new(
            ENGINE_RSMATTER,
            &["matter-rs-engine", "rs-matter", "rs-matter-macros"],
        ),
        Package::new("matter-rs-bridge", &["matter-rs-engine"]),
        Package::new(
            "matter-rs",
            &["matter-rs-engine", ENGINE_RSMATTER, "matter-rs-bridge"],
        ),
    ];
    assert_eq!(check_layering(&packages), vec![]);
    assert_eq!(check_rs_matter_isolation(&packages), vec![]);
}

#[test]
fn checker_rejects_upward_dependency() {
    let packages = vec![
        Package::new("matter-rs-engine", &["matter-rs-bridge"]),
        Package::new("matter-rs-bridge", &["matter-rs-engine"]),
    ];
    assert_eq!(
        check_layering(&packages),
        vec![Violation::ForbiddenWorkspaceDependency {
            package: "matter-rs-engine".to_owned(),
            dependency: "matter-rs-bridge".to_owned(),
        }]
    );
}

#[test]
fn checker_rejects_dependency_on_engine_implementation_outside_binary() {
    let packages = vec![Package::new(
        "matter-rs-bridge",
        &["matter-rs-engine", ENGINE_RSMATTER],
    )];
    assert_eq!(
        check_layering(&packages),
        vec![Violation::ForbiddenWorkspaceDependency {
            package: "matter-rs-bridge".to_owned(),
            dependency: ENGINE_RSMATTER.to_owned(),
        }]
    );
}

#[test]
fn checker_rejects_unruled_crate() {
    let packages = vec![Package::new("matter-rs-common", &[])];
    assert_eq!(
        check_layering(&packages),
        vec![Violation::UnruledCrate {
            package: "matter-rs-common".to_owned(),
        }]
    );
}

#[test]
fn checker_rejects_rs_matter_outside_engine_rsmatter() {
    let packages = vec![
        Package::new("matter-rs-bridge", &["matter-rs-engine", "rs-matter"]),
        Package::new("matter-rs", &["rs-matter-macros"]),
        Package::new(ENGINE_RSMATTER, &["rs-matter"]),
    ];
    assert_eq!(
        check_rs_matter_isolation(&packages),
        vec![
            Violation::RsMatterOutsideEngine {
                package: "matter-rs-bridge".to_owned(),
                dependency: "rs-matter".to_owned(),
            },
            Violation::RsMatterOutsideEngine {
                package: "matter-rs".to_owned(),
                dependency: "rs-matter-macros".to_owned(),
            },
        ]
    );
}

/// The crates of the management API's HTTP stack. None of them may be part of a build without
/// the feature `mgmt-api`.
const HTTP_STACK: [&str; 8] = [
    "matter-rs-mgmt-api",
    "axum",
    "axum-core",
    "hyper",
    "hyper-util",
    "http",
    "http-body",
    "tower",
];

/// The names of the packages a build of the binary with `feature_arguments` links: what cargo
/// resolves for the normal and build dependencies of `matter-rs` on this platform. Development
/// dependencies are left out; they never reach a binary.
fn resolved_packages(feature_arguments: &[&str]) -> BTreeSet<String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .current_dir(workspace_root())
        .args([
            "tree",
            "--locked",
            "--package",
            "matter-rs",
            "--edges",
            "normal,build",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ])
        .args(feature_arguments)
        .output()
        .expect("run cargo tree");
    assert!(
        output.status.success(),
        "cargo tree {feature_arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

/// The features of the engine facade that a build of the binary with `feature_arguments`
/// turns on.
fn facade_features(feature_arguments: &[&str]) -> BTreeSet<String> {
    features_of("matter-rs-engine", feature_arguments)
}

/// The features of the workspace crate `package` that a build of the binary with
/// `feature_arguments` turns on.
fn features_of(package: &str, feature_arguments: &[&str]) -> BTreeSet<String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .current_dir(workspace_root())
        .args([
            "tree",
            "--locked",
            "--package",
            "matter-rs",
            "--edges",
            "normal,build",
            "--prefix",
            "none",
            "--format",
            "{p}|{f}",
        ])
        .args(feature_arguments)
        // The output is parsed: no colour codes, whatever the environment asks for.
        .env("CARGO_TERM_COLOR", "never")
        .output()
        .expect("run cargo tree");
    assert!(
        output.status.success(),
        "cargo tree {feature_arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    let features: Vec<&str> = text
        .lines()
        .filter(|line| {
            line.strip_prefix(package)
                .is_some_and(|rest| rest.starts_with(' '))
        })
        .filter_map(|line| line.split('|').nth(1))
        // A repeated package is marked with a trailing `(*)`, which is no feature.
        .map(|features| features.split_whitespace().next().unwrap_or(""))
        .filter(|features| !features.starts_with('('))
        .collect();
    assert!(
        !features.is_empty(),
        "the build {feature_arguments:?} contains {package}"
    );
    features
        .iter()
        .flat_map(|features| features.split(','))
        .filter(|feature| !feature.is_empty())
        .map(str::to_owned)
        .collect()
}

#[test]
fn no_http_stack_without_feature() {
    let binary = workspace_packages()
        .into_iter()
        .find(|package| package.name == "matter-rs")
        .expect("the binary package");
    let default_features = binary.manifest["features"]["default"]
        .as_array()
        .expect("default features");
    assert!(
        !default_features
            .iter()
            .any(|feature| feature.as_str() == Some("mgmt-api")),
        "`mgmt-api` must not be a default feature"
    );

    for (profile, arguments) in [
        (
            "minimal bridge",
            &["--no-default-features", "--features", "role-bridge"][..],
        ),
        ("default", &[][..]),
    ] {
        let packages = resolved_packages(arguments);
        // Guard against a vacuous pass: the build does contain the crates it is made of.
        for expected in ["matter-rs", "matter-rs-config", "matter-rs-bridge", "tokio"] {
            assert!(
                packages.contains(expected),
                "{profile}: {expected} is missing from the resolved packages; is the reader \
                 broken? {packages:?}"
            );
        }
        let found: Vec<&str> = HTTP_STACK
            .iter()
            .copied()
            .filter(|name| packages.contains(*name))
            .collect();
        assert!(
            found.is_empty(),
            "the {profile} build resolves the HTTP stack of the management API: {found:?}"
        );
    }

    // And the feature does bring it, so the check above can fail.
    let packages = resolved_packages(&["--features", "mgmt-api"]);
    for expected in ["matter-rs-mgmt-api", "axum", "hyper"] {
        assert!(
            packages.contains(expected),
            "`mgmt-api` does not resolve {expected}: {packages:?}"
        );
    }
}

/// The crates of the web UI that must never be linked into the service: the logic and the
/// browser application are compiled to WebAssembly and embedded as a built bundle, and their
/// dependencies with them. `qrcodegen`, which the browser application draws with, is not one
/// of them: the service draws the pairing QR code into a terminal with it.
const BROWSER_SIDE: [&str; 7] = [
    "matter-rs-ui-core",
    "matter-rs-ui-app",
    "leptos",
    "reactive_graph",
    "tachys",
    "web-sys",
    "js-sys",
];

/// The web UI is part of a build only with the feature `ui`, which is off by default. With it
/// the build gains one crate, the one that embeds the bundle, on top of the management API it
/// implies; the browser side is never linked.
#[test]
fn ui_only_with_its_feature() {
    const UI: &str = "matter-rs-ui";
    let binary = workspace_packages()
        .into_iter()
        .find(|package| package.name == "matter-rs")
        .expect("the binary package");
    let features = binary.manifest["features"].as_table().expect("features");
    assert!(
        !features["default"]
            .as_array()
            .expect("default features")
            .iter()
            .any(|feature| feature.as_str() == Some("ui")),
        "`ui` must not be a default feature"
    );
    assert!(
        features["ui"]
            .as_array()
            .expect("the feature `ui`")
            .iter()
            .any(|feature| feature.as_str() == Some("mgmt-api")),
        "`ui` implies `mgmt-api`"
    );

    let minimal = &["--no-default-features", "--features", "role-bridge"][..];
    let with_api = resolved_packages(&["--features", "mgmt-api"]);
    for (profile, packages) in [
        ("minimal bridge", resolved_packages(minimal)),
        ("default", resolved_packages(&[])),
        ("mgmt-api", with_api.clone()),
    ] {
        assert!(
            packages.contains("matter-rs-config"),
            "{profile}: is the reader broken? {packages:?}"
        );
        let found: Vec<&str> = [UI]
            .into_iter()
            .chain(BROWSER_SIDE)
            .filter(|name| packages.contains(*name))
            .collect();
        assert!(
            found.is_empty(),
            "the {profile} build resolves crates of the web UI: {found:?}"
        );
    }

    let with_ui = resolved_packages(&["--features", "ui"]);
    let gained: Vec<&String> = with_ui.difference(&with_api).collect();
    assert_eq!(
        gained,
        [UI],
        "`ui` adds the crate that embeds the bundle to a build with the management API, and \
         nothing else"
    );
    let found: Vec<&str> = BROWSER_SIDE
        .into_iter()
        .filter(|name| with_ui.contains(*name))
        .collect();
    assert!(
        found.is_empty(),
        "the `ui` build links the browser side of the UI: {found:?}"
    );
    // The feature alone is enough: it brings the management API with it.
    assert!(
        with_ui.contains("matter-rs-mgmt-api") && with_ui.contains("axum"),
        "`ui` does not bring the management API"
    );
}

/// The controller role is part of a build only with the feature `role-controller`, which is
/// off by default. With it the build gains the role crate and the crate of the attestation
/// trust roots, which brings the project's only HTTP client; a build without the feature
/// contains neither, so a bridge makes no HTTP request and is not larger for it.
#[test]
fn controller_role_only_with_its_feature() {
    const CONTROLLER: &str = "matter-rs-controller";
    const TRUST_ROOTS: &str = "matter-rs-paa";
    /// The HTTP client of the trust roots and what it is built on.
    const HTTP_CLIENT: [&str; 4] = ["reqwest", "hyper", "hyper-rustls", "hyper-util"];
    let minimal = &["--no-default-features", "--features", "role-bridge"][..];
    for (profile, arguments) in [("minimal bridge", minimal), ("default", &[][..])] {
        let packages = resolved_packages(arguments);
        assert!(
            packages.contains("matter-rs-bridge"),
            "{profile}: the build contains the bridge role"
        );
        assert!(
            !packages.contains(CONTROLLER),
            "{profile}: {CONTROLLER} is linked without the feature `role-controller`"
        );
        let found: Vec<&str> = [TRUST_ROOTS]
            .into_iter()
            .chain(HTTP_CLIENT)
            .filter(|name| packages.contains(*name))
            .collect();
        assert!(
            found.is_empty(),
            "the {profile} build resolves the HTTP client of the attestation trust roots: \
             {found:?}"
        );
    }

    let without = resolved_packages(minimal);
    let with = resolved_packages(&[
        "--no-default-features",
        "--features",
        "role-bridge,role-controller",
    ]);
    let gained: BTreeSet<&str> = with.difference(&without).map(String::as_str).collect();
    for expected in [CONTROLLER, TRUST_ROOTS].into_iter().chain(HTTP_CLIENT) {
        assert!(
            gained.contains(expected),
            "`role-controller` does not bring {expected}: {gained:?}"
        );
    }
    // Of the workspace, the feature adds these two crates and nothing else.
    let workspace: Vec<&str> = gained
        .iter()
        .copied()
        .filter(|name| name.starts_with(WORKSPACE_PREFIX))
        .collect();
    assert_eq!(workspace, [CONTROLLER, TRUST_ROOTS]);
}

/// The controller contract of the facade is compiled only into a build with the controller
/// role. Without the role the facade is built with the features it had before the contract
/// existed, which is what keeps such a build unchanged byte for byte.
#[test]
fn controller_contract_only_with_the_controller_role() {
    const CONTRACT: &str = "controller";
    let minimal = &["--no-default-features", "--features", "role-bridge"][..];
    for (profile, arguments) in [("minimal bridge", minimal), ("default", &[][..])] {
        let features = facade_features(arguments);
        assert_eq!(
            features.iter().map(String::as_str).collect::<Vec<_>>(),
            ["std"],
            "{profile}: the facade is built with `std` and nothing else"
        );
    }

    let with = facade_features(&[
        "--no-default-features",
        "--features",
        "role-bridge,role-controller",
    ]);
    assert!(
        with.contains(CONTRACT),
        "`role-controller` turns the controller contract of the facade on"
    );
}

/// Showing the devices of a controller to the adapters (the contract's `controlled` module,
/// the MQTT adapter's node topics and Home Assistant discovery) is compiled only into a
/// build with the controller role: a bridge has no code of it.
#[test]
fn controlled_devices_only_with_the_controller_role() {
    const FEATURE: &str = "role-controller";
    const CRATES: [&str; 2] = ["matter-rs-adapter-api", "matter-rs-adapter-mqtt"];
    let minimal = &[
        "--no-default-features",
        "--features",
        "role-bridge,adapter-mqtt",
    ][..];
    for (profile, arguments) in [("minimal bridge", minimal), ("default", &[][..])] {
        for package in CRATES {
            let features = features_of(package, arguments);
            assert!(
                features.contains("role-bridge") && !features.contains(FEATURE),
                "{profile}: {package} is built with {features:?}"
            );
        }
    }
    for package in CRATES {
        let with = features_of(
            package,
            &[
                "--no-default-features",
                "--features",
                "role-bridge,adapter-mqtt,role-controller",
            ],
        );
        assert!(
            with.contains(FEATURE),
            "`role-controller` turns `{FEATURE}` of {package} on: {with:?}"
        );
    }
}

/// The MQTT client and broker and the adapter built on them.
const MQTT_STACK: [&str; 3] = ["matter-rs-adapter-mqtt", "rumqttc", "rumqttd"];

/// The process adapter, which lets the configuration name a program for the service to start,
/// is in a build only when it is asked for: not in the default build, not in any build of
/// other features, and with it a bridge needs no MQTT.
#[test]
fn process_adapter_only_with_its_feature() {
    const ADAPTER: &str = "matter-rs-adapter-process";
    for arguments in [
        &[][..],
        &["--no-default-features", "--features", "role-bridge"],
        &[
            "--no-default-features",
            "--features",
            "role-bridge,adapter-mqtt",
        ],
        &["--no-default-features", "--features", "role-controller"],
        &["--features", "role-controller,mgmt-api,ui"],
    ] {
        let packages = resolved_packages(arguments);
        assert!(packages.contains("matter-rs-bridge"), "{arguments:?}");
        assert!(
            !packages.contains(ADAPTER),
            "{arguments:?} resolves the process adapter"
        );
    }
    let with = resolved_packages(&[
        "--no-default-features",
        "--features",
        "role-bridge,adapter-process",
    ]);
    assert!(with.contains(ADAPTER), "{with:?}");
    let mqtt: Vec<&str> = MQTT_STACK
        .iter()
        .copied()
        .filter(|name| with.contains(*name))
        .collect();
    assert!(mqtt.is_empty(), "a bridge with programs resolves {mqtt:?}");
    // The feature alone brings the bridge role with it.
    let alone = resolved_packages(&["--no-default-features", "--features", "adapter-process"]);
    assert!(alone.contains(ADAPTER) && alone.contains("matter-rs-bridge"));
}

/// The crates that talk D-Bus, and those that bring a Bluetooth host through it.
const DBUS_STACK: [&str; 8] = [
    "zbus",
    "zbus_names",
    "zvariant",
    "bluer",
    "btleplug",
    "dbus",
    "dbus-tokio",
    "libdbus-sys",
];

/// The minimal controller, the build of `--no-default-features --features role-controller`,
/// handles devices on the IP network only: it links neither MQTT nor D-Bus.
#[test]
fn minimal_controller_has_no_mqtt_and_no_dbus() {
    let packages = resolved_packages(&["--no-default-features", "--features", "role-controller"]);
    // Guard against a vacuous pass: this is the controller, and the names are the ones cargo
    // lists (the default build has the MQTT stack).
    assert!(packages.contains("matter-rs-controller"), "{packages:?}");
    let default = resolved_packages(&[]);
    for name in ["matter-rs-adapter-mqtt", "rumqttc"] {
        assert!(default.contains(name), "{name} is not what cargo calls it");
    }
    let found: Vec<&str> = MQTT_STACK
        .iter()
        .chain(&DBUS_STACK)
        .copied()
        .filter(|name| packages.contains(*name))
        .collect();
    assert!(
        found.is_empty(),
        "the minimal controller resolves {found:?}"
    );
}

/// Every feature of the binary but the two that bring a Bluetooth radio, the one that sets
/// up the Wi-Fi of the machine (it brings the radio of the machine with it) and the one
/// that brings the Thread radio of the machine.
const ALL_BUT_RADIOS: &str = "role-bridge,role-controller,groups,adapter-mqtt,adapter-process,\
                                 mqtt-tls,z2m-import,journald,log-json,schema,mgmt-api,ui,thread,\
                                 self-update";

/// Bluetooth is optional and means absent when it is not chosen: no build without the feature
/// `ble` or `thread-radio` resolves a D-Bus client, whatever else it has, and none without
/// `ble` has the engine's radio. With the feature the build has both.
#[test]
fn dbus_only_with_bluetooth() {
    const ENGINE: &str = "matter-rs-engine-rsmatter";
    // The list above is every feature but the one: a feature that is added later and brings
    // D-Bus with it must not escape this test.
    let manifest = std::fs::read_to_string(workspace_root().join("crates/matter-rs/Cargo.toml"))
        .expect("read the manifest of the binary");
    let manifest: toml::Table = toml::from_str(&manifest).unwrap_or_else(|error| {
        panic!("the manifest of the binary is no TOML: {}", error.message())
    });
    let mut declared: Vec<&str> = manifest["features"]
        .as_table()
        .expect("a features table")
        .keys()
        .map(String::as_str)
        .filter(|name| !["default", "ble", "host-wifi", "ble-proxy", "thread-radio"].contains(name))
        .collect();
    declared.sort_unstable();
    let mut listed: Vec<&str> = ALL_BUT_RADIOS.split(',').collect();
    listed.sort_unstable();
    assert_eq!(listed, declared, "ALL_BUT_RADIOS names every other feature");

    for arguments in [
        &[][..],
        &["--no-default-features", "--features", "role-bridge"],
        &["--no-default-features", "--features", "role-controller"],
        &["--no-default-features", "--features", ALL_BUT_RADIOS],
    ] {
        let packages = resolved_packages(arguments);
        let found: Vec<&str> = DBUS_STACK
            .iter()
            .copied()
            .filter(|name| packages.contains(*name))
            .collect();
        assert!(found.is_empty(), "{arguments:?} resolves {found:?}");
        let engine = features_of(ENGINE, arguments);
        for feature in [
            "ble",
            "ble-transport",
            "ble-advertise",
            "host-wifi",
            "host-wifi-nm",
        ] {
            assert!(
                !engine.contains(feature),
                "{arguments:?} turns on the engine's `{feature}`: {engine:?}"
            );
        }
    }

    // Guard against a vacuous pass: with the feature the build has what the others lack,
    // under the names cargo lists.
    let arguments = ["--no-default-features", "--features", "ble"];
    let packages = resolved_packages(&arguments);
    assert!(packages.contains("matter-rs-controller"), "{packages:?}");
    if cfg!(target_os = "linux") {
        assert!(
            packages.contains("zbus"),
            "`ble` resolves no zbus: {packages:?}"
        );
    }
    let engine = features_of(ENGINE, &arguments);
    assert!(engine.contains("ble"), "{engine:?}");
    let config = features_of("matter-rs-config", &arguments);
    assert!(config.contains("ble"), "{config:?}");
    // Bluetooth alone sets up no Wi-Fi: nothing of the backend is built, and the
    // configuration refuses the key.
    assert!(!engine.contains("host-wifi-nm"), "{engine:?}");
    assert!(!config.contains("host-wifi"), "{config:?}");

    // The Wi-Fi of the machine comes with its own feature, which brings Bluetooth.
    let arguments = ["--no-default-features", "--features", "host-wifi"];
    let engine = features_of(ENGINE, &arguments);
    for feature in ["ble", "ble-advertise", "host-wifi-nm"] {
        assert!(engine.contains(feature), "{feature}: {engine:?}");
    }
    let config = features_of("matter-rs-config", &arguments);
    assert!(config.contains("host-wifi"), "{config:?}");
}

/// The Thread radio of the machine is optional and means absent when it is not chosen: no
/// build without the feature `thread-radio` resolves the crate that asks the border router
/// agent, the builds with Bluetooth and with Thread networks included. The feature alone
/// brings that crate, the D-Bus client it asks with, Thread networks and the table of the
/// configuration, and no Bluetooth.
#[test]
fn thread_radio_only_with_its_feature() {
    const RADIO: &str = "matter-rs-thread-radio";
    const ENGINE: &str = "matter-rs-engine-rsmatter";
    let all_but_this = format!("{ALL_BUT_RADIOS},ble,host-wifi,ble-proxy");
    for arguments in [
        &[][..],
        &["--no-default-features", "--features", "role-bridge"],
        &["--no-default-features", "--features", "role-controller"],
        &["--no-default-features", "--features", "thread"],
        &["--no-default-features", "--features", &all_but_this],
    ] {
        let packages = resolved_packages(arguments);
        assert!(!packages.contains(RADIO), "{arguments:?} resolves {RADIO}");
        for package in ["matter-rs-config", "matter-rs-mgmt-api"] {
            if packages.contains(package) {
                let features = features_of(package, arguments);
                assert!(
                    !features.contains("thread-radio"),
                    "{arguments:?}: {features:?}"
                );
            }
        }
    }

    let arguments = ["--no-default-features", "--features", "thread-radio"];
    let packages = resolved_packages(&arguments);
    for expected in [RADIO, "matter-rs-controller"] {
        assert!(packages.contains(expected), "{expected}: {packages:?}");
    }
    if cfg!(target_os = "linux") {
        assert!(
            packages.contains("zbus"),
            "`thread-radio` resolves no zbus: {packages:?}"
        );
    }
    // The agent is asked with the D-Bus client the workspace has already, and never through
    // the C library.
    for name in ["dbus", "dbus-tokio", "libdbus-sys", "bluer", "btleplug"] {
        assert!(!packages.contains(name), "`thread-radio` resolves {name}");
    }
    let config = features_of("matter-rs-config", &arguments);
    for feature in ["thread", "thread-radio"] {
        assert!(config.contains(feature), "{feature}: {config:?}");
    }
    let controller = features_of("matter-rs-controller", &arguments);
    assert!(controller.contains("thread"), "{controller:?}");
    let engine = features_of(ENGINE, &arguments);
    for feature in ["ble", "ble-transport"] {
        assert!(
            !engine.contains(feature),
            "`thread-radio` turns on the engine's `{feature}`: {engine:?}"
        );
    }
}

/// What only the server for lent radios brings: our crate for it and the WebSocket
/// implementation of the HTTP stack.
const LENT_RADIO_STACK: [&str; 3] = ["matter-rs-ble-proxy", "tungstenite", "tokio-tungstenite"];

/// Radios lent by other machines are optional and mean absent when not chosen: no build
/// without the feature `ble-proxy` resolves anything of them, the build with the host's own
/// Bluetooth included. The feature alone gives the engine its radio seam without a D-Bus
/// client, so such a controller runs on a machine without Bluetooth and without its libraries.
#[test]
fn lent_radios_only_with_their_feature() {
    const ENGINE: &str = "matter-rs-engine-rsmatter";
    let all_but_these = format!("{ALL_BUT_RADIOS},ble");
    for arguments in [
        &[][..],
        &["--no-default-features", "--features", "role-bridge"],
        &["--no-default-features", "--features", "role-controller"],
        &["--no-default-features", "--features", "ble"],
        &["--no-default-features", "--features", &all_but_these],
    ] {
        let packages = resolved_packages(arguments);
        let found: Vec<&str> = LENT_RADIO_STACK
            .iter()
            .copied()
            .filter(|name| packages.contains(*name))
            .collect();
        assert!(found.is_empty(), "{arguments:?} resolves {found:?}");
        for package in ["matter-rs-config", "matter-rs-mgmt-api"] {
            if packages.contains(package) {
                let features = features_of(package, arguments);
                assert!(
                    !features.contains("ble-proxy"),
                    "{arguments:?}: {features:?}"
                );
            }
        }
    }

    // The feature alone: the controller, the management API that carries the connection,
    // the radio seam of the engine, and no D-Bus.
    let arguments = ["--no-default-features", "--features", "ble-proxy"];
    let packages = resolved_packages(&arguments);
    for name in LENT_RADIO_STACK
        .iter()
        .chain(&["matter-rs-controller", "matter-rs-mgmt-api"])
    {
        assert!(packages.contains(*name), "`ble-proxy` resolves no {name}");
    }
    let found: Vec<&str> = DBUS_STACK
        .iter()
        .copied()
        .filter(|name| packages.contains(*name))
        .collect();
    assert!(found.is_empty(), "`ble-proxy` alone resolves {found:?}");
    let engine = features_of(ENGINE, &arguments);
    assert!(engine.contains("ble-transport"), "{engine:?}");
    assert!(!engine.contains("ble"), "{engine:?}");
    for package in ["matter-rs-config", "matter-rs-mgmt-api"] {
        let features = features_of(package, &arguments);
        assert!(features.contains("ble-proxy"), "{package}: {features:?}");
    }
    let config = features_of("matter-rs-config", &arguments);
    assert!(!config.contains("ble"), "{config:?}");
}

/// Thread networks are optional and mean absent when they are not chosen: no build without
/// the feature `thread` turns the feature on in any crate that has one. And the feature is
/// no Thread stack: it adds no package to a controller build.
#[test]
fn thread_networks_only_with_their_feature() {
    const PARTS: [&str; 3] = [
        "matter-rs-controller",
        "matter-rs-config",
        "matter-rs-mgmt-api",
    ];
    let all_but_thread = ALL_BUT_RADIOS.replace(",thread", "");
    assert!(!all_but_thread.contains("thread"), "{all_but_thread}");
    let all_but_thread = format!("{all_but_thread},ble,ble-proxy");
    for arguments in [
        &[][..],
        &["--no-default-features", "--features", "role-controller"],
        &["--no-default-features", "--features", &all_but_thread],
    ] {
        let packages = resolved_packages(arguments);
        for part in PARTS {
            if packages.contains(part) {
                let features = features_of(part, arguments);
                assert!(
                    !features.contains("thread"),
                    "{arguments:?} turns on `thread` of {part}: {features:?}"
                );
            }
        }
    }

    // Guard against a vacuous pass: with the feature every one of them has it.
    let with = ["--no-default-features", "--features", "thread,mgmt-api"];
    for part in PARTS {
        let features = features_of(part, &with);
        assert!(features.contains("thread"), "{part}: {features:?}");
    }
    // The feature implies the controller and brings nothing else.
    let controller = resolved_packages(&["--no-default-features", "--features", "role-controller"]);
    let thread = resolved_packages(&["--no-default-features", "--features", "thread"]);
    let added: Vec<&String> = thread.difference(&controller).collect();
    assert!(added.is_empty(), "the feature `thread` adds {added:?}");
    assert!(thread.contains("matter-rs-controller"), "{thread:?}");
}

/// `engine-rsmatter` runs its background tasks on `zruntime`, the runtime zbus runs its
/// connections on. With a second version of it in the build they would run on a runtime zbus
/// knows nothing of, and nothing but this says so: both compile side by side.
#[test]
fn the_runtime_of_zbus_is_there_once() {
    let lock = std::fs::read_to_string(workspace_root().join("Cargo.lock"))
        .expect("the lock file is readable");
    let packages = lock
        .lines()
        .filter(|line| *line == "name = \"zruntime\"")
        .count();
    assert_eq!(
        packages, 1,
        "raise `zruntime` in crates/engine-rsmatter to the version zbus depends on"
    );
}
