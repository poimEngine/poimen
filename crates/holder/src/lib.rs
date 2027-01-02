//! The only crate that owns a PTY or an agent's pipes, and their child processes. Runs as a separate process from the daemon.

pub mod access;
pub mod activity;
pub mod env;
mod history;
pub mod input;
mod journal;
pub mod output;
pub mod process_scope;
pub mod pty;
mod serve;

pub use serve::{Config, serve, serve_frames, serve_frames_with_budget, serve_with_history};
