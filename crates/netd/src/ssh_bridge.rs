//! The helper's half of an SSH tunnel: between the bytes of the iroh stream (the peer's `open`, the
//! host's answer, then the SSH connection raw) and the daemon's door (the same two messages, then
//! `Chunk`s). It decides nothing: the daemon answers every `open`, and the only thing the helper
//! adds is turning the daemon's `stop` into the code the stream ends with.
use poimen_protocol::netd::{DoorConfig, DoorHello, DoorKind};
use poimen_protocol::ssh::{Chunk, FromHost, MAX_CHUNK_BYTES, Refusal, ToHost};
use poimen_protocol::{read_frame, write_frame};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Duration;

/// How long a peer has to send its first message.
const FIRST_MESSAGE: Duration = Duration::from_secs(10);

/// What the transport calls for each SSH stream a listed peer opens: a connection to the daemon's
/// door that starts with the secret and the id the transport authenticated for the peer.
pub fn connector(door: DoorConfig) -> poimen_net::iroh_transport::SshConnector {
    Arc::new(move |peer: &str, raw: UnixStream| {
        let mut to_door = UnixStream::connect(&door.path).ok()?;
        write_frame(
            &mut to_door,
            &DoorHello {
                token: door.token.clone(),
                peer: peer.to_owned(),
                kind: DoorKind::Ssh,
            },
        )
        .ok()?;
        bridge(raw, to_door)
    })
}

/// Carry one tunnel until it ends. Returns the code the stream must be reset with when the daemon
/// ended it on purpose (grant taken back, host stopping), `None` when it just ended.
pub fn bridge(raw: UnixStream, door: UnixStream) -> Option<u32> {
    let (mut from_peer, mut to_peer) = (raw.try_clone().ok()?, raw);
    let (mut from_door, mut to_door) = (door.try_clone().ok()?, door);
    let _ = from_peer.set_read_timeout(Some(FIRST_MESSAGE));
    let Ok(open) = read_frame::<_, ToHost>(&mut from_peer) else {
        let _ = write_frame(
            &mut to_peer,
            &FromHost::Refused {
                reason: Refusal::Malformed,
            },
        );
        return None;
    };
    let _ = from_peer.set_read_timeout(None);
    write_frame(&mut to_door, &open).ok()?;
    let answer = match read_frame::<_, FromHost>(&mut from_door) {
        Ok(a) => a,
        Err(_) => FromHost::Refused {
            reason: Refusal::Unavailable,
        },
    };
    write_frame(&mut to_peer, &answer).ok()?;
    if !matches!(answer, FromHost::Opened {}) {
        return None;
    }

    // The peer to the door.
    let mut up_door = to_door.try_clone().ok()?;
    let up = std::thread::spawn(move || {
        let mut buf = vec![0u8; MAX_CHUNK_BYTES];
        loop {
            match from_peer.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let data = buf[..n].to_vec();
                    if write_frame(&mut up_door, &Chunk::Data { data }).is_err() {
                        break;
                    }
                }
            }
        }
        // The daemon reads the end of the stream as the peer leaving.
        let _ = up_door.shutdown(Shutdown::Write);
    });

    // The door to the peer.
    let mut code = None;
    while let Ok(chunk) = read_frame::<_, Chunk>(&mut from_door) {
        match chunk {
            Chunk::Data { data } => {
                if to_peer.write_all(&data).is_err() {
                    break;
                }
            }
            Chunk::Stop { reason } => {
                code = reason.code();
                break;
            }
        }
    }
    let _ = to_peer.shutdown(Shutdown::Both);
    let _ = to_door.shutdown(Shutdown::Both);
    let _ = up.join();
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use poimen_protocol::ssh::{STOP_REVOKED, Stop};

    /// A fake daemon on the other end of `door`: answers the open and then follows `script`.
    fn daemon(answer: FromHost, script: impl FnOnce(UnixStream) + Send + 'static) -> UnixStream {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            let _: ToHost = read_frame(&mut theirs).unwrap();
            write_frame(&mut theirs, &answer).unwrap();
            script(theirs);
        });
        ours
    }

    fn frames(peer: &mut UnixStream) -> FromHost {
        read_frame(peer).unwrap()
    }

    #[test]
    fn bytes_go_both_ways_raw_on_the_peer_side_and_in_chunks_on_the_door_side() {
        let door = daemon(FromHost::Opened {}, |mut d| {
            let Chunk::Data { data } = read_frame(&mut d).unwrap() else {
                panic!("not data")
            };
            let mut back = data.clone();
            back.reverse();
            write_frame(&mut d, &Chunk::Data { data: back }).unwrap();
            // The peer leaving ends the conversation.
            assert!(read_frame::<_, Chunk>(&mut d).is_err());
            write_frame(
                &mut d,
                &Chunk::Stop {
                    reason: Stop::Ended,
                },
            )
            .unwrap();
        });
        let (mut peer, raw) = UnixStream::pair().unwrap();
        let run = std::thread::spawn(move || bridge(raw, door));
        write_frame(&mut peer, &ToHost::Open {}).unwrap();
        assert_eq!(frames(&mut peer), FromHost::Opened {});
        peer.write_all(b"SSH-2.0-abc").unwrap();
        let mut back = [0u8; 11];
        peer.read_exact(&mut back).unwrap();
        assert_eq!(&back, b"cba-0.2-HSS");
        peer.shutdown(Shutdown::Write).unwrap();
        assert_eq!(run.join().unwrap(), None);
    }

    #[test]
    fn a_stop_from_the_daemon_becomes_the_code_the_stream_ends_with() {
        let door = daemon(FromHost::Opened {}, |mut d| {
            write_frame(
                &mut d,
                &Chunk::Stop {
                    reason: Stop::Revoked,
                },
            )
            .unwrap();
        });
        let (mut peer, raw) = UnixStream::pair().unwrap();
        let run = std::thread::spawn(move || bridge(raw, door));
        write_frame(&mut peer, &ToHost::Open {}).unwrap();
        assert_eq!(frames(&mut peer), FromHost::Opened {});
        assert_eq!(run.join().unwrap(), Some(STOP_REVOKED));
        let mut rest = Vec::new();
        peer.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty());
    }

    #[test]
    fn a_refusal_is_passed_on_and_no_bytes_follow() {
        let door = daemon(
            FromHost::Refused {
                reason: Refusal::NoAccess,
            },
            |_| {},
        );
        let (mut peer, raw) = UnixStream::pair().unwrap();
        let run = std::thread::spawn(move || bridge(raw, door));
        write_frame(&mut peer, &ToHost::Open {}).unwrap();
        assert_eq!(
            frames(&mut peer),
            FromHost::Refused {
                reason: Refusal::NoAccess
            }
        );
        assert_eq!(run.join().unwrap(), None);
    }

    #[test]
    fn a_first_message_that_is_not_an_open_never_reaches_the_daemon() {
        let (door, mut daemon_end) = UnixStream::pair().unwrap();
        let (mut peer, raw) = UnixStream::pair().unwrap();
        let run = std::thread::spawn(move || bridge(raw, door));
        write_frame(
            &mut peer,
            &serde_json::json!({"type":"open","host":"10.0.0.1"}),
        )
        .unwrap();
        assert_eq!(
            frames(&mut peer),
            FromHost::Refused {
                reason: Refusal::Malformed
            }
        );
        assert_eq!(run.join().unwrap(), None);
        // Nothing was forwarded: the door only sees the end.
        assert!(read_frame::<_, ToHost>(&mut daemon_end).is_err());
    }
}
