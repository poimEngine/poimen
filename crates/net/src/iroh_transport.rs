//! Peer-to-peer [`Transport`] over iroh: QUIC with TLS 1.3 between public keys, relays for
//! machines without a public address, and NAT hole punching (ADR-0017).
//!
//! Each peer is an `EndpointId` (its Ed25519 public key). Frames travel length-prefixed on one
//! long-lived unidirectional stream per direction, so they stay in order. The list of allowed
//! peers is closed: a connection from any other key is rejected right after the handshake,
//! before it can deliver a single frame. An empty list admits nobody.
use crate::accept_limit::{AcceptLimits, Limiter, Source, Verdict};
use crate::{Frame, MAX_FRAME_BYTES, Transport};
use iroh::endpoint::IncomingAddr;
use iroh::endpoint::{
    AfterHandshakeOutcome, Connection, ConnectionError, EndpointHooks, SendStream, presets,
};
use iroh::protocol::{AcceptError, IncomingFilterOutcome, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, RelayMode};
pub use iroh::{EndpointId, RelayUrl, SecretKey};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{Mutex, mpsc};

pub const ALPN: &[u8] = b"poimen/control/v2";
/// Terminals one peer watches on this machine, on connections of their own.
pub const TERMINAL_ALPN: &[u8] = b"poimen/terminal/v1";
/// SSH tunnels to this machine's `sshd`, on connections of their own.
pub const SSH_ALPN: &[u8] = b"poimen/ssh/v1";
/// Remote delegation RPCs between daemons, on connections of their own.
pub const DELEGATION_ALPN: &[u8] = b"poimen/delegation/v1";
/// Terminal streams one connection may have open at once.
const MAX_TERMINAL_STREAMS: usize = 8;
/// SSH streams one connection may have open at once (the daemon holds the real per-peer cap).
const MAX_SSH_STREAMS: usize = 4;

/// Opens, for a peer that has just opened a terminal stream, the other end of it (the daemon's
/// door, in the network helper). The transport only moves bytes between the two; what is said on
/// the stream, and whether the peer may say it, is decided on the other side.
pub type TerminalConnector =
    Arc<dyn Fn(&str) -> io::Result<std::os::unix::net::UnixStream> + Send + Sync>;
/// Serves, for a peer that has just opened an SSH stream, the other end of it: gets the peer's bytes
/// as they came (the first message, then the SSH connection) over a local stream, runs until the
/// tunnel is over and returns the application error code the stream must end with, if the host
/// ended it and did not simply see it finish. Blocking: it runs off the async threads.
pub type SshConnector =
    Arc<dyn Fn(&str, std::os::unix::net::UnixStream) -> Option<u32> + Send + Sync>;
/// Frames waiting between the QUIC readers and the bridge. Full means the readers stop reading,
/// and QUIC flow control slows the sender.
const READ_AHEAD: usize = 16;
/// `ponytail:` one dial at a time, so an unreachable peer delays sends to others by this much.
/// Per-peer dial tasks if that matters.
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);

pub struct IrohConfig {
    pub secret: SecretKey,
    /// Relays used by this machine and put in every dial hint. Empty means no relay.
    pub relays: Vec<RelayUrl>,
    /// Certificates (DER) of authorities trusted for relays, besides the usual public ones. For a
    /// relay of one's own with a certificate that no public authority signed.
    pub relay_roots: Vec<Vec<u8>>,
    /// The only peers that may connect or be dialed.
    pub allowed: BTreeSet<EndpointId>,
    /// Known direct addresses, for tests and for peers that publish one.
    pub addresses: HashMap<EndpointId, Vec<SocketAddr>>,
    /// Fixed UDP port to listen on (for a firewall rule or a test). `None` picks a free one.
    pub port: Option<u16>,
    /// Specific local IP to bind (for example a WireGuard `wg0` address). `None` binds all.
    pub bind: Option<std::net::IpAddr>,
    /// Cost control for handshakes from strangers (#239).
    pub limits: AcceptLimits,
    /// Where terminals that peers watch are served. `None`: the terminal protocol is not offered.
    pub terminals: Option<TerminalConnector>,
    /// Where SSH tunnels that peers open are served. `None`: the SSH protocol is not offered.
    pub ssh: Option<SshConnector>,
    /// Where remote delegation RPCs from peers are served. `None`: delegation is not offered.
    pub delegation: Option<TerminalConnector>,
}

/// The live allow list. Removing a key closes nothing by itself; [`IrohTransport::revoke`] does.
type Allowed = Arc<RwLock<BTreeSet<EndpointId>>>;

/// Who may connect: the listed keys, and, while a pairing is open, anyone. A guest is let in only
/// so it can ask to join; it is remembered so the door can be closed on it afterwards.
#[derive(Debug, Default)]
struct Guests {
    open: std::sync::atomic::AtomicBool,
    seen: std::sync::Mutex<std::collections::HashSet<EndpointId>>,
}

#[derive(Debug)]
struct Gate(Allowed, Arc<std::sync::atomic::AtomicU64>, Arc<Guests>);

impl EndpointHooks for Gate {
    async fn after_handshake<'a>(&'a self, conn: &'a Connection) -> AfterHandshakeOutcome {
        let ok = self
            .0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&conn.remote_id());
        if ok {
            AfterHandshakeOutcome::accept()
        } else if self.2.open.load(std::sync::atomic::Ordering::SeqCst) {
            self.2
                .seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(conn.remote_id());
            AfterHandshakeOutcome::accept()
        } else {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            AfterHandshakeOutcome::accept().reject(7u32.into(), b"not authorised")
        }
    }
}

struct Peer {
    conn: Connection,
    out: Option<SendStream>,
}

struct Shared {
    peers: Mutex<HashMap<EndpointId, Peer>>,
    inbound: mpsc::Sender<Frame>,
    /// Connections being closed, by their stable id: nothing more is read from them.
    leaving: std::sync::Mutex<HashSet<usize>>,
}

impl Shared {
    fn leaving(&self) -> std::sync::MutexGuard<'_, HashSet<usize>> {
        self.leaving.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Close the connection of a peer that is no longer welcome. Closing drops what is still on its
/// way, so this first gives the last thing written (why it is being sent out) up to a second to
/// arrive. Nothing the peer sends from now on is delivered.
fn send_out(shared: &Arc<Shared>, mut peer: Peer, reason: &'static [u8]) {
    let id = peer.conn.stable_id();
    shared.leaving().insert(id);
    let shared = shared.clone();
    tokio::spawn(async move {
        if let Some(mut out) = peer.out.take()
            && out.finish().is_ok()
        {
            let _ = tokio::time::timeout(Duration::from_secs(1), out.stopped()).await;
        }
        peer.conn.close(7u32.into(), reason);
        shared.leaving().remove(&id);
    });
}

pub struct IrohTransport {
    endpoint: Endpoint,
    _router: Router,
    shared: Arc<Shared>,
    inbox: Mutex<mpsc::Receiver<Frame>>,
    allowed: Allowed,
    strangers: Arc<std::sync::atomic::AtomicU64>,
    guests: Arc<Guests>,
    relays: Vec<RelayUrl>,
    addresses: std::sync::Mutex<HashMap<EndpointId, Vec<SocketAddr>>>,
    /// Relays a peer told us it uses, besides the ones this machine is configured with.
    peer_relays: std::sync::Mutex<HashMap<EndpointId, Vec<RelayUrl>>>,
    /// Connections peers hold open for terminals, to close them when a peer is revoked.
    terminal_conns: TerminalConns,
    /// Connections this machine opened to peers' terminals, one per peer, reused for every stream.
    terminal_out: Mutex<HashMap<EndpointId, Connection>>,
    /// The same for SSH tunnels, which travel on connections of their own.
    ssh_out: Mutex<HashMap<EndpointId, Connection>>,
    /// The same for remote delegation RPC streams.
    delegation_out: Mutex<HashMap<EndpointId, Connection>>,
}

type TerminalConns = Arc<std::sync::Mutex<HashMap<EndpointId, Vec<Connection>>>>;

#[derive(Clone)]
struct Control {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Control {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Control")
    }
}

impl ProtocolHandler for Control {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let id = conn.remote_id();
        self.shared.peers.lock().await.insert(
            id,
            Peer {
                conn: conn.clone(),
                out: None,
            },
        );
        read_frames(conn, id, self.shared.clone()).await;
        Ok(())
    }
}

/// The terminal protocol: a peer opens one bidirectional stream per terminal, and this side joins
/// it to the daemon. Only listed machines: a guest let in so it can ask to join a network is not
/// one of them.
#[derive(Clone)]
struct Terminals {
    allowed: Allowed,
    route: Route,
    conns: TerminalConns,
}

/// What a peer's streams on one protocol are joined to.
#[derive(Clone)]
enum Route {
    Terminal(TerminalConnector),
    Ssh(SshConnector),
}

impl std::fmt::Debug for Terminals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Terminals")
    }
}

impl ProtocolHandler for Terminals {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let id = conn.remote_id();
        let listed = self
            .allowed
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id);
        if !listed {
            conn.close(7u32.into(), b"not authorised");
            return Ok(());
        }
        self.conns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id)
            .or_default()
            .push(conn.clone());
        let room = Arc::new(tokio::sync::Semaphore::new(match self.route {
            Route::Terminal(_) => MAX_TERMINAL_STREAMS,
            Route::Ssh(_) => MAX_SSH_STREAMS,
        }));
        while let Ok((send, recv)) = conn.accept_bi().await {
            // Past the limit the stream is dropped, which resets it: the peer sees it refused.
            let Ok(permit) = room.clone().try_acquire_owned() else {
                continue;
            };
            let (peer, route) = (id.to_string(), self.route.clone());
            tokio::spawn(async move {
                match route {
                    Route::Terminal(c) => pump(peer, c, send, recv).await,
                    Route::Ssh(c) => ssh_pump(peer, c, send, recv).await,
                }
                drop(permit);
            });
        }
        if let Some(list) = self
            .conns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&id)
        {
            list.retain(|c| c.stable_id() != conn.stable_id());
        }
        Ok(())
    }
}

/// Join one terminal stream to the daemon's end, byte for byte, until either side ends.
async fn pump(
    peer: String,
    connector: TerminalConnector,
    send: SendStream,
    recv: iroh::endpoint::RecvStream,
) {
    // Connecting may block briefly (a Unix socket): never on the async threads.
    let Ok(Ok(std_stream)) = tokio::task::spawn_blocking(move || connector(&peer)).await else {
        return;
    };
    join(std_stream, send, recv).await;
}

/// Join one SSH stream to its connector. The connector speaks to a local stream and tells, when it
/// is done, whether the host ended the tunnel on purpose: then the QUIC stream is reset with that
/// code, so the peer can tell a taken-back grant from a connection that simply ended.
async fn ssh_pump(
    peer: String,
    connector: SshConnector,
    mut send: SendStream,
    mut recv: iroh::endpoint::RecvStream,
) {
    let Ok((mine, theirs)) = std::os::unix::net::UnixStream::pair() else {
        return;
    };
    if mine.set_nonblocking(true).is_err() {
        return;
    }
    let Ok(local) = tokio::net::UnixStream::from_std(mine) else {
        return;
    };
    let run = tokio::task::spawn_blocking(move || connector(&peer, theirs));
    let (mut from_host, mut to_host) = local.into_split();
    {
        let up = async {
            let _ = tokio::io::copy(&mut recv, &mut to_host).await;
            let _ = tokio::io::AsyncWriteExt::shutdown(&mut to_host).await;
        };
        let down = async {
            let _ = tokio::io::copy(&mut from_host, &mut send).await;
        };
        tokio::pin!(up, down);
        // The peer finishing its side is not the end (the host's last bytes may still be coming);
        // the host finishing its side is.
        tokio::select! {
            _ = &mut up => { down.await; }
            _ = &mut down => {}
        }
    }
    drop((from_host, to_host));
    match run.await.ok().flatten() {
        Some(code) => {
            let _ = send.reset(code.into());
            let _ = recv.stop(code.into());
        }
        None => {
            let _ = send.finish();
        }
    }
}

/// Join a local stream to a QUIC stream until either side ends.
async fn join(
    std_stream: std::os::unix::net::UnixStream,
    mut send: SendStream,
    mut recv: iroh::endpoint::RecvStream,
) {
    if std_stream.set_nonblocking(true).is_err() {
        return;
    }
    let Ok(local) = tokio::net::UnixStream::from_std(std_stream) else {
        return;
    };
    let (mut from_daemon, mut to_daemon) = local.into_split();
    let up = async {
        let _ = tokio::io::copy(&mut recv, &mut to_daemon).await;
        let _ = tokio::io::AsyncWriteExt::shutdown(&mut to_daemon).await;
    };
    let down = async {
        let _ = tokio::io::copy(&mut from_daemon, &mut send).await;
        let _ = send.finish();
    };
    // When the daemon ends the stream the peer has nothing more to say; when the peer ends it the
    // daemon is told by the shutdown. Either way both halves are done together.
    tokio::select! {
        _ = up => {}
        _ = down => {}
    }
}

/// Read frames until the peer goes away. A frame over the limit closes the connection.
async fn read_frames(conn: Connection, id: EndpointId, shared: Arc<Shared>) {
    let peer = id.to_string();
    while let Ok(mut rx) = conn.accept_uni().await {
        loop {
            let mut len = [0u8; 4];
            if rx.read_exact(&mut len).await.is_err() {
                break;
            }
            let n = u32::from_be_bytes(len) as usize;
            if n > MAX_FRAME_BYTES {
                conn.close(2u32.into(), b"frame too large");
                return;
            }
            let mut payload = vec![0u8; n];
            if rx.read_exact(&mut payload).await.is_err() {
                break;
            }
            let frame = Frame {
                peer: peer.clone(),
                payload,
            };
            // Closed by us counts too: what had already arrived can still be read afterwards.
            if shared.leaving().contains(&conn.stable_id())
                || matches!(conn.close_reason(), Some(ConnectionError::LocallyClosed))
            {
                return;
            }
            if shared.inbound.send(frame).await.is_err() {
                return;
            }
        }
    }
}

fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

/// Share only TLS roots and relay selection across separately keyed endpoints.
pub fn endpoint_builder(relays: Vec<RelayUrl>, roots: &[Vec<u8>]) -> iroh::endpoint::Builder {
    let mode = if relays.is_empty() {
        RelayMode::Disabled
    } else {
        RelayMode::custom(relays)
    };
    let mut builder = Endpoint::builder(presets::Minimal);
    if !roots.is_empty() {
        builder = builder.ca_tls_config(
            iroh::tls::CaTlsConfig::embedded().with_extra_roots(
                roots
                    .iter()
                    .map(|der| rustls_pki_types::CertificateDer::from(der.clone())),
            ),
        );
    }
    builder.relay_mode(mode)
}

impl IrohTransport {
    /// Bind the endpoint. Must run inside the bridge runtime ([`crate::Net::start_with`]).
    pub async fn bind(cfg: IrohConfig) -> io::Result<Self> {
        let allowed: Allowed = Arc::new(RwLock::new(cfg.allowed));
        let strangers = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let guests = Arc::new(Guests::default());
        let mut builder = endpoint_builder(cfg.relays.clone(), &cfg.relay_roots);
        if cfg.bind.is_some() || cfg.port.is_some() {
            let ip = cfg.bind.unwrap_or_else(|| [0, 0, 0, 0].into());
            let port = cfg.port.unwrap_or(0);
            builder = builder
                .clear_ip_transports()
                .bind_addr(SocketAddr::new(ip, port))
                .map_err(other)?;
        }
        let endpoint = builder
            .secret_key(cfg.secret)
            .alpns({
                let mut alpns = vec![ALPN.to_vec()];
                if cfg.terminals.is_some() {
                    alpns.push(TERMINAL_ALPN.to_vec());
                }
                if cfg.ssh.is_some() {
                    alpns.push(SSH_ALPN.to_vec());
                }
                if cfg.delegation.is_some() {
                    alpns.push(DELEGATION_ALPN.to_vec());
                }
                alpns
            })
            .hooks(Gate(allowed.clone(), strangers.clone(), guests.clone()))
            .bind()
            .await
            .map_err(other)?;
        let (tx, rx) = mpsc::channel(READ_AHEAD);
        let shared = Arc::new(Shared {
            peers: Mutex::new(HashMap::new()),
            inbound: tx,
            leaving: Default::default(),
        });
        let terminal_conns: TerminalConns = Arc::default();
        let limiter = std::sync::Mutex::new(Limiter::new(cfg.limits, std::time::Instant::now()));
        let router = Router::builder(endpoint.clone())
            .incoming_filter(Arc::new(move |incoming| {
                let source = match incoming.remote_addr() {
                    IncomingAddr::Ip(addr) => Source::Ip(addr.ip()),
                    IncomingAddr::Relay { endpoint_id, .. } => {
                        Source::Relay(endpoint_id.to_string())
                    }
                    _ => return IncomingFilterOutcome::Ignore,
                };
                let verdict = limiter.lock().unwrap_or_else(|e| e.into_inner()).judge(
                    source,
                    incoming.remote_addr_validated(),
                    std::time::Instant::now(),
                );
                match verdict {
                    Verdict::Accept => IncomingFilterOutcome::Accept,
                    Verdict::Retry => IncomingFilterOutcome::Retry,
                    Verdict::Ignore => IncomingFilterOutcome::Ignore,
                }
            }))
            .accept(
                ALPN,
                Control {
                    shared: shared.clone(),
                },
            );
        let router = match cfg.terminals.clone() {
            Some(connector) => router.accept(
                TERMINAL_ALPN,
                Terminals {
                    allowed: allowed.clone(),
                    route: Route::Terminal(connector),
                    conns: terminal_conns.clone(),
                },
            ),
            None => router,
        };
        let router = match cfg.ssh.clone() {
            Some(connector) => router.accept(
                SSH_ALPN,
                Terminals {
                    allowed: allowed.clone(),
                    route: Route::Ssh(connector),
                    conns: terminal_conns.clone(),
                },
            ),
            None => router,
        };
        let router = match cfg.delegation.clone() {
            Some(connector) => router.accept(
                DELEGATION_ALPN,
                Terminals {
                    allowed: allowed.clone(),
                    route: Route::Terminal(connector),
                    conns: terminal_conns.clone(),
                },
            ),
            None => router,
        }
        .spawn();
        Ok(Self {
            endpoint,
            _router: router,
            shared,
            inbox: Mutex::new(rx),
            allowed,
            strangers,
            guests,
            relays: cfg.relays,
            addresses: std::sync::Mutex::new(cfg.addresses),
            peer_relays: std::sync::Mutex::new(HashMap::new()),
            terminal_conns,
            terminal_out: Mutex::new(HashMap::new()),
            ssh_out: Mutex::new(HashMap::new()),
            delegation_out: Mutex::new(HashMap::new()),
        })
    }

    /// Handshakes that completed with a key outside the list, since the endpoint started.
    /// Each one cost the full TLS work before it was refused, which is what the limits bound.
    pub fn stranger_handshakes(&self) -> u64 {
        self.strangers.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// What this machine would use to reach `peer` besides its own relays: the relays and
    /// addresses the peer announced or the invitation carried.
    pub fn known_route(&self, peer: EndpointId) -> (Vec<RelayUrl>, Vec<SocketAddr>) {
        let relays = self
            .peer_relays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&peer)
            .cloned()
            .unwrap_or_default();
        let addresses = self
            .addresses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&peer)
            .cloned()
            .unwrap_or_default();
        (relays, addresses)
    }

    pub fn id(&self) -> EndpointId {
        self.endpoint.id()
    }

    /// Local sockets. A socket on every interface is reported with the address this machine uses
    /// to reach the outside (what another machine can dial); loopback only when there is no route.
    pub fn local_addrs(&self) -> Vec<SocketAddr> {
        self.endpoint
            .bound_sockets()
            .into_iter()
            .map(|mut a| {
                if a.ip().is_unspecified() {
                    a.set_ip(outbound_ip(a.is_ipv4()).unwrap_or(if a.is_ipv4() {
                        [127, 0, 0, 1].into()
                    } else {
                        std::net::Ipv6Addr::LOCALHOST.into()
                    }));
                }
                a
            })
            .collect()
    }

    /// Admit a peer for new connections.
    pub fn allow(&self, id: EndpointId) {
        self.allowed
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id);
    }

    /// Remove a peer from the list and close its connection now.
    pub async fn revoke_peer(&self, id: EndpointId) {
        self.allowed
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if let Some(peer) = self.shared.peers.lock().await.remove(&id) {
            send_out(&self.shared, peer, b"revoked");
        }
        for cache in [&self.terminal_out, &self.ssh_out, &self.delegation_out] {
            if let Some(conn) = cache.lock().await.remove(&id) {
                conn.close(7u32.into(), b"revoked");
            }
        }
        // Its terminals and SSH tunnels go with it.
        let open = self
            .terminal_conns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id)
            .unwrap_or_default();
        for conn in open {
            conn.close(7u32.into(), b"revoked");
        }
    }

    async fn stream(
        &self,
        peer: &str,
        local: std::os::unix::net::UnixStream,
        alpn: &[u8],
        cache: &Mutex<HashMap<EndpointId, Connection>>,
    ) -> io::Result<()> {
        let id: EndpointId = peer.parse().map_err(other)?;
        // Only machines on the list: this is the same rule as for sending.
        if !self
            .allowed
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "peer is not allowed",
            ));
        }
        let cached = {
            let out = cache.lock().await;
            out.get(&id).filter(|c| c.close_reason().is_none()).cloned()
        };
        let conn = match cached {
            Some(c) => c,
            None => {
                let c = self.dial_alpn(id, alpn).await?;
                cache.lock().await.insert(id, c.clone());
                c
            }
        };
        let (send, recv) = conn.open_bi().await.map_err(other)?;
        tokio::spawn(join(local, send, recv));
        Ok(())
    }

    async fn dial(&self, id: EndpointId) -> io::Result<Connection> {
        let conn = self.dial_alpn(id, ALPN).await?;
        let reader = conn.clone();
        tokio::spawn(read_frames(reader, id, self.shared.clone()));
        Ok(conn)
    }

    async fn dial_alpn(&self, id: EndpointId, alpn: &[u8]) -> io::Result<Connection> {
        let mut addr = EndpointAddr::new(id);
        for relay in &self.relays {
            addr = addr.with_relay_url(relay.clone());
        }
        let told = self
            .peer_relays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned();
        for relay in told.into_iter().flatten() {
            addr = addr.with_relay_url(relay);
        }
        let known = self
            .addresses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned();
        for ip in known.into_iter().flatten() {
            addr = addr.with_ip_addr(ip);
        }
        tokio::time::timeout(DIAL_TIMEOUT, self.endpoint.connect(addr, alpn))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "dial timed out"))?
            .map_err(other)
    }

    pub async fn shutdown(&self) {
        self.endpoint.close().await;
    }
}

impl Transport for IrohTransport {
    async fn send(&self, frame: Frame) -> io::Result<()> {
        let id: EndpointId = frame.peer.parse().map_err(other)?;
        // Listed machines, and guests that are inside while a pairing is open: a guest that asked
        // to join is answered over the connection it opened, never dialed.
        let guest = self.guests.open.load(std::sync::atomic::Ordering::SeqCst)
            && self
                .guests
                .seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&id);
        if !guest
            && !self
                .allowed
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&id)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "peer is not allowed",
            ));
        }
        // Never hold the peer table across a wait: a dial or a slow write would otherwise block
        // a revocation and the registration of incoming connections.
        let stale = {
            let peers = self.shared.peers.lock().await;
            peers
                .get(&id)
                .is_none_or(|p| p.conn.close_reason().is_some())
        };
        if stale {
            let conn = self.dial(id).await?;
            self.shared
                .peers
                .lock()
                .await
                .insert(id, Peer { conn, out: None });
        }
        let (conn, stream) = {
            let mut peers = self.shared.peers.lock().await;
            let peer = peers.get_mut(&id).ok_or_else(|| other("peer vanished"))?;
            (peer.conn.clone(), peer.out.take())
        };
        let mut out = match stream {
            Some(out) => out,
            None => conn.open_uni().await.map_err(other)?,
        };
        let mut buf = Vec::with_capacity(4 + frame.payload.len());
        buf.extend_from_slice(&(frame.payload.len() as u32).to_be_bytes());
        buf.extend_from_slice(&frame.payload);
        let sent = out.write_all(&buf).await.map_err(other);
        let mut peers = self.shared.peers.lock().await;
        match (sent.is_ok(), peers.get_mut(&id)) {
            // Keep the stream for the next frame, unless the peer was revoked meanwhile.
            (true, Some(peer)) if peer.conn.stable_id() == conn.stable_id() => peer.out = Some(out),
            // Only drop the connection that failed; a newer connection from the peer must stay.
            (false, Some(peer)) if peer.conn.stable_id() == conn.stable_id() => {
                peers.remove(&id);
            }
            _ => {}
        }
        sent
    }

    async fn recv(&self) -> io::Result<Option<Frame>> {
        Ok(self.inbox.lock().await.recv().await)
    }

    async fn path(&self, peer: &str) -> Option<crate::PathInfo> {
        let id: EndpointId = peer.parse().ok()?;
        let conn = self.shared.peers.lock().await.get(&id)?.conn.clone();
        if conn.close_reason().is_some() {
            return None;
        }
        let paths = conn.paths();
        let selected = paths
            .iter()
            .find(|p| p.is_selected())
            .or_else(|| paths.iter().next())?;
        let kind = if selected.is_ip() {
            crate::PathKind::Direct
        } else if selected.is_relay() {
            crate::PathKind::Relay
        } else {
            return None;
        };
        Some(crate::PathInfo {
            kind,
            rtt: selected.rtt(),
        })
    }

    async fn allow(&self, peer: &str) {
        if let Ok(id) = peer.parse() {
            IrohTransport::allow(self, id);
        }
    }

    async fn guests(&self, on: bool) {
        self.guests
            .open
            .store(on, std::sync::atomic::Ordering::SeqCst);
        if on {
            return;
        }
        // Closing the door also closes the guests still inside, unless they were listed since.
        let inside: Vec<EndpointId> = self
            .guests
            .seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        for id in inside {
            let listed = self
                .allowed
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&id);
            if !listed && let Some(peer) = self.shared.peers.lock().await.remove(&id) {
                send_out(&self.shared, peer, b"pairing closed");
            }
        }
    }

    async fn hint(&self, peer: &str, addresses: &[String]) {
        let Ok(id) = peer.parse::<EndpointId>() else {
            return;
        };
        // A hint is a socket address or an `https://` relay URL: where a peer says it can be reached.
        let relays: Vec<RelayUrl> = addresses
            .iter()
            .filter(|a| a.starts_with("https://"))
            .filter_map(|a| a.parse().ok())
            .take(4)
            .collect();
        if !relays.is_empty() {
            self.peer_relays
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, relays);
        }
        let parsed: Vec<SocketAddr> = addresses
            .iter()
            .filter_map(|a| a.parse().ok())
            .take(8)
            .collect();
        if !parsed.is_empty() {
            self.addresses
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, parsed);
        }
    }

    async fn terminal(&self, peer: &str, local: std::os::unix::net::UnixStream) -> io::Result<()> {
        self.stream(peer, local, TERMINAL_ALPN, &self.terminal_out)
            .await
    }

    async fn ssh(&self, peer: &str, local: std::os::unix::net::UnixStream) -> io::Result<()> {
        self.stream(peer, local, SSH_ALPN, &self.ssh_out).await
    }

    async fn delegation(
        &self,
        peer: &str,
        local: std::os::unix::net::UnixStream,
    ) -> io::Result<()> {
        self.stream(peer, local, DELEGATION_ALPN, &self.delegation_out)
            .await
    }

    async fn revoke(&self, peer: &str) {
        if let Ok(id) = peer.parse() {
            self.revoke_peer(id).await;
        }
    }
}

/// Most certificates read from a relay authority file, and its largest size.
const MAX_RELAY_ROOTS: usize = 8;
const MAX_RELAY_CA_BYTES: u64 = 64 * 1024;

/// Read the certificates of a PEM file (`[mesh] relay_ca`): one to eight, in a file of at most
/// 64 KiB. Anything else is an error that names the file, so the link does not start with a trust
/// setting the user did not mean.
pub fn load_relay_roots(path: &Path) -> io::Result<Vec<Vec<u8>>> {
    use rustls_pki_types::{CertificateDer, pem::PemObject};
    let bad = |what: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("relay_ca {}: {what}", path.display()),
        )
    };
    let meta = std::fs::metadata(path)
        .map_err(|e| io::Error::new(e.kind(), format!("relay_ca {}: {e}", path.display())))?;
    if !meta.is_file() || meta.len() > MAX_RELAY_CA_BYTES {
        return Err(bad("not a file, or larger than 64 KiB"));
    }
    let text = std::fs::read(path)?;
    let certs = CertificateDer::pem_slice_iter(&text)
        .map(|c| c.map(|c| c.as_ref().to_vec()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| bad("not a valid PEM file of certificates"))?;
    if certs.is_empty() || certs.len() > MAX_RELAY_ROOTS {
        return Err(bad("must hold from 1 to 8 certificates"));
    }
    Ok(certs)
}

/// Read the secret key at `path`, or create it with mode 0600.
///
/// Several processes may ask at once (the daemon's helper and `poimen mesh id`). A new key is
/// written to a private temporary file and published with a hard link, which never replaces an
/// existing key and never shows a half-written one; whoever loses the race reads the winner's key.
pub fn load_or_create_key(path: &Path) -> io::Result<SecretKey> {
    let read = || -> io::Result<SecretKey> {
        let raw = std::fs::read(path)?;
        let bytes: [u8; 32] = raw
            .as_slice()
            .try_into()
            .map_err(|_| other("key file must hold 32 bytes"))?;
        Ok(SecretKey::from_bytes(&bytes))
    };
    match read() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        found => return found,
    }
    let key = SecretKey::generate();
    let mut name = path.as_os_str().to_owned();
    name.push(format!(
        ".tmp-{}-{:x}",
        std::process::id(),
        u64::from_le_bytes(key.to_bytes()[..8].try_into().unwrap())
    ));
    let tmp = std::path::PathBuf::from(name);
    let published = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        io::Write::write_all(&mut f, &key.to_bytes())?;
        f.sync_all()?;
        std::fs::hard_link(&tmp, path)
    })();
    let _ = std::fs::remove_file(&tmp);
    match published {
        Ok(()) => Ok(key),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => read(),
        Err(e) => Err(e),
    }
}

/// The address this machine would use to reach the internet, found by "connecting" a UDP socket
/// (nothing is sent). ponytail: only the primary route; several interfaces need a real listing.
fn outbound_ip(v4: bool) -> Option<std::net::IpAddr> {
    let (bind, probe) = if v4 {
        ("0.0.0.0:0", "192.0.2.1:9")
    } else {
        ("[::]:0", "[2001:db8::1]:9")
    };
    let s = std::net::UdpSocket::bind(bind).ok()?;
    s.connect(probe).ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
}
