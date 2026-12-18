//! Versioned TOML configuration and safe resolution of user and project settings.

mod load;
mod resolve;
mod schema;

pub use load::{Current, config_root, load, user_file};
pub use resolve::{Resolved, Source, resolve};
pub use schema::{Agents, Config, ConfigError, SCHEMA_VERSION, Session, ShellProfile, Terminal};
