//! Scope and incarnation are authenticated from the server context, never
//! decoded from the client's token.
use super::{Error, Scope};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::fmt::Write;

pub(super) struct Signer(Hmac<Sha256>);

/// The position of a cursor and an opaque key for that change. The key is unique per scope,
/// incarnation and position, and is too short to be used as a cursor.
pub(crate) fn change_key(cursor: &str) -> Option<(u64, &str)> {
    let seq = u64::from_str_radix(cursor.get(..16)?, 16).ok()?;
    Some((seq, cursor.get(..48)?))
}

impl Signer {
    pub fn new(key: &[u8], scope: &Scope) -> Result<Self, Error> {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).map_err(|_| Error::Storage)?;
        mac.update(b"poimen/watch/v1\0");
        mac.update(&serde_json::to_vec(scope).map_err(|_| Error::InvalidDocument)?);
        Ok(Self(mac))
    }

    fn at(&self, incarnation: &str, seq: u64) -> Hmac<Sha256> {
        let mut mac = self.0.clone();
        mac.update(incarnation.as_bytes());
        mac.update(&seq.to_be_bytes());
        mac
    }

    pub fn sign(&self, incarnation: &str, seq: u64) -> String {
        let mut out = format!("{seq:016x}");
        for byte in self.at(incarnation, seq).finalize().into_bytes() {
            write!(&mut out, "{byte:02x}").expect("String write");
        }
        out
    }

    pub fn verify(&self, incarnation: &str, cursor: &str) -> Result<u64, Error> {
        if cursor.len() != 80 || !cursor.is_ascii() {
            return Err(Error::CursorExpired);
        }
        let seq = u64::from_str_radix(&cursor[..16], 16).map_err(|_| Error::CursorExpired)?;
        let mut tag = [0; 32];
        for (byte, start) in tag.iter_mut().zip((16..80).step_by(2)) {
            *byte = u8::from_str_radix(&cursor[start..start + 2], 16)
                .map_err(|_| Error::CursorExpired)?;
        }
        self.at(incarnation, seq)
            .verify_slice(&tag)
            .map_err(|_| Error::CursorExpired)?;
        Ok(seq)
    }
}
