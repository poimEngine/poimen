use serde::{Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};

/// Largest accepted payload. Control messages are small; terminal bytes will use their own channel.
pub const MAX_FRAME_LEN: usize = 64 * 1024;

#[derive(Debug)]
pub enum FrameError {
    /// The peer closed the stream before a new frame started.
    Closed,
    /// The declared or produced payload is larger than `MAX_FRAME_LEN`. The stream cannot be resynchronized.
    TooLarge(usize),
    Io(io::Error),
    Json(serde_json::Error),
}

impl From<io::Error> for FrameError {
    fn from(e: io::Error) -> Self {
        FrameError::Io(e)
    }
}

pub fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> Result<(), FrameError> {
    let payload = serde_json::to_vec(msg).map_err(FrameError::Json)?;
    if payload.len() > MAX_FRAME_LEN {
        return Err(FrameError::TooLarge(payload.len()));
    }
    w.write_all(&(payload.len() as u32).to_be_bytes())?;
    w.write_all(&payload)?;
    w.flush()?;
    Ok(())
}

/// Read one frame. The length is checked before any payload buffer is allocated.
pub fn read_frame<R: Read, T: DeserializeOwned>(r: &mut R) -> Result<T, FrameError> {
    let mut head = [0u8; 4];
    match r.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(FrameError::Closed),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(head) as usize;
    if len > MAX_FRAME_LEN {
        return Err(FrameError::TooLarge(len));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    serde_json::from_slice(&payload).map_err(FrameError::Json)
}
