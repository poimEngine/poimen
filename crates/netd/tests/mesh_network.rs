//! Three real daemons form a network over QUIC on loopback: one creates it, invites the others,
//! they join, one is removed, and a restart keeps what was agreed (#241).
use poimen_daemon::NetSettings;
use poimen_daemon::{Config, current_uid, serve_until_with_net, socket_path};
use poimen_local::write_request;
use poimen_netd::net::iroh_transport::load_or_create_key;
use poimen_protocol::{Request, RequestBody, Response, ResponseBody, read_frame};
use poimen_sdk::CommunityGovernor;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

struct Node {
    dir: PathBuf,
    runtime: PathBuf,
    id: String,
    port: u16,
    bind: Option<String>,
    advertise: Vec<String>,
    shutdown: Arc<AtomicBool>,
    daemon: Option<JoinHandle<std::io::Result<()>>>,
}

fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

impl Node {
    fn new(dir: PathBuf) -> Self {
        std::fs::create_dir_all(&dir).unwrap();
        let runtime = dir.join("run");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        let id = load_or_create_key(&dir.join("mesh.key"))
            .unwrap()
            .public()
            .to_string();
        let mut node = Self {
            dir,
            runtime,
            id,
            port: free_port(),
            bind: None,
            advertise: Vec::new(),
            shutdown: Arc::new(AtomicBool::new(false)),
            daemon: None,
        };
        node.start();
        node
    }

    fn new_with(dir: PathBuf, port: u16, bind: Option<String>, advertise: Vec<String>) -> Self {
        std::fs::create_dir_all(&dir).unwrap();
        let runtime = dir.join("run");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        let id = load_or_create_key(&dir.join("mesh.key"))
            .unwrap()
            .public()
            .to_string();
        let mut node = Self {
            dir,
            runtime,
            id,
            port,
            bind,
            advertise,
            shutdown: Arc::new(AtomicBool::new(false)),
            daemon: None,
        };
        node.start();
        node
    }

    fn start(&mut self) {
        self.shutdown = Arc::new(AtomicBool::new(false));
        let cfg = Config {
            runtime_dir: self.runtime.clone(),
            holder_program: "/bin/true".into(),
            holder_args: vec![],
            owner_uid: current_uid().unwrap(),
        };
        let settings = NetSettings {
            program: env!("CARGO_BIN_EXE_poimen-net").into(),
            key_path: self.dir.join("mesh.key"),
            state_path: self.dir.join("mesh-network.json"),
            relays: vec![],
            relay_ca: None,
            allowed: vec![],
            port: Some(self.port),
            bind: self.bind.clone(),
            advertise: self.advertise.clone(),
            announce_secs: Some(1),
            door: None,
            client_door: None,
            ssh_port: None,
        };
        let flag = self.shutdown.clone();
        self.daemon = Some(std::thread::spawn(move || {
            serve_until_with_net(
                cfg,
                flag,
                Box::new(CommunityGovernor::default()),
                Some(settings),
            )
        }));
    }

    fn stop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(d) = self.daemon.take() {
            let _ = d.join();
        }
    }

    fn call(&self, body: RequestBody) -> ResponseBody {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(stream) = UnixStream::connect(socket_path(&self.runtime)) {
                stream
                    .set_read_timeout(Some(Duration::from_secs(40)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut c = Client(stream);
                if matches!(
                    c.call(RequestBody::Hello { versions: vec![1] }),
                    ResponseBody::HelloOk { .. }
                ) {
                    return c.call(body);
                }
            }
            assert!(Instant::now() < deadline, "daemon did not come up");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn status(&self) -> (String, u64, Vec<String>) {
        match self.call(RequestBody::MeshStatus) {
            ResponseBody::MeshNetwork {
                role,
                epoch,
                members,
                ..
            } => (role, epoch, members),
            other => panic!("{other:?}"),
        }
    }

    /// Wait until `check` holds for this node's view of the network.
    fn until(&self, what: &str, check: impl Fn(&(String, u64, Vec<String>)) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let view = self.status();
            if check(&view) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}: {view:?}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Client(UnixStream);

impl Client {
    fn call(&mut self, body: RequestBody) -> ResponseBody {
        write_request(&mut self.0, &Request { id: 1, body }).unwrap();
        let res: Response = read_frame(&mut self.0).unwrap();
        res.body
    }
}

fn invite(from: &Node, member: &Node) -> String {
    match from.call(RequestBody::MeshInvite {
        member: member.id.clone(),
    }) {
        ResponseBody::MeshNetwork {
            invitation: Some(text),
            ..
        } => text,
        other => panic!("{other:?}"),
    }
}

fn join(node: &Node, invitation: &str) -> ResponseBody {
    node.call(RequestBody::MeshJoin {
        invitation: invitation.to_owned(),
        wait_ms: 20_000,
    })
}

fn refused(reply: &ResponseBody) -> bool {
    matches!(reply, ResponseBody::Error { .. })
}

#[test]
fn three_machines_form_a_network_lose_a_member_and_survive_a_restart() {
    let root = std::env::temp_dir().join(format!("mesh-network-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (mut a, mut b, c) = (
        Node::new(root.join("a")),
        Node::new(root.join("b")),
        Node::new(root.join("c")),
    );

    // Nobody is in a network, and only the operator of an authority can invite.
    assert_eq!(a.status().0, "none");
    assert!(refused(&a.call(RequestBody::MeshInvite {
        member: b.id.clone()
    })));

    // A creates it and is alone in it.
    assert!(matches!(
        a.call(RequestBody::MeshCreate {
            network_id: "net-1".into()
        }),
        ResponseBody::MeshNetwork { .. }
    ));
    assert_eq!(a.status(), ("authority".into(), 1, vec![a.id.clone()]));
    assert!(
        refused(&a.call(RequestBody::MeshCreate {
            network_id: "net-2".into()
        })),
        "a second network was created"
    );

    // B joins with an invitation made for B.
    let for_b = invite(&a, &b);
    assert!(
        refused(&join(&c, &for_b)),
        "C used an invitation made for B"
    );
    assert!(
        matches!(join(&b, &for_b), ResponseBody::MeshNetwork { ref role, epoch: 2, .. } if role == "member")
    );
    a.until("A sees B", |v| v.1 == 2 && v.2.contains(&b.id));
    assert!(refused(&join(&b, &for_b)), "B joined twice");

    // The invitation is spent: not even B can reuse it elsewhere.
    let for_c = invite(&a, &c);
    assert!(matches!(join(&c, &for_c), ResponseBody::MeshNetwork { .. }));
    // B learns of C from the authority's push.
    b.until("B sees C", |v| v.2.contains(&c.id) && v.1 == 3);
    c.until("C sees everyone", |v| v.2.len() == 3);

    // The authority sees the others: alive, reached directly, with their load and a fresh signal.
    let fleet = |node: &Node| match node.call(RequestBody::MeshFleet) {
        ResponseBody::MeshFleet { rows } => rows,
        other => panic!("{other:?}"),
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    let rows = loop {
        let rows = fleet(&a);
        if rows.len() == 2
            && rows
                .iter()
                .all(|r| r.state == "online" && r.transport.is_some())
        {
            break rows;
        }
        assert!(
            Instant::now() < deadline,
            "the fleet never came up: {rows:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    for row in &rows {
        assert!(row.id == b.id || row.id == c.id);
        assert_eq!(row.transport.as_deref(), Some("direct"));
        assert!(row.rtt_ms.is_some() && row.age_secs.is_some_and(|s| s < 30));
        assert_eq!(row.sessions, Some(0));
        assert!(row.mem_total_mib.is_some_and(|m| m > 0));
    }
    // A member sees the authority and the other member too, and never itself.
    let seen: Vec<String> = fleet(&b).into_iter().map(|r| r.id).collect();
    assert!(!seen.contains(&b.id) && seen.contains(&a.id));

    // Members cannot invite or remove: only the authority can.
    assert!(refused(&b.call(RequestBody::MeshInvite {
        member: c.id.clone()
    })));
    assert!(refused(&b.call(RequestBody::MeshRemove {
        member: c.id.clone()
    })));

    // A removes B: the others learn of it and B is no longer a member of their list.
    assert!(matches!(
        a.call(RequestBody::MeshRemove {
            member: b.id.clone()
        }),
        ResponseBody::MeshNetwork { .. }
    ));
    a.until("A drops B", |v| v.1 == 4 && !v.2.contains(&b.id));
    c.until("C drops B", |v| v.1 == 4 && !v.2.contains(&b.id));
    // A removed machine is never invited again.
    assert!(refused(&a.call(RequestBody::MeshInvite {
        member: b.id.clone()
    })));

    // The removed machine is told: its own view says it was removed, and it keeps no peers.
    b.until("B learns it was removed", |v| v.0 == "removed" && v.1 == 4);
    assert!(refused(&b.call(RequestBody::MeshInvite {
        member: c.id.clone()
    })));

    // A restart keeps the network, with its lists verified again.
    let before = c.status();
    let mut c = c;
    c.stop();
    c.start();
    c.until("C after restart", |v| *v == before);

    // C is off while the network changes, and catches up on its own when it comes back: it finds
    // the authority again from the address it saved when it joined.
    c.stop();
    let d = Node::new(root.join("d"));
    let for_d = invite(&a, &d);
    assert!(matches!(
        join(&d, &for_d),
        ResponseBody::MeshNetwork { epoch: 5, .. }
    ));
    c.start();
    c.until("C catches up", |v| v.1 == 5 && v.2.contains(&d.id));
    d.until("D sees C", |v| v.2.contains(&c.id));

    a.stop();
    a.start();
    a.until("A after restart", |v| {
        v.0 == "authority" && v.1 == 5 && !v.2.contains(&b.id)
    });
    b.stop();
    let _ = std::fs::remove_dir_all(&root);
}

fn pending(node: &Node) -> Vec<poimen_protocol::PendingJoinInfo> {
    match node.call(RequestBody::MeshPending) {
        ResponseBody::MeshPending { rows } => rows,
        other => panic!("{other:?}"),
    }
}

fn pair_line(node: &Node) -> String {
    match node.call(RequestBody::MeshPair) {
        ResponseBody::MeshNetwork {
            invitation: Some(text),
            ..
        } => text,
        other => panic!("{other:?}"),
    }
}

fn wait_for_requests(a: &Node, n: usize) -> Vec<poimen_protocol::PendingJoinInfo> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let rows = pending(a);
        if rows.len() >= n {
            return rows;
        }
        assert!(
            Instant::now() < deadline,
            "requests never arrived: {rows:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn pairing_without_knowing_the_id_needs_a_person_to_compare_a_code_and_approve() {
    use poimen_netd::net::membership::{Invitation, pairing_code};
    let root = std::env::temp_dir().join(format!("mesh-pairing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (a, b, c) = (
        Node::new(root.join("a")),
        Node::new(root.join("b")),
        Node::new(root.join("c")),
    );
    // Only the authority of a network can pair, and nobody is waiting yet.
    assert!(refused(&a.call(RequestBody::MeshPair)));
    assert!(matches!(
        a.call(RequestBody::MeshCreate {
            network_id: "net-1".into()
        }),
        ResponseBody::MeshNetwork { .. }
    ));
    assert!(pending(&a).is_empty());

    // A makes an invitation that is not for any key. Whoever holds the line can ask, no more.
    let line = pair_line(&a);
    let invitation = Invitation::decode(&line).expect("an invitation");
    assert!(invitation.is_open());
    let b_screen = pairing_code(&invitation.token, &invitation.authority, &b.id);
    let c_screen = pairing_code(&invitation.token, &invitation.authority, &c.id);
    assert_ne!(b_screen, c_screen);

    std::thread::scope(|scope| {
        // B holds the line and so does a stranger C that got a copy of it.
        let b_join = scope.spawn(|| join_waiting(&b, &line, 40_000));
        let c_join = scope.spawn(|| join_waiting(&c, &line, 40_000));
        let rows = wait_for_requests(&a, 2);
        // The authority shows each request with the code that machine shows on its own screen.
        let code_of = |id: &str| rows.iter().find(|r| r.member == id).map(|r| r.code.clone());
        assert_eq!(code_of(&b.id).as_deref(), Some(b_screen.as_str()));
        assert_eq!(code_of(&c.id).as_deref(), Some(c_screen.as_str()));
        // Nothing has been added: waiting is not joining.
        assert_eq!(a.status().2, vec![a.id.clone()]);
        // A codes that matches nothing, and an id prefix too short to be one, approve nothing.
        assert!(refused(&a.call(RequestBody::MeshApprove {
            who: "000-000".into()
        })));
        assert!(refused(&a.call(RequestBody::MeshApprove {
            who: b.id[..3].to_string()
        })));
        assert_eq!(a.status().1, 1);

        // The person at A compares and approves the code that B shows.
        let approved = a.call(RequestBody::MeshApprove {
            who: b_screen.clone(),
        });
        assert!(
            matches!(approved, ResponseBody::MeshNetwork { epoch: 2, .. }),
            "{approved:?}"
        );
        let b_answer = b_join.join().unwrap();
        assert!(
            matches!(b_answer, ResponseBody::MeshNetwork { ref role, epoch: 2, .. } if role == "member"),
            "{b_answer:?}"
        );
        // C, with the same line, is told the invitation went to someone else.
        match c_join.join().unwrap() {
            ResponseBody::Error { message, .. } => {
                assert!(message.contains("another machine"), "{message}")
            }
            other => panic!("{other:?}"),
        }
    });
    a.until("B is a member", |v| {
        v.2.contains(&b.id) && !v.2.contains(&c.id)
    });
    assert!(pending(&a).is_empty());

    // A second round: a person can also say no, and the line stays good for the right machine.
    let line2 = pair_line(&a);
    std::thread::scope(|scope| {
        let c_join = scope.spawn(|| join_waiting(&c, &line2, 40_000));
        let rows = wait_for_requests(&a, 1);
        assert_eq!(rows[0].member, c.id);
        let denied = a.call(RequestBody::MeshDeny {
            who: c.id[..10].to_string(),
        });
        assert!(
            matches!(denied, ResponseBody::MeshNetwork { epoch: 2, .. }),
            "{denied:?}"
        );
        match c_join.join().unwrap() {
            ResponseBody::Error { message, .. } => assert!(message.contains("denied"), "{message}"),
            other => panic!("{other:?}"),
        }
    });
    assert!(!a.status().2.contains(&c.id));
    // The spent line from the first round is refused, not answered with a membership.
    assert!(refused(&join_waiting(&c, &line, 10_000)));

    let _ = std::fs::remove_dir_all(&root);
}

/// The first request finds nobody: the machine asks again while it still has time.
#[test]
fn a_join_sent_before_the_authority_is_reachable_still_gets_in() {
    let root = std::env::temp_dir().join(format!("mesh-early-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (mut a, b) = (Node::new(root.join("a")), Node::new(root.join("b")));
    a.call(RequestBody::MeshCreate {
        network_id: "net-1".into(),
    });
    let line = invite(&a, &b);
    a.stop();
    std::thread::scope(|s| {
        let joined = s.spawn(|| join_waiting(&b, &line, 30_000));
        // Longer than one attempt to connect.
        std::thread::sleep(Duration::from_secs(7));
        a.start();
        let reply = joined.join().unwrap();
        assert!(
            matches!(reply, ResponseBody::MeshNetwork { ref role, epoch: 2, .. } if role == "member"),
            "{reply:?}"
        );
    });
    let _ = std::fs::remove_dir_all(&root);
}

fn join_waiting(node: &Node, invitation: &str, wait_ms: u32) -> ResponseBody {
    node.call(RequestBody::MeshJoin {
        invitation: invitation.to_owned(),
        wait_ms,
    })
}

/// Both the authority and a member remember each other's latest announced route on disk (#426):
/// when A moves to a new address and restarts, A still finds B and tells B where A moved; when B
/// then restarts too, B finds A at the new address instead of the old one from the invitation.
#[test]
fn authority_and_member_persist_updated_routes_across_restarts() {
    let root = std::env::temp_dir().join(format!("mesh-routes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (mut a, mut b) = (Node::new(root.join("a")), Node::new(root.join("b")));
    assert!(matches!(
        a.call(RequestBody::MeshCreate {
            network_id: "net-routes".into()
        }),
        ResponseBody::MeshNetwork { .. }
    ));
    let for_b = invite(&a, &b);
    assert!(matches!(join(&b, &for_b), ResponseBody::MeshNetwork { .. }));

    let wait_online = |node: &Node, peer_id: &str, what: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let reply = node.call(RequestBody::MeshFleet);
            if let ResponseBody::MeshFleet { ref rows } = reply
                && rows
                    .iter()
                    .any(|r| r.id == peer_id && r.state == "online" && r.transport.is_some())
            {
                return;
            }
            assert!(Instant::now() < deadline, "{what}: {reply:?}");
            std::thread::sleep(Duration::from_millis(150));
        }
    };
    wait_online(&a, &b.id, "A never saw B online");
    wait_online(&b, &a.id, "B never saw A online");

    // Wait until A has persisted B's announced route on disk, then move A to a brand new port.
    let b_port = format!(":{}", b.port);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let saved = std::fs::read_to_string(a.dir.join("mesh-network.json")).unwrap_or_default();
        if saved.contains(&b_port) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "A did not persist B's route: {saved}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    let old_a_port = a.port;
    a.stop();
    a.port = free_port();
    assert_ne!(a.port, old_a_port);
    a.start();
    // A finds B using B's saved route and announces A's new port; B saves A's new port.
    wait_online(&a, &b.id, "restarted A on new port never reached B");
    let new_a_port = format!(":{}", a.port);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let saved = std::fs::read_to_string(b.dir.join("mesh-network.json")).unwrap_or_default();
        if saved.contains(&new_a_port) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "B did not persist A's updated route ({new_a_port}): {saved}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // Now B also stops and moves to a new port: A cannot dial B's old port, so B must reach A
    // using A's persisted *updated* route (not the stale invitation port).
    b.stop();
    b.port = free_port();
    b.start();
    wait_online(
        &b,
        &a.id,
        "restarted B never reached A at its updated route",
    );
    wait_online(&a, &b.id, "A never saw restarted B online");
    let new_b_port = format!(":{}", b.port);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let saved = std::fs::read_to_string(a.dir.join("mesh-network.json")).unwrap_or_default();
        if saved.contains(&new_b_port) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "A did not persist B's updated route ({new_b_port}): {saved}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    a.stop();
    b.stop();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fixed_bind_port_and_explicit_advertise_connect_directly_without_relay_across_restart() {
    let root = std::env::temp_dir().join(format!("poimen-direct-wg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let fixed_port = free_port();
    // Node A binds exclusively to 127.0.0.1:<fixed_port> (simulating a WireGuard wg0 IP or VPS
    // public IP) with no relays at all, and explicitly advertises both that loopback address and a
    // documentation-range public IP:port to prove `advertise` overrides default socket reporting.
    let expected_addrs = vec![
        format!("127.0.0.1:{fixed_port}"),
        format!("198.51.100.10:{fixed_port}"),
    ];
    let mut a = Node::new_with(
        root.join("a"),
        fixed_port,
        Some("127.0.0.1".into()),
        expected_addrs.clone(),
    );
    let mut b = Node::new(root.join("b"));

    assert!(matches!(
        a.call(RequestBody::MeshCreate {
            network_id: "wg-direct".into()
        }),
        ResponseBody::MeshNetwork { .. }
    ));
    let inv_line = invite(&a, &b);
    let parsed_inv =
        poimen_netd::net::membership::Invitation::decode(&inv_line).expect("valid invitation");
    assert!(parsed_inv.relays.is_empty(), "must have no relays");
    assert_eq!(
        parsed_inv.addresses, expected_addrs,
        "invitation must carry the explicit advertised direct endpoints"
    );

    assert!(matches!(
        join(&b, &inv_line),
        ResponseBody::MeshNetwork { .. }
    ));

    let wait_direct = |node: &Node, peer_id: &str, what: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let reply = node.call(RequestBody::MeshFleet);
            if let ResponseBody::MeshFleet { ref rows } = reply
                && rows.iter().any(|r| {
                    r.id == peer_id
                        && r.state == "online"
                        && r.transport.as_deref() == Some("direct")
                })
            {
                return;
            }
            assert!(Instant::now() < deadline, "{what}: {reply:?}");
            std::thread::sleep(Duration::from_millis(150));
        }
    };
    wait_direct(&a, &b.id, "A never saw B direct");
    wait_direct(&b, &a.id, "B never saw A direct");

    // Restart A on the SAME bind IP + fixed UDP port (simulating VPS/daemon restart without relay).
    a.stop();
    a.start();
    wait_direct(&a, &b.id, "restarted A never reconnected direct to B");
    wait_direct(&b, &a.id, "B never reconnected direct to restarted A");

    a.stop();
    b.stop();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn secondary_failover_single_authority_and_conflict_blocks_new_grants() {
    use poimen_netd::net::membership::Authority;
    use poimen_protocol::ErrorCode;

    let root = std::env::temp_dir().join(format!("poimen-p27-failover-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let mut a = Node::new(root.join("a"));
    let mut b = Node::new(root.join("b"));
    let mut c = Node::new(root.join("c"));

    // 1. Authority A creates the network and admits B (secondary relay/forwarder) and C.
    assert!(matches!(
        a.call(RequestBody::MeshCreate {
            network_id: "p27-lab".into()
        }),
        ResponseBody::MeshNetwork { epoch: 1, .. }
    ));
    let inv_b = invite(&a, &b);
    assert!(matches!(
        join(&b, &inv_b),
        ResponseBody::MeshNetwork { epoch: 2, .. }
    ));
    let inv_c = invite(&a, &c);
    assert!(matches!(
        join(&c, &inv_c),
        ResponseBody::MeshNetwork { epoch: 3, .. }
    ));
    b.until("B learns epoch 3", |s| s.1 == 3 && s.2.len() == 3);
    c.until("C learns epoch 3", |s| s.1 == 3 && s.2.len() == 3);

    // 2. Secondary B can never sign a new list (invite / pair / remove all refused).
    assert!(matches!(
        b.call(RequestBody::MeshInvite {
            member: c.id.clone()
        }),
        ResponseBody::Error { .. }
    ));
    assert!(matches!(
        b.call(RequestBody::MeshPair),
        ResponseBody::Error { .. }
    ));
    assert!(matches!(
        b.call(RequestBody::MeshRemove {
            member: c.id.clone()
        }),
        ResponseBody::Error { .. }
    ));

    // 3. Secondary route propagation while primary authority A is down:
    // C goes offline; A advances membership to epoch 4 by admitting D and propagates to B;
    // then A shuts down; C comes back (knowing B's saved route) and receives epoch 4 from
    // secondary B well under 60 s.
    let c_port_str = format!(":{}", c.port);
    let b_port_str = format!(":{}", b.port);
    // In loopback without relays, give B C's direct address via a Route frame or peer_hints
    // once both have joined; check if B/C already have each other's routes, otherwise seed
    // B's saved peer_hints with C's loopback port (equivalent to having learned C's relay/route).
    b.stop();
    {
        let path = b.dir.join("mesh-network.json");
        let mut doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        doc["peer_hints"][&c.id] = serde_json::json!([format!("127.0.0.1{c_port_str}")]);
        std::fs::write(&path, doc.to_string()).unwrap();
    }
    b.start();
    c.stop();
    {
        let path = c.dir.join("mesh-network.json");
        let mut doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        doc["peer_hints"][&b.id] = serde_json::json!([format!("127.0.0.1{b_port_str}")]);
        std::fs::write(&path, doc.to_string()).unwrap();
    }
    let mut d = Node::new(root.join("d"));
    let inv_d = invite(&a, &d);
    assert!(matches!(
        join(&d, &inv_d),
        ResponseBody::MeshNetwork { epoch: 4, .. }
    ));
    b.until("B learns epoch 4 before A stops", |s| {
        s.1 == 4 && s.2.len() == 4
    });

    let failover_start = Instant::now();
    a.stop();
    d.stop();
    c.start();
    c.until(
        "C catches up to epoch 4 via secondary B while A is down",
        |s| s.1 == 4 && s.2.len() == 4,
    );
    assert!(
        failover_start.elapsed() < Duration::from_secs(60),
        "secondary failover exceeded 60 s: {:?}",
        failover_start.elapsed()
    );

    // 4. Membership conflict at epoch 4 blocks all NEW remote grants on B's daemon,
    // while still allowing revocations, and survives a daemon restart.
    let a_key = load_or_create_key(&a.dir.join("mesh.key")).unwrap();
    let saved_a: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(a.dir.join("mesh-network.json")).unwrap())
            .unwrap();
    let mut split_state: poimen_netd::net::membership::AuthorityState =
        serde_json::from_value(saved_a["state"].clone()).unwrap();
    // Construct a conflicting epoch-4 list signed by A's key with a different member set.
    let extra_id = load_or_create_key(&root.join("extra.key"))
        .unwrap()
        .public()
        .to_string();
    split_state.current.epoch = 3;
    split_state.current.members.retain(|m| m != &d.id);
    let split_auth = Authority::restore(a_key, split_state).unwrap();
    let split_inv = split_auth.invite(&extra_id, 1_900_000_000).unwrap();
    let conflict_signed = split_auth
        .join(&split_inv.token, &extra_id, 1_900_000_000)
        .unwrap();

    // First confirm B allows granting before any conflict exists.
    assert!(matches!(
        b.call(RequestBody::PeerGrant {
            peer: c.id.clone(),
            workspace: "w1".into(),
            kinds: vec!["Task".into()],
        }),
        ResponseBody::PeerAccess { .. }
    ));

    // Deliver the conflicting authority-signed epoch-4 list over real QUIC from member C's key.
    c.stop();
    let c_key = load_or_create_key(&c.dir.join("mesh.key")).unwrap();
    let b_id: poimen_netd::net::iroh_transport::EndpointId = b.id.parse().unwrap();
    let b_addr: std::net::SocketAddr = format!("127.0.0.1:{}", b.port).parse().unwrap();
    let payload = serde_json::to_vec(&poimen_protocol::peer::PeerMessage::Membership {
        payload: conflict_signed.payload,
        signature: conflict_signed.signature,
    })
    .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        use poimen_netd::net::{
            Frame, Transport,
            iroh_transport::{IrohConfig, IrohTransport},
        };
        use std::collections::{BTreeSet, HashMap};
        let sender = IrohTransport::bind(IrohConfig {
            secret: c_key,
            relays: vec![],
            relay_roots: vec![],
            allowed: BTreeSet::from([b_id]),
            addresses: HashMap::from([(b_id, vec![b_addr])]),
            port: None,
            bind: None,
            limits: Default::default(),
            terminals: None,
            ssh: None,
            delegation: None,
        })
        .await
        .unwrap();
        // Send Hello agreement first, then the conflicting Membership list.
        let hello = serde_json::to_vec(&poimen_protocol::peer::PeerMessage::Hello {
            offer: poimen_protocol::peer::Offer::local(),
        })
        .unwrap();
        sender
            .send(Frame {
                peer: b.id.clone(),
                payload: hello,
            })
            .await
            .unwrap();
        sender
            .send(Frame {
                peer: b.id.clone(),
                payload,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        sender.shutdown().await;
    });

    // Wait until B persists conflict_epoch=4 and daemon rejects new grants.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = b.call(RequestBody::PeerGrant {
            peer: a.id.clone(),
            workspace: "w1".into(),
            kinds: vec!["Task".into()],
        });
        if matches!(
            reply,
            ResponseBody::Error {
                code: ErrorCode::InvalidState,
                ref message,
            } if message.contains("membership conflict")
        ) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "B did not block new grant after conflict: {reply:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // All other new grant types must also be blocked on B.
    assert!(matches!(
        b.call(RequestBody::PeerQuota {
            peer: a.id.clone(),
            memory_mib: 256,
            max_sessions: 1,
        }),
        ResponseBody::Error {
            code: ErrorCode::InvalidState,
            ref message,
        } if message.contains("membership conflict")
    ));
    assert!(matches!(
        b.call(RequestBody::PeerSsh {
            peer: a.id.clone(),
            allow: true,
        }),
        ResponseBody::Error {
            code: ErrorCode::InvalidState,
            ref message,
        } if message.contains("membership conflict")
    ));
    assert!(matches!(
        b.call(RequestBody::PeerTerminals {
            peer: a.id.clone(),
            workspace: "w1".into(),
            access: Some(poimen_protocol::terminal::Access::Observe),
        }),
        ResponseBody::Error {
            code: ErrorCode::InvalidState,
            ref message,
        } if message.contains("membership conflict")
    ));

    // Revocations MUST remain allowed during a membership conflict!
    assert!(matches!(
        b.call(RequestBody::PeerRevoke {
            peer: c.id.clone(),
            workspace: Some("w1".into()),
        }),
        ResponseBody::PeerAccess { .. }
    ));
    assert!(matches!(
        b.call(RequestBody::PeerQuota {
            peer: c.id.clone(),
            memory_mib: 0,
            max_sessions: 0,
        }),
        ResponseBody::PeerAccess { .. }
    ));
    assert!(matches!(
        b.call(RequestBody::PeerSsh {
            peer: c.id.clone(),
            allow: false,
        }),
        ResponseBody::PeerAccess { .. }
    ));
    assert!(matches!(
        b.call(RequestBody::PeerTerminals {
            peer: c.id.clone(),
            workspace: "w1".into(),
            access: None,
        }),
        ResponseBody::PeerAccess { .. }
    ));

    // Conflict lock must survive a full restart of B's daemon and poimen-net helper.
    b.stop();
    b.start();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = b.call(RequestBody::PeerGrant {
            peer: a.id.clone(),
            workspace: "w1".into(),
            kinds: vec!["Task".into()],
        });
        if matches!(
            reply,
            ResponseBody::Error {
                code: ErrorCode::InvalidState,
                ref message,
            } if message.contains("membership conflict")
        ) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "restarted B did not keep membership conflict lock: {reply:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    b.stop();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn library_revision_survives_disconnect_and_resolves_offline_edits() {
    use poimen_protocol::v2::Uuid;
    use poimen_sdk::{PoimenClient, library_mesh::*};

    let root = std::env::temp_dir().join(format!("mesh-lib-{}", Uuid::now_v7()));
    let mut a = Node::new(root.join("a"));
    let mut b = Node::new(root.join("b"));
    assert!(matches!(
        a.call(RequestBody::MeshCreate {
            network_id: "library".into()
        }),
        ResponseBody::MeshNetwork { .. }
    ));
    assert!(matches!(
        join(&b, &invite(&a, &b)),
        ResponseBody::MeshNetwork { .. }
    ));
    a.until("paired", |s| s.2.contains(&b.id));
    b.until("paired", |s| s.2.contains(&a.id));
    let scope = Scope::Project("team".into());
    let padded = format!(
        "{}{}",
        include_str!("../../../tests/fixtures/flows/review.json"),
        " ".repeat(CHUNK)
    );
    let source = padded.as_str();
    let connect = |n: &Node| PoimenClient::connect(&socket_path(&n.runtime)).unwrap();
    let deadline = || Instant::now() + Duration::from_secs(15);
    let control = |n: &Node| {
        poimen_sdk::ControlClient::connect_until(&socket_path(&n.runtime), deadline()).unwrap()
    };
    use poimen_sdk::library;
    let project = |n: &Node| library::Scope::Project {
        root: n.dir.to_str().unwrap().into(),
    };
    for n in [&a, &b] {
        assert!(
            matches!(n.call(RequestBody::CreateWorkspace),ResponseBody::WorkspaceCreated {workspace} if workspace.to_string()=="w1")
        );
        connect(n)
            .library_mesh(Command::Bind {
                scope: scope.clone(),
                root: n.dir.to_str().unwrap().into(),
            })
            .unwrap();
    }
    let grant = |n: &Node, peer: &Node, rights: Rights| {
        connect(n)
            .library_mesh(Command::Grant {
                peer: peer.id.clone(),
                scope: scope.clone(),
                rights,
            })
            .unwrap()
    };
    let saved = control(&a)
        .save_flow_until(
            "w1",
            &project(&a),
            library::Edit {
                id: None,
                base: None,
                name: "review".into(),
                format: library::Format::Json,
                tags: vec![],
            },
            source,
            deadline(),
        )
        .unwrap();
    let pattern = saved.id;
    let first = saved.revision.to_string();
    let base = connect(&a).library_entry(&scope, &first).unwrap().revision;
    assert_eq!(base.pattern, pattern);
    assert!(connect(&b).sync_library(&a.id, &scope, false).is_err());
    grant(
        &a,
        &b,
        Rights {
            read: true,
            ..Default::default()
        },
    );
    let transfer = |action| PeerRequest::Transfer {
        scope: scope.clone(),
        action,
    };
    let read = |offset| Command::Remote {
        peer: a.id.clone(),
        request: transfer(Transfer::Chunk {
            id: first.clone(),
            offset,
        }),
    };
    let Answer::Chunk { offset, data } = connect(&b).library_mesh(read(0)).unwrap() else {
        panic!("expected source chunk")
    };
    connect(&b)
        .library_mesh(Command::Local {
            request: transfer(Transfer::Offer {
                id: first.clone(),
                revision: base.clone(),
            }),
        })
        .unwrap();
    assert_eq!(
        connect(&b)
            .library_mesh(Command::Local {
                request: transfer(Transfer::Append {
                    id: first.clone(),
                    offset,
                    data
                })
            })
            .unwrap(),
        Answer::Receipt {
            offset: Some(CHUNK as u32)
        }
    );
    grant(&a, &b, Rights::default());
    assert!(connect(&b).library_mesh(read(CHUNK as u32)).is_err());
    assert_eq!(
        connect(&b)
            .library_mesh(Command::Status {
                peer: a.id.clone(),
                scope: scope.clone()
            })
            .unwrap(),
        Answer::Status {
            status: "access_denied".into()
        }
    );
    b.stop();
    b.start();
    b.until("B rejoined with a partial transfer", |s| s.1 == 2);
    grant(
        &a,
        &b,
        Rights {
            read: true,
            ..Default::default()
        },
    );
    let stats = connect(&b).sync_library(&a.id, &scope, false).unwrap();
    assert_eq!((stats.chunks, stats.bytes), (1, source.len() - CHUNK));
    assert_eq!(
        connect(&b)
            .sync_library(&a.id, &scope, false)
            .unwrap()
            .bytes,
        0
    );
    assert!(connect(&b).sync_library(&a.id, &scope, true).is_err());

    a.stop();
    b.stop();
    b.start();
    b.until("B reopened", |s| s.1 == 2);
    let mut cb = connect(&b);
    let mut local = control(&b);
    let library::Answer::Page { entries, .. } = local
        .library_until(
            "w1",
            &project(&b),
            library::Command::List {
                query: "review".into(),
                cursor: None,
                limit: 8,
                deleted: false,
            },
            deadline(),
        )
        .unwrap()
    else {
        panic!("expected search results")
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].revision, saved.revision);
    assert_eq!(
        local
            .open_flow_until(
                "w1",
                &project(&b),
                pattern,
                Some(saved.revision),
                deadline()
            )
            .unwrap()
            .1,
        source
    );
    let copied = cb.library_entry(&scope, &first).unwrap();
    assert_eq!(
        cb.library_source(&scope, &copied).unwrap(),
        source.as_bytes()
    );
    let right = Uuid::now_v7().to_string();
    let mut renamed = base.clone();
    renamed.parents = vec![first.clone()];
    renamed.name = "renamed".into();
    cb.save_mesh_revision(&scope, &right, renamed.clone(), source.as_bytes())
        .unwrap();

    a.start();
    a.until("A reopened", |s| s.1 == 2);
    let mut ca = connect(&a);
    let left = Uuid::now_v7().to_string();
    let changed = source.replace("\"x\":0", "\"x\":9");
    let mut moved = base.clone();
    moved.parents = vec![first.clone()];
    moved.blob = source_digest(changed.as_bytes());
    moved.size = changed.len() as u32;
    ca.save_mesh_revision(&scope, &left, moved, changed.as_bytes())
        .unwrap();
    cb.sync_library(&a.id, &scope, false).unwrap();
    let review = Review::load(&mut cb, &scope, &right, &left).unwrap();
    assert!(review.lines().iter().any(|s| s.contains("renamed")));
    let merged = Uuid::now_v7().to_string();
    review
        .resolve(
            &mut cb,
            &scope,
            false,
            Some((Format::Json, changed.as_bytes())),
            &merged,
        )
        .unwrap();
    grant(
        &a,
        &b,
        Rights {
            read: true,
            write: true,
            ..Default::default()
        },
    );
    cb.sync_library(&a.id, &scope, true).unwrap();
    let heads = ca.library_heads(&scope).unwrap();
    assert_eq!(heads.len(), 1);
    assert_eq!(heads[0].id, merged);
    assert_eq!(heads[0].revision.parents.len(), 2);
    assert_eq!(heads[0].revision.name, "renamed");
    assert_eq!(
        ca.library_source(&scope, &heads[0]).unwrap(),
        changed.as_bytes()
    );
    grant(&a, &b, Rights::default());
    assert!(cb.sync_library(&a.id, &scope, false).is_err());
    assert_eq!(
        cb.library_mesh(Command::Status {
            peer: a.id.clone(),
            scope
        })
        .unwrap(),
        Answer::Status {
            status: "access_denied".into()
        }
    );
}
