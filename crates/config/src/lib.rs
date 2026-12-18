//! Versioned TOML configuration and safe resolution of user and project settings.

pub mod limits;
mod load;
mod lua;
mod resolve;
mod schema;

pub use limits::{HistoryRetention, MAX_HISTORY_BYTES, PasteDecision, TerminalLimits, explain_key};
pub use load::{
    Current, config_root, load, user_file, user_lua_file, write_default_user_config,
    write_default_user_lua,
};
pub use lua::default_lua_template;
pub use resolve::{Resolved, Source, resolve, resolve_with_lua};
pub use schema::{
    Agents, BorderStyle, Config, ConfigError, KeymapConfig, RgbColor, SCHEMA_VERSION, Session,
    ShellProfile, Terminal, ThemeConfig, ThemePreset, TuiConfig, default_template,
};
