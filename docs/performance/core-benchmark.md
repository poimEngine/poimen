# Core Headless Benchmark Suite (#37)

Poimen's core performance benchmark measures terminal parsing, PTY draining, VT reply
latency, idle resource consumption, mixed-load CLI orchestration, and persistent framed
SDK/holder throughput without requiring a graphical display server (`DISPLAY` and
`WAYLAND_DISPLAY` are cleared on every run).

## Standard Workload & Geometry

| Parameter | Default | Purpose |
| --- | --- | --- |
| Geometry | `28×88` | Matches the POC terminal geometry so parser and PTY drain runs are directly comparable across revisions. |
| Bulk stream | `100,000` lines | Synthetic ANSI SGR + multi-byte UTF-8 workload ending in `POIMEN_BENCH_100K_TAIL_OK`. |
| Sessions (mixed CLI) | `6` | Local sessions running under one isolated daemon to measure contention, RSS/PSS, cgroup peak, and teardown. |
| Cache policy | `reread` (default) or `warm` | `reread` drops the binary from the Linux page cache via `posix_fadvise(POSIX_FADV_DONTNEED)` before sampling; `warm` leaves it resident. Always recorded in `environment.cache_policy`. |

## Lanes

1. **`vt_parser`** (`benches/core/vt_parser.rs`): Release binary compiled from `poimen-vt` (`--bench vt_core`) feeding 100,000 lines in 4 KiB chunks into a `28×88` screen and asserting final-tail marker and geometry integrity.
2. **`pty_drain_100k`**: Real `poimen holder --rows 28 --cols 88` draining 100,000 lines through a Linux PTY, checking `drain.outcome == "complete"`, `POIMEN_BENCH_100K_TAIL_OK` in the rendered VT screen, and direct-child reaping (`survivor_count == 0`).
3. **`vt_response_and_idle`**: Real `28×88` holder measuring `CSI 6 n` / `terminal_reply` + `wait_revision` round-trip latency (`p50`/`p95`), followed by a quiet window reporting idle CPU (% of one core from `/proc/<pid>/stat`), RSS, PSS (`/proc/<pid>/smaps_rollup`), and cgroup `memory.peak` when available.
4. **`mixed_cli`**: Real `poimen daemon` with multiple local sessions exercising CLI commands (`list`, `inspect`, `pane read`) and `attach` echo probes (`p50`/`p95`). Records **both** `workflow_ms` (work before teardown) and `lifecycle_with_teardown_ms` (full lifecycle through `stop` and reaping), plus `cpu_time_ms`, `cgroup_peak_bytes`, `first_probe_failures`, `failures`, and `survivor_count`.
5. **`persistent_sdk`**: Separate lane using persistent framed Unix-socket connections directly to `daemon.sock` and `holder.sock` (no per-command CLI fork/exec overhead), measuring echo `p50`/`p95`, daemon RPC `p50`/`p95`, CPU time, RSS/PSS, and lifecycle timings.

## Running

### Single-candidate release run

```bash
python3 scripts/bench/core.py --build-release --output /tmp/bench-sample.json
```

### Paired alternating comparison (A vs B)

```bash
python3 scripts/bench/compare.py \
  --a-binary /path/to/baseline/poimen --a-vt-bench /path/to/baseline/vt_core --a-label baseline \
  --b-binary /path/to/candidate/poimen --b-vt-bench /path/to/candidate/vt_core --b-label candidate \
  --pairs 6 \
  --output /tmp/bench-paired.json
```

### Recording a later unpaired run

```bash
python3 scripts/bench/core.py --build-release --unpaired --label followup-note --output /tmp/bench-followup.json
python3 scripts/bench/compare.py --from-json /tmp/bench-baseline.json /tmp/bench-followup.json --unpaired-followup
```

## Integrity, Eligibility, and Reporting Rules

- Every sample JSON includes `commit`, `binary_digest` (SHA-256), `effective_config`, `environment` (host, kernel, arch, toolchain, workload, `cache_policy`), `p50`/`p95`, `first_probe_failures`, and `integrity`.
- **Integrity gate:** If any integrity check fails (`integrity.ok == false`), the sample is marked `eligible_for_ranking: false` and excluded from paired rankings while remaining visible in `ineligible_samples`.
- **First-probe failures:** Failures on the first probe of a round are never dropped; they are retained in `first_probe_failures` and counted in the report.
- **Paired alternating order:** `compare.py` alternates `AB` and `BA` across pairs and publishes the median paired difference (`B - A`) together with a non-parametric paired interval (exact binomial sign interval plus `p25`/`p75`/`min`/`max`).
- **Teardown transparency:** Both `workflow_ms` and `lifecycle_with_teardown_ms` are published side by side, and `teardown_changed_outcome` flags any comparison where teardown alters which candidate is faster.
- **Unpaired runs:** Any later run not collected in an alternating pair is explicitly labeled `paired: false` and `comparison_mode: "unpaired_followup"`.

---

## Historical Graphical Comparison (Reference Only)

> **Warning — Not comparable to headless runs.** The figures below come from the earlier graphical POC and the December 2026 six-terminal follow-up on a shared host. They included graphical/compositor or host-specific factors and must **never** be ranked directly against headless `scripts/bench/core.py` samples.

| Reference Run | Revision | Geometry / Scope | Reported Summary | Notes |
| --- | --- | --- | --- | --- |
| POC graphical comparison | pre-v1 POC | `28×88`, 100,000-line stream | Visual/GUI terminal comparison baseline | Included display compositor overhead; kept only as historical context for why `28×88` and 100,000 lines were chosen. |
| Six-terminal CLI echo & RSS (`#37` comment, 2026-12-22) | `b545d95` vs `3f0e0dd` (core `68db78f`) | 6 local terminals, 30 echoes after 5 warm-up, 18 alternating pairs | Median per-round `p95`: `0.660 ms` vs `0.701 ms` (`+0.083 ms` paired median); aggregate RSS: `116.13 MiB` vs `111.63 MiB` (`-4.55 MiB` paired median) | Shared Linux x86-64 glibc host, Rust 1.96.1 release; all 18 pairs recovered 6/6 processes with 0 orphans. |

## TUI display queue

Set `POIMEN_TUI_DISPLAY_METRICS=1` on the TUI process and capture stderr to a file. The first successful paint emits a JSON line. The renderer then emits at most one cumulative snapshot per second. This opt-in reports numeric counts and does not include screen content or account identifiers.

- `capacity` is one pending frame. Input, holder, and view changes coalesce in the main loop's pending redraw flag before a synchronous frame presentation.
- `high_water` is the largest observed pending frame count. `frames_presented` increments only after the renderer successfully draws. Compare snapshots before and after the workload to confirm that it painted new frames.
- `dirty_panes_high_water` is the largest number of distinct pane snapshots waiting for refresh. Repeated updates to the same pane occupy one entry. The provider transport, durable transcript and chat subscription each have their own buffering.

The JSON record uses `metric=tui_display_queue`, `version=1` and `unit=frames`.
