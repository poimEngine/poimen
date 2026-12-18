//! Versioned TOML configuration and safe resolution of user and project settings.

mod schema;

pub use schema::{Agents, Config, ConfigError, SCHEMA_VERSION, Session, ShellProfile, Terminal};
