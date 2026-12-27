//! The helper's side of the conversation with the daemon (`poimen_protocol::netd`).
//!
//! The helper starts the link when the daemon says `Start`, then serves the daemon's requests and
//! asks it to answer the reads that peers make. When the socket closes the daemon is gone, and so
//! is the helper: nothing here outlives its daemon.
use crate::mesh::{Mesh, MeshSettings, Serve};
use crate::network::{Metrics, Network, Persist};
use poimen_protocol::netd::{ClientHello, DoorKind, FromNetd, NetdConfig, ToNetd};
use poimen_protocol::v2;
use poimen_protocol::{
    ErrorCode, FleetRowInfo, PendingJoinInfo, RequestBody, ResponseBody, read_frame, write_frame,
};
use std::collections::HashMap;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a peer's read waits for the daemon before it gets an error. A read is a store lookup:
/// anything slower than this means the daemon is stuck, and the peer should hear that.
const SERVE_TIMEOUT: Duration = Duration::from_secs(10);

type Waiting = Arc<Mutex<HashMap<u64, mpsc::SyncSender<v2::Reply>>>>;

struct Out(Mutex<UnixStream>);

impl Out {
    fn send(&self, message: &FromNetd) {
        let mut stream = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let _ = write_frame(&mut *stream, message);
    }
}

fn state_persist(path: String) -> Persist {
    Box::new(move |state| write_private(Path::new(&path), state.as_bytes()))
}

/// Write `bytes` to `path` through a temporary file, mode 0600, so a crash never leaves half a file.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

fn read_state(path: &str) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Tickets the daemon handed to local clients, until they are used or run out.
#[derive(Clone, Default)]
struct Tickets(Arc<Mutex<HashMap<String, (String, std::time::Instant)>>>);

/// A ticket lives this long, and at most this many wait at once.
const TICKET_LIFE: Duration = Duration::from_secs(30);
const MAX_TICKETS: usize = 64;

impl Tickets {
    fn put(&self, ticket: String, peer: String) {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        all.retain(|_, (_, at)| now.duration_since(*at) < TICKET_LIFE);
        if all.len() < MAX_TICKETS {
            all.insert(ticket, (peer, now));
        }
    }

    /// The machine a ticket is for; the ticket is spent.
    fn take(&self, ticket: &str) -> Option<String> {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (peer, at) = all.remove(ticket)?;
        (std::time::Instant::now().duration_since(at) < TICKET_LIFE).then_some(peer)
    }
}

/// Stops the client door and removes its socket.
struct ClientDoor {
    stop: Arc<std::sync::atomic::AtomicBool>,
    path: std::path::PathBuf,
}

impl Drop for ClientDoor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Open the socket local clients come to with a ticket. A client that shows a ticket the daemon
/// issued for a machine gets a terminal stream to that machine; anything else is dropped without
/// a word. The helper does not look at what is said on the stream.
fn client_door(path: &str, tickets: Tickets, net: Arc<crate::net::Net>) -> Option<ClientDoor> {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::remove_file(path);
    let listener = std::os::unix::net::UnixListener::bind(path).ok()?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).ok()?;
    listener.set_nonblocking(true).ok()?;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    std::thread::Builder::new()
        .name("poimen-client-door".into())
        .spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        let (tickets, net) = (tickets.clone(), net.clone());
                        std::thread::spawn(move || {
                            let _ = conn.set_nonblocking(false);
                            let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
                            let Ok(mut reader) = conn.try_clone() else {
                                return;
                            };
                            let Ok(hello) = read_frame::<_, ClientHello>(&mut reader) else {
                                return;
                            };
                            // The daemon writes the ticket to the helper just before it answers the
                            // client, on another thread: give it a moment to arrive.
                            let mut peer = tickets.take(&hello.ticket);
                            for _ in 0..100 {
                                if peer.is_some() {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(20));
                                peer = tickets.take(&hello.ticket);
                            }
                            let Some(peer) = peer else { return };
                            let _ = conn.set_read_timeout(None);
                            let _ = match hello.kind {
                                DoorKind::Terminal => net.terminal(&peer, conn),
                                DoorKind::Ssh => net.ssh(&peer, conn),
                                DoorKind::Delegation => net.delegation(&peer, conn),
                            };
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            }
        })
        .ok()?;
    Some(ClientDoor {
        stop,
        path: path.into(),
    })
}

/// The last load the daemon sent, which it does every few seconds, and when it came.
#[derive(Default)]
struct Load {
    at: Option<Instant>,
    metrics: Metrics,
}

impl Load {
    /// What to tell the others at `now`. Memory from a daemon that went quiet is no longer known:
    /// the signal itself is fresh, so nobody else could tell.
    fn at(&self, now: Instant) -> Metrics {
        let old = |at| now.saturating_duration_since(at) > Duration::from_secs(30);
        if self.at.is_none_or(old) {
            return Metrics {
                sessions: self.metrics.sessions,
                ..Metrics::default()
            };
        }
        self.metrics
    }
}

/// Run the helper over `socket` until the daemon goes away.
pub fn run(socket: UnixStream) -> io::Result<()> {
    let mut reader = socket.try_clone()?;
    let out = Arc::new(Out(Mutex::new(socket)));
    let ToNetd::Start { config } =
        read_frame::<_, ToNetd>(&mut reader).map_err(|e| io::Error::other(format!("{e:?}")))?
    else {
        return Err(io::Error::other("the daemon did not start with `start`"));
    };
    let sample = Arc::new(Mutex::new(Load::default()));
    let waiting: Waiting = Arc::new(Mutex::new(HashMap::new()));
    let (mesh, network) = match boot(&config, &out, &waiting, &sample) {
        Ok(up) => up,
        Err(e) => {
            out.send(&FromNetd::Failed {
                reason: e.to_string(),
            });
            return Err(e);
        }
    };
    let net = mesh.handle();
    out.send(&FromNetd::Ready {
        id: mesh.id(),
        listen: mesh.local_addrs().iter().map(|a| a.to_string()).collect(),
    });
    if let Some(epoch) = network.conflict_epoch() {
        out.send(&FromNetd::MembershipConflict { epoch });
    }
    let _keep = mesh; // dropped when the daemon goes away: stops the link and joins its threads
    let tickets = Tickets::default();
    let _door = config
        .client_door
        .as_deref()
        .and_then(|path| client_door(path, tickets.clone(), net.clone()));
    loop {
        match read_frame::<_, ToNetd>(&mut reader) {
            Ok(ToNetd::Call { id, request }) => {
                let (network, out) = (network.clone(), out.clone());
                // Joining waits for another machine; never hold the reader for it.
                std::thread::spawn(move || {
                    out.send(&FromNetd::Reply {
                        id,
                        body: answer(&network, request),
                    });
                });
            }
            Ok(ToNetd::Allow { peer }) => {
                let _ = net.allow(&peer);
            }
            Ok(ToNetd::Revoke { peer }) => {
                // A member of the network stays admitted whatever the daemon's grants say: the
                // network decides who is a member, the grants only decide what a machine may see.
                if !network.peers().contains(&peer) {
                    let _ = net.revoke(&peer);
                }
            }
            Ok(ToNetd::Sample {
                sessions,
                mem_total_mib,
                mem_available_mib,
            }) => {
                *sample.lock().unwrap_or_else(|e| e.into_inner()) = Load {
                    at: Some(Instant::now()),
                    metrics: Metrics {
                        sessions,
                        mem_total_mib,
                        mem_available_mib,
                    },
                };
            }
            Ok(ToNetd::Served { id, reply }) => {
                if let Some(tx) = waiting
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id)
                {
                    let _ = tx.send(reply);
                }
            }
            Ok(ToNetd::Ticket { ticket, peer }) => tickets.put(ticket, peer),
            Ok(ToNetd::Start { .. }) => {} // already started: ignore a second one
            // The daemon closed the socket (or died): so do we.
            Err(_) => return Ok(()),
        }
    }
}

fn boot(
    config: &NetdConfig,
    out: &Arc<Out>,
    waiting: &Waiting,
    sample: &Arc<Mutex<Load>>,
) -> io::Result<(Mesh, Arc<Network>)> {
    let key = crate::net::iroh_transport::load_or_create_key(Path::new(&config.key_path))?;
    let saved = read_state(&config.state_path)?;
    let network = Network::open(
        key,
        saved.as_deref(),
        config.relays.clone(),
        state_persist(config.state_path.clone()),
    )?;
    let mut allowed = config.allowed.clone();
    for peer in network.peers() {
        if !allowed.contains(&peer) {
            allowed.push(peer);
        }
    }
    let next = Arc::new(AtomicU64::new(1));
    let serve: Serve = {
        let (out, waiting) = (out.clone(), waiting.clone());
        Box::new(move |peer, operation| {
            let id = next.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = mpsc::sync_channel(1);
            waiting
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, tx);
            out.send(&FromNetd::Serve {
                id,
                peer: peer.to_owned(),
                request: v2::Request {
                    id,
                    deadline_ms: 0,
                    operation,
                },
            });
            rx.recv_timeout(SERVE_TIMEOUT).unwrap_or_else(|_| {
                waiting
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                v2::Reply::Error {
                    code: "internal".into(),
                    message: "the daemon did not answer in time".into(),
                    decision: None,
                }
            })
        })
    };
    let bind = config
        .bind
        .as_deref()
        .map(|s| {
            s.parse::<std::net::IpAddr>().map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("bind {s:?}: {e}"))
            })
        })
        .transpose()?;
    let advertised = config
        .advertise
        .iter()
        .map(|s| {
            s.parse::<std::net::SocketAddr>()
                .map(|a| a.to_string())
                .map_err(|e| {
                    io::Error::new(io::ErrorKind::InvalidInput, format!("advertise {s:?}: {e}"))
                })
        })
        .collect::<io::Result<Vec<_>>>()?;
    let mesh = Mesh::start(
        MeshSettings {
            key_path: config.key_path.clone().into(),
            relays: config.relays.clone(),
            relay_ca: config.relay_ca.clone().map(Into::into),
            allowed,
            addresses: Vec::new(),
            port: config.port,
            bind,
            announce_secs: config.announce_secs,
            door: config.door.clone(),
        },
        Some(serve),
        Some(network.clone()),
    )?;
    let out_conflict = out.clone();
    network.set_on_conflict(Box::new(move |epoch| {
        out_conflict.send(&FromNetd::MembershipConflict { epoch });
    }));
    let sample = sample.clone();
    network.set_sample(Box::new(move || {
        sample
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .at(Instant::now())
    }));
    let direct_addrs = if advertised.is_empty() {
        mesh.local_addrs().iter().map(|a| a.to_string()).collect()
    } else {
        advertised
    };
    network.attach(mesh.handle(), direct_addrs);
    Ok((mesh, network))
}

fn error(message: impl std::fmt::Display) -> ResponseBody {
    ResponseBody::Error {
        code: ErrorCode::InvalidRequest,
        message: message.to_string(),
    }
}

fn status(network: &Network, invitation: Option<String>) -> ResponseBody {
    let s = network.status();
    ResponseBody::MeshNetwork {
        role: s.role.into(),
        network_id: s.network_id,
        epoch: s.epoch,
        authority: s.authority,
        members: s.members,
        invitation,
    }
}

/// One operator request, answered from the network.
pub fn answer(network: &Network, request: RequestBody) -> ResponseBody {
    match request {
        RequestBody::MeshCreate { network_id } => network
            .create(&network_id)
            .map_or_else(error, |_| status(network, None)),
        RequestBody::MeshInvite { member } => network
            .invite(&member)
            .map_or_else(error, |text| status(network, Some(text))),
        RequestBody::MeshPair => network
            .pair()
            .map_or_else(error, |text| status(network, Some(text))),
        RequestBody::MeshJoin {
            invitation,
            wait_ms,
        } => network
            .join(
                &invitation,
                Duration::from_millis(u64::from(wait_ms.clamp(1, 120_000))),
            )
            .map_or_else(error, |_| status(network, None)),
        RequestBody::MeshRemove { member } => network
            .remove(&member)
            .map_or_else(error, |_| status(network, None)),
        RequestBody::MeshApprove { who } => network
            .approve(&who)
            .map_or_else(error, |_| status(network, None)),
        RequestBody::MeshDeny { who } => network
            .deny(&who)
            .map_or_else(error, |_| status(network, None)),
        RequestBody::MeshStatus => status(network, None),
        RequestBody::MeshPending => ResponseBody::MeshPending {
            rows: network
                .pending()
                .into_iter()
                .map(|p| PendingJoinInfo {
                    age_secs: p.at_age().as_secs(),
                    member: p.member,
                    code: p.code,
                })
                .collect(),
        },
        RequestBody::MeshFleet => ResponseBody::MeshFleet {
            rows: network
                .fleet()
                .into_iter()
                .map(|row| {
                    let path = network.path(&row.id);
                    let memory = row.metrics.and_then(|m| m.memory_mib());
                    FleetRowInfo {
                        transport: path.map(|p| {
                            match p.kind {
                                crate::net::PathKind::Direct => "direct",
                                crate::net::PathKind::Relay => "relay",
                            }
                            .to_string()
                        }),
                        rtt_ms: path.map(|p| p.rtt.as_millis() as u64),
                        age_secs: row.age.map(|a| a.as_secs()),
                        sessions: row.metrics.map(|m| m.sessions),
                        mem_total_mib: memory.map(|(total, _)| total),
                        mem_available_mib: memory.map(|(_, available)| available),
                        state: row.presence.to_string(),
                        id: row.id,
                    }
                })
                .collect(),
        },
        _ => error("not a network request"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_from_a_daemon_that_went_quiet_is_no_longer_told() {
        let at = Instant::now();
        let load = Load {
            at: Some(at),
            metrics: Metrics {
                sessions: 2,
                mem_total_mib: 8_000,
                mem_available_mib: 5_000,
            },
        };
        let after = |secs| load.at(at + Duration::from_secs(secs));
        assert_eq!(after(30), load.metrics);
        assert_eq!((after(31).sessions, after(31).memory_mib()), (2, None));
        assert_eq!(Load::default().at(at).memory_mib(), None);
    }
}
