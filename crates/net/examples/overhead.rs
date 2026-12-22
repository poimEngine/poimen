//! Memory and latency of the bridge over a simulated link. Linux only (reads /proc).
//! `cargo run --release -p poimen-net --example overhead`
use poimen_net::{Frame, Limits, Net, sim};
use std::time::{Duration, Instant};

fn rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        .unwrap()
}

fn main() {
    let off = rss_kib();
    let (a, b) = sim::pair(64, Duration::ZERO);
    let (net_a, _in_a) = Net::start(a, Limits::default()).unwrap();
    let (net_b, in_b) = Net::start(b, Limits::default()).unwrap();
    let idle = rss_kib();
    let frame = |n: u32| Frame {
        peer: "p".into(),
        payload: n.to_le_bytes().to_vec(),
    };
    let mut us = vec![];
    for n in 0..5000 {
        let t = Instant::now();
        net_a
            .send_timeout(frame(n), Duration::from_secs(1))
            .unwrap();
        in_b.recv_timeout(Duration::from_secs(1)).unwrap().unwrap();
        us.push(t.elapsed().as_micros());
    }
    us.sort();
    let busy = rss_kib();
    println!("rss_kib off={off} two_bridges_idle={idle} after_5000_frames={busy}");
    println!(
        "one_way_latency_us p50={} p95={} p99={} max={}",
        us[2500], us[4750], us[4950], us[4999]
    );
    net_a.shutdown();
    net_b.shutdown();
}
