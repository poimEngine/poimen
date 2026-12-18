//! Schema version 1. The `raw` module holds the serde shapes; callers only see validated values.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;

pub const SCHEMA_VERSION: u32 = 1;

const MAX_SCROLLBACK_LINES: u32 = 1_000_000;
const MAX_PASTE_BYTES: u32 = 16 * 1024 * 1024;
const MAX_CONCURRENT_SESSIONS: u32 = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub session: Session,
    pub agents: Agents,
    pub terminal: Terminal,
    pub shell_profiles: BTreeMap<String, ShellProfile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub default_shell_profile: Option<String>,
    /// Sessions that may run at once, 1..=256.
    pub max_concurrent: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agents {
    pub default_provider: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terminal {
    /// Lines kept per terminal, 0..=1_000_000.
    pub scrollback_lines: u32,
    /// Largest single paste in bytes, 1..=16_777_216.
    pub max_paste_bytes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellProfile {
    pub program: String,
    /// Passed to the program one by one; never joined into a shell string.
    pub args: Vec<String>,
}

/// A problem in one configuration file. `Display` names the file and, when known, the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub file: String,
    pub key: Option<String>,
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.key {
            Some(k) => write!(f, "{}: {k}: {}", self.file, self.message),
            None => write!(f, "{}: {}", self.file, self.message),
        }
    }
}

impl std::error::Error for ConfigError {}

mod raw {
    use super::*;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Root {
        /// Checked earlier by `VersionProbe`; kept so unknown-key detection still accepts it.
        #[serde(rename = "schema_version")]
        pub _schema_version: u32,
        #[serde(default)]
        pub session: RawSession,
        #[serde(default)]
        pub agents: RawAgents,
        #[serde(default)]
        pub terminal: RawTerminal,
        #[serde(default)]
        pub shell_profiles: BTreeMap<String, RawProfile>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawSession {
        pub default_shell_profile: Option<String>,
        pub max_concurrent: Option<u32>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawAgents {
        pub default_provider: Option<String>,
    }

    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    pub struct RawTerminal {
        pub scrollback_lines: Option<u32>,
        pub max_paste_bytes: Option<u32>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct RawProfile {
        pub program: String,
        #[serde(default)]
        pub args: Vec<String>,
    }
}

/// Only reads `schema_version`, so an unsupported version gets a clear error instead of unknown-key noise.
#[derive(Deserialize)]
struct VersionProbe {
    schema_version: Option<toml::Value>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            session: Session {
                default_shell_profile: None,
                max_concurrent: 32,
            },
            agents: Agents {
                default_provider: None,
            },
            terminal: Terminal {
                scrollback_lines: 10_000,
                max_paste_bytes: 256 * 1024,
            },
            shell_profiles: BTreeMap::new(),
        }
    }
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Config {
    /// Parse and validate one document. `file` is only used in diagnostics.
    pub fn parse(text: &str, file: &str) -> Result<Config, ConfigError> {
        let err = |key: Option<&str>, message: String| ConfigError {
            file: file.to_owned(),
            key: key.map(str::to_owned),
            message,
        };

        let probe: VersionProbe = toml::from_str(text).map_err(|e| err(None, e.to_string()))?;
        match probe.schema_version {
            None => {
                return Err(err(
                    Some("schema_version"),
                    format!("missing; this build supports {SCHEMA_VERSION}"),
                ));
            }
            Some(toml::Value::Integer(v)) if v == i64::from(SCHEMA_VERSION) => {}
            Some(v) => {
                return Err(err(
                    Some("schema_version"),
                    format!("unsupported value {v}; this build supports {SCHEMA_VERSION}"),
                ));
            }
        }

        let root: raw::Root = toml::from_str(text).map_err(|e| err(None, e.to_string()))?;
        let defaults = Config::default();

        let max_concurrent = root
            .session
            .max_concurrent
            .unwrap_or(defaults.session.max_concurrent);
        if !(1..=MAX_CONCURRENT_SESSIONS).contains(&max_concurrent) {
            return Err(err(
                Some("session.max_concurrent"),
                format!("{max_concurrent} is out of range 1..={MAX_CONCURRENT_SESSIONS}"),
            ));
        }
        let scrollback_lines = root
            .terminal
            .scrollback_lines
            .unwrap_or(defaults.terminal.scrollback_lines);
        if scrollback_lines > MAX_SCROLLBACK_LINES {
            return Err(err(
                Some("terminal.scrollback_lines"),
                format!("{scrollback_lines} is out of range 0..={MAX_SCROLLBACK_LINES}"),
            ));
        }
        let max_paste_bytes = root
            .terminal
            .max_paste_bytes
            .unwrap_or(defaults.terminal.max_paste_bytes);
        if !(1..=MAX_PASTE_BYTES).contains(&max_paste_bytes) {
            return Err(err(
                Some("terminal.max_paste_bytes"),
                format!("{max_paste_bytes} is out of range 1..={MAX_PASTE_BYTES}"),
            ));
        }

        let mut shell_profiles = BTreeMap::new();
        for (name, p) in root.shell_profiles {
            let key = format!("shell_profiles.{name}");
            if !valid_name(&name) {
                return Err(err(
                    Some(&key),
                    "profile names use 1..=64 letters, digits, '-' or '_'".into(),
                ));
            }
            if p.program.is_empty() || p.program.contains('\0') {
                return Err(err(
                    Some(&format!("{key}.program")),
                    "must be a non-empty path without NUL".into(),
                ));
            }
            if p.args.iter().any(|a| a.contains('\0')) {
                return Err(err(
                    Some(&format!("{key}.args")),
                    "arguments must not contain NUL".into(),
                ));
            }
            shell_profiles.insert(
                name,
                ShellProfile {
                    program: p.program,
                    args: p.args,
                },
            );
        }

        if let Some(name) = &root.session.default_shell_profile
            && !shell_profiles.contains_key(name)
        {
            return Err(err(
                Some("session.default_shell_profile"),
                format!("unknown profile {name:?}"),
            ));
        }
        if let Some(p) = &root.agents.default_provider
            && !valid_name(p)
        {
            return Err(err(
                Some("agents.default_provider"),
                "provider ids use 1..=64 letters, digits, '-' or '_'".into(),
            ));
        }

        Ok(Config {
            session: Session {
                default_shell_profile: root.session.default_shell_profile,
                max_concurrent,
            },
            agents: Agents {
                default_provider: root.agents.default_provider,
            },
            terminal: Terminal {
                scrollback_lines,
                max_paste_bytes,
            },
            shell_profiles,
        })
    }
}
