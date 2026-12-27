//! The `[node]` section beyond the passcode: what the product says about itself, the passcode
//! verifier and the attestation credentials.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use matter_rs_engine::{Attestation, ProductDetails, Secret};

use super::{Build, ConfigSource, Loaded, load_with_build};
use crate::environment::fake::FakeEnvironment;
use crate::error::Error;
use crate::redact::redact_secrets;

const NODE: &str = "[node]\npasscode = 13572468\ndiscriminator = 3840\n";

/// What makes a path absolute on this platform: Windows wants a drive.
const ROOT: &str = if cfg!(windows) { "C:" } else { "" };

/// The path of a credential file.
fn key_path(name: &str) -> String {
    format!("{ROOT}/keys/{name}.der")
}

/// A `[node.attestation]` section with all four files.
fn attestation() -> String {
    format!(
        "[node.attestation]\ncertification_declaration = \"{}\"\npai = \"{}\"\n\
         dac = \"{}\"\ndac_key = \"{}\"\n",
        key_path("cd"),
        key_path("pai"),
        key_path("dac"),
        key_path("key"),
    )
}

/// The content of the key file: text that is found again wherever it leaks.
const KEY: &[u8] = b"KEYKEYKEYKEYKEYKEYKEYKEYKEYKEYKE";

fn environment() -> FakeEnvironment {
    FakeEnvironment::default().with_var("HOME", "/home/someone")
}

fn with_files(key_mode: u32) -> FakeEnvironment {
    environment()
        .with_credential(key_path("cd"), &[1, 0xFF], 0o100_644)
        .with_credential(key_path("pai"), &[2], 0o100_644)
        .with_credential(key_path("dac"), &[3], 0o100_644)
        .with_credential(key_path("key"), KEY, key_mode)
}

fn load_mode(
    text: &str,
    environment: &FakeEnvironment,
    mode: Option<u32>,
) -> Result<Loaded, Error> {
    let source = ConfigSource {
        name: "config.toml",
        text,
        directory: Some("/etc/matter-rs".as_ref()),
        mode,
    };
    load_with_build(&source, environment, &Build::current())
}

fn loaded(text: &str, environment: &FakeEnvironment) -> Loaded {
    match load_mode(text, environment, None) {
        Ok(loaded) => loaded,
        Err(Error::Invalid(report)) => panic!("unexpected errors:\n{report}"),
        Err(error) => panic!("unexpected error: {error}"),
    }
}

fn errors(text: &str, environment: &FakeEnvironment) -> Vec<String> {
    match load_mode(text, environment, None) {
        Ok(_) => panic!("expected errors in\n{text}"),
        Err(Error::Invalid(report)) => report.errors().map(ToString::to_string).collect(),
        Err(error) => panic!("unexpected error: {error}"),
    }
}

fn warnings(loaded: &Loaded) -> Vec<String> {
    loaded.report.warnings().map(ToString::to_string).collect()
}

/// A verifier with the right form; whether it is one of the curve only the engine can tell.
fn verifier() -> String {
    let mut bytes = vec![0x11; 97];
    bytes[32] = 0x04;
    STANDARD.encode(bytes)
}

fn with_verifier(verifier: &str, salt: &str, iterations: u32) -> String {
    format!(
        "[node]\ndiscriminator = 3840\n[node.passcode_verifier]\nverifier = {verifier}\n\
         salt = \"{salt}\"\niterations = {iterations}\n"
    )
}

#[test]
fn a_file_without_the_new_keys_is_what_it_was() {
    let loaded = loaded(NODE, &environment());
    let node = &loaded.config.node;
    assert_eq!(node.setup, Secret::new(13_572_468).into());
    assert_eq!(node.attestation, Attestation::Test);
    assert_eq!(node.product, ProductDetails::default());
    assert!(warnings(&loaded).is_empty(), "{:?}", warnings(&loaded));
}

#[test]
fn product_details_are_taken_as_written() {
    let text = format!(
        "{NODE}hardware_version = 3\nhardware_version_string = \"rev C\"\n\
         manufacturing_date = \"20261224LINE-7\"\npart_number = \"PN-1\"\n\
         product_url = \"https://example.org/p?x=1\"\nproduct_label = \"Hall bridge\"\n"
    );
    assert_eq!(
        loaded(&text, &environment()).config.node.product,
        ProductDetails {
            hardware_version: Some(3),
            hardware_version_string: Some("rev C".into()),
            manufacturing_date: Some("20261224LINE-7".into()),
            part_number: Some("PN-1".into()),
            product_url: Some("https://example.org/p?x=1".into()),
            product_label: Some("Hall bridge".into()),
        }
    );
}

#[test]
fn product_details_matter_does_not_allow_are_refused() {
    for (line, expected) in [
        ("hardware_version = 65536", "`node.hardware_version`"),
        (
            "hardware_version_string = \"\"",
            "`node.hardware_version_string`",
        ),
        ("manufacturing_date = \"2026-12-24\"", "YYYYMMDD"),
        ("manufacturing_date = \"20260230\"", "YYYYMMDD"),
        (
            "manufacturing_date = \"202612\"",
            "`node.manufacturing_date`",
        ),
        ("product_url = \"http://example.org\"", "https://"),
        ("product_url = \"https://example.org/a b\"", "https://"),
        ("part_number = \"\"", "`node.part_number`"),
    ] {
        let errors = errors(&format!("{NODE}{line}\n"), &environment());
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains(expected), "{line}: {}", errors[0]);
        assert!(errors[0].starts_with("config.toml:4:"), "{}", errors[0]);
    }
    // 32 characters that take 64 bytes.
    let text = format!("{NODE}part_number = \"{}\"\n", "\u{e4}".repeat(32));
    let errors = errors(&text, &environment());
    assert!(
        errors.len() == 1 && errors[0].contains("64 bytes"),
        "{errors:?}"
    );
}

#[test]
fn a_verifier_stands_in_place_of_the_passcode() {
    let salt = STANDARD.encode([7; 16]);
    let text = with_verifier(&format!("\"{}\"", verifier()), &salt, 1000);
    let loaded_plain = loaded(&text, &environment());
    let setup = &loaded_plain.config.node.setup;
    assert!(setup.passcode().is_none());
    let resolved = setup.verifier().expect("a verifier");
    assert_eq!(resolved.verifier.expose().len(), 97);
    assert_eq!(resolved.salt, [7; 16]);
    assert_eq!(resolved.iterations, 1000);

    // From a variable or a file, like every secret.
    let environment = environment()
        .with_var("VERIFIER", &verifier())
        .with_file("/run/verifier", &format!("{}\n", verifier()));
    for form in ["{ env = \"VERIFIER\" }", "{ file = \"/run/verifier\" }"] {
        let loaded = loaded(&with_verifier(form, &salt, 1000), &environment);
        assert_eq!(&loaded.config.node.setup, setup, "{form}");
    }

    // It is a secret: in no debug output, and not in what the management API shows.
    assert!(!format!("{:?}", loaded_plain.config).contains("17, 17, 17"));
    let file: crate::ConfigFile = toml::from_str(&text).unwrap();
    assert!(!format!("{file:?}").contains(&verifier()));
    let shown = redact_secrets("config.toml", &text).unwrap();
    assert!(!shown.text.contains(&verifier()), "{}", shown.text);
    assert!(!shown.json.to_string().contains(&verifier()));
    let back = crate::restore_secrets("config.toml", &shown.text, &text).unwrap();
    assert_eq!(back, text);

    // Written into a file others can read it is warned about, as the passcode is.
    let readable = load_mode(&text, &environment, Some(0o100_644)).unwrap();
    let warnings = warnings(&readable);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("`node.passcode_verifier.verifier`")
            && warnings[0].contains("mode 644"),
        "{warnings:?}"
    );
}

#[test]
fn exactly_one_of_passcode_and_verifier_is_needed() {
    let missing = errors("[node]\ndiscriminator = 3840\n", &environment());
    assert_eq!(missing.len(), 1, "{missing:?}");
    assert!(
        missing[0].contains("`passcode`") && missing[0].contains("passcode_verifier"),
        "{missing:?}"
    );

    let salt = STANDARD.encode([7; 16]);
    let both = with_verifier(&format!("\"{}\"", verifier()), &salt, 1000)
        .replace("[node]\n", "[node]\npasscode = 13572468\n");
    let both = errors(&both, &environment());
    assert_eq!(both.len(), 1, "{both:?}");
    assert!(both[0].contains("are both set"), "{both:?}");
    assert!(!both[0].contains("13572468"), "{both:?}");
}

#[test]
fn an_unusable_verifier_is_refused_without_showing_it() {
    let good = verifier();
    let salt = STANDARD.encode([7; 16]);
    let quoted = |text: &str| format!("\"{text}\"");
    let short = STANDARD.encode([0x22; 96]);
    for (text, expected) in [
        (with_verifier("\"no base64!\"", &salt, 1000), "not base64"),
        (
            with_verifier(&quoted(&good), "no base64!", 1000),
            "salt` is not base64",
        ),
        (with_verifier(&quoted(&short), &salt, 1000), "97"),
        (
            with_verifier(&quoted(&good), &STANDARD.encode([7; 15]), 1000),
            "salt",
        ),
        (with_verifier(&quoted(&good), &salt, 999), "iterations"),
        (
            with_verifier(&quoted("<redacted>"), &salt, 1000),
            "placeholder",
        ),
    ] {
        let errors = errors(&text, &environment()).join("\n");
        assert!(errors.contains(expected), "{expected} in {errors}");
        for secret in [good.as_str(), short.as_str(), "no base64!"] {
            assert!(!errors.contains(secret), "{errors}");
        }
    }

    // What the engine says about it is reported at the table.
    let refusing = FakeEnvironment {
        refusal: Some("no point of the curve".into()),
        ..environment()
    };
    let errors = errors(&with_verifier(&quoted(&good), &salt, 1000), &refusing);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].contains("`node.passcode_verifier`: no point of the curve"),
        "{errors:?}"
    );
}

#[test]
fn attestation_credentials_are_read_from_their_files() {
    let loaded = loaded(&format!("{NODE}{}", attestation()), &with_files(0o100_600));
    assert!(warnings(&loaded).is_empty(), "{:?}", warnings(&loaded));
    assert_eq!(
        loaded.config.node.attestation,
        Attestation::Files {
            cd: vec![1, 0xFF],
            pai: vec![2],
            dac: vec![3],
            dac_key: Secret::new(KEY.to_vec()),
        }
    );
    // The configuration shows no key, neither as text nor as numbers.
    let debug = format!("{:?} {:#?}", loaded.config, loaded.config);
    assert!(!debug.contains("KEYKEY"), "{debug}");
    assert!(!debug.contains("75, 69, 89"), "{debug}");
    assert!(!debug.replace(char::is_whitespace, "").contains("75,69,89"));
}

#[test]
fn a_missing_file_is_named() {
    for name in ["cd", "pai", "dac", "key"] {
        let mut environment = with_files(0o100_600);
        let path = key_path(name);
        environment.credentials.remove(std::path::Path::new(&path));
        let errors = errors(&format!("{NODE}{}", attestation()), &environment);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains(&format!("`{path}` cannot be read")),
            "{errors:?}"
        );
    }
}

#[test]
fn all_four_files_are_needed() {
    for key in ["certification_declaration", "pai", "dac", "dac_key"] {
        let section: String = attestation()
            .lines()
            .filter(|line| !line.starts_with(&format!("{key} =")))
            .map(|line| format!("{line}\n"))
            .collect();
        let errors = errors(&format!("{NODE}{section}"), &with_files(0o100_600));
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains(&format!(
                "missing required key `{key}` in `[node.attestation]`"
            )),
            "{errors:?}"
        );
    }
}

#[test]
fn relative_paths_are_refused() {
    let section = attestation().replace(&key_path("dac"), "dac.der");
    let errors = errors(&format!("{NODE}{section}"), &with_files(0o100_600));
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].contains("`node.attestation.dac` must be an absolute path"),
        "{errors:?}"
    );
}

#[test]
fn credentials_the_engine_refuses_are_an_error() {
    let environment = FakeEnvironment {
        refusal: Some("the private key does not belong to the certificate".into()),
        ..with_files(0o100_600)
    };
    let errors = errors(&format!("{NODE}{}", attestation()), &environment);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].starts_with("config.toml:4:")
            && errors[0].contains("`node.attestation`: the private key does not belong"),
        "{errors:?}"
    );
}

#[test]
fn a_key_file_others_can_read_warns() {
    let loaded = loaded(&format!("{NODE}{}", attestation()), &with_files(0o100_644));
    let warnings = warnings(&loaded);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains(&format!("`{}`", key_path("key"))) && warnings[0].contains("mode 644"),
        "{warnings:?}"
    );
    assert!(!warnings[0].contains("KEYKEY"), "{warnings:?}");
}

#[test]
fn test_credentials_of_another_vendor_warn() {
    let foreign = format!("{NODE}vendor_id = 0x1234\n");
    let loaded_foreign = loaded(&foreign, &environment());
    let found = warnings(&loaded_foreign);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with("config.toml:4:13: warning:")
            && found[0].contains("0x1234")
            && found[0].contains("test credentials"),
        "{found:?}"
    );
    // With credentials of its own, or with the test vendor, there is nothing to say.
    let own = format!("{foreign}{}", attestation());
    assert!(warnings(&loaded(&own, &with_files(0o100_600))).is_empty());
    let test = format!("{NODE}vendor_id = 0xFFF1\n");
    assert!(warnings(&loaded(&test, &environment())).is_empty());
}
