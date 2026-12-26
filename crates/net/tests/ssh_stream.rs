//! SSH tunnels over QUIC: a listed peer opens a stream and it is joined to the connector; the code
//! the connector returns is what the stream is reset with; nobody else gets that far, a revoked peer
//! loses its tunnels, and without a connector the protocol is not offered. Real QUIC on loopback.
#![cfg(feature = "iroh")]
use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey, endpoint::presets};
use poimen_net::Transport;
use poimen_net::iroh_transport::{IrohConfig, IrohTransport, SSH_ALPN, SshConnector};
use std::collections::{BTreeSet, HashMap};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Seen = Arc<Mutex<Vec<String>>>;

/// A connector that echoes bytes until it reads `stop`, and then ends the tunnel with `code`.
fn echo(code: Option<u32>) -> (SshConnector, Seen) {
    let seen: Seen = Arc::default();
    let log = seen.clone();
    let connector: SshConnector = Arc::new(move |peer: &str, mut raw| {
        log.lock().unwrap().push(peer.to_owned());
        let mut buf = [0u8; 256];
        while let Ok(n) = raw.read(&mut buf) {
            if n == 0 {
                return None;
            }
            if &buf[..n] == b"stop" {
                return code;
            }
            if raw.write_all(&buf[..n]).is_err() {
                return None;
            }
        }
        None
    });
    (connector, seen)
}

async fn server(allowed: BTreeSet<iroh::EndpointId>, ssh: Option<SshConnector>) -> IrohTransport {
    IrohTransport::bind(IrohConfig {
        secret: SecretKey::generate(),
        relays: vec![],
        relay_roots: vec![],
        allowed,
        addresses: HashMap::new(),
        port: None,
        bind: None,
        limits: Default::default(),
        terminals: None,
        delegation: None,
        ssh,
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
async fn a_listed_peer_gets_a_tunnel_and_the_hosts_stop_code_reaches_it() {
    let (connector, seen) = echo(Some(21));
    let key = SecretKey::generate();
    let srv = server(BTreeSet::from([key.public()]), Some(connector)).await;
    let me = client(key.clone()).await;
    let conn = within("connect", me.connect(addr(&srv), SSH_ALPN))
        .await
        .unwrap();

    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(b"SSH-2.0-test").await.unwrap();
    let mut back = [0u8; 12];
    within("echo", recv.read_exact(&mut back)).await.unwrap();
    assert_eq!(&back, b"SSH-2.0-test");
    assert_eq!(*seen.lock().unwrap(), vec![key.public().to_string()]);

    // The host ends it on purpose: the peer sees the code, not a clean end.
    send.write_all(b"stop").await.unwrap();
    let mut late = [0u8; 1];
    let err = within("reset", recv.read_exact(&mut late))
        .await
        .unwrap_err();
    assert!(
        format!("{err:?}").contains("21"),
        "the stream did not end with the host's code: {err:?}"
    );
}

#[tokio::test]
async fn a_tunnel_that_ends_by_itself_ends_cleanly() {
    let (connector, _) = echo(None);
    let key = SecretKey::generate();
    let srv = server(BTreeSet::from([key.public()]), Some(connector)).await;
    let me = client(key).await;
    let conn = me.connect(addr(&srv), SSH_ALPN).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(b"stop").await.unwrap();
    let mut buf = [0u8; 8];
    // A finished stream reads to its end (`None`), not as an error.
    let end = within("clean end", recv.read(&mut buf)).await.unwrap();
    assert!(end.is_none(), "the stream did not end cleanly");
}

#[tokio::test]
async fn strangers_guests_and_revoked_peers_get_no_tunnel_and_the_protocol_can_be_off() {
    let (connector, seen) = echo(None);
    let key = SecretKey::generate();
    let srv = server(BTreeSet::from([key.public()]), Some(connector)).await;

    let stranger = client(SecretKey::generate()).await;
    let denied = tokio::time::timeout(Duration::from_secs(5), async {
        let c = stranger.connect(addr(&srv), SSH_ALPN).await?;
        let (mut s, mut r) = c.open_bi().await?;
        s.write_all(b"x").await?;
        let mut b = [0u8; 1];
        r.read_exact(&mut b).await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await;
    assert!(!matches!(denied, Ok(Ok(()))), "a stranger got a tunnel");

    srv.guests(true).await;
    let guest = client(SecretKey::generate()).await;
    let got = tokio::time::timeout(Duration::from_secs(5), async {
        let c = guest.connect(addr(&srv), SSH_ALPN).await?;
        let (mut s, mut r) = c.open_bi().await?;
        s.write_all(b"x").await?;
        let mut b = [0u8; 1];
        r.read_exact(&mut b).await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await;
    assert!(!matches!(got, Ok(Ok(()))), "a guest got a tunnel");
    assert!(
        seen.lock().unwrap().is_empty(),
        "the connector was asked for someone unlisted"
    );

    // A listed peer, revoked: its tunnel closes at once.
    let me = client(key.clone()).await;
    let conn = me.connect(addr(&srv), SSH_ALPN).await.unwrap();
    let (mut s, mut r) = conn.open_bi().await.unwrap();
    s.write_all(b"hi").await.unwrap();
    let mut b = [0u8; 2];
    within("echo", r.read_exact(&mut b)).await.unwrap();
    srv.revoke_peer(key.public()).await;
    within("the connection closes", conn.closed()).await;

    // Without a connector the protocol is not offered.
    let other = SecretKey::generate();
    let off = server(BTreeSet::from([other.public()]), None).await;
    let c = client(other).await;
    let r = tokio::time::timeout(Duration::from_secs(5), c.connect(addr(&off), SSH_ALPN)).await;
    assert!(!matches!(r, Ok(Ok(_))), "the protocol was offered");
}

#[tokio::test]
async fn a_machine_opens_a_tunnel_to_another_through_its_own_transport() {
    let (connector, seen) = echo(Some(22));
    let me_key = SecretKey::generate();
    let host = server(BTreeSet::from([me_key.public()]), Some(connector)).await;
    let mut addresses = HashMap::new();
    addresses.insert(host.id(), host.local_addrs());
    let me = IrohTransport::bind(IrohConfig {
        secret: me_key.clone(),
        relays: vec![],
        relay_roots: vec![],
        allowed: BTreeSet::from([host.id()]),
        addresses,
        port: None,
        bind: None,
        limits: Default::default(),
        terminals: None,
        delegation: None,
        ssh: None,
    })
    .await
    .unwrap();

    // The local end the client program holds; the transport joins the other one to the tunnel.
    let (mut ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
    me.ssh(&host.id().to_string(), theirs).await.unwrap();
    tokio::task::spawn_blocking(move || {
        ours.write_all(b"SSH-2.0-me").unwrap();
        let mut back = [0u8; 10];
        ours.read_exact(&mut back).unwrap();
        assert_eq!(&back, b"SSH-2.0-me");
        ours.write_all(b"stop").unwrap();
        // The host ended it on purpose: nothing more comes, and the stream is over.
        let mut rest = Vec::new();
        let _ = ours.read_to_end(&mut rest);
        assert!(rest.is_empty());
    })
    .await
    .unwrap();
    assert_eq!(*seen.lock().unwrap(), vec![me_key.public().to_string()]);

    // A machine that is not listed cannot be tunnelled to, and the local end is dropped.
    let stranger = SecretKey::generate().public();
    let (mut ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
    assert!(me.ssh(&stranger.to_string(), theirs).await.is_err());
    // The other end is already closed, so this reads to the end at once (and macOS refuses a
    // timeout on such a socket).
    let mut rest = Vec::new();
    ours.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty());
}
