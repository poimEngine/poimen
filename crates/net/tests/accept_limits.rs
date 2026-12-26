//! A stranger that hammers an open endpoint costs a bounded number of handshakes, and the endpoint
//! still serves a listed peer once the flood stops (#239). Real QUIC on loopback, no relay.
#![cfg(feature = "iroh")]
use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey, endpoint::presets};
use poimen_net::accept_limit::AcceptLimits;
use poimen_net::iroh_transport::{ALPN, IrohConfig, IrohTransport};
use poimen_net::{Frame, Transport};
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

async fn server(limits: AcceptLimits, allowed: BTreeSet<iroh::EndpointId>) -> IrohTransport {
    IrohTransport::bind(IrohConfig {
        secret: SecretKey::generate(),
        relays: vec![],
        relay_roots: vec![],
        allowed,
        addresses: HashMap::new(),
        port: None,
        bind: None,
        limits,
        terminals: None,
        delegation: None,
        ssh: None,
    })
    .await
    .unwrap()
}

/// `attempts` connection tries at once from fresh stranger endpoints on loopback.
async fn flood(target: &IrohTransport, attempts: usize) {
    let addrs = target.local_addrs();
    let mut tries = Vec::new();
    for _ in 0..attempts {
        let addrs = addrs.clone();
        let id = target.id();
        tries.push(tokio::spawn(async move {
            let ep = Endpoint::builder(presets::Minimal)
                .secret_key(SecretKey::generate())
                .relay_mode(RelayMode::Disabled)
                .bind()
                .await
                .unwrap();
            let mut addr = EndpointAddr::new(id);
            for a in addrs {
                addr = addr.with_ip_addr(a);
            }
            let _ = tokio::time::timeout(Duration::from_secs(4), ep.connect(addr, ALPN)).await;
            ep.close().await;
        }));
    }
    for t in tries {
        let _ = t.await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_flood_of_strangers_is_bounded_and_a_listed_peer_still_gets_in() {
    let limits = AcceptLimits::default();
    let guarded = server(limits, BTreeSet::new()).await;
    let started = std::time::Instant::now();
    flood(&guarded, 200).await;
    let spent = started.elapsed().as_secs_f64();
    let capped = guarded.stranger_handshakes();

    let open = server(
        AcceptLimits {
            per_source_rate: 1e9,
            per_source_burst: 1e9,
            global_rate: 1e9,
            global_burst: 1e9,
            retry_rate: 1e9,
            retry_burst: 1e9,
            max_sources: 4096,
        },
        BTreeSet::new(),
    )
    .await;
    flood(&open, 200).await;
    let uncapped = open.stranger_handshakes();

    eprintln!(
        "flood of 200: {capped} handshakes with limits, {uncapped} without, over {spent:.1}s"
    );
    // The limits are what keep it low: without them nearly every attempt finishes a handshake.
    assert!(
        uncapped >= 150,
        "the flood did not reach the endpoint: {uncapped}"
    );
    // A source earns its burst plus its rate over the time the flood lasted; a little slack for
    // retransmitted first packets that arrive just as a token appears, and for a slow runner
    // measuring the flood a little short. Without limits about 199 get through.
    let ceiling = limits.per_source_burst + limits.per_source_rate * spent + 12.0;
    assert!(
        capped as f64 <= ceiling,
        "{capped} handshakes in {spent:.1}s, ceiling {ceiling:.0}"
    );
    assert!(
        capped > 0,
        "nothing got through, so the test proves nothing"
    );
    assert!(
        capped * 4 < uncapped,
        "limits barely helped: {capped} against {uncapped}"
    );

    // A listed peer on the same address gets in once the bucket has refilled.
    let peer_key = SecretKey::generate();
    guarded.allow(peer_key.public());
    let peer = IrohTransport::bind(IrohConfig {
        secret: peer_key,
        relays: vec![],
        relay_roots: vec![],
        allowed: BTreeSet::from([guarded.id()]),
        addresses: HashMap::from([(guarded.id(), guarded.local_addrs())]),
        port: None,
        bind: None,
        limits: AcceptLimits::default(),
        terminals: None,
        delegation: None,
        ssh: None,
    })
    .await
    .unwrap();
    let peer_id = peer.id().to_string();
    let mut delivered = false;
    for _ in 0..20 {
        let sent = peer
            .send(Frame {
                peer: guarded.id().to_string(),
                payload: b"hello".to_vec(),
            })
            .await;
        if sent.is_ok()
            && let Ok(Ok(Some(frame))) =
                tokio::time::timeout(Duration::from_secs(1), guarded.recv()).await
        {
            assert_eq!(frame.peer, peer_id);
            delivered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(delivered, "the listed peer never got in after the flood");
}
