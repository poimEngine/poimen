//! The host side of an SSH tunnel from another machine (`poimen_protocol::ssh`).
//!
//! One conversation per stream: the first message asks for a tunnel, the answer says whether the
//! peer may have one, and then the bytes of the SSH connection flow between the peer and this
//! machine's `sshd` until either side ends it. Everything that decides is here and in the daemon's
//! store; the transport only carries bytes:
//! - the peer never says where to connect: the port comes from the owner's configuration and the
//!   address is always loopback;
//! - the grant is read when the tunnel opens and again whenever `peer_epoch` moves, so taking it
//!   back cuts the tunnel within a fraction of a second, also when it is quiet;
//! - a machine with no grant gets the same refusal whatever is listening on the port.
use poimen_protocol::ssh::{
    Chunk, FromHost, MAX_CHUNK_BYTES, MAX_OPEN_PER_PEER, Refusal, Stop, ToHost, decide,
};
use poimen_protocol::{FrameError, read_frame, write_frame};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// How often an open tunnel looks at whether the peer's grant moved while it is quiet.
const WATCH_EVERY: Duration = Duration::from_millis(200);
/// How long a peer has to send its first message.
const FIRST_MESSAGE: Duration = Duration::from_secs(10);
/// How long the `sshd` has to accept the connection.
const CONNECT: Duration = Duration::from_secs(3);

/// What the host needs from the daemon. A trait so the conversation can be tested without one.
pub trait Env: Send + Sync + 'static {
    /// Whether `peer` may tunnel to this machine's `sshd`.
    fn granted(&self, peer: &str) -> io::Result<bool>;
    /// A number that changes whenever any peer's access changes.
    fn epoch(&self) -> io::Result<u64>;
    /// The port of the `sshd` on loopback, from the owner's configuration; `None` when SSH is off.
    fn port(&self) -> Option<u16>;
}

pub struct Host<E: Env> {
    env: Arc<E>,
    open: Mutex<HashMap<String, usize>>,
}

/// One open tunnel: who ends it first says why, and only once.
struct Tunnel {
    out: Mutex<UnixStream>,
    sshd: TcpStream,
    done: AtomicBool,
}

impl Tunnel {
    fn send(&self, chunk: &Chunk) -> bool {
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        write_frame(&mut *out, chunk).is_ok()
    }

    /// End the tunnel with a reason, once. Shutting the sockets wakes the threads reading from them.
    fn stop(&self, reason: Stop) {
        if !self.done.swap(true, Ordering::SeqCst) {
            self.send(&Chunk::Stop { reason });
            let _ = self.sshd.shutdown(Shutdown::Both);
            let out = self.out.lock().unwrap_or_else(|e| e.into_inner());
            let _ = out.shutdown(Shutdown::Both);
        }
    }
}

impl<E: Env> Host<E> {
    pub fn new(env: Arc<E>) -> Arc<Self> {
        Arc::new(Self {
            env,
            open: Mutex::new(HashMap::new()),
        })
    }

    /// Tunnels `peer` holds open now.
    #[cfg(test)]
    fn open_count(&self, peer: &str) -> usize {
        self.open
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(peer)
            .copied()
            .unwrap_or(0)
    }

    /// Serve one stream until it ends. `client` is the door connection, already past its hello.
    pub fn serve(self: &Arc<Self>, peer: &str, mut client: UnixStream) {
        let Ok(mut reader) = client.try_clone() else {
            return;
        };
        let _ = reader.set_read_timeout(Some(FIRST_MESSAGE));
        let refuse = |client: &mut UnixStream, reason: Refusal| {
            let _ = write_frame(client, &FromHost::Refused { reason });
            let _ = client.shutdown(Shutdown::Both);
        };
        match read_frame::<_, ToHost>(&mut reader) {
            Ok(ToHost::Open {}) => {}
            Err(_) => return refuse(&mut client, Refusal::Malformed),
        }
        // The epoch is taken before the grant is read: a change from here on is always seen.
        let (Ok(epoch), Ok(granted)) = (self.env.epoch(), self.env.granted(peer)) else {
            return refuse(&mut client, Refusal::NoAccess);
        };
        if let Err(r) = decide(granted) {
            return refuse(&mut client, r);
        }
        let Some(_slot) = Slot::take(self, peer) else {
            return refuse(&mut client, Refusal::TooMany);
        };
        let Some(port) = self.env.port() else {
            return refuse(&mut client, Refusal::Unavailable);
        };
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let Ok(sshd) = TcpStream::connect_timeout(&addr, CONNECT) else {
            return refuse(&mut client, Refusal::Unavailable);
        };
        let _ = sshd.set_nodelay(true);
        let (Ok(mut from_sshd), Ok(mut to_sshd), Ok(out)) =
            (sshd.try_clone(), sshd.try_clone(), client.try_clone())
        else {
            return refuse(&mut client, Refusal::Unavailable);
        };
        if write_frame(&mut client, &FromHost::Opened {}).is_err() {
            return;
        }
        let _ = reader.set_read_timeout(None);
        let tunnel = Arc::new(Tunnel {
            out: Mutex::new(out),
            sshd,
            done: AtomicBool::new(false),
        });

        // sshd to the peer.
        let t = tunnel.clone();
        let output = thread::spawn(move || {
            let mut buf = vec![0u8; MAX_CHUNK_BYTES];
            loop {
                match from_sshd.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if !t.send(&Chunk::Data {
                            data: buf[..n].to_vec(),
                        }) {
                            break;
                        }
                    }
                }
            }
            t.stop(Stop::Ended);
        });

        // The grant, looked at again whenever anything moved.
        let (t, env, peer_id) = (tunnel.clone(), self.env.clone(), peer.to_owned());
        let watch = thread::spawn(move || {
            let mut seen = epoch;
            while !t.done.load(Ordering::SeqCst) {
                thread::sleep(WATCH_EVERY);
                match env.epoch() {
                    Ok(now) if now == seen => {}
                    Ok(now) => {
                        seen = now;
                        if !env.granted(&peer_id).unwrap_or(false) {
                            return t.stop(Stop::Revoked);
                        }
                    }
                    Err(_) => return t.stop(Stop::HostStopping),
                }
            }
        });

        // The peer to sshd.
        loop {
            match read_frame::<_, Chunk>(&mut reader) {
                Ok(Chunk::Data { data }) if !data.is_empty() && data.len() <= MAX_CHUNK_BYTES => {
                    if to_sshd.write_all(&data).is_err() {
                        break;
                    }
                }
                Ok(_) | Err(FrameError::Closed) | Err(_) => break,
            }
        }
        tunnel.stop(Stop::Ended);
        let _ = output.join();
        let _ = watch.join();
    }
}

/// A place among the tunnels one peer holds open, given back when dropped.
struct Slot<E: Env> {
    host: Arc<Host<E>>,
    peer: String,
}

impl<E: Env> Slot<E> {
    fn take(host: &Arc<Host<E>>, peer: &str) -> Option<Self> {
        let mut open = host.open.lock().unwrap_or_else(|e| e.into_inner());
        let n = open.entry(peer.to_owned()).or_insert(0);
        if *n >= MAX_OPEN_PER_PEER {
            return None;
        }
        *n += 1;
        Some(Self {
            host: host.clone(),
            peer: peer.to_owned(),
        })
    }
}

impl<E: Env> Drop for Slot<E> {
    fn drop(&mut self) {
        let mut open = self.host.open.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = open.get_mut(&self.peer) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.peer);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicU64;

    const PEER: &str = "3e09b428403e09b428403e09b428403e09b428403e09b428403e09b428403e09";

    struct Fake {
        granted: AtomicBool,
        epoch: AtomicU64,
        port: Mutex<Option<u16>>,
    }

    impl Env for Fake {
        fn granted(&self, _: &str) -> io::Result<bool> {
            Ok(self.granted.load(Ordering::SeqCst))
        }
        fn epoch(&self) -> io::Result<u64> {
            Ok(self.epoch.load(Ordering::SeqCst))
        }
        fn port(&self) -> Option<u16> {
            *self.port.lock().unwrap()
        }
    }

    /// A TCP server that echoes every byte back, standing in for the `sshd`.
    fn echo() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        thread::spawn(move || {
            for s in l.incoming().flatten() {
                thread::spawn(move || {
                    let (mut r, mut w) = (s.try_clone().unwrap(), s);
                    let _ = io::copy(&mut r, &mut w);
                });
            }
        });
        port
    }

    struct Rig {
        env: Arc<Fake>,
        host: Arc<Host<Fake>>,
    }

    fn rig(granted: bool, port: Option<u16>) -> Rig {
        let env = Arc::new(Fake {
            granted: AtomicBool::new(granted),
            epoch: AtomicU64::new(1),
            port: Mutex::new(port),
        });
        Rig {
            host: Host::new(env.clone()),
            env,
        }
    }

    /// Start a conversation: returns the peer's end and the thread serving the host's.
    fn dial(r: &Rig) -> (UnixStream, thread::JoinHandle<()>) {
        let (a, b) = UnixStream::pair().unwrap();
        let host = r.host.clone();
        let h = thread::spawn(move || host.serve(PEER, b));
        a.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        (a, h)
    }

    fn ask(s: &mut UnixStream) -> FromHost {
        write_frame(s, &ToHost::Open {}).unwrap();
        read_frame(s).unwrap()
    }

    fn read_until_stop(s: &mut UnixStream) -> Stop {
        loop {
            match read_frame::<_, Chunk>(s) {
                Ok(Chunk::Stop { reason }) => return reason,
                Ok(Chunk::Data { .. }) => {}
                Err(e) => panic!("no stop: {e:?}"),
            }
        }
    }

    #[test]
    fn a_granted_peer_reaches_the_sshd_and_back() {
        let r = rig(true, Some(echo()));
        let (mut s, h) = dial(&r);
        assert_eq!(ask(&mut s), FromHost::Opened {});
        write_frame(
            &mut s,
            &Chunk::Data {
                data: b"SSH-2.0-test\r\n".to_vec(),
            },
        )
        .unwrap();
        let mut got = Vec::new();
        while got.len() < 14 {
            match read_frame::<_, Chunk>(&mut s).unwrap() {
                Chunk::Data { data } => got.extend(data),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(got, b"SSH-2.0-test\r\n");
        // The peer leaves; the host ends and gives the place back.
        drop(s);
        h.join().unwrap();
        assert_eq!(r.host.open_count(PEER), 0);
    }

    #[test]
    fn without_a_grant_it_is_refused_whatever_listens_on_the_port() {
        for port in [Some(echo()), None] {
            let r = rig(false, port);
            let (mut s, h) = dial(&r);
            assert_eq!(
                ask(&mut s),
                FromHost::Refused {
                    reason: Refusal::NoAccess
                }
            );
            h.join().unwrap();
        }
    }

    #[test]
    fn with_no_port_or_nothing_listening_the_tunnel_is_unavailable() {
        let closed = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        for port in [None, Some(closed)] {
            let r = rig(true, port);
            let (mut s, h) = dial(&r);
            assert_eq!(
                ask(&mut s),
                FromHost::Refused {
                    reason: Refusal::Unavailable
                }
            );
            h.join().unwrap();
            assert_eq!(r.host.open_count(PEER), 0);
        }
    }

    #[test]
    fn a_peer_holds_at_most_its_share_of_tunnels() {
        let r = rig(true, Some(echo()));
        let mut open = Vec::new();
        for _ in 0..MAX_OPEN_PER_PEER {
            let (mut s, h) = dial(&r);
            assert_eq!(ask(&mut s), FromHost::Opened {});
            open.push((s, h));
        }
        let (mut s, h) = dial(&r);
        assert_eq!(
            ask(&mut s),
            FromHost::Refused {
                reason: Refusal::TooMany
            }
        );
        h.join().unwrap();
        // One leaves and another may come in.
        let (s, h) = open.remove(0);
        drop(s);
        h.join().unwrap();
        let (mut s, _h) = dial(&r);
        assert_eq!(ask(&mut s), FromHost::Opened {});
    }

    #[test]
    fn taking_the_grant_back_cuts_a_quiet_tunnel() {
        let r = rig(true, Some(echo()));
        let (mut s, h) = dial(&r);
        assert_eq!(ask(&mut s), FromHost::Opened {});
        r.env.granted.store(false, Ordering::SeqCst);
        r.env.epoch.fetch_add(1, Ordering::SeqCst);
        assert_eq!(read_until_stop(&mut s), Stop::Revoked);
        h.join().unwrap();
        assert_eq!(r.host.open_count(PEER), 0);
    }

    #[test]
    fn a_change_that_leaves_the_grant_alone_does_not_cut_the_tunnel() {
        let r = rig(true, Some(echo()));
        let (mut s, _h) = dial(&r);
        assert_eq!(ask(&mut s), FromHost::Opened {});
        r.env.epoch.fetch_add(1, Ordering::SeqCst);
        thread::sleep(WATCH_EVERY * 3);
        write_frame(
            &mut s,
            &Chunk::Data {
                data: b"x".to_vec(),
            },
        )
        .unwrap();
        assert_eq!(
            read_frame::<_, Chunk>(&mut s).unwrap(),
            Chunk::Data {
                data: b"x".to_vec()
            }
        );
    }

    #[test]
    fn the_sshd_closing_ends_the_tunnel() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        thread::spawn(move || drop(l.accept()));
        let r = rig(true, Some(port));
        let (mut s, h) = dial(&r);
        assert_eq!(ask(&mut s), FromHost::Opened {});
        assert_eq!(read_until_stop(&mut s), Stop::Ended);
        h.join().unwrap();
    }

    #[test]
    fn the_first_message_must_be_an_open() {
        let r = rig(true, Some(echo()));
        let (mut s, h) = dial(&r);
        s.write_all(&[0, 0, 0, 3, b'n', b'o', b'!']).unwrap();
        assert_eq!(
            read_frame::<_, FromHost>(&mut s).unwrap(),
            FromHost::Refused {
                reason: Refusal::Malformed
            }
        );
        h.join().unwrap();
    }
}
