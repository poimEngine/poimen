//! Keyboard-first interactive TUI workspace for Poimen (`ratatui` + `crossterm`).

pub mod accounts_studio;
pub mod activity;
pub mod attention;
mod backend;
pub mod capacity;
mod chat;
pub mod commands;
pub mod config_studio;
pub mod event_loop;
pub mod fanout;
pub mod focus;
pub mod git_changes;
pub mod layout;
pub mod marks;
pub mod mouse;
pub mod network;
pub mod ops_studio;
pub mod patterns_studio;
pub mod persistence;
pub mod plugins;
pub mod remote;
pub mod remote_tree;
pub mod roles_skills_studio;
pub mod selection;
pub mod shortcuts;
pub mod split;
pub mod summary;
pub mod theme;
pub mod work;
pub mod workspace_tree;

pub use backend::run_tui;
