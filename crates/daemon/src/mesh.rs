//! Optional link to other machines. Nothing here runs unless the caller starts it: with the
//! `iroh` feature off the code is absent, and with it on the daemon behaves exactly as before
//! until [`Mesh::start`] is called.
//!
//! The network lives in `poimen-net`, on its own thread. The daemon keeps its threads, its locks
//! and its single SQLite writer, and talks to the network only through two bounded queues, so no
//! lock is ever held across a network wait. For now the worker answers `ping` with `pong`; the
//! real control protocol is P11 (#153) and the daemon authorises and executes whatever it carries.
use crate::net::iroh_transport::{self, EndpointId, IrohConfig, IrohTransport, RelayUrl};
use crate::net::{Frame, Limits, Net};
use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct MeshSettings {
    /// Where the 32-byte secret key lives (created with mode 0600).
    pub key_path: PathBuf,
    /// Relay URLs. Empty disables relays: only direct addresses work.
    pub relays: Vec<String>,
    /// Peer ids that may connect. Empty admits nobody.
    pub allowed: Vec<String>,
}

pub struct Mesh {
    net: Arc<Net>,
    id: EndpointId,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Mesh {
    pub fn start(settings: MeshSettings) -> io::Result<Self> {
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
            allowed,
            addresses: HashMap::new(),
        };
        let (net, inbox) = Net::start_with(
            move || async move { IrohTransport::bind(cfg).await },
            Limits::default(),
        )?;
        let net = Arc::new(net);
        let stop = Arc::new(AtomicBool::new(false));
        let worker = thread::Builder::new().name("poimen-mesh".into()).spawn({
            let (net, stop) = (net.clone(), stop.clone());
            move || {
                while !stop.load(Ordering::Relaxed) {
                    match inbox.recv_timeout(Duration::from_millis(200)) {
                        Ok(Some(frame)) if frame.payload == b"ping" => {
                            let _ = net.send(Frame {
                                peer: frame.peer,
                                payload: b"pong".to_vec(),
                            });
                        }
                        Ok(_) => {}
                        Err(_) => return,
                    }
                }
            }
        })?;
        Ok(Self {
            net,
            id,
            stop,
            worker: Some(worker),
        })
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
    }
}

impl Drop for Mesh {
    fn drop(&mut self) {
        self.stop();
    }
}
