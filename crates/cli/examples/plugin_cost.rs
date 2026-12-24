//! What one plugin process costs on this machine.
//!
//! `cargo build --release -p poimen-cli && cargo run --release -p poimen-cli --example plugin_cost -- "$PWD/target/release/poimen"`
use poimen_config::plugins::Plugin;
use poimen_daemon::plugins::{Host, Limits};
use serde_json::json;
use std::{fs, path::Path, process::Command, time::Instant};

fn main() {
    let program = std::env::args()
        .nth(1)
        .expect("usage: plugin_cost ABSOLUTE-PATH-TO-POIMEN");
    let plugin = Plugin {
        id: "cost".into(),
        version: "1.0.0".into(),
        permissions: Default::default(),
        manifest: String::new(),
        code: "poimen.on('session.exited', function(event) local x = event.uid end)".into(),
    };
    let (mut starts, mut calls) = (Vec::new(), Vec::new());
    let (mut rss, mut pss) = (Vec::new(), Vec::new());
    for _ in 0..50 {
        let at = Instant::now();
        let mut host = Host::start(Path::new(&program), &plugin, Limits::default()).unwrap();
        starts.push(at.elapsed().as_micros());
        for _ in 0..100 {
            let at = Instant::now();
            host.call("session.exited", &json!({ "uid": "s1" }))
                .unwrap();
            calls.push(at.elapsed().as_micros());
        }
        let pid = host.pid().to_string();
        let ps = Command::new("ps").args(["-o", "rss=", "-p", &pid]).output();
        let ps = String::from_utf8(ps.unwrap().stdout).unwrap();
        rss.push(ps.trim().parse::<u64>().unwrap());
        // Only Linux says how much of it is shared.
        if let Ok(rollup) = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
            let line = rollup.lines().find(|l| l.starts_with("Pss:")).unwrap();
            pss.push(
                line.split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse::<u64>()
                    .unwrap(),
            );
        }
    }
    for (name, times) in [("start", &mut starts), ("call", &mut calls)] {
        times.sort();
        let at = |p: usize| times[(times.len() - 1) * p / 100];
        println!("{name} us: p50 {} p95 {} max {}", at(50), at(95), at(100));
    }
    for (name, mut sizes) in [("rss", rss), ("pss", pss)] {
        sizes.sort();
        if let Some(median) = sizes.get(sizes.len() / 2) {
            println!("{name} KiB: median {median}");
        }
    }
}
