//! The helper's side of the conversation with the daemon (`poimen_protocol::netd`).
//!
//! The helper starts the link when the daemon says `Start`, then serves the daemon's requests and
//! asks it to answer the reads that peers make. When the socket closes the daemon is gone, and so
//! is the helper: nothing here outlives its daemon.
use crate::mesh::{Mesh, MeshSettings, Serve};
use crate::network::{Metrics, Network, Persist};
use poimen_protocol::netd::{FromNetd, NetdConfig, ToNetd};
use poimen_protocol::v2;
use poimen_protocol::{
    ErrorCode, FleetRowInfo, PendingJoinInfo, RequestBody, ResponseBody, read_frame, write_frame,
};
use std::collections::HashMap;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

/// Run the helper over `socket` until the daemon goes away.
pub fn run(socket: UnixStream) -> io::Result<()> {
    let mut reader = socket.try_clone()?;
    let out = Arc::new(Out(Mutex::new(socket)));
    let ToNetd::Start { config } =
        read_frame::<_, ToNetd>(&mut reader).map_err(|e| io::Error::other(format!("{e:?}")))?
    else {
        return Err(io::Error::other("the daemon did not start with `start`"));
    };
    let sample = Arc::new((AtomicU32::new(0), AtomicU64::new(0), AtomicU64::new(0)));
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
    let _keep = mesh; // dropped when the daemon goes away: stops the link and joins its threads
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
                let _ = net.revoke(&peer);
            }
            Ok(ToNetd::Sample {
                sessions,
                mem_total_mib,
                mem_available_mib,
            }) => {
                sample.0.store(sessions, Ordering::Relaxed);
                sample.1.store(mem_total_mib, Ordering::Relaxed);
                sample.2.store(mem_available_mib, Ordering::Relaxed);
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
    sample: &Arc<(AtomicU32, AtomicU64, AtomicU64)>,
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
                }
            })
        })
    };
    let mesh = Mesh::start(
        MeshSettings {
            key_path: config.key_path.clone().into(),
            relays: config.relays.clone(),
            allowed,
            addresses: Vec::new(),
            port: config.port,
            announce_secs: config.announce_secs,
            door: config.door.clone(),
        },
        Some(serve),
        Some(network.clone()),
    )?;
    let sample = sample.clone();
    network.set_sample(Box::new(move || Metrics {
        sessions: sample.0.load(Ordering::Relaxed),
        mem_total_mib: sample.1.load(Ordering::Relaxed),
        mem_available_mib: sample.2.load(Ordering::Relaxed),
    }));
    network.attach(
        mesh.handle(),
        mesh.local_addrs().iter().map(|a| a.to_string()).collect(),
    );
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
                        mem_total_mib: row.metrics.map(|m| m.mem_total_mib),
                        mem_available_mib: row.metrics.map(|m| m.mem_available_mib),
                        state: row.presence.to_string(),
                        id: row.id,
                    }
                })
                .collect(),
        },
        _ => error("not a network request"),
    }
}
