//! What one plugin process costs on this Linux machine.
//!
//! `cargo build --release -p poimen-cli && cargo run --release -p poimen-cli --example plugin_cost -- "$PWD/target/release/poimen"`
use poimen_config::plugins::Plugin;
use poimen_daemon::plugins::{Host, Limits};
use serde_json::json;
use std::{fs, path::Path, time::Instant};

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
    let (mut starts, mut calls, mut memory) = (Vec::new(), Vec::new(), Vec::new());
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
        let rollup = fs::read_to_string(format!("/proc/{}/smaps_rollup", host.pid())).unwrap();
        let kib = |key: &str| -> u64 {
            let line = rollup.lines().find(|l| l.starts_with(key)).unwrap();
            line.split_whitespace().nth(1).unwrap().parse().unwrap()
        };
        memory.push((kib("Rss:"), kib("Pss:")));
    }
    for (name, times) in [("start", &mut starts), ("call", &mut calls)] {
        times.sort();
        let at = |p: usize| times[(times.len() - 1) * p / 100];
        println!("{name} us: p50 {} p95 {} max {}", at(50), at(95), at(100));
    }
    memory.sort();
    println!("memory KiB (rss, pss): {:?}", memory[memory.len() / 2]);
}
