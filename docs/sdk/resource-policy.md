# Public SDK & `ResourceGovernor` contract

`poimen-sdk` (`crates/sdk`) exposes two public surfaces with zero GUI, PTY, or private dependencies:

1. **`PoimenClient` (`poimen_sdk::client`)** — local protocol v1 client for CLI, TUI, desktop apps (`poimen-app`), and third-party Rust tools.
2. **`ResourceGovernor` (`poimen_sdk::policy`)** — public trait for resource admission, verifiable memory reclamation, and session cleanup accounting.

## Boundary with `poimen-lowmem`

- `poimEngine/poimen` ships `CommunityGovernor` and always compiles from a public checkout with public crates only.
- `poimEngine/poimen-lowmem` (private) depends on `poimen-sdk` and implements `ResourceGovernor` with memory-budget admission (`queued: resource_capacity`), role-aware prioritization, and inactive VT scrollback compaction/disk spill.
- Suspending execution (`SIGSTOP`) is explicitly excluded from `ReclaimAction` because freezing a process does not return RAM to the OS.

## External consumer verification

`tests/fixtures/external-sdk/` is an independent Cargo project outside the workspace that imports only the public `poimen-sdk` API and implements a custom `ResourceGovernor`. It is compiled and tested automatically during `cargo test --workspace`.

## Single-executable composition

Pass a boxed `ResourceGovernor` to `poimen_cli::main_with_governor` at the executable entry point. This keeps argument handling, exit codes and all modes in the same CLI. The daemon owns the injected implementation for its entire lifetime. Existing callers of `run_cli`, `serve` and `serve_until` retain the community default. Use [the v1 policy probe](../protocol/local.md#optional-v1-policy-probe) to check which implementation the daemon is running. Ensure the application and governor resolve one identical `poimen-sdk` package ID in `cargo metadata --locked --format-version 1`.

## Live launch accounting

`SessionResourceSnapshot` exposes `rss_bytes` and `scrollback_bytes` as
`Option<u64>`. `effective_memory_bytes()` returns the delegated cgroup
reading or the RSS, preserving missing observations. `reservation_bytes`
is the total estimate. `committed_bytes()` charges the larger of measured
and reserved bytes. The daemon requires a reading from running sessions.
Only starting sessions can be represented by a reservation alone.

For each create the daemon accounts for its own RSS and that of the
holders separately. It subtracts still unconsumed reservations from
available RAM. The SDK's `AdmissionRequest::capacity_error` applies the
minimum margins even when a custom policy would allow the request. A
policy can add stricter limits. The daemon resolves role names against
user configuration. Plain shells and adopted sessions use Active,
unrecognized role names use Worker. The current live sampler requires
Linux procfs and checks visible cgroup v2 ancestors. If it cannot measure
capacity, creation waits and returns `resource_capacity`.

The synthetic `policy` probe has no live sessions or infrastructure costs.
See [the wire contract](../protocol/local.md#capacity-when-creating-a-session)
for retry and compatibility details.

## Reclaiming a live terminal

`ResourceGovernor` opts in through `live_reclaim`, `plan_live_reclaim` and `history_store`. The defaults disable reclamation. The daemon passes measured session usage and separate daemon and holder RSS. Reservations influence admission only. A missing measurement skips the sample. The returned action is revalidated by the daemon and the target holder. Re-evaluation uses fresh readings after each action.

The holder obtains a session-scoped `poimen_sdk::history::HistoryStore` from the same executable. Implement `save` with bounded writes, durable publication and read-back verification. `load` decodes directly into a staged grid and must report incomplete reads, changed file identity or checksum errors. `retire` is called after successful installation or when a session ends. The receipt is held by the live holder. Storage failures are reported through [holder status](../protocol/holder.md#optional-pressure-controller). The last observed RSS delta can be absent, zero or positive. The number of bytes written to disk is a separate measurement.
