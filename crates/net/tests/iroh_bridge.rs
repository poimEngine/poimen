//! Two real iroh endpoints on loopback, each behind its own `Net` bridge. No relay, no Internet.
#![cfg(feature = "iroh")]
use iroh::{EndpointId, SecretKey};
use poimen_net::iroh_transport::{IrohConfig, IrohTransport};
use poimen_net::{Frame, Inbox, Limits, Net, SendError};
use std::collections::{BTreeSet, HashMap};
use std::sync::mpsc;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);

struct Node {
    net: Net,
    inbox: Inbox,
    id: EndpointId,
    addrs: Vec<std::net::SocketAddr>,
}

fn node(
    secret: SecretKey,
    allowed: &[EndpointId],
    peers: &[(EndpointId, Vec<std::net::SocketAddr>)],
    limits: Limits,
) -> Node {
    let id = secret.public();
    let (info_tx, info_rx) = mpsc::channel();
    let cfg = IrohConfig {
        secret,
        relays: vec![],
        relay_roots: vec![],
        allowed: allowed.iter().copied().collect::<BTreeSet<_>>(),
        addresses: peers.iter().cloned().collect::<HashMap<_, _>>(),
        port: None,
        bind: None,
        limits: Default::default(),
        terminals: None,
        delegation: None,
        ssh: None,
    };
    let (net, inbox) = Net::start_with(
        move || async move {
            let t = IrohTransport::bind(cfg).await?;
            info_tx.send(t.local_addrs()).unwrap();
            Ok(t)
        },
        limits,
    )
    .expect("start");
    Node {
        net,
        inbox,
        id,
        addrs: info_rx.recv().unwrap(),
    }
}

fn frame(to: EndpointId, body: &[u8]) -> Frame {
    Frame {
        peer: to.to_string(),
        payload: body.to_vec(),
    }
}

fn pair(limits: Limits) -> (Node, Node) {
    let (ka, kb) = (SecretKey::generate(), SecretKey::generate());
    let (ida, idb) = (ka.public(), kb.public());
    // B must know A's address to dial; A learns B when B connects, and replies on that link.
    let a = node(ka, &[idb], &[], limits);
    let b = node(kb, &[ida], &[(ida, a.addrs.clone())], limits);
    (a, b)
}

#[test]
fn frames_cross_in_both_directions_in_order() {
    let (a, b) = pair(Limits::default());
    for i in 0..20u8 {
        b.net.send_timeout(frame(a.id, &[i]), WAIT).unwrap();
    }
    for i in 0..20u8 {
        let f = a.inbox.recv_timeout(WAIT).unwrap().expect("frame from b");
        assert_eq!(f.payload, vec![i]);
        assert_eq!(f.peer, b.id.to_string());
    }
    a.net.send_timeout(frame(b.id, b"pong"), WAIT).unwrap();
    assert_eq!(
        b.inbox.recv_timeout(WAIT).unwrap().unwrap().payload,
        b"pong"
    );
}

#[test]
fn a_peer_outside_the_list_never_delivers_a_frame() {
    // Same setup twice: the only difference is whether A lists C.
    for (listed, expect_frame) in [(true, true), (false, false)] {
        let (ka, kc) = (SecretKey::generate(), SecretKey::generate());
        let (ida, idc) = (ka.public(), kc.public());
        let allow: Vec<EndpointId> = if listed { vec![idc] } else { vec![] };
        let a = node(ka, &allow, &[], Limits::default());
        let c = node(kc, &[ida], &[(ida, a.addrs.clone())], Limits::default());
        let _ = c.net.send_timeout(frame(a.id, b"let me in"), WAIT);
        let got = a.inbox.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(got.is_some(), expect_frame, "listed={listed}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn revoking_a_peer_closes_its_link_and_refuses_it_again() {
    use poimen_net::Transport;
    let (ka, kb) = (SecretKey::generate(), SecretKey::generate());
    let (ida, idb) = (ka.public(), kb.public());
    let cfg = |secret,
               allowed: Vec<EndpointId>,
               peers: HashMap<EndpointId, Vec<std::net::SocketAddr>>| IrohConfig {
        secret,
        relays: vec![],
        relay_roots: vec![],
        allowed: allowed.into_iter().collect(),
        addresses: peers,
        port: None,
        bind: None,
        limits: Default::default(),
        terminals: None,
        delegation: None,
        ssh: None,
    };
    let a = IrohTransport::bind(cfg(ka, vec![idb], HashMap::new()))
        .await
        .unwrap();
    let b = IrohTransport::bind(cfg(kb, vec![ida], HashMap::from([(ida, a.local_addrs())])))
        .await
        .unwrap();
    b.send(frame(ida, b"one")).await.unwrap();
    assert_eq!(a.recv().await.unwrap().unwrap().payload, b"one");
    a.revoke_peer(idb).await;
    // B's old connection is closed; a fresh dial is turned away at the handshake.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = b.send(frame(ida, b"two")).await;
    let late = tokio::time::timeout(Duration::from_secs(2), a.recv()).await;
    assert!(late.is_err(), "a revoked peer delivered {late:?}");
    // And A refuses to send to it.
    assert!(a.send(frame(idb, b"x")).await.is_err());
}

#[test]
fn a_slow_receiver_slows_the_sender_without_growing_memory() {
    let limits = Limits {
        outbound: 4,
        inbound: 4,
    };
    let (a, b) = pair(limits);
    let body = vec![7u8; 32 * 1024];
    let mut refused = 0;
    let mut sent = 0;
    for _ in 0..400 {
        match b.net.send(frame(a.id, &body)) {
            Ok(()) => sent += 1,
            Err(SendError::Full(_)) => refused += 1,
            Err(e) => panic!("{e:?}"),
        }
    }
    // Nobody reads on A: the queues must have refused part of the burst instead of buffering all.
    assert!(refused > 0, "sent {sent}, refused {refused}");
    assert!(b.net.stats().sent <= sent);
    // Once A reads, what was accepted arrives.
    let mut got = 0;
    while a
        .inbox
        .recv_timeout(Duration::from_secs(3))
        .unwrap()
        .is_some()
    {
        got += 1;
    }
    assert!(got > 0 && got <= sent, "got {got} of {sent}");
}

#[test]
fn shutdown_returns_promptly_and_closes_the_inbox() {
    let (a, b) = pair(Limits::default());
    b.net.send_timeout(frame(a.id, b"x"), WAIT).unwrap();
    let t = std::time::Instant::now();
    a.net.shutdown();
    b.net.shutdown();
    assert!(t.elapsed() < Duration::from_secs(5));
    assert!(a.net.send(frame(b.id, b"late")).is_err());
}

#[test]
fn revoking_through_the_bridge_closes_the_link_and_allowing_readmits() {
    let (a, b) = pair(Limits::default());
    b.net.send_timeout(frame(a.id, b"before"), WAIT).unwrap();
    assert_eq!(
        a.inbox.recv_timeout(WAIT).unwrap().unwrap().payload,
        b"before"
    );

    a.net.revoke(&b.id.to_string()).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    // B keeps trying; nothing may arrive while it is revoked, new dials included.
    for _ in 0..3 {
        let _ = b.net.send_timeout(frame(a.id, b"while revoked"), WAIT);
        std::thread::sleep(Duration::from_millis(300));
    }
    assert!(
        a.inbox
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .is_none()
    );

    a.net.allow(&b.id.to_string()).unwrap();
    let deadline = std::time::Instant::now() + WAIT;
    let mut got = None;
    while got.is_none() && std::time::Instant::now() < deadline {
        let _ = b.net.send_timeout(frame(a.id, b"after"), WAIT);
        got = a.inbox.recv_timeout(Duration::from_secs(1)).unwrap();
    }
    assert_eq!(got.expect("readmitted").payload, b"after");
}

#[tokio::test(flavor = "current_thread")]
async fn a_peer_route_keeps_relays_and_addresses_and_ignores_the_rest() {
    use poimen_net::Transport;
    let (ka, kb) = (SecretKey::generate(), SecretKey::generate());
    let a = IrohTransport::bind(IrohConfig {
        secret: ka,
        relays: vec![],
        relay_roots: vec![],
        allowed: BTreeSet::from([kb.public()]),
        addresses: HashMap::new(),
        port: None,
        bind: None,
        limits: Default::default(),
        terminals: None,
        delegation: None,
        ssh: None,
    })
    .await
    .unwrap();
    let peer = kb.public();
    assert_eq!(a.known_route(peer), (vec![], vec![]));
    let many: Vec<String> = (0..9)
        .map(|i| format!("https://relay{i}.example.com"))
        .collect();
    let mut hints = many.clone();
    hints.extend([
        "10.1.2.3:4000".to_string(),
        "nonsense".to_string(),
        "http://insecure.example.com".to_string(),
    ]);
    a.hint(&peer.to_string(), &hints).await;
    let (relays, addresses) = a.known_route(peer);
    assert_eq!(relays.len(), 4, "relays are bounded");
    assert_eq!(
        addresses,
        vec!["10.1.2.3:4000".parse::<std::net::SocketAddr>().unwrap()]
    );
    // A new announcement replaces the old route instead of piling up.
    a.hint(
        &peer.to_string(),
        &["https://relay-b.example.com".to_string()],
    )
    .await;
    assert_eq!(a.known_route(peer).0.len(), 1);
    // A hint for a key that is not valid is dropped.
    a.hint("nope", &["https://x.example.com".to_string()]).await;
}

#[test]
fn the_bridge_reports_how_a_connected_peer_is_reached() {
    use poimen_net::PathKind;
    let (a, b) = pair(Limits::default());
    // No connection yet, or a stranger: nothing to report.
    assert_eq!(
        a.net.path(&b.id.to_string(), Duration::from_millis(500)),
        None
    );
    b.net.send_timeout(frame(a.id, b"hello"), WAIT).unwrap();
    assert_eq!(
        a.inbox.recv_timeout(WAIT).unwrap().unwrap().payload,
        b"hello"
    );
    // Loopback is a direct path, with a round trip measured in the lab clock, not seconds.
    let mut seen = None;
    for _ in 0..20 {
        seen = a.net.path(&b.id.to_string(), Duration::from_secs(2));
        if seen.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let info = seen.expect("a path for a connected peer");
    assert_eq!(info.kind, PathKind::Direct);
    assert!(info.rtt < Duration::from_secs(1), "{:?}", info.rtt);
    assert_eq!(a.net.path("not-a-key", Duration::from_millis(500)), None);
}

#[test]
fn an_open_door_lets_unlisted_machines_in_and_closing_it_sends_them_out() {
    let (ka, kc, kd) = (
        SecretKey::generate(),
        SecretKey::generate(),
        SecretKey::generate(),
    );
    let (ida, idd) = (ka.public(), kd.public());
    let a = node(ka, &[], &[], Limits::default()); // lists nobody
    let c = node(kc, &[ida], &[(ida, a.addrs.clone())], Limits::default());
    let d = node(kd, &[ida], &[(ida, a.addrs.clone())], Limits::default());

    // Door shut: nothing from a stranger arrives.
    let _ = c.net.send_timeout(frame(a.id, b"closed"), WAIT);
    assert!(
        a.inbox
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .is_none()
    );

    // Door open: strangers get in, and a frame from each arrives with its key.
    a.net.guests(true).unwrap();
    a.net.settle(WAIT);
    let mut got = vec![];
    let deadline = std::time::Instant::now() + WAIT;
    while got.len() < 2 && std::time::Instant::now() < deadline {
        let _ = c.net.send_timeout(frame(a.id, b"c"), WAIT);
        let _ = d.net.send_timeout(frame(a.id, b"d"), WAIT);
        while let Ok(Some(f)) = a.inbox.recv_timeout(Duration::from_millis(500)) {
            if !got.contains(&f.peer) {
                got.push(f.peer);
            }
        }
    }
    assert!(
        got.contains(&c.id.to_string()) && got.contains(&idd.to_string()),
        "{got:?}"
    );

    // One of them is listed meanwhile; closing the door keeps it and sends the other out.
    a.net.allow(&idd.to_string()).unwrap();
    a.net.guests(false).unwrap();
    a.net.settle(WAIT);
    std::thread::sleep(Duration::from_millis(500));
    while a
        .inbox
        .recv_timeout(Duration::from_millis(200))
        .unwrap()
        .is_some()
    {}
    for _ in 0..3 {
        let _ = c.net.send_timeout(frame(a.id, b"c after"), WAIT);
        let _ = d.net.send_timeout(frame(a.id, b"d after"), WAIT);
        std::thread::sleep(Duration::from_millis(300));
    }
    let mut after = vec![];
    while let Ok(Some(f)) = a.inbox.recv_timeout(Duration::from_millis(500)) {
        after.push((f.peer, f.payload));
    }
    assert!(
        after.iter().any(|(p, _)| *p == idd.to_string()),
        "the listed one was cut off: {after:?}"
    );
    assert!(
        after.iter().all(|(p, _)| *p != c.id.to_string()),
        "the guest stayed: {after:?}"
    );
}

/// What a machine tells others to dial is an address they can reach: when this host has a route
/// out, no advertised address is loopback (another machine could never use it).
#[test]
fn the_advertised_addresses_are_not_loopback_when_there_is_a_route() {
    let has_route = std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("192.0.2.1:9").map(|_| s))
        .and_then(|s| s.local_addr())
        .is_ok_and(|a| !a.ip().is_unspecified() && !a.ip().is_loopback());
    let n = node(SecretKey::generate(), &[], &[], Limits::default());
    assert!(!n.addrs.is_empty());
    if has_route {
        let v4: Vec<_> = n.addrs.iter().filter(|a| a.is_ipv4()).collect();
        assert!(!v4.is_empty(), "{:?}", n.addrs);
        assert!(v4.iter().all(|a| !a.ip().is_loopback()), "{:?}", n.addrs);
    }
}

/// A machine that is sent out first gets the message that says why, and from then on nothing it
/// sends is delivered. The message is long so that it is still on its way when the door closes.
#[test]
fn a_machine_sent_out_hears_why_and_is_not_heard_again() {
    const PARTS: u8 = 8;
    for listed in [true, false] {
        for round in 0..5 {
            let (ka, kb) = (SecretKey::generate(), SecretKey::generate());
            let (ida, idb) = (ka.public(), kb.public());
            let allow: Vec<EndpointId> = if listed { vec![idb] } else { vec![] };
            let a = node(ka, &allow, &[], Limits::default());
            let b = node(kb, &[ida], &[(ida, a.addrs.clone())], Limits::default());
            a.net.guests(!listed).unwrap();
            assert!(a.net.settle(WAIT));
            b.net.send_timeout(frame(ida, b"hello"), WAIT).unwrap();
            a.inbox.recv_timeout(WAIT).unwrap().expect("hello");

            for part in 0..PARTS {
                let body = vec![part; 60 * 1024];
                a.net.send_timeout(frame(idb, &body), WAIT).unwrap();
            }
            assert!(a.net.drain(WAIT));
            if listed {
                a.net.revoke(&idb.to_string()).unwrap();
            } else {
                a.net.guests(false).unwrap();
            }
            assert!(a.net.settle(WAIT));
            for _ in 0..200 {
                let _ = b.net.send(frame(ida, b"after"));
            }
            for part in 0..PARTS {
                let got = b.inbox.recv_timeout(WAIT).unwrap();
                assert!(
                    got.is_some_and(|f| f.payload[0] == part),
                    "listed {listed}, round {round}: part {part} never arrived"
                );
            }
            let after = a.inbox.recv_timeout(Duration::from_millis(300)).unwrap();
            assert!(after.is_none(), "listed {listed}, round {round}: {after:?}");
        }
    }
}

/// Cutting a dead primary route and supplying a secondary route via control-plane `hint`
/// recovers bidirectional QUIC delivery well below the 60 s P27 budget.
#[test]
fn switching_to_a_secondary_route_recovers_communication_under_sixty_seconds() {
    let (ka, kb) = (SecretKey::generate(), SecretKey::generate());
    let (ida, idb) = (ka.public(), kb.public());
    let dead_port = {
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.local_addr().unwrap()
    };
    let a = node(ka, &[idb], &[], Limits::default());
    // B starts knowing only a dead primary endpoint for A.
    let b = node(kb, &[ida], &[(ida, vec![dead_port])], Limits::default());

    let started = std::time::Instant::now();
    // Publish A's live secondary route (as the control plane does on relay/route failover).
    let live_hints: Vec<String> = a.addrs.iter().map(|addr| addr.to_string()).collect();
    b.net.hint(&ida.to_string(), live_hints).unwrap();
    assert!(b.net.settle(WAIT));

    b.net
        .send_timeout(frame(ida, b"via-secondary"), WAIT)
        .unwrap();
    let got = a
        .inbox
        .recv_timeout(WAIT)
        .unwrap()
        .expect("frame over secondary route");
    assert_eq!(got.payload, b"via-secondary");
    assert_eq!(got.peer, idb.to_string());

    a.net
        .send_timeout(frame(idb, b"secondary-ack"), WAIT)
        .unwrap();
    let ack = b
        .inbox
        .recv_timeout(WAIT)
        .unwrap()
        .expect("reply over secondary route");
    assert_eq!(ack.payload, b"secondary-ack");
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "failover took too long: {:?}",
        started.elapsed()
    );

    a.net.shutdown();
    b.net.shutdown();
}
