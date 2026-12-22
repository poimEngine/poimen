# poimen

Persistent Rust runtime for coding agents and shells: daemon, per-PTY holders, VT engine (`alacritty_terminal` + `vte`), local protocol v1, Neovim-style TOML + Lua configuration, public Rust SDK (`poimen-sdk`), scriptable JSON CLI, and interactive multi-pane TUI.

> `poimEngine/poimen` is strictly the terminal engine/runtime (no GUI; the separate GUI lives in `poimEngine/poimen-app`).

## Guías de uso

- **[Wiki de Poimen](https://github.com/poimEngine/poimen/wiki)** · [Instalar](https://github.com/poimEngine/poimen/wiki/Instalar-Poimen) · [Primera sesión](https://github.com/poimEngine/poimen/wiki/Primera-sesion) · [Atajos](https://github.com/poimEngine/poimen/wiki/Atajos)
- [Iniciar un agente](https://github.com/poimEngine/poimen/wiki/Agentes) · [Coordinar agentes](https://github.com/poimEngine/poimen/wiki/Mensajes) · [Automatizar con la CLI](https://github.com/poimEngine/poimen/wiki/Comandos)
- [Manual técnico](docs/manual/README.md) · Compilación, configuración, persistencia y mediciones locales.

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
