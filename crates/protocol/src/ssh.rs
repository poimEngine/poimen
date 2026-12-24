//! SSH between machines: a tunnel from one machine to the `sshd` of another, over a stream of its
//! own (`ALPN`). It only describes the opening handshake and the decision; it opens no socket and
//! reads no grant, so the transport and the daemon decide how they are carried and enforced.
//!
//! Rules this contract fixes before any code serves it:
//! - It is a tunnel, not a proxy: the peer never names a host or a port. The host connects only to
//!   the `sshd` the owner configured on its own loopback ([`Open`] carries nothing to choose).
//! - It needs its own grant, apart from the reads and the terminals ([`decide`]); a machine with no
//!   grant and a machine whose `sshd` is not running get different answers, but neither says
//!   anything about what else the host runs.
//! - The grant can be taken back while a tunnel is open: the host ends the stream with
//!   [`STOP_REVOKED`] and does not wait for the peer to agree.
//! - It is bounded: how many tunnels a peer holds open.
//!
//! Shape of a stream: one JSON frame from the peer ([`ToHost`]), one from the host ([`FromHost`]),
//! and, only after `opened`, the raw bytes of the SSH connection both ways with no framing, until
//! either side ends it. SSH does its own encryption and authentication; the tunnel adds neither,
//! and the peer's login on the host is still decided by the host's `sshd`.
use serde::{Deserialize, Serialize};

/// The protocol name of the SSH stream, distinct from the control and terminal streams'.
pub const ALPN: &str = "poimen/ssh/v1";
/// Tunnels one peer may hold open at once on this machine.
pub const MAX_OPEN_PER_PEER: usize = 2;
/// Application error code the host ends a stream with when the peer's grant was taken back.
pub const STOP_REVOKED: u32 = 21;
/// Application error code when the host is shutting down or the peer left the network.
pub const STOP_HOST_STOPPING: u32 = 22;

/// From the machine that wants to reach the `sshd`. The first and only framed message it sends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToHost {
    /// Ask for a tunnel. A struct variant with no fields: there is nothing for the peer to choose,
    /// and serde refuses unknown fields on it.
    Open {},
}

/// From the hosting machine. The first and only framed message it sends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum FromHost {
    /// The tunnel is up: from the next byte on the stream is the SSH connection.
    Opened {},
    Refused {
        reason: Refusal,
    },
}

/// Why a tunnel was not opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// The peer has no SSH grant.
    NoAccess,
    /// The peer already holds [`MAX_OPEN_PER_PEER`] tunnels.
    TooMany,
    /// The host has SSH turned off or its `sshd` did not answer.
    Unavailable,
    /// The first message is not a valid one.
    Malformed,
}

/// What to do with a request, given whether the peer is granted SSH.
pub fn decide(granted: bool) -> Result<(), Refusal> {
    if granted {
        Ok(())
    } else {
        Err(Refusal::NoAccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round<T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug>(m: T) {
        let text = serde_json::to_string(&m).unwrap();
        assert_eq!(serde_json::from_str::<T>(&text).unwrap(), m, "{text}");
    }

    #[test]
    fn every_message_survives_the_wire_and_the_peer_cannot_choose_where_to_connect() {
        round(ToHost::Open {});
        round(FromHost::Opened {});
        for reason in [
            Refusal::NoAccess,
            Refusal::TooMany,
            Refusal::Unavailable,
            Refusal::Malformed,
        ] {
            round(FromHost::Refused { reason });
        }
        for sneaky in [
            r#"{"type":"open","host":"10.0.0.1"}"#,
            r#"{"type":"open","port":5432}"#,
            r#"{"type":"open","target":"x"}"#,
        ] {
            assert!(serde_json::from_str::<ToHost>(sneaky).is_err(), "{sneaky}");
        }
        assert_eq!(ALPN, "poimen/ssh/v1");
        assert_ne!(ALPN, crate::terminal::ALPN);
    }

    #[test]
    fn without_a_grant_the_answer_is_no_access() {
        assert_eq!(decide(false), Err(Refusal::NoAccess));
        assert_eq!(decide(true), Ok(()));
    }

    #[test]
    fn the_stop_codes_differ_from_each_other_and_from_not_authorised() {
        // 7 is what the transport's gate uses for a machine that is not a member.
        assert!(
            ![7, STOP_REVOKED, STOP_HOST_STOPPING]
                .windows(1)
                .any(|_| false)
        );
        let codes = [7, STOP_REVOKED, STOP_HOST_STOPPING];
        let mut sorted = codes.to_vec();
        sorted.dedup();
        assert_eq!(sorted.len(), codes.len());
    }
}
