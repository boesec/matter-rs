//! `matter-rs mqtt import-z2m`: writes the devices of a `Zigbee2MQTT` instance into a devices
//! file.
//!
//! The command reads the configuration, connects to the broker of its MQTT adapter with that
//! adapter's settings, takes the device list `Zigbee2MQTT` retains on `<base>/bridge/devices`
//! and appends a `[devices.<id>]` table for every device it can map and that the file does not
//! have yet. The file is edited by hand afterwards and is never changed otherwise; what the
//! import found but did not write is reported on standard output.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use matter_rs_adapter_mqtt::z2m::{
    AvailabilitySetting, ImportOptions, devices_topic, fetch_import_data, parse_bridge_info,
    parse_device_list, plan_import, read_device_options,
};
use matter_rs_bridge::Layout;
use matter_rs_config::{AdapterConfig, Environment, Error, Platform, load};
use matter_rs_engine::{Attestation, SetupCredentials};

use crate::identity::ServiceEnvironment;
use crate::{ImportArgs, ImportLayout, config_path, error_chain, fail};

/// The system as the import sees it: like the real one, but a devices file that does not exist
/// yet reads as an empty one. The first import is what creates the file the configuration
/// names.
struct ImportEnvironment;

impl Environment for ImportEnvironment {
    fn var(&self, name: &str) -> Option<String> {
        ServiceEnvironment.var(name)
    }

    fn read_file(&self, path: &Path) -> io::Result<String> {
        ServiceEnvironment.read_file(path)
    }

    fn read_devices_file(&self, path: &Path) -> io::Result<String> {
        match ServiceEnvironment.read_file(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
            other => other,
        }
    }

    fn read_credential_file(&self, path: &Path) -> io::Result<Vec<u8>> {
        ServiceEnvironment.read_credential_file(path)
    }

    fn file_mode(&self, path: &Path) -> Option<u32> {
        ServiceEnvironment.file_mode(path)
    }

    fn check_setup(&self, setup: &SetupCredentials) -> Result<(), String> {
        ServiceEnvironment.check_setup(setup)
    }

    fn check_attestation(
        &self,
        vendor_id: u16,
        product_id: u16,
        attestation: &Attestation,
    ) -> Result<(), String> {
        ServiceEnvironment.check_attestation(vendor_id, product_id, attestation)
    }

    fn platform(&self) -> Platform {
        ServiceEnvironment.platform()
    }

    fn is_privileged(&self) -> bool {
        ServiceEnvironment.is_privileged()
    }
}

/// Runs the import; see the module documentation.
pub(crate) fn run(config: Option<PathBuf>, args: &ImportArgs) -> ExitCode {
    let path = match config_path(config) {
        Ok(path) => path,
        Err(message) => return fail(&message),
    };
    let loaded = match load(&path, &ImportEnvironment) {
        Ok(loaded) => loaded,
        Err(Error::Invalid(report)) => {
            eprint!("{report}");
            return fail(&format!("{} is not valid", path.display()));
        }
        Err(error) => return fail(&error_chain(&error)),
    };
    eprint!("{}", loaded.report);
    let config = &loaded.config;

    // The adapter whose broker Zigbee2MQTT is on.
    let mqtt: Vec<(&String, &matter_rs_adapter_mqtt::Config)> = config
        .adapters
        .iter()
        .filter_map(|(id, adapter)| match adapter {
            AdapterConfig::Mqtt(mqtt) => Some((id, mqtt)),
            #[allow(unreachable_patterns)]
            _ => None,
        })
        .collect();
    let (adapter_id, adapter) = match (&args.adapter, mqtt.as_slice()) {
        (Some(wanted), _) => match mqtt.iter().find(|(id, _)| *id == wanted) {
            Some(found) => *found,
            None => {
                return fail(&format!(
                    "{} has no `[adapters.{wanted}]` table of kind `mqtt`",
                    path.display()
                ));
            }
        },
        (None, [only]) => *only,
        (None, []) => {
            return fail(&format!(
                "{} has no adapter of kind `mqtt`; the import reads the device list from the \
                 broker of one",
                path.display()
            ));
        }
        (None, several) => {
            let ids: Vec<&str> = several.iter().map(|(id, _)| id.as_str()).collect();
            return fail(&format!(
                "{} has several MQTT adapters (`{}`); name the one Zigbee2MQTT is on with \
                 --adapter",
                path.display(),
                ids.join("`, `")
            ));
        }
    };

    let mut options = ImportOptions {
        base_topic: &args.base_topic,
        adapter: adapter_id,
        availability: AvailabilitySetting::Unknown,
        layout: match args.layout {
            ImportLayout::Composed => Layout::Composed,
            ImportLayout::Split => Layout::Split,
        },
    };
    if let Err(message) = options.check() {
        return fail(&message);
    }

    // The file to write: as asked, else the one the configuration includes, else `devices.toml`
    // next to the configuration file.
    let output = args
        .output
        .clone()
        .or_else(|| config.devices_file.clone())
        .unwrap_or_else(|| path.with_file_name("devices.toml"));
    let existing = match fs::read_to_string(&output) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return fail(&format!("cannot read {}: {error}", output.display())),
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return fail(&format!("cannot start the runtime: {error}")),
    };
    let fetched = match runtime.block_on(fetch_import_data(
        adapter,
        adapter_id,
        &args.base_topic,
        Duration::from_secs(args.timeout),
    )) {
        Ok(fetched) => fetched,
        Err(error) => return fail(&format!("adapter `{adapter_id}`: {error}")),
    };
    // Without bridge information the setting stays unknown; the report says so.
    options.availability = fetched
        .bridge_info
        .as_deref()
        .map_or(AvailabilitySetting::Unknown, parse_bridge_info);
    let mut devices = match parse_device_list(&fetched.devices) {
        Ok(devices) => devices,
        Err(error) => {
            return fail(&format!(
                "`{}` is no device list of Zigbee2MQTT: {error}",
                devices_topic(&args.base_topic)
            ));
        }
    };
    // The device list does not say which way a cover counts its position; the bridge
    // information does. Without it the direction stays unknown, and the written table says
    // that the default of Zigbee2MQTT was assumed.
    if let Some(info) = fetched.bridge_info.as_deref() {
        read_device_options(&mut devices, info);
    }

    // Ids the configuration defines are never written a second time, wherever they are.
    let defined: BTreeSet<String> = config.devices.keys().cloned().collect();
    let plan = match plan_import(&devices, existing.as_deref(), &defined, &options) {
        Ok(plan) => plan,
        Err(error) => return fail(&format!("{}: {error}", output.display())),
    };

    if !plan.append.is_empty()
        && let Err(error) = append(&path, &output, &plan.append, existing.is_some())
    {
        return fail(&format!("cannot write {}: {error}", output.display()));
    }

    print!("{}", plan.report);
    println!();
    let added = plan.report.added.len();
    match (added, existing.is_some()) {
        (0, true) => println!("{} is unchanged.", output.display()),
        (0, false) => println!(
            "{} is not written: there is no device to import.",
            output.display()
        ),
        (_, true) => println!(
            "Appended {added} {} to {}.",
            plural(added),
            output.display()
        ),
        (_, false) => println!("Wrote {added} {} to {}.", plural(added), output.display()),
    }
    notes(
        &path,
        &output,
        config.devices_file.as_deref(),
        adapter_id,
        adapter,
    );
    ExitCode::SUCCESS
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "device" } else { "devices" }
}

/// What the owner has to know beyond the report: whether the configuration includes the file,
/// and what the imported devices need from the adapter.
fn notes(
    config: &Path,
    output: &Path,
    included: Option<&Path>,
    adapter_id: &str,
    adapter: &matter_rs_adapter_mqtt::Config,
) {
    let same_file = |a: &Path, b: &Path| match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    if !included.is_some_and(|included| same_file(included, output)) && output.exists() {
        println!(
            "note: {} does not include this file; add `devices_file = \"{}\"` before its first \
             section.",
            config.display(),
            output.display()
        );
    }
    if adapter.set_json {
        println!(
            "note: adapter `{adapter_id}` has `set_json = true`; Zigbee2MQTT takes the commands \
             of the imported devices only as they are, without the `{{\"val\": ...}}` wrapper."
        );
    }
}

/// Appends `text` to the devices file, or creates the file with it. An existing file is opened
/// for appending only, so nothing that is in it can change, and it keeps its mode. `config` is
/// the configuration file the devices file belongs to.
fn append(config: &Path, path: &Path, text: &str, exists: bool) -> io::Result<()> {
    let mut file = if exists {
        OpenOptions::new().append(true).open(path)?
    } else {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        create(config, path)?
    };
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

/// Creates the devices file, empty, with the read and write bits of the configuration file.
/// The command may run as root and the service that reads the file as another user, so the
/// umask must not decide; and the devices file must not be open to more than the configuration
/// is. It starts closed and gets the bits on the open handle, which the umask does not touch.
#[cfg(unix)]
fn create(config: &Path, path: &Path) -> io::Result<File> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let mode = fs::metadata(config)?.permissions().mode() & 0o666;
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    Ok(file)
}

/// Creates the devices file, empty. There are no mode bits to take over from the configuration.
#[cfg(not(unix))]
fn create(_config: &Path, path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Command;

    use super::*;

    /// The command may run as root under a strict umask, while the service that has to read
    /// the devices file runs as another user: a new file gets the read and write bits of the
    /// configuration file, whatever the umask says, and so is never open to more than that
    /// one. The umask belongs to the whole process, so the test runs once more in processes
    /// of their own, which a shell starts with a strict and with an open one.
    #[test]
    fn a_new_devices_file_has_the_mode_of_the_configuration() {
        const UMASK: &str = "MATTER_RS_TEST_UMASK";
        let name = "a_new_devices_file_has_the_mode_of_the_configuration";
        if std::env::var_os(UMASK).is_none() {
            let module = module_path!();
            let module = module.split_once("::").map_or(module, |(_, path)| path);
            for umask in ["077", "000"] {
                let output = Command::new("sh")
                    .args(["-c", &format!(r#"umask {umask}; exec "$0" "$@""#)])
                    .arg(std::env::current_exe().expect("the test binary"))
                    .args([&format!("{module}::{name}"), "--exact", "--nocapture"])
                    .env(UMASK, umask)
                    .output()
                    .expect("the shell starts");
                let said = String::from_utf8_lossy(&output.stdout);
                print!("{said}{}", String::from_utf8_lossy(&output.stderr));
                assert!(output.status.success(), "umask {umask} failed, see above");
                assert!(said.contains("1 passed"), "{name} did not run");
            }
            return;
        }

        let scratch = std::env::temp_dir().join(format!("matter-rs-import-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        fs::create_dir_all(&scratch).unwrap();
        let config = scratch.join("config.toml");
        fs::write(&config, "").unwrap();
        let set = |path: &Path, mode: u32| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;

        // Of the configuration's mode only reading and writing are taken over.
        for (of_config, of_devices) in [
            (0o640, 0o640),
            (0o600, 0o600),
            (0o644, 0o644),
            (0o400, 0o400),
            (0o750, 0o640),
        ] {
            set(&config, of_config);
            let devices = scratch.join(format!("{of_config:o}.toml"));
            append(&config, &devices, "# new\n", false).unwrap();
            assert_eq!(mode(&devices), of_devices, "configuration {of_config:o}");
            assert_eq!(fs::read_to_string(&devices).unwrap(), "# new\n");
        }

        // A file that is there keeps its mode.
        let devices = scratch.join("kept.toml");
        fs::write(&devices, "# old\n").unwrap();
        set(&devices, 0o600);
        set(&config, 0o644);
        append(&config, &devices, "# more\n", true).unwrap();
        assert_eq!(mode(&devices), 0o600);
        assert_eq!(fs::read_to_string(&devices).unwrap(), "# old\n# more\n");

        fs::remove_dir_all(&scratch).unwrap();
    }
}
