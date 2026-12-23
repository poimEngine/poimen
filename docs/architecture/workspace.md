# Rust workspace layout

`poimEngine/poimen` is **the core engine and terminal runtime only** — it never contains a graphical user interface. The desktop GUI lives separately (and remains pending) in `poimEngine/poimen-app`, which consumes this engine over the versioned protocol. Nothing in this workspace depends on graphics or window-system libraries.

The core is a Cargo workspace under `crates/`.

| Crate | Role | May depend on |
| --- | --- | --- |
| `domain` | Session identity, ownership, lifecycle. Pure logic | none |
| `providers` | Versioned adapter capabilities, launch arguments and lifecycle | none |
| `local` | Unix peer credentials, listener keys and authenticated handshakes | `protocol` |
| `protocol` | Versioned control messages, independent of the transport | `domain` |
| `config` | Versioned TOML schema and safe resolution | `domain`, `providers` |
| `vt` | Renderer-independent terminal state (`alacritty_terminal` + `vte`, ADR-0009) | none |
| `sdk` | Public Rust client and `ResourceGovernor` policy traits for CLI, TUI, GUI, and `poimen-lowmem` | `domain`, `protocol`, `local` |
| `holder` | Owns the PTY, VT screen state, and child processes | `domain`, `protocol`, `vt`, `local` |
| `net` | Optional async transport island: one runtime thread bridged to the daemon by bounded queues, plus a simulated link. Not a transport yet (ADR-0017, #237) | none |
| `daemon` | Per-user process that serves clients | `domain`, `protocol`, `config`, `sdk`, `local`, `providers`, `net` (optional, `net` feature) |
| `tui` | Interactive keyboard-first TUI workspace (`ratatui` + `crossterm`) | `domain`, `protocol`, `config`, `daemon`, `sdk`, `local` |
| `mcp` | Scoped coordination tools over local stdio | `protocol`, `sdk` |
| `cli` | The single `poimen` binary (`daemon`, `holder`, `tui` and CLI client modes) | `domain`, `protocol`, `config`, `daemon`, `holder`, `tui`, `sdk`, `local`, `mcp` |

## Process ownership

- The **holder** is the only process that owns a PTY and its children. The `local` crate also uses `libc` for peer credentials, Unix session IDs and private file opens. The `config` crate uses `libc` for no-follow, nonblocking file flags and the effective UID. PTY access stays inside `holder`.
- The **daemon** starts a holder as a separate process through an executable path and never links the `holder` crate, so a daemon restart does not end sessions.
- The **`poimen` binary** (`cli`) links both `daemon` and `holder` solely to dispatch its `poimen daemon` and `poimen holder` subcommands from one executable; client subcommands (`start`, `list`, `inspect`, `attach`, `stop`) talk to the daemon and holder using `local` and `protocol`.
- External clients can use the SDK for authenticated access.

## Planned crates

`keymap`, `theme` and `agent` are tracked in their own issues and will be added to the table and to `scripts/check-deps.py` when they land.

## The network island

`net` keeps the daemon synchronous: threads, locks and the single SQLite writer stay as they are. With the `net` feature off, the daemon links no async runtime. With it on, `Net::start` runs one `current_thread` runtime on its own thread and connects it to the daemon through two bounded queues. A full outbound queue refuses frames; a daemon that stops reading makes the bridge stop reading the link, so memory stays bounded. Only `daemon` may depend on `net`, and `cli`, `tui` and `holder` never link it directly. The transport itself (iroh or integrated WireGuard) is decided in #237; the `Transport` trait here is replaced by the common `PeerTransport` of #153.

## Checks

```sh
cargo metadata --locked --format-version 1 >/dev/null
cargo check --workspace --locked
python3 scripts/check-deps.py
```

`scripts/check-deps.py` fails when a crate adds a dependency edge that is not in the table, or when a crate uses a PTY or OS process crate outside the boundaries above. The license is `LicenseRef-Pending` until the license decision is made; the minimum supported Rust version is not declared yet.
