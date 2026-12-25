//! A flood of handshakes from machines that are not on the list, for measuring what it costs the
//! machine under attack (#239). It is a tool, not a check: without `FLOOD_TARGET` it returns at
//! once (the workspace baseline refuses ignored tests, so it is not `#[ignore]`d); with it, it runs
//! against a running `poimen-net` and prints what it did (`--nocapture`).
//!
//! FLOOD_TARGET=host:port FLOOD_ID=<64 hex> [FLOOD_RATE=1000] [FLOOD_SECS=10] [FLOOD_SOURCES=1]
//!
//! With more than one source the attempts come from that many loopback addresses
//! (127.0.1.1, 127.0.1.2, ...), which is the only way to look like several origins from one machine.
#![cfg(feature = "iroh")]
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey, endpoint::presets};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

fn var(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

#[tokio::test]
async fn flood_handshakes_from_strangers() {
    if std::env::var_os("FLOOD_TARGET").is_none() {
        return;
    }
    let target: SocketAddr = var("FLOOD_TARGET", "")
        .parse()
        .expect("FLOOD_TARGET=host:port");
    let id: EndpointId = var("FLOOD_ID", "").parse().expect("FLOOD_ID=<64 hex>");
    let rate: u64 = var("FLOOD_RATE", "1000").parse().unwrap();
    let secs: u64 = var("FLOOD_SECS", "10").parse().unwrap();
    let sources: u8 = var("FLOOD_SOURCES", "1").parse().unwrap();

    let mut endpoints = Vec::new();
    for i in 0..sources {
        let mut b = Endpoint::builder(presets::Minimal)
            .secret_key(SecretKey::generate())
            .relay_mode(RelayMode::Disabled);
        if sources > 1 {
            b = b
                .clear_ip_transports()
                .bind_addr(SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::new(127, 0, 1, i + 1)),
                    0,
                ))
                .unwrap();
        }
        endpoints.push(b.bind().await.unwrap());
    }
    let addr = EndpointAddr::new(id).with_ip_addr(target);
    let (tried, reached, refused) = (
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicU64::new(0)),
    );
    let start = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_micros(1_000_000 / rate));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    let mut n = 0usize;
    while start.elapsed() < Duration::from_secs(secs) {
        tick.tick().await;
        let ep = endpoints[n % endpoints.len()].clone();
        n += 1;
        let (addr, tried, reached, refused) = (
            addr.clone(),
            tried.clone(),
            reached.clone(),
            refused.clone(),
        );
        tokio::spawn(async move {
            tried.fetch_add(1, Ordering::Relaxed);
            match tokio::time::timeout(
                Duration::from_millis(400),
                ep.connect(addr, b"poimen/control/v2"),
            )
            .await
            {
                // The handshake completed: the machine paid for all of it, then closes.
                Ok(Ok(conn)) => {
                    reached.fetch_add(1, Ordering::Relaxed);
                    conn.close(0u32.into(), b"done");
                }
                _ => {
                    refused.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
    }
    tokio::time::sleep(Duration::from_millis(600)).await;
    let secs_run = start.elapsed().as_secs_f64();
    println!(
        "flood: {} attempts in {:.1}s ({:.0}/s) from {} source(s); handshakes completed {}, not completed {}",
        tried.load(Ordering::Relaxed),
        secs_run,
        tried.load(Ordering::Relaxed) as f64 / secs_run,
        sources,
        reached.load(Ordering::Relaxed),
        refused.load(Ordering::Relaxed),
    );
}
