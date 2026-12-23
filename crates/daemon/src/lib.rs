//! Per-user daemon: serves clients and tracks sessions. It starts a holder process but never links the holder crate.

mod access;
pub mod adapters;
mod admission;
mod cleanup;
pub mod controllers;
mod git;
mod holder_client;
mod peer_reads;
pub use peer_reads::PeerReads;
mod queue;
mod reconcile;
mod server;
#[cfg(feature = "net")]
pub use poimen_net as net;
#[cfg(feature = "iroh")]
pub mod mesh;
#[cfg(feature = "iroh")]
pub mod network;
mod store;
mod topology_state;
mod transport;
pub mod watch;

pub use holder_client::{HolderMeta, probe_holder, query_status, read_meta};
pub use reconcile::{ReconcileReport, reconcile};
#[cfg(feature = "iroh")]
pub use server::serve_until_with_mesh;
pub use server::{Config, serve, serve_until, serve_until_with_governor};
pub use store::peers::{Denied, PeerDenied, PeerGrant, valid_peer};
pub use store::{RequestOutcome, RequestReconcileReport, Store, state_db_path};
pub use transport::{
    OwnedSocket, current_uid, default_runtime_dir, ensure_owned_dir, session_dir, sessions_dir,
    socket_path,
};

/// Conditional resource projection failures.
pub use store::{Receipt, ResourceCommand, ResourceError};
pub mod validation;
