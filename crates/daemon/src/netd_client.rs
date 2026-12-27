//! The daemon's side of the network helper `poimen-net`.
//!
//! The helper holds the network (iroh, relays, membership) in a process of its own, so the `poimen`
//! binary that daemon, holders and clients share stays small. The daemon starts it when the user
//! turns the link on, over a socket pair that becomes the helper's standard input, forwards the
//! operator's `mesh` requests to it, and answers the reads that peers make, from its own store
//! under each peer's grant. The helper is restarted, with a growing pause, if it dies; when the
//! daemon stops, the socket closes and so does the helper.
use poimen_protocol::netd::{FromNetd, NetdConfig, ToNetd};
use poimen_protocol::{RequestBody, ResponseBody, read_frame, v2, write_frame};
use std::collections::HashMap;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const HELPER: &str = "poimen-net";

/// Where the helper is: next to the running `poimen`, or on the `PATH`.
pub fn find_helper() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let beside = dir.join(HELPER);
        if beside.is_file() {
            return Some(beside);
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(HELPER))
            .find(|p| p.is_file())
    })
}

/// `$XDG_STATE_HOME/poimen` (or `~/.local/state/poimen`), created private.
pub fn state_dir() -> io::Result<PathBuf> {
    let abs = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let dir = abs("XDG_STATE_HOME")
        .or_else(|| abs("HOME").map(|h| h.join(".local").join("state")))
        .ok_or_else(|| io::Error::other("neither XDG_STATE_HOME nor HOME is an absolute path"))?
        .join("poimen");
    crate::ensure_owned_dir(&dir, crate::current_uid()?)?;
    Ok(dir)
}

/// `mesh.key`: this machine's identity, kept outside the runtime directory so it survives a logout.
pub fn default_key_path() -> io::Result<PathBuf> {
    Ok(state_dir()?.join("mesh.key"))
}

/// The network this machine belongs to, kept by the helper.
pub fn default_state_path() -> io::Result<PathBuf> {
    Ok(state_dir()?.join("mesh-network.json"))
}

#[derive(Clone, Debug)]
pub struct NetSettings {
    /// The helper's executable.
    pub program: PathBuf,
    pub key_path: PathBuf,
    pub state_path: PathBuf,
    pub relays: Vec<String>,
    /// `[mesh] relay_ca`: a PEM file of an authority trusted for relays.
    pub relay_ca: Option<String>,
    /// Machines allowed to connect from the start.
    pub allowed: Vec<String>,
    pub port: Option<u16>,
    /// Specific local IPv4/IPv6 address to bind (`[mesh] bind`), e.g. a WireGuard `wg0` IP.
    pub bind: Option<String>,
    /// Explicit direct `IP:port` addresses advertised to peers (`[mesh] advertise`).
    pub advertise: Vec<String>,
    pub announce_secs: Option<u64>,
    /// Set by the daemon when it starts the helper; callers leave it `None`.
    pub door: Option<poimen_protocol::netd::DoorConfig>,
    /// Where the helper opens its door for local clients that want a terminal on another machine.
    /// Set by the daemon too.
    pub client_door: Option<String>,
    /// The port of this machine's `sshd` on loopback, for peers with the SSH grant (`[mesh]
    /// ssh_port`). `None`: SSH tunnels are refused as unavailable. Only the daemon reads it.
    pub ssh_port: Option<u16>,
}

/// Answers a read that a machine with an agreement makes: `(peer id, operation)`.
pub type Answer = Box<dyn Fn(&str, v2::Operation) -> v2::Reply + Send + Sync>;
/// `(sessions, memory total MiB, memory available MiB)`, pushed to the helper for the heartbeat.
pub type Load = Box<dyn Fn() -> (u32, u64, u64) + Send + Sync>;

struct Link {
    writer: Mutex<UnixStream>,
    pending: Mutex<HashMap<u64, mpsc::SyncSender<ResponseBody>>>,
    ready: Mutex<Option<(String, Vec<String>)>>,
}

impl Link {
    fn send(&self, message: &ToNetd) -> io::Result<()> {
        let mut stream = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        write_frame(&mut *stream, message).map_err(|e| io::Error::other(format!("{e:?}")))
    }
}

struct Inner {
    client_door: Option<String>,
    link: Mutex<Option<Arc<Link>>>,
    stop: AtomicBool,
    next: AtomicU64,
    membership_conflict: AtomicU64,
}

pub struct Netd {
    inner: Arc<Inner>,
    supervisor: Mutex<Option<JoinHandle<()>>>,
}

impl Netd {
    /// Start the helper and keep it running. Returns at once: until the helper reports `Ready`
    /// (`id`), requests fail with a message saying so.
    pub fn start(settings: NetSettings, answer: Answer, load: Load) -> io::Result<Arc<Self>> {
        if !settings.program.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "the network helper {} was not found",
                    settings.program.display()
                ),
            ));
        }
        let inner = Arc::new(Inner {
            client_door: settings.client_door.clone(),
            link: Mutex::new(None),
            stop: AtomicBool::new(false),
            next: AtomicU64::new(1),
            membership_conflict: AtomicU64::new(0),
        });
        let (answer, load) = (Arc::new(answer), Arc::new(load));
        let supervisor = thread::Builder::new().name("poimen-netd".into()).spawn({
            let inner = inner.clone();
            move || supervise(&inner, &settings, &answer, &load)
        })?;
        Ok(Arc::new(Self {
            inner,
            supervisor: Mutex::new(Some(supervisor)),
        }))
    }

    fn link(&self) -> Option<Arc<Link>> {
        self.inner
            .link
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// This machine's id once the helper is up.
    pub fn id(&self) -> Option<String> {
        self.link()?
            .ready
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(id, _)| id.clone())
    }

    /// Non-zero epoch where conflicting signed membership lists were observed (A25/P27).
    /// While `Some(epoch)`, new remote grants are blocked.
    pub fn membership_conflict(&self) -> Option<u64> {
        let epoch = self.inner.membership_conflict.load(Ordering::SeqCst);
        (epoch > 0).then_some(epoch)
    }

    /// Forward an operator request and wait up to `timeout` for the answer.
    pub fn call(&self, request: RequestBody, timeout: Duration) -> Result<ResponseBody, String> {
        // The helper takes a moment to come up (and again after a restart): wait for it a little.
        let until = Instant::now() + Duration::from_secs(10);
        let link = loop {
            if let Some(l) = self
                .link()
                .filter(|l| l.ready.lock().unwrap_or_else(|e| e.into_inner()).is_some())
            {
                break l;
            }
            if Instant::now() >= until || self.inner.stop.load(Ordering::SeqCst) {
                return Err("the network helper is not running".into());
            }
            thread::sleep(Duration::from_millis(50));
        };
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        link.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        if let Err(e) = link.send(&ToNetd::Call { id, request }) {
            link.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(format!("the network helper is gone: {e}"));
        }
        rx.recv_timeout(timeout).map_err(|_| {
            link.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            "the network helper did not answer".to_string()
        })
    }

    /// A one-use ticket for a local client that wants a terminal on `peer`, and the socket to take
    /// it to. The helper has the ticket before this returns. `None` when the helper is not ready or
    /// has no client door.
    pub fn ticket(&self, peer: &str) -> Option<(String, String)> {
        let path = self.inner.client_door.clone()?;
        let link = self
            .link()
            .filter(|l| l.ready.lock().unwrap_or_else(|e| e.into_inner()).is_some())?;
        let ticket = random_hex(16).ok()?;
        link.send(&ToNetd::Ticket {
            ticket: ticket.clone(),
            peer: peer.to_owned(),
        })
        .ok()?;
        Some((path, ticket))
    }

    pub fn allow(&self, peer: &str) {
        if let Some(link) = self.link() {
            let _ = link.send(&ToNetd::Allow {
                peer: peer.to_owned(),
            });
        }
    }

    pub fn revoke(&self, peer: &str) {
        if let Some(link) = self.link() {
            let _ = link.send(&ToNetd::Revoke {
                peer: peer.to_owned(),
            });
        }
    }

    /// Like `revoke`, a moment later and only if `still_unwanted` says so then. Open terminals of
    /// the peer end on their own within a fraction of a second, with the reason; cutting the
    /// connection first would drop that reason on the floor.
    pub fn revoke_soon(
        self: &Arc<Self>,
        peer: &str,
        still_unwanted: impl FnOnce() -> bool + Send + 'static,
    ) {
        let (netd, peer) = (self.clone(), peer.to_owned());
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(1));
            if !netd.inner.stop.load(Ordering::SeqCst) && still_unwanted() {
                netd.revoke(&peer);
            }
        });
    }

    /// Stop the helper and wait for it. Safe to call twice.
    pub fn stop(&self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        if let Some(link) = self.link() {
            let _ = link
                .writer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .shutdown(std::net::Shutdown::Both);
        }
        let handle = self
            .supervisor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

impl Drop for Netd {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn(settings: &NetSettings) -> io::Result<(Child, UnixStream)> {
    let (ours, theirs) = UnixStream::pair()?;
    let child = Command::new(&settings.program)
        .arg("run")
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(theirs)))
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()?;
    Ok((child, ours))
}

/// Keep one helper running until the daemon stops: start it, serve it, and start it again after a
/// pause (2 s, doubling to 60 s) if it dies. A helper that never reports ready is given up on.
fn supervise(inner: &Arc<Inner>, settings: &NetSettings, answer: &Arc<Answer>, load: &Arc<Load>) {
    let mut pause = Duration::from_secs(2);
    while !inner.stop.load(Ordering::SeqCst) {
        let started = Instant::now();
        match spawn(settings) {
            Ok((mut child, socket)) => {
                let served = run_generation(inner, settings, answer, load, socket, &mut child);
                let _ = child.kill();
                let _ = child.wait();
                *inner.link.lock().unwrap_or_else(|e| e.into_inner()) = None;
                if served {
                    pause = Duration::from_secs(2);
                }
            }
            Err(e) => eprintln!("poimen: could not start the network helper: {e}"),
        }
        if inner.stop.load(Ordering::SeqCst) {
            return;
        }
        if started.elapsed() > Duration::from_secs(60) {
            pause = Duration::from_secs(2);
        }
        eprintln!(
            "poimen: the network helper stopped; starting it again in {} s",
            pause.as_secs()
        );
        let until = Instant::now() + pause;
        while Instant::now() < until && !inner.stop.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(100));
        }
        pause = (pause * 2).min(Duration::from_secs(60));
    }
}

/// Serve one helper from start to end. Returns whether it ever became ready.
fn run_generation(
    inner: &Arc<Inner>,
    settings: &NetSettings,
    answer: &Arc<Answer>,
    load: &Arc<Load>,
    socket: UnixStream,
    child: &mut Child,
) -> bool {
    let Ok(mut reader) = socket.try_clone() else {
        return false;
    };
    let link = Arc::new(Link {
        writer: Mutex::new(socket),
        pending: Mutex::new(HashMap::new()),
        ready: Mutex::new(None),
    });
    let config = NetdConfig {
        key_path: settings.key_path.display().to_string(),
        state_path: settings.state_path.display().to_string(),
        relays: settings.relays.clone(),
        relay_ca: settings.relay_ca.clone(),
        allowed: settings.allowed.clone(),
        port: settings.port,
        bind: settings.bind.clone(),
        advertise: settings.advertise.clone(),
        announce_secs: settings.announce_secs,
        door: settings.door.clone(),
        client_door: settings.client_door.clone(),
    };
    if link.send(&ToNetd::Start { config }).is_err() {
        return false;
    }
    *inner.link.lock().unwrap_or_else(|e| e.into_inner()) = Some(link.clone());
    // Reads asked for by peers are answered one at a time on their own thread, so a slow store
    // lookup never keeps the daemon from hearing the helper's replies.
    let (serve_tx, serve_rx) = mpsc::channel::<(u64, String, v2::Request)>();
    let server = {
        let (link, answer) = (link.clone(), answer.clone());
        thread::spawn(move || {
            while let Ok((id, peer, request)) = serve_rx.recv() {
                let reply = answer(&peer, request.operation);
                if link.send(&ToNetd::Served { id, reply }).is_err() {
                    return;
                }
            }
        })
    };
    // The load goes to the helper every few seconds, for the heartbeat.
    let stop_load = Arc::new(AtomicBool::new(false));
    let pusher = {
        let (link, load, stop) = (link.clone(), load.clone(), stop_load.clone());
        thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let (sessions, mem_total_mib, mem_available_mib) = load();
                if link
                    .send(&ToNetd::Sample {
                        sessions,
                        mem_total_mib,
                        mem_available_mib,
                    })
                    .is_err()
                {
                    return;
                }
                for _ in 0..50 {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        })
    };
    let mut ever_ready = false;
    loop {
        match read_frame::<_, FromNetd>(&mut reader) {
            Ok(FromNetd::Ready { id, listen }) => {
                eprintln!("poimen network link on, peer id {id}");
                *link.ready.lock().unwrap_or_else(|e| e.into_inner()) = Some((id, listen));
                ever_ready = true;
            }
            Ok(FromNetd::Failed { reason }) => {
                eprintln!("poimen network link not started: {reason}");
                break;
            }
            Ok(FromNetd::Reply { id, body }) => {
                if let Some(tx) = link
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id)
                {
                    let _ = tx.send(body);
                }
            }
            Ok(FromNetd::Serve { id, peer, request }) => {
                let _ = serve_tx.send((id, peer, request));
            }
            Ok(FromNetd::MembershipConflict { epoch }) => {
                eprintln!(
                    "poimen membership conflict detected at epoch {epoch}; blocking new remote grants"
                );
                inner.membership_conflict.store(epoch, Ordering::SeqCst);
            }
            Err(_) => break,
        }
    }
    stop_load.store(true, Ordering::SeqCst);
    drop(serve_tx);
    // Whoever still waits for an answer hears that the helper is gone.
    link.pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    let _ = child.try_wait();
    let _ = pusher.join();
    let _ = server.join();
    ever_ready
}

/// `Path` for the helper next to a binary under test, used by tests of other crates.
pub fn helper_beside(exe: &Path) -> Option<PathBuf> {
    exe.parent().map(|d| d.join(HELPER)).filter(|p| p.is_file())
}

/// `bytes` random bytes from the system, as hex.
pub fn random_hex(bytes: usize) -> io::Result<String> {
    use std::io::Read;
    let mut raw = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut raw)?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}
