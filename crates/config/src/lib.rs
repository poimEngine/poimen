//! Versioned TOML configuration and safe resolution of user and project settings.

mod load;
mod resolve;
mod schema;

pub use load::{Current, config_root, load, user_file, user_lua_file, write_default_user_config};
pub use resolve::{Resolved, Source, resolve};
pub use schema::{
    Agents, BorderStyle, Config, ConfigError, KeymapConfig, RgbColor, SCHEMA_VERSION, Session,
    ShellProfile, Terminal, ThemeConfig, ThemePreset, TuiConfig, default_template,
};
