//! Keyboard-first interactive TUI workspace for Poimen (`ratatui` + `crossterm`).

mod backend;
pub mod focus;
pub mod layout;
pub mod mouse;
pub mod split;

pub use backend::run_tui;
