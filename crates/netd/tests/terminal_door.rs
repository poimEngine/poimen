//! The daemon's door for terminals that peers watch: it exists while the network helper runs, only
//! this user can open it, and it answers nobody who does not hold the secret the helper was given.
use poimen_daemon::NetSettings;
use poimen_daemon::{Config, current_uid, serve_until_with_net};
use poimen_protocol::netd::DoorHello;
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
            allowed: vec![],
            port: None,
            announce_secs: None,
            door: None,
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
    for token in ["", "0".repeat(64).as_str(), "guess"] {
        let mut s = UnixStream::connect(&door).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write_frame(
            &mut s,
            &DoorHello {
                token: token.into(),
                peer: peer.clone(),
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
