//! Pins the systemd packaging: the shipped unit leaves the configuration directory read-only,
//! and the example drop-in, which switches saving the configuration on, opens exactly that
//! directory and changes nothing else. Both release packages carry the example, and the files that
//! point to it name where the Debian package puts it.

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

#[test]
fn both_packages_carry_the_example_drop_in() {
    let file = "config-write.conf.example";
    for path in [
        "packaging/deb/build-deb.sh",
        ".github/workflows/release.yml",
    ] {
        let text = read(&workspace_root().join(path));
        assert!(
            text.contains(&format!("packaging/systemd/{file}")),
            "{path} does not pack {file}"
        );
    }
    let installed = format!("usr/share/doc/matter-rs/examples/{file}");
    for path in [
        "packaging/deb/build-deb.sh",
        "packaging/deb/check-package.sh",
    ] {
        let text = read(&workspace_root().join(path));
        assert!(
            text.contains(&installed),
            "{path} does not name {installed}"
        );
    }
}

#[test]
fn the_unit_and_the_documentation_say_where_the_example_is() {
    for path in [
        "packaging/systemd/matter-rs.service",
        "packaging/systemd/config-write.conf.example",
        "doc/mgmt-api.md",
    ] {
        let text = read(&workspace_root().join(path));
        assert!(
            text.contains("/usr/share/doc/matter-rs/examples/"),
            "{path} does not say where the package puts the example"
        );
    }
}

/// The elements of the D-Bus policy the packages ship, as `(name, attributes)`, without
/// comments, the document type and closing tags.
fn policy_elements() -> Vec<(String, Vec<(String, String)>)> {
    let text = read(&workspace_root().join("packaging/dbus/matter-rs-bluetooth.conf"));
    let mut rest = text.as_str();
    let mut elements = Vec::new();
    while let Some(start) = rest.find('<') {
        rest = &rest[start..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            let end = comment.find("-->").expect("the comment ends");
            rest = &comment[end + 3..];
            continue;
        }
        let end = rest.find('>').expect("the element ends");
        let element = rest[1..end].trim_end_matches('/').trim();
        rest = &rest[end + 1..];
        if element.starts_with(['!', '/']) {
            continue;
        }
        let (name, attributes) = element
            .split_once(char::is_whitespace)
            .unwrap_or((element, ""));
        let mut pairs = Vec::new();
        let mut attributes = attributes.trim();
        while !attributes.is_empty() {
            let (key, value) = attributes.split_once("=\"").expect("an attribute");
            let (value, after) = value.split_once('"').expect("a quoted value");
            pairs.push((key.trim().to_owned(), value.to_owned()));
            attributes = after.trim();
        }
        elements.push((name.to_owned(), pairs));
    }
    elements
}

/// The value of a string constant in the source of the Bluetooth radio.
fn radio_constant(name: &str) -> String {
    let source = read(&workspace_root().join("crates/engine-rsmatter/src/ble/bluez.rs"));
    let declaration = format!("const {name}: &str = \"");
    let start = source
        .find(&declaration)
        .unwrap_or_else(|| panic!("the radio has no constant {name}"))
        + declaration.len();
    let end = source[start..].find('"').expect("the value ends");
    source[start..start + end].to_owned()
}

/// The service user may send to the Bluetooth service what the radio calls, and nothing
/// else: no name to own, no other destination, no other user or group, no default rule.
#[test]
fn the_bus_policy_gives_the_service_user_bluetooth_and_nothing_else() {
    let elements = policy_elements();
    let names: Vec<&str> = elements.iter().map(|(name, _)| name.as_str()).collect();
    let rules = names.len() - 2;
    assert_eq!(names[..2], ["busconfig", "policy"], "{names:?}");
    assert!(
        rules > 0 && names[2..].iter().all(|name| *name == "allow"),
        "{names:?}"
    );
    assert_eq!(
        elements[1].1,
        [("user".to_owned(), "matter-rs".to_owned())],
        "the policy is for the service user alone"
    );

    let bluez = radio_constant("BLUEZ");
    let mut expected = vec![
        String::from("org.freedesktop.DBus.ObjectManager"),
        String::from("org.freedesktop.DBus.Properties"),
        radio_constant("ADAPTER"),
        radio_constant("DEVICE"),
        radio_constant("CHARACTERISTIC"),
    ];
    let mut allowed = Vec::new();
    for (_, attributes) in &elements[2..] {
        let keys: Vec<&str> = attributes.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(
            keys,
            ["send_destination", "send_interface"],
            "{attributes:?}"
        );
        assert_eq!(attributes[0].1, bluez, "{attributes:?}");
        allowed.push(attributes[1].1.clone());
    }
    expected.sort();
    allowed.sort();
    assert_eq!(allowed, expected);
}

/// The unit needs nothing for Bluetooth beyond the Unix socket of the system bus: no
/// Bluetooth socket of its own, no further group, and the bus is not hidden from it.
#[test]
fn the_unit_reaches_the_system_bus_and_no_bluetooth_socket() {
    let unit = directives("matter-rs.service");
    let value = |name: &str| {
        unit.iter()
            .filter(|(_, key, _)| key == name)
            .map(|(_, _, value)| value.as_str())
            .collect::<Vec<_>>()
    };
    let families = value("RestrictAddressFamilies").join(" ");
    assert!(
        families
            .split_whitespace()
            .any(|family| family == "AF_UNIX"),
        "{families}"
    );
    assert!(!families.contains("AF_BLUETOOTH"), "{families}");
    assert_eq!(value("User"), ["matter-rs"]);
    assert!(value("SupplementaryGroups").is_empty());
    // Any of these would put the bus socket out of reach or give the service another user.
    for hidden in [
        "PrivateUsers",
        "DynamicUser",
        "InaccessiblePaths",
        "TemporaryFileSystem",
    ] {
        assert!(value(hidden).is_empty(), "{hidden} is set");
    }
    assert!(value("IPAddressDeny").is_empty());
}

/// The rule for polkit gives the service user the three rights the Wi-Fi backend needs in
/// `NetworkManager`, and nothing else to anybody: one rule, one user, three actions, one
/// answer.
#[test]
fn the_polkit_rule_gives_the_service_user_three_rights_and_nothing_else() {
    let rule = read(&workspace_root().join("packaging/polkit/49-matter-rs-wifi.rules"));
    let code: String = rule
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let rights = [
        "org.freedesktop.NetworkManager.settings.modify.system",
        "org.freedesktop.NetworkManager.network-control",
        "org.freedesktop.NetworkManager.wifi.scan",
    ];
    #[cfg(all(feature = "host-wifi", target_os = "linux"))]
    assert_eq!(
        matter_rs_engine_rsmatter::NetworkManagerWifi::RIGHTS,
        rights,
        "the rule and the backend name the same rights"
    );
    for right in rights {
        assert!(
            code.contains(&format!("action.id === \"{right}\"")),
            "{right}"
        );
    }
    assert_eq!(code.matches("action.id").count(), rights.len(), "{code}");
    assert_eq!(code.matches("polkit.addRule").count(), 1, "{code}");
    assert_eq!(code.matches("polkit.Result.YES").count(), 1, "{code}");
    assert!(code.contains("subject.user !== \"matter-rs\""), "{code}");
    // Whoever is not the service user is not this rule's business, and it never matches by
    // a group or a prefix.
    for wide in ["isInGroup", "indexOf", "startsWith", "match("] {
        assert!(!code.contains(wide), "the rule uses {wide}");
    }

    // The example that takes the rights away says no to the same user, and only to it.
    let off = read(&workspace_root().join("packaging/polkit/48-matter-rs-wifi-off.rules.example"));
    assert!(off.contains("subject.user === \"matter-rs\""), "{off}");
    assert!(off.contains("polkit.Result.NO"), "{off}");
    assert!(!off.contains("polkit.Result.YES"), "{off}");
}

/// The rule is in both packages, at the place polkit reads and dpkg removes with the
/// package, never below `/etc`; the scripts that check and test the package look at it, and
/// the documents say that it is there and how to take its rights away.
#[test]
fn both_packages_carry_the_polkit_rule() {
    let source = "packaging/polkit/49-matter-rs-wifi.rules";
    let example = "48-matter-rs-wifi-off.rules.example";
    for path in [
        "packaging/deb/build-deb.sh",
        ".github/workflows/release.yml",
    ] {
        let text = read(&workspace_root().join(path));
        assert!(text.contains(source), "{path} does not pack {source}");
        assert!(text.contains(example), "{path} does not pack {example}");
    }
    let installed = "usr/share/polkit-1/rules.d/49-matter-rs-wifi.rules";
    for path in [
        "packaging/deb/build-deb.sh",
        "packaging/deb/check-package.sh",
        "packaging/deb/test-install.sh",
        "doc/pairing-over-bluetooth.md",
        "doc/builds.md",
        "README.md",
    ] {
        let text = read(&workspace_root().join(path));
        assert!(text.contains(installed), "{path} does not name {installed}");
    }
    let guide = read(&workspace_root().join("doc/pairing-over-bluetooth.md"));
    assert!(guide.contains(example), "the guide does not name {example}");
    assert!(
        guide.contains("/etc/polkit-1/rules.d/48-matter-rs-wifi-off.rules"),
        "the guide does not say where the example goes"
    );
    // The install test asks polkit itself, and looks after a removal.
    let test = read(&workspace_root().join("packaging/deb/test-install.sh"));
    assert!(
        test.contains("pkcheck"),
        "the install test does not ask polkit"
    );
    assert!(test.contains("the polkit rule is still there after remove"));
}

#[test]
fn both_packages_carry_the_bus_policy() {
    let source = "packaging/dbus/matter-rs-bluetooth.conf";
    for path in [
        "packaging/deb/build-deb.sh",
        ".github/workflows/release.yml",
    ] {
        let text = read(&workspace_root().join(path));
        assert!(text.contains(source), "{path} does not pack {source}");
    }
    let installed = "usr/share/dbus-1/system.d/matter-rs-bluetooth.conf";
    for path in [
        "packaging/deb/build-deb.sh",
        "packaging/deb/check-package.sh",
        "packaging/deb/test-install.sh",
        "packaging/systemd/matter-rs.service",
        "packaging/dbus/matter-rs-bluetooth.conf",
        "doc/controller.md",
    ] {
        let text = read(&workspace_root().join(path));
        let named = text.contains(installed)
            || text.contains("/usr/share/dbus-1/system.d/")
                && text.contains("matter-rs-bluetooth.conf");
        assert!(named, "{path} does not name {installed}");
    }
    // The bus leaves a rule for a user it does not know out, so it is told once the user
    // exists.
    let postinst = read(&workspace_root().join("packaging/deb/postinst"));
    let created = postinst.find("useradd").expect("the user is created");
    let reloaded = postinst.find("ReloadConfig").expect("the bus is told");
    assert!(created < reloaded);
}
