# poimen

Persistent Rust runtime for coding agents and shells: daemon, per-PTY holders, VT engine (`alacritty_terminal` + `vte`), local protocol v1, Neovim-style TOML + Lua configuration, public Rust SDK (`poimen-sdk`), scriptable JSON CLI, and interactive multi-pane TUI.

> `poimEngine/poimen` is strictly the terminal engine/runtime (no GUI; the separate GUI lives in `poimEngine/poimen-app`).

## User Manual (living guide)

- **[Manual de uso de Poimen (`docs/manual/README.md`)](docs/manual/README.md)** — Complete step-by-step guide to build, configure (TOML + Lua), use the interactive TUI (splits, zoom, live memory telemetry), control panes/agents via JSON CLI, use the durable inter-agent message bus & waits, and run `lowmem` benchmarks. Updated alongside new issues and features.

## Quick Start

```bash
cargo +1.96.1 build --release --locked --bin poimen
./target/release/poimen tui
```

## Architecture & Reference Docs

- [Arquitectura v1 y diagramas de comportamiento](docs/architecture/v1.md) — proposed design and verified baseline.
- [Workspace layout & crate boundaries](docs/architecture/workspace.md)
- [Configuration schema v1](docs/configuration/schema.md) & [Scope resolution](docs/configuration/resolution.md)
- [Local protocol v1](docs/protocol/local.md) & [Daemon–holder protocol](docs/protocol/holder.md)
- [Public SDK & `ResourceGovernor` policy contract](docs/sdk/resource-policy.md)
