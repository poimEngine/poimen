//! The link to other machines, inside the network helper. It lives in `poimen-net`, on its own
//! thread, and talks to the rest of the helper only through two bounded queues, so nothing ever
//! waits on the network while holding a lock. The worker speaks the common peer protocol (#153): it
//! negotiates version, operations and frame limit first, and refuses anything outside the agreement.
//! An agreed request goes to the `Serve` function (which asks the daemon, reads under the peer's
//! grant, #155); without one the answer is `not_implemented`, never an execution.
use crate::net::iroh_transport::{self, EndpointId, IrohConfig, IrohTransport, RelayUrl};
use crate::net::{Frame, Limits, Net};
use crate::network::Network;
use poimen_protocol::peer::{self, Agreement, Offer, PeerMessage, Rejection};
use poimen_protocol::v2;
use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Answers one agreed request from a peer (an id of 64 hex characters).
pub type Serve = Box<dyn FnMut(&str, v2::Operation) -> v2::Reply + Send>;

#[derive(Debug, Clone, Default)]
pub struct MeshSettings {
    /// Where the 32-byte secret key lives (created with mode 0600).
    pub key_path: PathBuf,
    /// Relay URLs. Empty disables relays: only direct addresses work.
    pub relays: Vec<String>,
    /// A PEM file with the authority of a relay of the user's own, trusted for relays besides the
    /// usual ones.
    pub relay_ca: Option<PathBuf>,
    /// Peer ids that may connect. Empty admits nobody.
    pub allowed: Vec<String>,
    /// Known direct addresses of peers (`id`, `host:port`), for peers on a LAN and for tests.
    pub addresses: Vec<(String, std::net::SocketAddr)>,
    /// Fixed UDP port to listen on. `None` picks a free one.
    pub port: Option<u16>,
    /// Specific local IP to bind (for example a WireGuard `wg0` address). `None` binds all.
    pub bind: Option<std::net::IpAddr>,
    /// Seconds between announcements of the newest membership list. `None` means 60.
    pub announce_secs: Option<u64>,
    /// The daemon's door for terminals that peers watch. `None`: terminals are not offered.
    pub door: Option<poimen_protocol::netd::DoorConfig>,
}

pub struct Mesh {
    net: Arc<Net>,
    id: EndpointId,
    local: Vec<std::net::SocketAddr>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    announcer: Option<JoinHandle<()>>,
}

impl Mesh {
    pub fn start(
        settings: MeshSettings,
        serve: Option<Serve>,
        network: Option<Arc<Network>>,
    ) -> io::Result<Self> {
        let secret = iroh_transport::load_or_create_key(&settings.key_path)?;
        let id = secret.public();
        let relays = settings
            .relays
            .iter()
            .map(|r| {
                r.parse::<RelayUrl>()
                    .map_err(|e| io::Error::other(e.to_string()))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let allowed = settings
            .allowed
            .iter()
            .map(|a| {
                a.parse::<EndpointId>()
                    .map_err(|e| io::Error::other(e.to_string()))
            })
            .collect::<io::Result<BTreeSet<_>>>()?;
        let cfg = IrohConfig {
            secret,
            relays,
            relay_roots: match &settings.relay_ca {
                Some(path) => iroh_transport::load_relay_roots(path)?,
                None => Vec::new(),
            },
            allowed,
            addresses: addresses_by_peer(&settings.addresses)?,
            port: settings.port,
            bind: settings.bind,
            limits: Default::default(),
            terminals: settings.door.clone().map(terminal_connector),
            ssh: settings.door.clone().map(crate::ssh_bridge::connector),
            delegation: settings.door.clone().map(delegation_connector),
        };
        let (local_tx, local_rx) = std::sync::mpsc::channel();
        let (net, inbox) = Net::start_with(
            move || async move {
                let transport = IrohTransport::bind(cfg).await?;
                let _ = local_tx.send(transport.local_addrs());
                Ok(transport)
            },
            Limits::default(),
        )?;
        let net = Arc::new(net);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_network = network.clone();
        let worker = thread::Builder::new().name("poimen-mesh".into()).spawn({
            let (net, stop) = (net.clone(), stop.clone());
            move || {
                let mut peers = Peers::new(serve, worker_network);
                while !stop.load(Ordering::Relaxed) {
                    match inbox.recv_timeout(Duration::from_millis(200)) {
                        Ok(Some(frame)) => {
                            for reply in peers.handle_all(frame) {
                                let _ = net.send(reply);
                            }
                        }
                        Ok(None) => {}
                        Err(_) => return,
                    }
                }
            }
        })?;
        // Members that missed an update catch up from this, without waiting to be spoken to.
        let announcer = match network {
            Some(network) => {
                let (stop, every) = (
                    stop.clone(),
                    Duration::from_secs(settings.announce_secs.unwrap_or(60).max(1)),
                );
                Some(
                    thread::Builder::new()
                        .name("poimen-announce".into())
                        .spawn(move || announce_loop(&network, &stop, every))?,
                )
            }
            None => None,
        };
        Ok(Self {
            net,
            id,
            announcer,
            local: local_rx.recv().unwrap_or_default(),
            stop,
            worker: Some(worker),
        })
    }

    /// Handle to change the peer list of the running link (admit or close a peer).
    pub fn handle(&self) -> Arc<Net> {
        self.net.clone()
    }

    /// Sockets this machine listens on, with loopback in place of unspecified addresses.
    pub fn local_addrs(&self) -> &[std::net::SocketAddr] {
        &self.local
    }

    /// This machine's public identity: what other machines put in their allow list.
    pub fn id(&self) -> String {
        self.id.to_string()
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.net.shutdown();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
        if let Some(w) = self.announcer.take() {
            let _ = w.join();
        }
    }
}

/// A heartbeat every quarter of `every` (15 s by default) and the membership list every `every`
/// (60 s). The first round comes soon after start-up.
fn announce_loop(network: &Network, stop: &AtomicBool, every: Duration) {
    let beat = (every / 4).max(Duration::from_secs(1));
    let mut wait = Duration::from_secs(3).min(beat);
    let mut round: u32 = 0;
    while !stop.load(Ordering::Relaxed) {
        let until = std::time::Instant::now() + wait;
        while std::time::Instant::now() < until {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        if round.is_multiple_of(4) {
            network.announce();
        }
        network.heartbeat();
        round = round.wrapping_add(1);
        wait = beat;
    }
}

impl Drop for Mesh {
    fn drop(&mut self) {
        self.stop();
    }
}

/// How a terminal stream from a peer reaches the daemon: a connection to its door that starts with
/// the secret and the id the transport authenticated for the peer, and then carries the stream.
fn terminal_connector(
    door: poimen_protocol::netd::DoorConfig,
) -> iroh_transport::TerminalConnector {
    door_connector(door, poimen_protocol::netd::DoorKind::Terminal)
}

fn delegation_connector(
    door: poimen_protocol::netd::DoorConfig,
) -> iroh_transport::TerminalConnector {
    door_connector(door, poimen_protocol::netd::DoorKind::Delegation)
}

fn door_connector(
    door: poimen_protocol::netd::DoorConfig,
    kind: poimen_protocol::netd::DoorKind,
) -> iroh_transport::TerminalConnector {
    Arc::new(move |peer: &str| {
        let mut stream = std::os::unix::net::UnixStream::connect(&door.path)?;
        poimen_protocol::write_frame(
            &mut stream,
            &poimen_protocol::netd::DoorHello {
                token: door.token.clone(),
                peer: peer.to_owned(),
                kind,
            },
        )
        .map_err(|e| io::Error::other(format!("{e:?}")))?;
        Ok(stream)
    })
}

/// This machine's id for `key_path`, creating the key (mode 0600) on first use.
pub fn identity(key_path: &Path) -> io::Result<String> {
    Ok(iroh_transport::load_or_create_key(key_path)?
        .public()
        .to_string())
}

/// What each connected peer agreed to. The peer list itself is closed by the transport, so only
/// allowed machines get here; the map is still bounded.
struct Peers {
    network: Option<Arc<Network>>,
    serve: Option<Serve>,
    local: Offer,
    agreed: HashMap<String, Agreement>,
}

const MAX_PEERS: usize = 256;

impl Peers {
    fn new(serve: Option<Serve>, network: Option<Arc<Network>>) -> Self {
        Self {
            network,
            serve,
            local: Offer::local(),
            agreed: HashMap::new(),
        }
    }

    fn reply(peer: String, message: &PeerMessage) -> Option<Frame> {
        serde_json::to_vec(message)
            .ok()
            .map(|payload| Frame { peer, payload })
    }

    fn refuse(peer: String, rejection: Rejection) -> Option<Frame> {
        Self::reply(peer, &PeerMessage::Rejected { rejection })
    }

    /// Answer one frame, possibly with several: membership messages are handled by the network,
    /// and a peer that has just agreed to talk is sent our newest membership list.
    fn handle_all(&mut self, frame: Frame) -> Vec<Frame> {
        if let Some(network) = self.network.clone()
            && let Ok(message) = serde_json::from_slice::<PeerMessage>(&frame.payload)
            && matches!(
                message,
                PeerMessage::Join { .. }
                    | PeerMessage::Joined { .. }
                    | PeerMessage::Membership { .. }
                    | PeerMessage::Route { .. }
                    | PeerMessage::Signal { .. }
                    | PeerMessage::Pending { .. }
                    | PeerMessage::Rejected {
                        rejection: Rejection::Join { .. }
                    }
            )
        {
            return network.handle(&frame.peer, message);
        }
        let peer = frame.peer.clone();
        let greet = matches!(
            serde_json::from_slice::<PeerMessage>(&frame.payload),
            Ok(PeerMessage::Hello { .. })
        );
        let mut out: Vec<Frame> = self.handle(frame).into_iter().collect();
        let accepted = out.iter().any(|f| {
            matches!(
                serde_json::from_slice::<PeerMessage>(&f.payload),
                Ok(PeerMessage::Accepted { .. })
            )
        });
        if greet
            && accepted
            && let Some(network) = &self.network
            && let Some(list) = network.greeting(&peer)
        {
            out.push(list);
        }
        out
    }

    /// Answer one frame from `frame.peer`. `None` means nothing to send back.
    fn handle(&mut self, frame: Frame) -> Option<Frame> {
        let peer = frame.peer;
        let Ok(message) = serde_json::from_slice::<PeerMessage>(&frame.payload) else {
            return Self::refuse(
                peer,
                Rejection::Malformed {
                    detail: "not a peer message".into(),
                },
            );
        };
        match message {
            PeerMessage::Hello { offer } => match peer::negotiate(&self.local, &offer) {
                Ok(agreement) => {
                    if self.agreed.len() >= MAX_PEERS && !self.agreed.contains_key(&peer) {
                        return Self::refuse(
                            peer,
                            Rejection::Malformed {
                                detail: "too many peers".into(),
                            },
                        );
                    }
                    self.agreed.insert(peer.clone(), agreement.clone());
                    Self::reply(peer, &PeerMessage::Accepted { agreement })
                }
                Err(rejection) => {
                    self.agreed.remove(&peer);
                    Self::refuse(peer, rejection)
                }
            },
            PeerMessage::Request { request } => {
                let capability = request.operation.capability().to_string();
                let allowed = match self.agreed.get(&peer) {
                    // No agreement yet: nothing is allowed.
                    None => Err(Rejection::NotAllowed { capability }),
                    Some(agreement) => agreement.gate(&request.operation),
                };
                match allowed {
                    Err(rejection) => Self::refuse(peer, rejection),
                    Ok(()) => {
                        let max = self.agreed.get(&peer).map_or(0, |a| a.max_frame) as usize;
                        let result = match self.serve.as_mut() {
                            Some(serve) => serve(&peer, request.operation),
                            None => v2::Reply::Error {
                                code: "not_implemented".into(),
                                message: "this machine does not serve peer requests".into(),
                                decision: None,
                            },
                        };
                        let mut message = PeerMessage::Response {
                            response: v2::Response {
                                id: request.id,
                                result,
                            },
                        };
                        // An answer that does not fit the agreed frame is replaced, never cut.
                        if serde_json::to_vec(&message).map_or(true, |b| b.len() > max) {
                            message = PeerMessage::Response {
                                response: v2::Response {
                                    id: request.id,
                                    result: v2::Reply::Error {
                                        code: "frame_too_large".into(),
                                        message: "the answer does not fit the agreed frame".into(),
                                        decision: None,
                                    },
                                },
                            };
                        }
                        Self::reply(peer, &message)
                    }
                }
            }
            // Only this machine answers; a peer cannot send us answers or verdicts.
            PeerMessage::Accepted { .. }
            | PeerMessage::Rejected { .. }
            | PeerMessage::Response { .. }
            | PeerMessage::Join { .. }
            | PeerMessage::Joined { .. }
            | PeerMessage::Membership { .. }
            | PeerMessage::Route { .. }
            | PeerMessage::Signal { .. }
            | PeerMessage::Pending { .. } => None,
        }
    }
}

fn addresses_by_peer(
    list: &[(String, std::net::SocketAddr)],
) -> io::Result<HashMap<EndpointId, Vec<std::net::SocketAddr>>> {
    let mut out: HashMap<EndpointId, Vec<std::net::SocketAddr>> = HashMap::new();
    for (id, addr) in list {
        let id = id
            .parse::<EndpointId>()
            .map_err(|e| io::Error::other(e.to_string()))?;
        out.entry(id).or_default().push(*addr);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(message: &PeerMessage) -> Frame {
        Frame {
            peer: "peer-a".into(),
            payload: serde_json::to_vec(message).unwrap(),
        }
    }

    fn decode(reply: Option<Frame>) -> PeerMessage {
        serde_json::from_slice(&reply.expect("a reply").payload).unwrap()
    }

    fn request(operation: v2::Operation) -> PeerMessage {
        PeerMessage::Request {
            request: v2::Request {
                id: 7,
                deadline_ms: 0,
                operation,
            },
        }
    }

    fn list() -> v2::Operation {
        v2::Operation::ListResources {
            selector: v2::Selector {
                workspace: "w1".into(),
                ..Default::default()
            },
            continuation: None,
        }
    }

    #[test]
    fn nothing_runs_before_the_handshake() {
        let mut peers = Peers::new(None, None);
        let reply = decode(peers.handle(frame(&request(list()))));
        assert!(matches!(
            reply,
            PeerMessage::Rejected {
                rejection: Rejection::NotAllowed { .. }
            }
        ));
    }

    #[test]
    fn after_the_handshake_only_agreed_operations_pass() {
        let mut peers = Peers::new(None, None);
        let hello = PeerMessage::Hello {
            offer: Offer::local(),
        };
        assert!(matches!(
            decode(peers.handle(frame(&hello))),
            PeerMessage::Accepted { .. }
        ));
        // An allowed read gets an answer (not executed yet).
        match decode(peers.handle(frame(&request(list())))) {
            PeerMessage::Response { response } => {
                assert_eq!(response.id, 7);
                assert!(
                    matches!(response.result, v2::Reply::Error { ref code, .. } if code == "not_implemented")
                );
            }
            other => panic!("{other:?}"),
        }
        // A mutation is refused by the gate, whatever the peer offered.
        let cancel = v2::Operation::Cancel {
            workspace: "w1".into(),
            request_id: v2::Uuid::nil(),
            run_uid: v2::Uuid::nil(),
            expected_version: 1,
        };
        assert!(matches!(
            decode(peers.handle(frame(&request(cancel)))),
            PeerMessage::Rejected {
                rejection: Rejection::NotAllowed { .. }
            }
        ));
    }

    #[test]
    fn an_incompatible_peer_is_diagnosed_and_stays_without_access() {
        let mut peers = Peers::new(None, None);
        let offer = Offer {
            versions: vec![9],
            capabilities: vec!["apply".into()],
            max_frame: 65536,
        };
        let reply = decode(peers.handle(frame(&PeerMessage::Hello { offer })));
        assert!(matches!(
            reply,
            PeerMessage::Rejected {
                rejection: Rejection::NoCommonVersion { .. }
            }
        ));
        assert!(matches!(
            decode(peers.handle(frame(&request(list())))),
            PeerMessage::Rejected { .. }
        ));
    }

    #[test]
    fn garbage_and_peer_verdicts_are_handled_safely() {
        let mut peers = Peers::new(None, None);
        let junk = Frame {
            peer: "peer-a".into(),
            payload: b"{\"type\":\"hello\"".to_vec(),
        };
        assert!(matches!(
            decode(peers.handle(junk)),
            PeerMessage::Rejected {
                rejection: Rejection::Malformed { .. }
            }
        ));
        let forged = PeerMessage::Accepted {
            agreement: Agreement {
                version: 1,
                capabilities: vec!["apply".into()],
                ignored: vec![],
                max_frame: 65536,
            },
        };
        assert!(peers.handle(frame(&forged)).is_none());
        // The forged agreement did not enable anything.
        assert!(matches!(
            decode(peers.handle(frame(&request(list())))),
            PeerMessage::Rejected { .. }
        ));
    }

    #[test]
    fn an_agreed_request_reaches_the_server_and_an_oversized_answer_is_replaced() {
        let mut peers = Peers::new(
            Some(Box::new(|peer, _| {
                assert_eq!(peer, "peer-a");
                v2::Reply::Error {
                    code: "big".into(),
                    message: "x".repeat(70_000),
                    decision: None,
                }
            })),
            None,
        );
        let hello = PeerMessage::Hello {
            offer: Offer::local(),
        };
        assert!(matches!(
            decode(peers.handle(frame(&hello))),
            PeerMessage::Accepted { .. }
        ));
        match decode(peers.handle(frame(&request(list())))) {
            PeerMessage::Response { response } => assert!(
                matches!(response.result, v2::Reply::Error { ref code, .. } if code == "frame_too_large")
            ),
            other => panic!("{other:?}"),
        }
        // Without a server there is nothing to run: not implemented, never an execution.
        let mut bare = Peers::new(None, None);
        bare.handle(frame(&hello));
        match decode(bare.handle(frame(&request(list())))) {
            PeerMessage::Response { response } => assert!(
                matches!(response.result, v2::Reply::Error { ref code, .. } if code == "not_implemented")
            ),
            other => panic!("{other:?}"),
        }
    }
}
