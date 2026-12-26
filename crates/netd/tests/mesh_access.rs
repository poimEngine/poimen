//! A real daemon with the network link on: granting admits a peer at once, revoking closes its
//! connection, and granting again readmits it. The operator talks to the daemon over its socket;
//! the peer is a separate iroh endpoint on loopback.
use poimen_daemon::NetSettings;
use poimen_daemon::{Config, current_uid, serve_until_with_net, socket_path};
use poimen_local::write_request;
use poimen_netd::net::iroh_transport::{
    EndpointId, IrohConfig, IrohTransport, SecretKey, load_or_create_key,
};
use poimen_netd::net::{Frame, Inbox, Limits, Net};
use poimen_protocol::peer::{Offer, PeerMessage};
use poimen_protocol::v2::{Operation, Reply, Request, Selector};
use poimen_protocol::{Request as Wire, RequestBody, Response, ResponseBody, read_frame};
use poimen_sdk::CommunityGovernor;
use std::collections::{BTreeSet, HashMap};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

struct Operator(UnixStream, u64);

impl Operator {
    fn connect(runtime: &Path) -> Self {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(stream) = UnixStream::connect(socket_path(runtime)) {
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut op = Self(stream, 1);
                if matches!(
                    op.call(RequestBody::Hello { versions: vec![1] }),
                    ResponseBody::HelloOk { .. }
                ) {
                    return op;
                }
            }
            assert!(Instant::now() < deadline, "daemon did not come up");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn call(&mut self, body: RequestBody) -> ResponseBody {
        let id = self.1;
        self.1 += 1;
        write_request(&mut self.0, &Wire { id, body }).unwrap();
        let res: Response = read_frame(&mut self.0).unwrap();
        res.body
    }
}

struct Peer {
    net: Net,
    inbox: Inbox,
    server: String,
}

impl Peer {
    fn new(secret: SecretKey, server: &str, port: u16) -> Self {
        let id: EndpointId = server.parse().unwrap();
        let cfg = IrohConfig {
            secret,
            relays: vec![],
            relay_roots: vec![],
            allowed: BTreeSet::from([id]),
            addresses: HashMap::from([(id, vec![([127, 0, 0, 1], port).into()])]),
            port: None,
            bind: None,
            limits: Default::default(),
            terminals: None,
            delegation: None,
            ssh: None,
        };
        let (net, inbox) = Net::start_with(
            move || async move { IrohTransport::bind(cfg).await },
            Limits::default(),
        )
        .unwrap();
        Self {
            net,
            inbox,
            server: server.to_owned(),
        }
    }

    fn say(&self, message: &PeerMessage) {
        let payload = serde_json::to_vec(message).unwrap();
        let _ = self.net.send_timeout(
            Frame {
                peer: self.server.clone(),
                payload,
            },
            Duration::from_secs(5),
        );
    }

    fn hear(&self, wait: Duration) -> Option<PeerMessage> {
        let frame = self.inbox.recv_timeout(wait).unwrap()?;
        Some(serde_json::from_slice(&frame.payload).unwrap())
    }

    /// Say hello until the server agrees, or give up.
    fn handshake(&self, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            self.say(&PeerMessage::Hello {
                offer: Offer::local(),
            });
            if let Some(PeerMessage::Accepted { .. }) = self.hear(Duration::from_secs(1)) {
                return true;
            }
        }
        false
    }

    fn list(&self) -> Option<Reply> {
        let operation = Operation::ListResources {
            selector: Selector {
                workspace: "w1".into(),
                ..Default::default()
            },
            continuation: None,
        };
        self.say(&PeerMessage::Request {
            request: Request {
                id: 1,
                deadline_ms: 0,
                operation,
            },
        });
        match self.hear(Duration::from_secs(3))? {
            PeerMessage::Response { response } => Some(response.result),
            _ => None,
        }
    }
}

#[test]
fn granting_admits_a_peer_live_and_revoking_disconnects_it() {
    let dir = std::env::temp_dir().join(format!("mesh-access-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let runtime = dir.join("run");
    std::fs::create_dir(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    let key_path = dir.join("mesh.key");
    let server_id = load_or_create_key(&key_path).unwrap().public().to_string();
    let port = {
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    let shutdown = Arc::new(AtomicBool::new(false));
    let daemon = {
        let (cfg, flag) = (
            Config {
                runtime_dir: runtime.clone(),
                holder_program: "/bin/true".into(),
                holder_args: vec![],
                owner_uid: current_uid().unwrap(),
            },
            shutdown.clone(),
        );
        let settings = NetSettings {
            program: env!("CARGO_BIN_EXE_poimen-net").into(),
            state_path: key_path.with_file_name("mesh-network.json"),
            key_path,
            relays: vec![],
            relay_ca: None,
            allowed: vec![],
            port: Some(port),
            bind: None,
            advertise: Vec::new(),
            announce_secs: None,
            door: None,
            client_door: None,
            ssh_port: None,
        };
        std::thread::spawn(move || {
            serve_until_with_net(
                cfg,
                flag,
                Box::new(CommunityGovernor::default()),
                Some(settings),
            )
        })
    };
    let mut operator = Operator::connect(&runtime);
    let secret = SecretKey::generate();
    let peer_id = secret.public().to_string();
    let peer = Peer::new(secret, &server_id, port);

    // Not listed and not granted: no answer at all.
    assert!(
        !peer.handshake(Duration::from_secs(3)),
        "an ungranted peer was admitted"
    );

    // Granting admits it without a restart.
    let granted = operator.call(RequestBody::PeerGrant {
        peer: peer_id.clone(),
        workspace: "w1".into(),
        kinds: vec![],
    });
    assert!(
        matches!(granted, ResponseBody::PeerAccess { changed: 1, .. }),
        "{granted:?}"
    );
    assert!(
        peer.handshake(Duration::from_secs(15)),
        "a granted peer was not admitted"
    );
    assert!(matches!(peer.list(), Some(Reply::Resources { .. })));

    // Revoking everything closes the connection: no more answers, and it cannot come back. Reads
    // are refused at once by the store; the connection itself is cut a second later, so that the
    // terminals the peer has open can end with their reason first.
    let revoked = operator.call(RequestBody::PeerRevoke {
        peer: peer_id.clone(),
        workspace: None,
    });
    assert!(
        matches!(revoked, ResponseBody::PeerAccess { changed: 1, .. }),
        "{revoked:?}"
    );
    std::thread::sleep(Duration::from_millis(2000));
    assert!(peer.list().is_none(), "a revoked peer still got an answer");
    assert!(
        !peer.handshake(Duration::from_secs(4)),
        "a revoked peer reconnected"
    );

    // Granting again readmits it.
    operator.call(RequestBody::PeerGrant {
        peer: peer_id,
        workspace: "w1".into(),
        kinds: vec![],
    });
    assert!(
        peer.handshake(Duration::from_secs(15)),
        "a regranted peer was not readmitted"
    );
    assert!(matches!(peer.list(), Some(Reply::Resources { .. })));

    drop(peer);
    shutdown.store(true, Ordering::SeqCst);
    let _ = daemon.join();
    let _ = std::fs::remove_dir_all(&dir);
}
