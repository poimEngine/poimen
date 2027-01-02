//! Headless `poimen-vt` parser throughput benchmark (#37).
//!
//! Feeds a deterministic synthetic workload (default: 100,000 lines at 28x88 geometry
//! with ANSI SGR styling and multi-byte UTF-8) into `poimen_vt::Screen`, verifies final
//! tail integrity, and emits machine-readable JSON on stdout.

use poimen_vt::Screen;
use serde_json::json;
use std::env;
use std::time::Instant;

const DEFAULT_LINES: usize = 100_000;
const DEFAULT_ROWS: u16 = 28;
const DEFAULT_COLS: u16 = 88;
const DEFAULT_CHUNK_BYTES: usize = 4_096;
const DEFAULT_REPEATS: usize = 3;
const DEFAULT_SCROLLBACK: usize = 10_000;
const TAIL_MARKER: &str = "POIMEN_BENCH_100K_TAIL_OK";

struct Args {
    lines: usize,
    rows: u16,
    cols: u16,
    chunk_bytes: usize,
    repeats: usize,
}

fn parse_args() -> Result<Args, String> {
    let mut cfg = Args {
        lines: DEFAULT_LINES,
        rows: DEFAULT_ROWS,
        cols: DEFAULT_COLS,
        chunk_bytes: DEFAULT_CHUNK_BYTES,
        repeats: DEFAULT_REPEATS,
    };
    let mut it = env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--lines" => {
                cfg.lines = it
                    .next()
                    .ok_or("--lines requires a value")?
                    .parse()
                    .map_err(|_| "invalid --lines")?;
            }
            "--rows" => {
                cfg.rows = it
                    .next()
                    .ok_or("--rows requires a value")?
                    .parse()
                    .map_err(|_| "invalid --rows")?;
            }
            "--cols" => {
                cfg.cols = it
                    .next()
                    .ok_or("--cols requires a value")?
                    .parse()
                    .map_err(|_| "invalid --cols")?;
            }
            "--chunk-bytes" => {
                cfg.chunk_bytes = it
                    .next()
                    .ok_or("--chunk-bytes requires a value")?
                    .parse()
                    .map_err(|_| "invalid --chunk-bytes")?;
            }
            "--repeats" => {
                cfg.repeats = it
                    .next()
                    .ok_or("--repeats requires a value")?
                    .parse()
                    .map_err(|_| "invalid --repeats")?;
            }
            "--bench" => {
                // Passed automatically by `cargo bench`; ignore.
            }
            "--self-test" => {
                cfg.lines = 1_000;
                cfg.repeats = 2;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if cfg.lines == 0 || cfg.chunk_bytes == 0 || cfg.repeats == 0 {
        return Err("lines, chunk-bytes, and repeats must be positive".into());
    }
    Ok(cfg)
}

fn build_workload(lines: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(lines.saturating_mul(92));
    for i in 0..lines {
        if i + 1 == lines {
            out.extend_from_slice(
                format!("\x1b[1;32m[{i:06}]\x1b[0m {TAIL_MARKER}\r\n").as_bytes(),
            );
        } else {
            let color = 31 + (i % 6);
            let sample = match i % 4 {
                0 => "café pingüino acción — streaming PTY output payload 0123456789abcdef",
                1 => "日本語テスト alpha=42 beta=99 gamma=128 status=ok throughput_probe",
                2 => "build[ok] crate=poimen-vt seq=feed chunk=4k frame=sgr_256_color_test",
                _ => "worker#04 -> topic/core/events partition=2 lag=0 ack=ok checksum=9f2a",
            };
            out.extend_from_slice(
                format!("\x1b[{color}m[{i:06}]\x1b[0m \x1b[1m{sample}\x1b[0m\r\n").as_bytes(),
            );
        }
    }
    out
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let idx = ((sorted.len() as f64) * p / 100.0).ceil() as usize;
    sorted[idx.saturating_sub(1).min(sorted.len() - 1)]
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("vt_core: {msg}");
            std::process::exit(2);
        }
    };

    let payload = build_workload(args.lines);
    let payload_bytes = payload.len();
    let mut elapsed_ms_samples = Vec::with_capacity(args.repeats);
    let mut all_markers_present = true;
    let mut all_geometry_matched = true;

    for _ in 0..args.repeats {
        let mut screen = Screen::new(args.rows, args.cols, DEFAULT_SCROLLBACK);
        let start = Instant::now();
        for chunk in payload.chunks(args.chunk_bytes) {
            screen.feed(chunk);
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let snap = screen.snapshot();
        let text = snap.plain_lines().join("\n");
        if !text.contains(TAIL_MARKER) {
            all_markers_present = false;
        }
        if snap.rows != args.rows || snap.cols != args.cols {
            all_geometry_matched = false;
        }
        elapsed_ms_samples.push(elapsed_ms);
    }

    let mut sorted = elapsed_ms_samples.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let p50_ms = percentile(&sorted, 50.0);
    let p95_ms = percentile(&sorted, 95.0);
    let p50_secs = (p50_ms / 1000.0).max(1e-9);
    let mib_per_sec_p50 = (payload_bytes as f64 / (1024.0 * 1024.0)) / p50_secs;
    let lines_per_sec_p50 = (args.lines as f64) / p50_secs;
    let integrity_ok = all_markers_present && all_geometry_matched;

    let report = json!({
        "benchmark": "vt_parser",
        "geometry": format!("{}x{}", args.rows, args.cols),
        "rows": args.rows,
        "cols": args.cols,
        "lines": args.lines,
        "chunk_bytes": args.chunk_bytes,
        "payload_bytes": payload_bytes,
        "repeats": args.repeats,
        "elapsed_ms": {
            "p50": p50_ms,
            "p95": p95_ms,
            "samples": elapsed_ms_samples,
        },
        "throughput": {
            "mib_per_sec_p50": mib_per_sec_p50,
            "lines_per_sec_p50": lines_per_sec_p50,
        },
        "integrity": {
            "ok": integrity_ok,
            "marker_present": all_markers_present,
            "geometry_matched": all_geometry_matched,
        },
    });
    println!("{report}");
    if !integrity_ok {
        std::process::exit(1);
    }
}
