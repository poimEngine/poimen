//! Versioned control messages for local session control. Independent of the transport.
//!
//! Wire format: a 4-byte big-endian length followed by that many bytes of UTF-8 JSON.
//! See `docs/protocol/local.md`.

pub mod activity;
pub mod capacity;
pub mod clients;
pub mod coordination;
pub mod delegation;
mod frame;
pub mod holder;
mod message;
pub mod netd;
mod pages;
pub use pages::collect_pages;
pub mod peer;
pub mod ssh;
pub mod terminal;
pub mod v2;
pub mod watch;

pub use activity::SessionActivity;
pub use frame::{FrameError, MAX_FRAME_LEN, read_frame, write_frame};
pub use message::*;

/// Versions this build speaks. The highest version both sides support is used.
pub const SUPPORTED_VERSIONS: &[u32] = &[1];

/// Pick the highest version in both lists, or `None` when there is no overlap.
pub fn negotiate(client_versions: &[u32]) -> Option<u32> {
    client_versions
        .iter()
        .copied()
        .filter(|v| SUPPORTED_VERSIONS.contains(v))
        .max()
}
