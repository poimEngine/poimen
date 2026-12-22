//! Session-scoped storage boundary. The holder owns VT state. Storage owns
//! publication and integrity checks and must never retain a borrowed stream.
use std::io::{self, Read, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryReceipt {
    pub bytes: u64,
    pub checksum: u64,
    pub device: u64,
    pub inode: u64,
}

pub type EncodeHistory<'a> = dyn FnMut(&mut dyn Write) -> io::Result<()> + 'a;
pub type DecodeHistory<'a> = dyn FnMut(&mut dyn Read) -> io::Result<()> + 'a;

pub trait HistoryStore: Send + Sync {
    /// Return only after a durable publication and read-back verification.
    fn save(&self, encode: &mut EncodeHistory<'_>) -> io::Result<HistoryReceipt>;
    /// Decode into staging. Success requires a complete, validated stream.
    fn load(&self, receipt: HistoryReceipt, decode: &mut DecodeHistory<'_>) -> io::Result<()>;
    /// Only after installing that exact history, or explicit terminal discard.
    fn retire(&self, receipt: HistoryReceipt) -> io::Result<()>;
}
