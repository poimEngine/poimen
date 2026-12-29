//! The network helper `poimen-net`: the transport (iroh), the membership of the network, relays,
//! heartbeats and pairing. It runs as its own process, started by the daemon only when the user
//! turns the link on, so the `poimen` binary that daemon, holders and clients share carries none of
//! it. The daemon keeps the data: every read a peer asks for is answered by the daemon, under that
//! peer's grant (`poimen_protocol::netd`).
pub use poimen_net as net;

pub mod clients;
pub mod mesh;
pub mod network;
pub mod server;
pub mod ssh_bridge;
