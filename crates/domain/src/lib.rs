//! Session identity, ownership, topology, access control and lifecycle states. Pure logic: no I/O, no async runtime, no OS or PTY dependency.

pub mod access;
pub mod session;
pub mod topology;
