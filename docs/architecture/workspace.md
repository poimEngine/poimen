# Rust workspace layout

`poimEngine/poimen` is **the core engine and terminal runtime only** — it never contains a graphical user interface. The desktop GUI lives separately (and remains pending) in `poimEngine/poimen-app`, which consumes this engine over the versioned protocol. Nothing in this workspace depends on graphics or window-system libraries.

The core is a Cargo workspace under `crates/`.

| Crate | Role | May depend on |
| --- | --- | --- |
| `domain` | Session identity, ownership, lifecycle. Pure logic | none |
| `protocol` | Versioned control messages, independent of the transport | `domain` |
| `config` | Versioned TOML schema and safe resolution | `domain` |
| `vt` | Renderer-independent terminal state (`alacritty_terminal` + `vte`, ADR-0009) | none |
| `sdk` | Public Rust client and `ResourceGovernor` policy traits for CLI, TUI, GUI, and `poimen-lowmem` | `domain`, `protocol` |
| `holder` | Owns the PTY, VT screen state, and child processes | `domain`, `protocol`, `vt` |
| `daemon` | Per-user process that serves clients | `domain`, `protocol`, `config`, `sdk` |
| `tui` | Interactive keyboard-first TUI workspace (`ratatui` + `crossterm`) | `domain`, `protocol`, `config`, `daemon`, `sdk` |
| `cli` | The single `poimen` binary (`daemon`, `holder`, `tui` and CLI client modes) | `domain`, `protocol`, `config`, `daemon`, `holder`, `tui`, `sdk` |

## Process ownership

- The **holder** is the only process that owns a PTY and its children. Only the `holder` crate may depend on PTY or OS process crates (`portable-pty`, `nix`, `libc`, `rustix`).
- The **daemon** starts a holder as a separate process through an executable path and never links the `holder` crate, so a daemon restart does not end sessions.
- The **`poimen` binary** (`cli`) links both `daemon` and `holder` solely to dispatch its `poimen daemon` and `poimen holder` subcommands from one executable; client subcommands (`start`, `list`, `inspect`, `attach`, `stop`) talk to the daemon and holder over `protocol` only.
- Future external clients (the TUI and desktop app) reach the daemon through `protocol` only.

## Planned crates

`keymap`, `theme`, `agent` and `net` are tracked in their own issues and will be added to the table and to `scripts/check-deps.py` when they land.

## Checks

```sh
cargo metadata --locked --format-version 1 >/dev/null
cargo check --workspace --locked
python3 scripts/check-deps.py
```

`scripts/check-deps.py` fails when a crate adds a dependency edge that is not in the table, or when a crate other than `holder` depends on a PTY or OS process crate. The license is `LicenseRef-Pending` until the license decision is made; the minimum supported Rust version is not declared yet.
