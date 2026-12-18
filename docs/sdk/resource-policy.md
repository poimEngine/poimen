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
