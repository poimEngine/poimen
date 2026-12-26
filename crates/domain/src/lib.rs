//! Session identity, ownership, topology, access control, inter-agent bus and lifecycle states. Pure logic: no I/O, no async runtime, no OS or PTY dependency.

pub mod access;
pub mod bus;
pub mod flow;
pub mod lifecycle;
pub mod placement;
pub mod resource;
pub mod session;
pub mod thread;
pub mod topology;
pub mod validation;
