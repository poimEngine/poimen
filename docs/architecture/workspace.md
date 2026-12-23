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

- The **holder** is the only process that owns a PTY and its children. The `local` crate also uses `libc` for peer credentials, Unix session IDs, private file opens and stopping the process group of a short-lived tool such as Git. The `config` crate uses `libc` for no-follow, nonblocking file flags and the effective UID. PTY access stays inside `holder`.
- The **daemon** starts a holder as a separate process through an executable path and never links the `holder` crate, so a daemon restart does not end sessions.
- The **`poimen` binary** (`cli`) links both `daemon` and `holder` solely to dispatch its `poimen daemon` and `poimen holder` subcommands from one executable; client subcommands (`start`, `list`, `inspect`, `attach`, `stop`) talk to the daemon and holder using `local` and `protocol`.
- External clients can use the SDK for authenticated access.
- The **daemon** runs Git for the `git_*` methods, so clients do not need the repository or Git themselves.
- The **daemon** replaces a project file with `files_save` only while it still has the version that the client read, and only for an operator. The new content goes to a private file in the same directory, with the same mode, owner and attributes, and is renamed over the old one. A file with several hard links is refused. A write by another program between the last check and the rename is lost. A daemon killed while saving can leave a `.poimen-save-*.tmp` file.
- The **daemon** also lists, finds and reads project files for the `files_*` methods. Clients open a root once and then send only relative paths. Every directory is opened without following links and held until the read ends. `.git` is never served. A file is cut at 4 MiB, and then it has no version. Git-ignored files are marked in lists and left out of searches. An operator can read them, but a managed agent cannot, because they often hold secrets. This limits the API only: an agent's own shell keeps the access of its user.

## Planned crates

`keymap`, `theme` and `agent` are tracked in their own issues and will be added to the table and to `scripts/check-deps.py` when they land.

## The network island

`net` keeps the daemon synchronous: threads, locks and the single SQLite writer stay as they are. With the `net` feature off, the daemon links no async runtime. With it on, `Net::start` runs one `current_thread` runtime on its own thread and connects it to the daemon through two bounded queues. A full outbound queue refuses frames; a daemon that stops reading makes the bridge stop reading the link, so memory stays bounded. Only `daemon` may depend on `net`, and `cli`, `tui` and `holder` never link it directly. The transport itself (iroh or integrated WireGuard) is decided in #237; the `Transport` trait here is replaced by the common `PeerTransport` of #153.

The `iroh` feature of `net` (and of `daemon`, which implies `net`) adds a real transport: QUIC with TLS 1.3 between Ed25519 public keys, optional relays, and NAT hole punching. The list of allowed peers is closed: a connection from any other key is rejected right after the handshake, before it can deliver a frame, and an empty list admits nobody. `daemon::mesh::Mesh::start` is the only entry point; nothing starts it yet, so a daemon built with the feature behaves as before until a caller does. The worker speaks the common peer protocol of [docs/protocol/peer.md](../protocol/peer.md): it negotiates version, read-only operations and frame limit first, refuses everything outside the agreement and hands allowed requests to `PeerReads`, which serves the four read operations under the peer's grant (see the peer protocol document). The user turns it on with `[mesh] enabled = true` in the user configuration (project files cannot); the `poimen` binary links it only when built with `--features iroh`, and `poimen mesh id` prints this machine's peer id. `Cargo.lock` carries the iroh dependency tree even when the feature is off, but no build without the feature compiles or links it.

An open endpoint hears from anyone, so `poimen-net::accept_limit` decides from the cheapest signals whether an incoming attempt costs anything at all (#239). An address that has not proved it can receive traffic gets a stateless QUIC `Retry` and nothing else, so spoofed sources cost one packet each and fill no table. A validated source (or a machine arriving through a relay) has a token bucket (2 handshakes per second after a burst of 8); a global bucket caps handshakes at 50 per second whatever the sources; and the per-source table has a fixed size, swept at most once a second. Attempts over a limit are ignored without answering. The peer list still rejects a key it does not know right after the handshake, before any frame reaches the daemon; the limits bound how many of those handshakes a stranger can start. Measured on loopback with 200 simultaneous attempts from fresh stranger endpoints over 8.5 s: 30 handshakes completed with the limits and 199 without. A source that shares an address with a listed peer (a NAT) shares its bucket, so a flood from it can delay the peer by seconds, not lock it out.

Measured with `cargo run --release -p poimen-daemon --features iroh --example mesh_memory -- off|on|relay` (a daemon in the example process, nine runs): resident memory of 9.8 MiB with the network off, +7.2 MiB with an idle endpoint and no relay, +10.7 MiB connected to a relay. The A29 budget is 15 MiB extra; with the full `poimen` binary and a relay, the daemon grows from 12.5 to 23.6 MiB (+11.1 MiB, against the 15 MiB budget). The PTY echo was measured with `scripts/baseline.py` in twelve interleaved runs per mode, pinned to six cores: P95 median 0.199 ms with the network off and 0.200 ms on (range 0.12 to 0.34 ms, all runs under the 0.5 ms goal), P50 0.042 ms in both. An earlier run on a busy host was too noisy to tell the modes apart.

## Checks

```sh
cargo metadata --locked --format-version 1 >/dev/null
cargo check --workspace --locked
python3 scripts/check-deps.py
```

`scripts/check-deps.py` fails when a crate adds a dependency edge that is not in the table, or when a crate uses a PTY or OS process crate outside the boundaries above. The license is `LicenseRef-Pending` until the license decision is made; the minimum supported Rust version is not declared yet.
