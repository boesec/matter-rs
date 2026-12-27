//! The configuration of one process adapter instance: the program and how it is started.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use matter_rs_engine::Secret;
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::Deserialize;

/// The most arguments a program is started with.
pub const MAX_ARGS: usize = 256;
/// The most environment variables a program is started with.
pub const MAX_ENV: usize = 256;
/// The longest argument, variable name or variable value, in bytes.
pub const MAX_TEXT_BYTES: usize = 32_768;

/// The keys of an `[adapters.<id>]` table with `kind = "process"`.
///
/// The service starts the program itself, without a shell, and talks to it over its standard
/// input and output; the contract is `doc/process-adapter.md`. The program runs as the user of
/// the service. It gets no environment besides the variables named here and no open file
/// besides its three standard streams.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The program: the absolute path of an executable file. It is started directly, never
    /// through a shell, so there is no search path, no expansion and no redirection; a script
    /// is started by naming its interpreter here and the script in `args`.
    pub command: PathBuf,
    /// The arguments of the program, each handed over as it is written. Do not put secrets
    /// here: other users of the machine can see the arguments of a running program.
    #[serde(default)]
    #[schemars(length(max = 256))]
    pub args: Vec<String>,
    /// The environment of the program: these variables and no others. Nothing is inherited
    /// from the service, not even `PATH` or `HOME`. Every value is treated as a secret: write
    /// it here, or read it with `{ env = "NAME" }` (a variable of the service) or
    /// `{ file = "PATH" }`.
    #[serde(default)]
    pub env: BTreeMap<String, SecretValue>,
    /// The working directory of the program: an absolute path. Without the key the program
    /// starts in the working directory of the service.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
}

/// One thing that is wrong with a [`Config`], at the key it concerns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigIssue {
    /// The key of the adapter table.
    pub key: &'static str,
    /// What is wrong, as a sentence fragment that follows the key. It repeats no value of
    /// `env`.
    pub message: String,
}

impl Config {
    /// Checks the rules the schema cannot express; empty when the configuration is usable.
    ///
    /// The checks look at the text only: whether the program exists is seen when it is
    /// started, so that a configuration can be checked on another machine.
    #[must_use]
    pub fn check(&self) -> Vec<ConfigIssue> {
        let mut issues = Vec::new();
        let mut issue = |key: &'static str, message: String| {
            issues.push(ConfigIssue { key, message });
        };
        if let Some(problem) = path_problem(&self.command) {
            issue("command", problem);
        }
        if self.args.len() > MAX_ARGS {
            issue("args", format!("has more than {MAX_ARGS} arguments"));
        }
        for (index, argument) in self.args.iter().enumerate() {
            if let Some(problem) = text_problem(argument) {
                issue("args", format!("argument {} {problem}", index + 1));
            }
        }
        if self.env.len() > MAX_ENV {
            issue("env", format!("has more than {MAX_ENV} variables"));
        }
        for (name, value) in &self.env {
            if name.is_empty() || name.contains('=') {
                issue(
                    "env",
                    String::from("has a variable whose name is empty or contains `=`"),
                );
            } else if let Some(problem) = text_problem(name) {
                issue("env", format!("has a variable whose name {problem}"));
            } else if let Some(problem) = value
                .plain()
                .and_then(|secret| text_problem(secret.expose()))
            {
                // The name is no secret; the value is, so only its problem is named.
                issue("env", format!("variable `{name}`: the value {problem}"));
            }
        }
        if let Some(problem) = self.cwd.as_deref().and_then(path_problem) {
            issue("cwd", problem);
        }
        issues
    }
}

/// Why a path cannot be used, if so.
fn path_problem(path: &Path) -> Option<String> {
    if path.as_os_str().is_empty() {
        return Some(String::from("is empty"));
    }
    if !path.is_absolute() {
        return Some(String::from(
            "must be an absolute path: nothing is searched for and no shell is involved",
        ));
    }
    path.to_str()
        .and_then(text_problem)
        .map(|problem| format!("{problem} (as a path)"))
}

/// Why a text cannot be handed to a program, if so.
fn text_problem(text: &str) -> Option<String> {
    if text.contains('\0') {
        return Some(String::from("contains a NUL character"));
    }
    (text.len() > MAX_TEXT_BYTES).then(|| format!("is longer than {MAX_TEXT_BYTES} bytes"))
}

/// The value of an environment variable as the configuration file writes it: the text itself,
/// or where to read it.
///
/// The configuration loader resolves the `env` and `file` forms into [`SecretValue::Plain`]
/// before the adapter sees the configuration; the adapter's factory refuses a configuration
/// with a value that is still unresolved. The `Debug` output never shows the text.
#[derive(Clone, PartialEq, Eq)]
pub enum SecretValue {
    /// The text itself.
    Plain(Secret<String>),
    /// The name of an environment variable of the service that holds the text.
    Env(String),
    /// The path of a file that holds the text; surrounding whitespace is ignored.
    File(PathBuf),
}

impl SecretValue {
    /// The resolved text, or `None` for a source that the loader has not resolved yet.
    #[must_use]
    pub fn plain(&self) -> Option<&Secret<String>> {
        match self {
            Self::Plain(secret) => Some(secret),
            Self::Env(_) | Self::File(_) => None,
        }
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plain(secret) => f.debug_tuple("Plain").field(secret).finish(),
            Self::Env(name) => f.debug_tuple("Env").field(name).finish(),
            Self::File(path) => f.debug_tuple("File").field(path).finish(),
        }
    }
}

/// The three forms of a value in the file.
#[derive(Deserialize)]
#[serde(untagged)]
enum ValueForm {
    Plain(String),
    Env(EnvSource),
    File(FileSource),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvSource {
    env: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileSource {
    file: PathBuf,
}

impl<'de> Deserialize<'de> for SecretValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // The error of an untagged enum repeats nothing of the input.
        Ok(match ValueForm::deserialize(deserializer)? {
            ValueForm::Plain(text) => Self::Plain(Secret::new(text)),
            ValueForm::Env(EnvSource { env }) => Self::Env(env),
            ValueForm::File(FileSource { file }) => Self::File(file),
        })
    }
}

impl JsonSchema for SecretValue {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SecretValue".into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "A secret value: the text itself, `{ env = \"NAME\" }` to read it from \
                            an environment variable of the service, or `{ file = \"PATH\" }` to \
                            read it from a file (surrounding whitespace is ignored).",
            "anyOf": [
                { "type": "string" },
                {
                    "type": "object",
                    "properties": {
                        "env": {
                            "type": "string",
                            "description": "Name of the environment variable that holds the value."
                        }
                    },
                    "required": ["env"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {
                        "file": {
                            "type": "string",
                            "description": "Path of the file that holds the value."
                        }
                    },
                    "required": ["file"],
                    "additionalProperties": false
                }
            ]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, MAX_ARGS, MAX_TEXT_BYTES, SecretValue};

    const SECRET: &str = "hunter2-token";

    fn parse(text: &str) -> Config {
        toml::from_str(text).expect("the section parses")
    }

    #[cfg(unix)]
    #[test]
    fn a_full_section_parses() {
        let config = parse(&format!(
            "command = \"/usr/bin/python3\"\nargs = [\"-u\", \"/opt/lamp.py\"]\ncwd = \"/opt\"\n\
             [env]\nTOKEN = \"{SECRET}\"\nHOME = {{ env = \"HOME\" }}\nKEY = {{ file = \"key\" }}\n"
        ));
        assert_eq!(config.command.to_str(), Some("/usr/bin/python3"));
        assert_eq!(config.args, ["-u", "/opt/lamp.py"]);
        assert_eq!(config.cwd.as_deref().and_then(|p| p.to_str()), Some("/opt"));
        assert_eq!(
            config.env["TOKEN"].plain().map(|s| s.expose().as_str()),
            Some(SECRET)
        );
        assert_eq!(config.env["HOME"], SecretValue::Env("HOME".into()));
        assert_eq!(config.env["KEY"], SecretValue::File("key".into()));
        assert!(config.env["HOME"].plain().is_none());
        assert!(config.check().is_empty(), "{:?}", config.check());
    }

    #[cfg(unix)]
    #[test]
    fn only_the_command_is_required_and_unknown_keys_are_refused() {
        let config = parse("command = \"/bin/true\"\n");
        assert!(config.args.is_empty() && config.env.is_empty() && config.cwd.is_none());
        assert!(toml::from_str::<Config>("args = []\n").is_err());
        assert!(toml::from_str::<Config>("command = \"/bin/true\"\nshell = true\n").is_err());
        // A value is a text or one of the two sources, nothing else.
        for value in ["1", "{ env = \"A\", file = \"b\" }", "{ other = \"x\" }"] {
            let text = format!("command = \"/bin/true\"\n[env]\nA = {value}\n");
            assert!(toml::from_str::<Config>(&text).is_err(), "{value}");
        }
    }

    #[test]
    fn the_value_of_a_variable_is_never_printed() {
        let config = parse(&format!(
            "command = \"/bin/true\"\n[env]\nTOKEN = \"{SECRET}\"\n"
        ));
        let printed = format!("{config:?}");
        assert!(!printed.contains(SECRET), "{printed}");
        assert!(printed.contains("TOKEN"), "{printed}");
    }

    #[test]
    fn check_names_what_cannot_be_used() {
        let keys = |text: &str| -> Vec<&'static str> {
            parse(text)
                .check()
                .into_iter()
                .map(|issue| issue.key)
                .collect()
        };
        assert_eq!(keys("command = \"lamp.py\"\n"), ["command"]);
        assert_eq!(keys("command = \"\"\n"), ["command"]);
        assert_eq!(
            keys("command = \"./lamp\"\ncwd = \"work\"\n"),
            ["command", "cwd"]
        );

        let mut config = parse("command = \"lamp\"\n");
        config.command = std::env::temp_dir().join("lamp");
        assert!(config.check().is_empty());
        config.args = vec![String::from("a\0b")];
        assert_eq!(config.check()[0].key, "args");
        assert!(config.check()[0].message.contains("argument 1"));
        config.args = vec![String::new(); MAX_ARGS + 1];
        assert_eq!(config.check().len(), 1);
        config.args = vec!["x".repeat(MAX_TEXT_BYTES + 1)];
        assert_eq!(config.check().len(), 1);
        config.args.clear();

        for name in ["", "A=B", "A\0"] {
            let mut config = config.clone();
            config.env.insert(
                name.into(),
                SecretValue::Plain(matter_rs_engine::Secret::new("v".into())),
            );
            let issues = config.check();
            assert_eq!(issues.len(), 1, "{name:?}");
            assert_eq!(issues[0].key, "env");
        }
    }

    #[test]
    fn a_refused_value_is_not_repeated() {
        let mut config = parse("command = \"lamp\"\n");
        config.command = std::env::temp_dir().join("lamp");
        config.env.insert(
            "TOKEN".into(),
            SecretValue::Plain(matter_rs_engine::Secret::new(format!("{SECRET}\0"))),
        );
        let issues = config.check();
        assert_eq!(issues.len(), 1);
        assert!(issues[0].message.contains("`TOKEN`"), "{issues:?}");
        assert!(!format!("{issues:?}").contains(SECRET), "{issues:?}");
    }
}
