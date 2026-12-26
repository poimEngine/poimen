//! The daemon's door for terminals that peers watch: it exists while the network helper runs, only
//! this user can open it, and it answers nobody who does not hold the secret the helper was given.
use poimen_daemon::NetSettings;
use poimen_daemon::{Config, current_uid, serve_until_with_net};
use poimen_protocol::netd::{DoorHello, DoorKind};
use poimen_protocol::terminal::{Mode, ToHost};
use poimen_protocol::{read_frame, write_frame};
use poimen_sdk::CommunityGovernor;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[test]
fn only_the_helper_holding_the_secret_gets_a_terminal_through_the_door() {
    let dir = std::env::temp_dir().join(format!("terminal-door-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let runtime = dir.join("run");
    std::fs::create_dir(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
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
            key_path: dir.join("mesh.key"),
            state_path: dir.join("mesh-network.json"),
            relays: vec![],
            relay_ca: None,
            allowed: vec![],
            port: None,
            bind: None,
            advertise: Vec::new(),
            announce_secs: None,
            door: None,
            client_door: None,
            ssh_port: None,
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
    let door = runtime.join("terminals.sock");
    let deadline = Instant::now() + Duration::from_secs(10);
    while UnixStream::connect(&door).is_err() {
        assert!(Instant::now() < deadline, "the door never opened");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        std::fs::metadata(&door).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Without the secret the door says nothing and closes, whatever the peer id.
    let peer = "a".repeat(64);
    for (token, kind) in ["", "0".repeat(64).as_str(), "guess"]
        .into_iter()
        .flat_map(|t| [(t, DoorKind::Terminal), (t, DoorKind::Ssh)])
    {
        let mut s = UnixStream::connect(&door).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write_frame(
            &mut s,
            &DoorHello {
                token: token.into(),
                peer: peer.clone(),
                kind,
            },
        )
        .unwrap();
        let _ = write_frame(
            &mut s,
            &ToHost::Open {
                target: "s1".into(),
                mode: Mode::Write,
                cols: 80,
                rows: 24,
            },
        );
        let mut rest = Vec::new();
        let _ = s.read_to_end(&mut rest);
        assert!(rest.is_empty(), "the door answered a stranger: {rest:?}");
    }
    // Nor does it answer something that is not even a hello.
    let mut s = UnixStream::connect(&door).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    write_frame(&mut s, &ToHost::Close {}).unwrap();
    assert!(read_frame::<_, serde_json::Value>(&mut s).is_err());

    // When the daemon stops the door goes away with it.
    shutdown.store(true, Ordering::SeqCst);
    daemon.join().unwrap().unwrap();
    assert!(!door.exists(), "the door was left behind");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- A peer over iroh reaches the door: the whole way from another machine to the host. ----

use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey, endpoint::presets};
use poimen_local::write_request;
use poimen_netd::net::iroh_transport::{TERMINAL_ALPN, load_or_create_key};
use poimen_protocol::terminal::{Access, FromHost, Refusal};
use poimen_protocol::{Request as Wire, RequestBody, Response, ResponseBody};
use std::path::Path;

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

/// One length-prefixed JSON frame on an async stream.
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

#[tokio::test]
async fn a_peer_with_terminal_access_reaches_the_host_over_iroh_and_loses_it_when_revoked() {
    let dir = std::env::temp_dir().join(format!("terminal-iroh-{}", std::process::id()));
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
            ssh_port: None,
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
    let mut target = EndpointAddr::new(server_id);
    target = target.with_ip_addr(std::net::SocketAddr::from(([127, 0, 0, 1], port)));

    // Nothing granted: the machine is not admitted, so there is no stream at all.
    let before = tokio::time::timeout(Duration::from_secs(4), async {
        let c = me.connect(target.clone(), TERMINAL_ALPN).await?;
        let (mut s, mut r) = c.open_bi().await?;
        send_frame(
            &mut s,
            &DoorHello {
                token: String::new(),
                peer: peer_id.clone(),
                kind: Default::default(),
            },
        )
        .await;
        let _ = recv_frame::<FromHost>(&mut r).await.ok_or("closed")?;
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await;
    assert!(
        !matches!(before, Ok(Ok(()))),
        "an ungranted machine got a stream"
    );

    // Granted terminal access, it is admitted at once. The terminal it asks for does not exist,
    // and the answer is the host's refusal, which only the daemon behind the door can give.
    let granted = operator.call(RequestBody::PeerTerminals {
        peer: peer_id.clone(),
        workspace: "w1".into(),
        access: Some(Access::Observe),
    });
    assert!(
        matches!(granted, ResponseBody::PeerAccess { changed: 1, .. }),
        "{granted:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    let conn = loop {
        if let Ok(Ok(c)) = tokio::time::timeout(
            Duration::from_secs(3),
            me.connect(target.clone(), TERMINAL_ALPN),
        )
        .await
        {
            break c;
        }
        assert!(Instant::now() < deadline, "a granted machine never got in");
    };
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send_frame(
        &mut send,
        &ToHost::Open {
            target: "s1".into(),
            mode: Mode::Observe,
            cols: 80,
            rows: 24,
        },
    )
    .await;
    let answer = tokio::time::timeout(Duration::from_secs(8), recv_frame::<FromHost>(&mut recv))
        .await
        .expect("the host never answered");
    assert_eq!(
        answer,
        Some(FromHost::Refused {
            reason: Refusal::NoAccess
        })
    );

    // Taking the access back closes what it had open.
    let off = operator.call(RequestBody::PeerTerminals {
        peer: peer_id.clone(),
        workspace: "w1".into(),
        access: None,
    });
    assert!(matches!(off, ResponseBody::PeerAccess { .. }), "{off:?}");
    tokio::time::timeout(Duration::from_secs(8), conn.closed())
        .await
        .expect("the connection survived the revocation");

    shutdown.store(true, Ordering::SeqCst);
    let _ = daemon.join();
    let _ = std::fs::remove_dir_all(&dir);
}
