//! The rules of the adapter sections beyond their schema, and the resolution of their secrets.

use std::collections::BTreeMap;

use toml::Spanned;
use toml::de::DeTable;

#[cfg(any(feature = "adapter-mqtt", feature = "adapter-process"))]
use super::span_at;
use crate::adapters::AdapterConfig;
use crate::diagnostic::Collector;
use crate::environment::Environment;
use crate::load::ConfigSource;

/// Checks every adapter of a valid file against the rules of its kind and resolves its secrets.
/// `None` when something failed; everything is reported.
///
/// A build without an adapter that has rules or secrets of its own keeps the adapters as they
/// were parsed.
#[cfg_attr(
    not(any(feature = "adapter-mqtt", feature = "adapter-process")),
    allow(unused_variables, clippy::unnecessary_wraps)
)]
pub(super) fn resolve_adapters(
    file: &crate::model::ConfigFile,
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    environment: &dyn Environment,
    out: &mut Collector<'_>,
) -> Option<BTreeMap<String, AdapterConfig>> {
    #[cfg(not(any(feature = "adapter-mqtt", feature = "adapter-process")))]
    {
        Some(file.adapters.clone())
    }
    #[cfg(any(feature = "adapter-mqtt", feature = "adapter-process"))]
    {
        let mut adapters = BTreeMap::new();
        let mut complete = true;
        for (id, adapter) in &file.adapters {
            let resolved = match adapter {
                #[cfg(feature = "adapter-mqtt")]
                AdapterConfig::Mqtt(config) => {
                    resolve_mqtt(id, config, document, source, environment, out)
                        .map(AdapterConfig::Mqtt)
                }
                #[cfg(feature = "adapter-process")]
                AdapterConfig::Process(config) => {
                    resolve_process(id, config, document, source, environment, out)
                        .map(AdapterConfig::Process)
                }
                #[allow(unreachable_patterns)]
                other => Some(other.clone()),
            };
            match resolved {
                Some(resolved) => {
                    adapters.insert(id.clone(), resolved);
                }
                None => complete = false,
            }
        }
        #[cfg(feature = "adapter-mqtt")]
        {
            complete &= check_discovery_ids(&file.adapters, document, out);
        }
        complete.then_some(adapters)
    }
}

/// The process adapter's own checks, each at its key, and the values of the program's
/// environment resolved into their plain form. No message repeats a value.
#[cfg(feature = "adapter-process")]
fn resolve_process(
    id: &str,
    config: &matter_rs_adapter_process::Config,
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    environment: &dyn Environment,
    out: &mut Collector<'_>,
) -> Option<matter_rs_adapter_process::Config> {
    use matter_rs_adapter_process::SecretValue;
    use matter_rs_engine::Secret;

    let mut ok = true;
    let mut env = BTreeMap::new();
    for (name, value) in &config.env {
        let span = span_at(document, &["adapters", id, "env", name]);
        let resolved = match value {
            SecretValue::Plain(secret) => Some(secret.clone()),
            SecretValue::Env(variable) => {
                let found = environment.var(variable).map(Secret::new);
                if found.is_none() {
                    out.error(
                        &span,
                        format!(
                            "`adapters.{id}.env`: the environment variable `{variable}` is not \
                             set"
                        ),
                    );
                }
                found
            }
            SecretValue::File(file) => {
                let path = match source.directory {
                    Some(directory) if file.is_relative() => directory.join(file),
                    _ => file.clone(),
                };
                match environment.read_file(&path) {
                    Ok(text) => Some(Secret::new(text.trim().to_owned())),
                    Err(error) => {
                        out.error(
                            &span,
                            format!(
                                "`adapters.{id}.env`: the secret file `{}` cannot be read: \
                                 {error}",
                                path.display()
                            ),
                        );
                        None
                    }
                }
            }
        };
        match resolved {
            Some(secret) => {
                env.insert(name.clone(), SecretValue::Plain(secret));
            }
            None => ok = false,
        }
    }
    // The rules are checked on the resolved values, so that a value read from a file is held
    // to the same bounds as one written into the configuration.
    let resolved = matter_rs_adapter_process::Config {
        env,
        ..config.clone()
    };
    if ok {
        for issue in resolved.check() {
            out.error(
                &span_at(document, &["adapters", id, issue.key]),
                format!("`adapters.{id}.{}` {}", issue.key, issue.message),
            );
            ok = false;
        }
    }
    ok.then_some(resolved)
}

/// Refuses two MQTT adapters whose Home Assistant discovery messages would take each other's
/// place. The message names the two tables and repeats nothing from them: a broker URL may
/// carry a password.
#[cfg(feature = "adapter-mqtt")]
fn check_discovery_ids(
    adapters: &BTreeMap<String, AdapterConfig>,
    document: &Spanned<DeTable<'_>>,
    out: &mut Collector<'_>,
) -> bool {
    let mqtt: Vec<_> = adapters
        .iter()
        .filter_map(|(id, adapter)| match adapter {
            AdapterConfig::Mqtt(config) => Some((id, config)),
            #[allow(unreachable_patterns)]
            _ => None,
        })
        .collect();
    let mut ok = true;
    for (index, (id, config)) in mqtt.iter().enumerate() {
        if let Some((first, _)) = mqtt[..index]
            .iter()
            .find(|(_, earlier)| earlier.discovery_collides(config))
        {
            out.error(
                &span_at(document, &["adapters", id, "name"]),
                format!(
                    "`adapters.{id}.name` gives the same Home Assistant discovery ids as \
                     `adapters.{first}.name`: they are on one broker with one `ha_prefix`, \
                     their instance names differ at most in characters other than letters, \
                     digits, `-` and `_`, and at least one of them has `ha_discovery` on, \
                     whose messages the other would overwrite or delete; change the `name` or \
                     the `ha_prefix` of one of them"
                ),
            );
            ok = false;
        }
    }
    ok
}

/// The MQTT adapter's own checks, each at its key, and the password resolved into its plain
/// form.
#[cfg(feature = "adapter-mqtt")]
fn resolve_mqtt(
    id: &str,
    config: &matter_rs_adapter_mqtt::Config,
    document: &Spanned<DeTable<'_>>,
    source: &ConfigSource<'_>,
    environment: &dyn Environment,
    out: &mut Collector<'_>,
) -> Option<matter_rs_adapter_mqtt::Config> {
    use matter_rs_adapter_mqtt::SecretText;
    use matter_rs_engine::Secret;

    let mut ok = true;
    for issue in config.check() {
        out.error(
            &span_at(document, &["adapters", id, issue.key]),
            format!("`adapters.{id}.{}`: {}", issue.key, issue.message),
        );
        ok = false;
    }
    let span = span_at(document, &["adapters", id, "password"]);
    let key = format!("`adapters.{id}.password`");
    let password = match &config.password {
        None => None,
        Some(SecretText::Plain(secret)) => {
            if let Some(mode) = source.mode
                && mode & 0o004 != 0
            {
                out.warning(
                    &span,
                    format!(
                        "{key} is written into a file that other users can read (mode {:o}); \
                         restrict the file (chmod 600) or read the password with \
                         `{{ env = \"NAME\" }}` or `{{ file = \"PATH\" }}`",
                        mode & 0o777
                    ),
                );
            }
            Some(SecretText::Plain(secret.clone()))
        }
        Some(SecretText::Env(name)) => match environment.var(name) {
            Some(value) => Some(SecretText::Plain(Secret::new(value))),
            None => {
                out.error(
                    &span,
                    format!("{key}: the environment variable `{name}` is not set"),
                );
                ok = false;
                None
            }
        },
        Some(SecretText::File(file)) => {
            let path = match source.directory {
                Some(directory) if file.is_relative() => directory.join(file),
                _ => file.clone(),
            };
            match environment.read_file(&path) {
                Ok(text) => Some(SecretText::Plain(Secret::new(text.trim().to_owned()))),
                Err(error) => {
                    out.error(
                        &span,
                        format!(
                            "{key}: the secret file `{}` cannot be read: {error}",
                            path.display()
                        ),
                    );
                    ok = false;
                    None
                }
            }
        }
    };
    ok.then(|| matter_rs_adapter_mqtt::Config {
        password,
        ..config.clone()
    })
}
