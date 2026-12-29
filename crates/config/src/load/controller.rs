//! The rules of the `[controller]` section beyond its schema: the attestation policy, the
//! refresh period of the ledger and the trust directory.

use core::time::Duration;
use std::path::PathBuf;

use matter_rs_controller::attestation::{ACCEPTABLE_FINDINGS, attestation_policy};
use matter_rs_engine::AttestationPolicy;
use toml::Spanned;
use toml::de::{DeTable, DeValue};

use super::{span_at, str_at, value_at};
use crate::diagnostic::Collector;
use crate::environment::Environment;
use crate::load::ConfigSource;
use crate::model::{
    ConfigFile, DEFAULT_DCL_REFRESH, DEFAULT_FABRIC_LABEL, DEFAULT_MAX_CACHE_SIZE,
    DEFAULT_MAX_IMAGE_SIZE, DEFAULT_MAX_NODES, DEFAULT_REPORT_INTERVAL, MAX_FABRIC_LABEL_LEN, Mode,
};

/// The shortest refresh period: the ledger is a shared public service and its roots change
/// rarely.
pub const MIN_DCL_REFRESH: Duration = Duration::from_secs(60 * 60);
/// The longest refresh period.
pub const MAX_DCL_REFRESH: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The controller role as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerConfig {
    /// The most devices the controller holds.
    pub max_nodes: usize,
    /// The longest time without a report the controller asks its devices for.
    pub report_interval: Duration,
    /// The label of the controller's fabric on its devices; empty when their labels are left
    /// alone.
    pub fabric_label: String,
    /// Device attestation.
    pub attestation: AttestationConfig,
    /// The Wi-Fi network devices commissioned over Bluetooth are given by default.
    #[cfg(feature = "bluetooth")]
    pub wifi: Option<WifiConfig>,
    /// Firmware updates for the controller's devices.
    pub updates: UpdatesConfig,
}

/// Where firmware updates for the controller's devices are looked for, as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatesConfig {
    /// Whether the ledger is asked for software versions.
    pub check: bool,
    /// How often the ledger is asked again.
    pub refresh: Duration,
    /// Whether the test ledger is asked as well. Never `true` without `check` or with
    /// `ledger_url`.
    pub testnet: bool,
    /// The address of a ledger that is asked instead of the public ones. Never set without
    /// `check`.
    pub ledger_url: Option<String>,
    /// The folder with update files, a relative path resolved against the directory of the
    /// configuration file.
    pub dir: Option<PathBuf>,
    /// The largest update file that is offered, in bytes.
    pub max_image_size: u64,
    /// The most space the service's own copies of update files take, in bytes.
    pub max_cache_size: u64,
}

/// The bytes of a megabyte, as the sizes of the configuration count them.
const MEGABYTE: u64 = 1_000_000;

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            check: true,
            refresh: DclConfig::default().refresh,
            testnet: false,
            ledger_url: None,
            dir: None,
            max_image_size: u64::from(DEFAULT_MAX_IMAGE_SIZE) * MEGABYTE,
            max_cache_size: u64::from(DEFAULT_MAX_CACHE_SIZE) * MEGABYTE,
        }
    }
}

/// Checks the address of a stand-in for the ledger: `https://`, or `http://` on the loopback
/// interface; a host, and no credentials, query or fragment.
fn check_ledger_url(url: &str) -> Result<(), &'static str> {
    let (plain, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (false, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (true, rest)
    } else {
        return Err("must begin with `https://`");
    };
    if rest
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '@' | '?' | '#' | '\\'))
    {
        return Err("must not contain credentials, a query, a fragment or whitespace");
    }
    let authority = rest.split('/').next().unwrap_or_default();
    // The host without its port: `[::1]:80`, `127.0.0.1:80`, `localhost`.
    let is_port = |port: &str| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit());
    let host = match authority.strip_prefix('[') {
        Some(bracketed) => match bracketed.split_once(']') {
            Some((host, "")) => host,
            Some((host, port)) if port.strip_prefix(':').is_some_and(is_port) => host,
            _ => return Err("names no host"),
        },
        None => match authority.rsplit_once(':') {
            Some((host, port)) if is_port(port) && !host.contains(':') => host,
            Some(_) => return Err("names no host"),
            None => authority,
        },
    };
    if host.is_empty() {
        return Err("names no host");
    }
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<core::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback());
    if plain && !loopback {
        return Err(
            "must begin with `https://`; plain `http://` is taken on the loopback interface only",
        );
    }
    Ok(())
}

/// A Wi-Fi network as configured, with its password resolved.
///
/// Its [`Debug`](core::fmt::Debug) output shows neither the name nor the password: the
/// password is a secret, and the name says where somebody lives.
#[cfg(feature = "bluetooth")]
#[derive(Clone, PartialEq, Eq)]
pub struct WifiConfig {
    /// The name of the network (SSID).
    pub ssid: String,
    /// The password; empty for an open network.
    pub password: matter_rs_engine::Secret<String>,
}

#[cfg(feature = "bluetooth")]
impl core::fmt::Debug for WifiConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WifiConfig")
            .field("ssid", &matter_rs_engine::Secret::new(()))
            .field("password", &self.password)
            .finish()
    }
}

/// The longest name of a Wi-Fi network, in bytes.
#[cfg(feature = "bluetooth")]
pub const MAX_WIFI_SSID_LEN: usize = 32;
/// The longest password of a Wi-Fi network, in bytes: a key of 64 hexadecimal digits.
#[cfg(feature = "bluetooth")]
pub const MAX_WIFI_PASSWORD_LEN: usize = 64;

impl Default for ControllerConfig {
    fn default() -> Self {
        Self {
            max_nodes: usize::from(DEFAULT_MAX_NODES),
            report_interval: Duration::from_secs(u64::from(DEFAULT_REPORT_INTERVAL)),
            fabric_label: String::from(DEFAULT_FABRIC_LABEL),
            attestation: AttestationConfig::default(),
            #[cfg(feature = "bluetooth")]
            wifi: None,
            updates: UpdatesConfig::default(),
        }
    }
}

/// Device attestation as configured.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttestationConfig {
    /// The directory with further trusted root certificates, a relative path resolved against
    /// the directory of the configuration file.
    pub trust_dir: Option<PathBuf>,
    /// Which findings a commissioning accepts; the strict policy without `accept`.
    pub policy: AttestationPolicy,
    /// The Distributed Compliance Ledger as a source of root certificates.
    pub dcl: DclConfig,
}

/// The Distributed Compliance Ledger as configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DclConfig {
    /// Whether the approved roots of the production ledger are fetched.
    pub enabled: bool,
    /// Whether the approved roots of the test ledger are fetched and trusted as well. Never
    /// `true` without `enabled`.
    pub testnet: bool,
    /// How often the roots are fetched again.
    pub refresh: Duration,
}

impl Default for DclConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            testnet: false,
            refresh: parse_refresh(DEFAULT_DCL_REFRESH).unwrap_or(MIN_DCL_REFRESH * 24),
        }
    }
}

/// A period written as a whole number with a unit: `m`, `h` or `d`. `None` when it is not
/// written that way or does not fit.
fn parse_refresh(text: &str) -> Option<Duration> {
    let unit = match text.as_bytes().last()? {
        b'm' => 60,
        b'h' => 60 * 60,
        b'd' => 24 * 60 * 60,
        _ => return None,
    };
    let digits = &text[..text.len() - 1];
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let count: u64 = digits.parse().ok()?;
    count.checked_mul(unit).map(Duration::from_secs)
}

/// The names of the kinds a configuration may accept, for messages.
fn acceptable_names() -> String {
    ACCEPTABLE_FINDINGS
        .iter()
        .map(|kind| format!("`{}`", kind.name()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Checks the `[controller]` section.
///
/// The outer `None` means the section is not usable (everything is reported); the inner `None`
/// that the file has no such section.
pub(super) fn resolve_controller(
    file: Option<&ConfigFile>,
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    #[cfg_attr(
        not(feature = "bluetooth"),
        allow(
            unused_variables,
            reason = "resolves the Wi-Fi password, which needs `ble`"
        )
    )]
    environment: &dyn Environment,
    out: &mut Collector<'_>,
) -> Option<Option<ControllerConfig>> {
    if value_at(document, &["controller"]).is_none() {
        return Some(None);
    }
    const ATTESTATION: [&str; 2] = ["controller", "attestation"];
    let path = |key: &'static str| [ATTESTATION[0], ATTESTATION[1], key];
    let dcl = |key: &'static str| [ATTESTATION[0], ATTESTATION[1], "dcl", key];

    // The rules read the document, so that they are checked even when another part of the
    // file is not valid. A value of the wrong type is left to the structure check.
    let mut usable = true;
    let mut terms: Vec<&str> = Vec::new();
    if let Some(DeValue::Array(entries)) = value_at(document, &path("accept")).map(Spanned::get_ref)
    {
        for entry in entries {
            let DeValue::String(term) = entry.get_ref() else {
                continue;
            };
            match attestation_policy([term.as_ref()]) {
                Ok(_) => terms.push(term.as_ref()),
                Err(error) => {
                    usable = false;
                    out.error(
                        &entry.span(),
                        format!(
                            "`controller.attestation.accept`: {error}; the findings that can be \
                             accepted are {}",
                            acceptable_names()
                        ),
                    );
                }
            }
        }
    }

    let refresh = match value_at(document, &dcl("refresh")) {
        None => Some(DclConfig::default().refresh),
        Some(_) => match str_at(document, &dcl("refresh")) {
            // Not a string: the structure check has reported it.
            None => None,
            Some(text) => {
                let parsed = parse_refresh(text)
                    .filter(|period| (MIN_DCL_REFRESH..=MAX_DCL_REFRESH).contains(period));
                if parsed.is_none() {
                    out.error(
                        &span_at(document, &dcl("refresh")),
                        "`controller.attestation.dcl.refresh` must be a whole number with a \
                         unit, `m` (minutes), `h` (hours) or `d` (days), from `\"1h\"` to \
                         `\"30d\"`, such as `\"24h\"`",
                    );
                }
                parsed
            }
        },
    };

    if let Some(label) = str_at(document, &["controller", "fabric_label"]) {
        // The structure check refuses more than 32 characters; bytes are what counts.
        let too_long = label.len() > MAX_FABRIC_LABEL_LEN && label.chars().count() <= 32;
        if too_long || label.chars().any(char::is_control) {
            usable = false;
            out.error(
                &span_at(document, &["controller", "fabric_label"]),
                "`controller.fabric_label` must be at most 32 bytes of UTF-8 without control \
                 characters (`\"\"` leaves the devices' labels alone)",
            );
        }
    }

    let file = file?;
    let controller = file.controller.as_ref()?;
    if file.mode == Mode::Bridge {
        out.warning(
            &span_at(document, &["controller"]),
            "the `[controller]` section has no effect in bridge mode; set `mode = \"controller\"` \
             to run the controller",
        );
    }
    let section = &controller.attestation;
    if section.dcl.testnet {
        if section.dcl.enabled {
            out.warning(
                &span_at(document, &dcl("testnet")),
                "`controller.attestation.dcl.testnet` trusts the root certificates of the test \
                 ledger, which are registered for development devices; switch it on for \
                 development only",
            );
        } else {
            out.warning(
                &span_at(document, &dcl("testnet")),
                "`controller.attestation.dcl.testnet` has no effect while \
                 `controller.attestation.dcl.enabled` is false: no ledger is asked",
            );
        }
    }
    #[cfg(feature = "bluetooth")]
    let wifi = resolve_wifi(controller.wifi.as_ref(), document, source, environment, out);
    let updates = resolve_updates(&controller.updates, document, source, out);
    if !usable {
        return None;
    }
    let trust_dir = section
        .trust_dir
        .as_ref()
        .map(|dir| match source.directory {
            Some(base) if dir.is_relative() => base.join(dir),
            _ => dir.clone(),
        });
    Some(Some(ControllerConfig {
        max_nodes: usize::from(controller.max_nodes),
        report_interval: Duration::from_secs(u64::from(controller.report_interval)),
        fabric_label: controller.fabric_label.clone(),
        attestation: AttestationConfig {
            trust_dir,
            // Every term was checked above, one by one for its position in the file.
            policy: attestation_policy(terms).ok()?,
            dcl: DclConfig {
                enabled: section.dcl.enabled,
                testnet: section.dcl.enabled && section.dcl.testnet,
                refresh: refresh?,
            },
        },
        #[cfg(feature = "bluetooth")]
        wifi: wifi?,
        updates: updates?,
    }))
}

/// Checks `[controller.updates]`. `None` means the table is not usable (everything is
/// reported).
fn resolve_updates(
    section: &crate::model::UpdatesSection,
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    out: &mut Collector<'_>,
) -> Option<UpdatesConfig> {
    let key = |key: &'static str| ["controller", "updates", key];
    let mut usable = true;
    let refresh = parse_refresh(&section.refresh)
        .filter(|period| (MIN_DCL_REFRESH..=MAX_DCL_REFRESH).contains(period));
    if refresh.is_none() {
        out.error(
            &span_at(document, &key("refresh")),
            "`controller.updates.refresh` must be a whole number with a unit, `m` (minutes), \
             `h` (hours) or `d` (days), from `\"1h\"` to `\"30d\"`, such as `\"24h\"`",
        );
    }
    if let Some(url) = &section.ledger_url {
        if let Err(problem) = check_ledger_url(url) {
            usable = false;
            out.error(
                &span_at(document, &key("ledger_url")),
                format!("`controller.updates.ledger_url` {problem}"),
            );
        } else if section.check {
            out.warning(
                &span_at(document, &key("ledger_url")),
                "`controller.updates.ledger_url` asks a stand-in instead of the public ledger: \
                 whoever answers there decides which update files are offered to the devices; \
                 set it for tests only",
            );
        }
    }
    for name in ["testnet", "ledger_url"] {
        let set = match name {
            "testnet" => section.testnet,
            _ => section.ledger_url.is_some(),
        };
        if set && !section.check {
            out.warning(
                &span_at(document, &key(name)),
                format!(
                    "`controller.updates.{name}` has no effect while `controller.updates.check` \
                     is false: no ledger is asked"
                ),
            );
        }
    }
    if section.testnet && section.check {
        if section.ledger_url.is_some() {
            out.warning(
                &span_at(document, &key("testnet")),
                "`controller.updates.testnet` has no effect with `controller.updates.ledger_url`: \
                 only the ledger at that address is asked",
            );
        } else {
            out.warning(
                &span_at(document, &key("testnet")),
                "`controller.updates.testnet` also offers the software versions of the test \
                 ledger, which are entered for development devices; switch it on for \
                 development only",
            );
        }
    }
    if section.max_cache_size < section.max_image_size {
        usable = false;
        out.error(
            &span_at(document, &key("max_cache_size")),
            format!(
                "`controller.updates.max_cache_size` ({}) must be at least \
                 `controller.updates.max_image_size` ({}): a file is copied there to be installed",
                section.max_cache_size, section.max_image_size
            ),
        );
    }
    if !usable {
        return None;
    }
    let ledger_url = section.ledger_url.clone().filter(|_| section.check);
    Some(UpdatesConfig {
        check: section.check,
        refresh: refresh?,
        testnet: section.check && section.testnet && ledger_url.is_none(),
        ledger_url: ledger_url.map(|url| url.trim_end_matches('/').to_owned()),
        dir: section.dir.as_ref().map(|dir| match source.directory {
            Some(base) if dir.is_relative() => base.join(dir),
            _ => dir.clone(),
        }),
        max_image_size: u64::from(section.max_image_size) * MEGABYTE,
        max_cache_size: u64::from(section.max_cache_size) * MEGABYTE,
    })
}

/// Checks `[controller.wifi]` and resolves its password. The outer `None` means the table is
/// not usable (everything is reported); no message repeats the name or the password.
#[cfg(feature = "bluetooth")]
fn resolve_wifi(
    section: Option<&crate::model::WifiSection>,
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    environment: &dyn Environment,
    out: &mut Collector<'_>,
) -> Option<Option<WifiConfig>> {
    const SSID: [&str; 3] = ["controller", "wifi", "ssid"];
    const PASSWORD: [&str; 3] = ["controller", "wifi", "password"];
    let Some(section) = section else {
        return Some(None);
    };
    let mut usable = true;
    // The structure check counts characters; a network name is counted in bytes.
    if section.ssid.is_empty() || section.ssid.len() > MAX_WIFI_SSID_LEN {
        usable = false;
        out.error(
            &span_at(document, &SSID),
            format!(
                "`controller.wifi.ssid` must be the name of a Wi-Fi network: 1 to \
                 {MAX_WIFI_SSID_LEN} bytes"
            ),
        );
    }
    let password = match &section.password {
        None => Some(matter_rs_engine::Secret::new(String::new())),
        Some(password) => {
            let span = span_at(document, &PASSWORD);
            if password.is_plain()
                && let Some(mode) = source.mode
                && mode & 0o004 != 0
            {
                out.warning(
                    &span,
                    format!(
                        "`controller.wifi.password` is written into a file that other users can \
                         read (mode {:o}); restrict the file (chmod 600) or read the password \
                         with `{{ env = \"NAME\" }}` or `{{ file = \"PATH\" }}`",
                        mode & 0o777
                    ),
                );
            }
            match password.resolve(environment, source.directory) {
                Ok(secret) if secret.expose().len() > MAX_WIFI_PASSWORD_LEN => {
                    out.error(
                        &span,
                        format!(
                            "`controller.wifi.password` is longer than a Wi-Fi password can \
                             be: at most {MAX_WIFI_PASSWORD_LEN} bytes"
                        ),
                    );
                    None
                }
                Ok(secret) => Some(secret),
                Err(error) => {
                    out.error(&span, format!("`controller.wifi.password`: {error}"));
                    None
                }
            }
        }
    };
    if !usable {
        return None;
    }
    Some(Some(WifiConfig {
        ssid: section.ssid.clone(),
        password: password?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_periods_are_a_number_with_a_unit() {
        assert_eq!(parse_refresh("24h"), Some(Duration::from_secs(86_400)));
        assert_eq!(parse_refresh("90m"), Some(Duration::from_secs(5_400)));
        assert_eq!(parse_refresh("7d"), Some(Duration::from_secs(604_800)));
        assert_eq!(parse_refresh("0h"), Some(Duration::ZERO));
        for bad in [
            "",
            "h",
            "24",
            "24 h",
            " 24h",
            "24H",
            "1.5h",
            "-1h",
            "+1h",
            "24hh",
            "١h",
            "1s",
            "99999999999999999999h",
            "18446744073709551615d",
        ] {
            assert_eq!(parse_refresh(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_default_is_the_documented_one() {
        let dcl = DclConfig::default();
        assert!(dcl.enabled);
        assert!(!dcl.testnet);
        assert_eq!(dcl.refresh, Duration::from_secs(24 * 60 * 60));
        assert_eq!(
            AttestationConfig::default().policy,
            AttestationPolicy::strict()
        );
    }
}
