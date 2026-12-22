//! The only crate that owns a PTY and its child processes. Runs as a separate process from the daemon.

pub mod access;
pub mod env;
mod history;
pub mod input;
pub mod output;
pub mod process_scope;
pub mod pty;
mod serve;

pub use serve::{Config, serve, serve_with_history};
