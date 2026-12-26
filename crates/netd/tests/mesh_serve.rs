//! A peer reads this daemon's resources over real QUIC (loopback, no relay): handshake, the
//! operation gate, the grant, and revocation, all the way down to the store.
use poimen_daemon::{PeerReads, Store};
use poimen_domain::{
    resource::Spec,
    topology::{MachineId, WorkspaceId},
};
use poimen_netd::mesh::{Mesh, MeshSettings, Serve};
use poimen_netd::net::iroh_transport::{IrohConfig, IrohTransport, SecretKey, load_or_create_key};
use poimen_netd::net::{Frame, Limits, Net};
use poimen_protocol::peer::{Offer, PeerMessage, Rejection};
use poimen_protocol::v2::{self, Operation, Reply, Request, Selector};
use serde_json::json;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);

struct Client {
    net: Net,
    inbox: poimen_netd::net::Inbox,
    server: String,
}

impl Client {
    fn new(secret: SecretKey, server: &str, addrs: &[std::net::SocketAddr]) -> Self {
        let id: poimen_netd::net::iroh_transport::EndpointId = server.parse().unwrap();
        let cfg = IrohConfig {
            secret,
            relays: vec![],
            relay_roots: vec![],
            allowed: BTreeSet::from([id]),
            addresses: HashMap::from([(id, addrs.to_vec())]),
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
        self.net
            .send_timeout(
                Frame {
                    peer: self.server.clone(),
                    payload,
                },
                WAIT,
            )
            .unwrap();
    }

    fn hear(&self) -> Option<PeerMessage> {
        let frame = self.inbox.recv_timeout(WAIT).unwrap()?;
        Some(serde_json::from_slice(&frame.payload).unwrap())
    }

    fn ask(&self, id: u64, operation: Operation) -> PeerMessage {
        self.say(&PeerMessage::Request {
            request: Request {
                id,
                deadline_ms: 0,
                operation,
            },
        });
        self.hear().expect("an answer")
    }
}

fn list(kind: &str) -> Operation {
    Operation::ListResources {
        selector: Selector {
            workspace: "w1".into(),
            kind: Some(kind.into()),
            ..Default::default()
        },
        continuation: None,
    }
}

#[test]
fn a_granted_peer_reads_over_quic_and_loses_access_when_revoked() {
    let dir = std::env::temp_dir().join(format!("mesh-serve-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let client_key = SecretKey::generate();
    let client_id = client_key.public().to_string();
    let server_key = dir.join("mesh.key");
    let server_id = load_or_create_key(&server_key)
        .unwrap()
        .public()
        .to_string();

    let mut store = Store::open(&dir.join("run")).unwrap();
    for (kind, name) in [("Task", "visible"), ("Run", "hidden")] {
        store
            .create_resource(
                kind.into(),
                MachineId::local(),
                WorkspaceId::new(1),
                name.into(),
                Spec::from_iter([("target".into(), json!("x"))]),
            )
            .unwrap();
    }
    store
        .grant_peer(&client_id, "w1", &["Task".to_string()])
        .unwrap();
    let store = Arc::new(Mutex::new(store));
    let mut reads = PeerReads::new("local");
    let served = store.clone();
    let serve: Serve = Box::new(move |peer, op| reads.handle(&served, peer, op));
    let mesh = Mesh::start(
        MeshSettings {
            key_path: server_key,
            relays: vec![],
            relay_ca: None,
            allowed: vec![client_id.clone()],
            addresses: vec![],
            port: None,
            bind: None,
            announce_secs: None,
            door: None,
        },
        Some(serve),
        None,
    )
    .unwrap();
    assert_eq!(mesh.id(), server_id);

    let client = Client::new(client_key, &server_id, mesh.local_addrs());

    // Nothing runs before the handshake.
    assert!(matches!(
        client.ask(1, list("Task")),
        PeerMessage::Rejected {
            rejection: Rejection::NotAllowed { .. }
        }
    ));
    client.say(&PeerMessage::Hello {
        offer: Offer::local(),
    });
    assert!(matches!(client.hear(), Some(PeerMessage::Accepted { .. })));

    // A granted kind comes back; a kind outside the grant does not.
    match client.ask(2, list("Task")) {
        PeerMessage::Response { response } => match response.result {
            Reply::Resources { page } => {
                assert_eq!(page.items.len(), 1);
                assert_eq!(page.items[0].name, "visible");
            }
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
    match client.ask(3, list("Run")) {
        PeerMessage::Response { response } => {
            assert!(
                matches!(response.result, Reply::Error { ref code, .. } if code == "forbidden")
            );
        }
        other => panic!("{other:?}"),
    }
    // A mutation never reaches the store: the gate refuses it.
    let cancel = Operation::Cancel {
        workspace: "w1".into(),
        request_id: v2::Uuid::nil(),
        run_uid: v2::Uuid::nil(),
        expected_version: 1,
    };
    assert!(matches!(
        client.ask(4, cancel),
        PeerMessage::Rejected {
            rejection: Rejection::NotAllowed { .. }
        }
    ));

    // Revoking takes the view away on the very next read, with the connection still open.
    store.lock().unwrap().revoke_peer(&client_id, None).unwrap();
    match client.ask(5, list("Task")) {
        PeerMessage::Response { response } => {
            assert!(
                matches!(response.result, Reply::Error { ref code, .. } if code == "forbidden")
            );
        }
        other => panic!("{other:?}"),
    }
    drop(client);
    drop(mesh);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_machine_outside_the_list_gets_no_answer() {
    let dir = std::env::temp_dir().join(format!("mesh-serve-out-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let server_key = dir.join("mesh.key");
    let server_id = load_or_create_key(&server_key)
        .unwrap()
        .public()
        .to_string();
    let serve: Serve =
        Box::new(|_, _| panic!("a machine outside the list must never reach the store"));
    let mesh = Mesh::start(
        MeshSettings {
            key_path: server_key,
            relays: vec![],
            relay_ca: None,
            allowed: vec![],
            addresses: vec![],
            port: None,
            bind: None,
            announce_secs: None,
            door: None,
        },
        Some(serve),
        None,
    )
    .unwrap();
    let stranger = Client::new(SecretKey::generate(), &server_id, mesh.local_addrs());
    let _ = stranger.net.send_timeout(
        Frame {
            peer: server_id.clone(),
            payload: serde_json::to_vec(&PeerMessage::Hello {
                offer: Offer::local(),
            })
            .unwrap(),
        },
        WAIT,
    );
    assert!(
        stranger
            .inbox
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .is_none()
    );
    drop(stranger);
    drop(mesh);
    let _ = std::fs::remove_dir_all(&dir);
}
