//! Terminals over QUIC: a listed peer opens a stream and it is joined byte for byte to whatever the
//! connector returns; nobody else gets that far, a revoked peer loses its streams, and without a
//! connector the protocol is not offered at all. Real QUIC on loopback, no relay.
#![cfg(feature = "iroh")]
use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey, endpoint::presets};
use poimen_net::Transport;
use poimen_net::iroh_transport::{IrohConfig, IrohTransport, TERMINAL_ALPN, TerminalConnector};
use std::collections::{BTreeSet, HashMap};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Seen = Arc<Mutex<Vec<String>>>;

/// A connector whose far end echoes every byte, and remembers for which peer it was asked.
fn echo() -> (TerminalConnector, Seen) {
    let seen: Seen = Arc::default();
    let log = seen.clone();
    let connector: TerminalConnector = Arc::new(move |peer: &str| {
        log.lock().unwrap().push(peer.to_owned());
        let (ours, mut theirs) = std::os::unix::net::UnixStream::pair()?;
        std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            while let Ok(n) = theirs.read(&mut buf) {
                if n == 0 || theirs.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
        });
        Ok(ours)
    });
    (connector, seen)
}

async fn server(
    allowed: BTreeSet<iroh::EndpointId>,
    terminals: Option<TerminalConnector>,
) -> IrohTransport {
    IrohTransport::bind(IrohConfig {
        secret: SecretKey::generate(),
        relays: vec![],
        relay_roots: vec![],
        allowed,
        addresses: HashMap::new(),
        port: None,
        bind: None,
        limits: Default::default(),
        terminals,
        delegation: None,
        ssh: None,
    })
    .await
    .unwrap()
}

async fn client(key: SecretKey) -> Endpoint {
    Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap()
}

fn addr(target: &IrohTransport) -> EndpointAddr {
    let mut a = EndpointAddr::new(target.id());
    for ip in target.local_addrs() {
        a = a.with_ip_addr(ip);
    }
    a
}

async fn within<T>(what: &str, f: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(8), f)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

#[tokio::test]
async fn a_listed_peer_gets_a_stream_to_the_connector_and_nobody_else_does() {
    let (connector, seen) = echo();
    let key = SecretKey::generate();
    let srv = server(BTreeSet::from([key.public()]), Some(connector)).await;

    // The listed peer: bytes go out and come back, and the connector was asked for exactly it.
    let me = client(key.clone()).await;
    let conn = within("connect", me.connect(addr(&srv), TERMINAL_ALPN))
        .await
        .unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(b"hello terminal").await.unwrap();
    let mut back = [0u8; 14];
    within("echo", recv.read_exact(&mut back)).await.unwrap();
    assert_eq!(&back, b"hello terminal");
    assert_eq!(*seen.lock().unwrap(), vec![key.public().to_string()]);

    // Several streams on one connection are independent.
    let (mut send2, mut recv2) = conn.open_bi().await.unwrap();
    send2.write_all(b"two").await.unwrap();
    let mut back2 = [0u8; 3];
    within("second echo", recv2.read_exact(&mut back2))
        .await
        .unwrap();
    assert_eq!(&back2, b"two");

    // A stranger is stopped at the handshake, before any stream.
    let stranger = client(SecretKey::generate()).await;
    let denied = tokio::time::timeout(Duration::from_secs(5), async {
        let c = stranger.connect(addr(&srv), TERMINAL_ALPN).await?;
        let (mut s, mut r) = c.open_bi().await?;
        s.write_all(b"x").await?;
        let mut b = [0u8; 1];
        r.read_exact(&mut b).await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await;
    assert!(!matches!(denied, Ok(Ok(()))), "a stranger got a terminal");
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "the connector was asked for a stranger"
    );

    // A guest let in while a pairing is open may talk to the control protocol, not to terminals.
    srv.guests(true).await;
    let guest = client(SecretKey::generate()).await;
    let got = tokio::time::timeout(Duration::from_secs(5), async {
        let c = guest.connect(addr(&srv), TERMINAL_ALPN).await?;
        let (mut s, mut r) = c.open_bi().await?;
        s.write_all(b"x").await?;
        let mut b = [0u8; 1];
        r.read_exact(&mut b).await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await;
    assert!(!matches!(got, Ok(Ok(()))), "a guest got a terminal");
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "the connector was asked for a guest"
    );

    // Revoking the peer closes its terminals at once.
    srv.revoke_peer(key.public()).await;
    within("the connection closes", conn.closed()).await;
    let mut late = [0u8; 1];
    assert!(recv.read_exact(&mut late).await.is_err());
}

#[tokio::test]
async fn without_a_connector_the_terminal_protocol_is_not_offered() {
    let key = SecretKey::generate();
    let srv = server(BTreeSet::from([key.public()]), None).await;
    let me = client(key).await;
    let r = tokio::time::timeout(
        Duration::from_secs(5),
        me.connect(addr(&srv), TERMINAL_ALPN),
    )
    .await;
    assert!(!matches!(r, Ok(Ok(_))), "the protocol was offered");
}

#[tokio::test]
async fn a_connection_holds_a_bounded_number_of_streams() {
    let (connector, _) = echo();
    let key = SecretKey::generate();
    let srv = server(BTreeSet::from([key.public()]), Some(connector)).await;
    let me = client(key).await;
    let conn = me.connect(addr(&srv), TERMINAL_ALPN).await.unwrap();
    let mut open = Vec::new();
    for _ in 0..8 {
        let (mut s, mut r) = conn.open_bi().await.unwrap();
        s.write_all(b"a").await.unwrap();
        let mut b = [0u8; 1];
        within("echo", r.read_exact(&mut b)).await.unwrap();
        open.push((s, r));
    }
    // The ninth is reset instead of served.
    let (mut s, mut r) = conn.open_bi().await.unwrap();
    let _ = s.write_all(b"a").await;
    let mut b = [0u8; 1];
    let ninth = tokio::time::timeout(Duration::from_secs(5), r.read_exact(&mut b)).await;
    assert!(!matches!(ninth, Ok(Ok(_))), "a ninth stream was served");
    // Giving one back makes room.
    let (mut s0, _r0) = open.remove(0);
    s0.finish().unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (mut s, mut r) = conn.open_bi().await.unwrap();
    s.write_all(b"z").await.unwrap();
    within("echo after room", r.read_exact(&mut b))
        .await
        .unwrap();
    assert_eq!(&b, b"z");
}
