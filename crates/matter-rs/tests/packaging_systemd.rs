//! Pins the systemd packaging: the shipped unit leaves the configuration directory read-only,
//! and the example drop-in, which switches saving the configuration on, opens exactly that
//! directory and changes nothing else.

mod common;

use common::{read, workspace_root};

/// The directives of a unit file or drop-in as `(section, key, value)`, without comments.
fn directives(file: &str) -> Vec<(String, String, String)> {
    let text = read(&workspace_root().join("packaging/systemd").join(file));
    let mut section = String::new();
    let mut directives = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            name.clone_into(&mut section);
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .unwrap_or_else(|| panic!("{file}: not a directive: {line}"));
        directives.push((
            section.clone(),
            key.trim().to_owned(),
            value.trim().to_owned(),
        ));
    }
    directives
}

/// The directory of the configuration file the unit starts the service with.
fn configuration_directory() -> String {
    let unit = directives("matter-rs.service");
    let (_, _, command) = unit
        .iter()
        .find(|(_, key, _)| key == "ExecStart")
        .expect("the unit has an ExecStart");
    let mut words = command.split_whitespace();
    words
        .find(|word| *word == "--config")
        .expect("ExecStart names --config");
    let file = words.next().expect("--config has a value");
    let (directory, _) = file.rsplit_once('/').expect("the path is absolute");
    directory.to_owned()
}

#[test]
fn the_unit_leaves_the_configuration_directory_read_only() {
    let unit = directives("matter-rs.service");
    assert!(
        unit.iter()
            .any(|(_, key, value)| key == "ProtectSystem" && value == "strict"),
        "without ProtectSystem=strict the directory is not read-only"
    );
    let directory = configuration_directory();
    for (_, key, value) in &unit {
        if !["ReadWritePaths", "ReadWriteDirectories", "BindPaths"].contains(&key.as_str()) {
            continue;
        }
        for path in value.split_whitespace() {
            let path = path.trim_start_matches(['-', '+']).trim_end_matches('/');
            assert!(
                directory != path && !directory.starts_with(&format!("{path}/")),
                "{key}={value} makes {directory} writable"
            );
        }
    }
    // Naming it as the service's configuration directory would open it too.
    assert!(
        !unit
            .iter()
            .any(|(_, key, _)| key == "ConfigurationDirectory")
    );
}

#[test]
fn the_drop_in_opens_exactly_the_configuration_directory() {
    let drop_in = directives("config-write.conf.example");
    assert_eq!(
        drop_in,
        [(
            "Service".to_owned(),
            "ReadWritePaths".to_owned(),
            configuration_directory()
        )]
    );
}
