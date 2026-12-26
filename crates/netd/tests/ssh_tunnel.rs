//! An SSH tunnel the whole way: a peer over iroh, the helper `poimen-net`, the daemon's door and a
//! TCP server standing in for the `sshd`. The grant is its own: terminals do not open it, taking it
//! back cuts a tunnel that is open, and the peer never says where to connect.
use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey, endpoint::presets};
use poimen_daemon::{Config, NetSettings, current_uid, serve_until_with_net};
use poimen_local::write_request;
use poimen_netd::net::iroh_transport::{SSH_ALPN, load_or_create_key};
use poimen_protocol::ssh::{FromHost, MAX_OPEN_PER_PEER, Refusal, STOP_REVOKED, ToHost};
use poimen_protocol::terminal::Access;
use poimen_protocol::{Request as Wire, RequestBody, Response, ResponseBody, read_frame};
use poimen_sdk::CommunityGovernor;
use std::io::{Read, Write};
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
            if let Ok(stream) = UnixStream::connect(poimen_daemon::socket_path(runtime)) {
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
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
        read_frame::<_, Response>(&mut self.0).unwrap().body
    }
}

async fn send_frame<T: serde::Serialize>(s: &mut iroh::endpoint::SendStream, m: &T) {
    let body = serde_json::to_vec(m).unwrap();
    s.write_all(&(body.len() as u32).to_be_bytes())
        .await
        .unwrap();
    s.write_all(&body).await.unwrap();
}

async fn recv_frame<T: serde::de::DeserializeOwned>(
    r: &mut iroh::endpoint::RecvStream,
) -> Option<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await.ok()?;
    let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
    r.read_exact(&mut body).await.ok()?;
    serde_json::from_slice(&body).ok()
}

/// Opens a tunnel on a new stream and returns it with the host's answer.
async fn open(
    conn: &iroh::endpoint::Connection,
) -> (
    iroh::endpoint::SendStream,
    iroh::endpoint::RecvStream,
    FromHost,
) {
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send_frame(&mut send, &ToHost::Open {}).await;
    let answer = tokio::time::timeout(Duration::from_secs(8), recv_frame::<FromHost>(&mut recv))
        .await
        .expect("the host never answered")
        .expect("the stream ended before an answer");
    (send, recv, answer)
}

async fn connect(me: &Endpoint, target: &EndpointAddr) -> iroh::endpoint::Connection {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(Ok(c)) =
            tokio::time::timeout(Duration::from_secs(3), me.connect(target.clone(), SSH_ALPN)).await
        {
            return c;
        }
        assert!(
            Instant::now() < deadline,
            "an admitted machine never got in"
        );
    }
}

#[tokio::test]
async fn a_peer_with_the_ssh_grant_reaches_the_sshd_over_iroh_and_loses_it_when_it_is_taken_back() {
    let dir = std::env::temp_dir().join(format!("ssh-iroh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let runtime = dir.join("run");
    std::fs::create_dir(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    let key_path = dir.join("mesh.key");
    let server_id = load_or_create_key(&key_path).unwrap().public();
    let port = {
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    };

    // The "sshd": greets, then echoes.
    let sshd = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let ssh_port = sshd.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in sshd.incoming() {
            let Ok(mut conn) = conn else { break };
            std::thread::spawn(move || {
                let _ = conn.write_all(b"SSH-2.0-fake\r\n");
                let mut buf = [0u8; 4096];
                while let Ok(n) = conn.read(&mut buf) {
                    if n == 0 || conn.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });

    let shutdown = Arc::new(AtomicBool::new(false));
    let daemon = {
        let cfg = Config {
            runtime_dir: runtime.clone(),
            holder_program: "/bin/true".into(),
            holder_args: vec![],
            owner_uid: current_uid().unwrap(),
        };
        let settings = NetSettings {
            program: env!("CARGO_BIN_EXE_poimen-net").into(),
            state_path: dir.join("mesh-network.json"),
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
            ssh_port: Some(ssh_port),
        };
        let flag = shutdown.clone();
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
    let me = Endpoint::builder(presets::Minimal)
        .secret_key(secret)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap();
    let target = EndpointAddr::new(server_id)
        .with_ip_addr(std::net::SocketAddr::from(([127, 0, 0, 1], port)));

    // Admitted for terminals only: the machine gets in, and the tunnel is still refused.
    let terminals = operator.call(RequestBody::PeerTerminals {
        peer: peer_id.clone(),
        workspace: "w1".into(),
        access: Some(Access::Observe),
    });
    assert!(
        matches!(terminals, ResponseBody::PeerAccess { changed: 1, .. }),
        "{terminals:?}"
    );
    let conn = connect(&me, &target).await;
    let (_s, _r, answer) = open(&conn).await;
    assert_eq!(
        answer,
        FromHost::Refused {
            reason: Refusal::NoAccess
        }
    );

    // With the SSH grant the bytes reach the sshd and come back, whatever the peer asks for.
    let granted = operator.call(RequestBody::PeerSsh {
        peer: peer_id.clone(),
        allow: true,
    });
    assert!(
        matches!(granted, ResponseBody::PeerAccess { .. }),
        "{granted:?}"
    );
    let (mut send, mut recv, answer) = open(&conn).await;
    assert_eq!(answer, FromHost::Opened {});
    let mut greeting = [0u8; 14];
    tokio::time::timeout(Duration::from_secs(5), recv.read_exact(&mut greeting))
        .await
        .expect("no greeting from the sshd")
        .unwrap();
    assert_eq!(&greeting, b"SSH-2.0-fake\r\n");
    send.write_all(b"SSH-2.0-client\r\n").await.unwrap();
    let mut echoed = [0u8; 16];
    tokio::time::timeout(Duration::from_secs(5), recv.read_exact(&mut echoed))
        .await
        .expect("the sshd never answered")
        .unwrap();
    assert_eq!(&echoed, b"SSH-2.0-client\r\n");

    // Only so many tunnels at once.
    let mut held = vec![(send, recv)];
    for _ in 1..MAX_OPEN_PER_PEER {
        let (s, r, a) = open(&conn).await;
        assert_eq!(a, FromHost::Opened {});
        held.push((s, r));
    }
    let (_s, _r, over) = open(&conn).await;
    assert_eq!(
        over,
        FromHost::Refused {
            reason: Refusal::TooMany
        }
    );

    // Taking the grant back cuts the open tunnels with the code the contract fixes, while the
    // machine stays admitted for what else it was granted.
    let off = operator.call(RequestBody::PeerSsh {
        peer: peer_id.clone(),
        allow: false,
    });
    assert!(matches!(off, ResponseBody::PeerAccess { .. }), "{off:?}");
    let (_send, mut recv) = held.remove(0);
    let mut byte = [0u8; 1];
    let end = tokio::time::timeout(Duration::from_secs(8), recv.read_exact(&mut byte))
        .await
        .expect("the tunnel survived the revocation");
    let end = format!("{:?}", end.unwrap_err());
    assert!(
        end.contains(&STOP_REVOKED.to_string()),
        "the tunnel did not end with the revoked code: {end}"
    );
    assert!(
        conn.close_reason().is_none(),
        "the machine lost its other access"
    );
    let (_s, _r, after) = open(&conn).await;
    assert_eq!(
        after,
        FromHost::Refused {
            reason: Refusal::NoAccess
        }
    );

    shutdown.store(true, Ordering::SeqCst);
    let _ = daemon.join();
    let _ = std::fs::remove_dir_all(&dir);
}
