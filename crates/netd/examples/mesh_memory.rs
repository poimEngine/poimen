//! Measures the resident memory of a real daemon with the network off and on.
//! `cargo run --release -p poimen-netd --example mesh_memory -- off|on|relay` (relay uses the public n0 relay: synthetic key, no data)
use poimen_daemon::{Config, current_uid, serve_until};
use poimen_netd::mesh::{Mesh, MeshSettings};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .map(str::to_string)
        })
        .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
        .unwrap_or(0)
}

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "off".into());
    let dir = std::env::temp_dir().join(format!("poimen-mem-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let cfg = Config {
        runtime_dir: dir.join("run"),
        holder_program: "/bin/true".into(),
        holder_args: vec![],
        owner_uid: current_uid().unwrap(),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let d = std::thread::spawn(move || serve_until(cfg, s2));
    std::thread::sleep(Duration::from_secs(2));
    let before = rss_kb();
    let mut mesh = None;
    if mode != "off" {
        mesh = Some(
            Mesh::start(
                MeshSettings {
                    key_path: dir.join("mesh.key"),
                    relay_ca: None,
                    relays: if mode == "relay" {
                        vec!["https://use1-1.relay.n0.iroh.link./".into()]
                    } else {
                        vec![]
                    },
                    allowed: vec![],
                    addresses: vec![],
                    port: None,
                    bind: None,
                    announce_secs: None,
                    door: None,
                },
                None,
                None,
            )
            .expect("mesh"),
        );
    }
    std::thread::sleep(Duration::from_secs(5));
    let after = rss_kb();
    println!(
        "mode={mode} before_kb={before} after_kb={after} delta_kb={}",
        after as i64 - before as i64
    );
    drop(mesh);
    stop.store(true, Ordering::Relaxed);
    let _ = d.join();
    let _ = std::fs::remove_dir_all(&dir);
}
