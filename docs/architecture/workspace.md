# Rust workspace layout

`poimEngine/poimen` is **the core engine and terminal runtime only** — it never contains a graphical user interface. The desktop GUI lives separately (and remains pending) in `poimEngine/poimen-app`, which consumes this engine over the versioned protocol. Nothing in this workspace depends on graphics or window-system libraries.

The core is a Cargo workspace under `crates/`.

| Crate | Role | May depend on |
| --- | --- | --- |
| `domain` | Session identity, ownership, lifecycle. Pure logic | none |
| `providers` | Versioned adapter capabilities, launch arguments and lifecycle | `domain` |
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
| `cli` | The single `poimen` binary (`daemon`, `holder`, `plugin-host`, `tui` and CLI client modes) | `domain`, `protocol`, `config`, `daemon`, `holder`, `tui`, `sdk`, `local`, `mcp` |

## Process ownership

- The **holder** is the only process that owns a PTY and its children. The `local` crate also uses `libc` for peer credentials, Unix session IDs, private file opens and stopping the process group of a short-lived tool such as Git. The `config` crate uses `libc` for no-follow, nonblocking file flags and the effective UID. PTY access stays inside `holder`.
- On Linux the TUI requests only the `fs` feature of `rustix` for inotify notifications about gallery files. Other platforms use full reconciliation. The dependency check rejects additional requested features, including process and PTY APIs.
- The **daemon** starts a holder as a separate process through an executable path and never links the `holder` crate, so a daemon restart does not end sessions.
- The **`poimen` binary** (`cli`) links both `daemon` and `holder` solely to dispatch its `poimen daemon` and `poimen holder` subcommands from one executable; client subcommands (`start`, `list`, `inspect`, `attach`, `stop`) talk to the daemon and holder using `local` and `protocol`.
- A **plugin** runs in its own process, `poimen plugin-host`, over a private socket pair. The supervisor in `daemon::plugins` measures time from outside and kills it. The process ends when the channel closes. `Subscription` gives it the session exits read from List and Watch. `daemon::server::plugins` runs the ones the operator approved, publishes the `Session` resources they follow and keeps their notices.
- External clients can use the SDK for authenticated access.
- The **daemon** runs Git for the `git_*` methods, so clients do not need the repository or Git themselves.
- The **daemon** runs the user's `gh` for the `pull_*` methods. It is the only process that contacts a code host, and only when an operator asks. It pushes a branch and opens a pull request only for a draft that the operator confirmed. `gh` and Git's credential helpers keep the credentials.
- The **daemon** replaces a project file with `files_save` only while it still has the version that the client read, and only for an operator. The new content goes to a private file in the same directory, with the same mode, owner and attributes, and is renamed over the old one. A file with several hard links is refused. A write by another program between the last check and the rename is lost. A daemon killed while saving can leave a `.poimen-save-*.tmp` file.
- The **daemon** also lists, finds and reads project files for the `files_*` methods. Clients open a root once and then send only relative paths. Every directory is opened without following links and held until the read ends. `.git` is never served. A file is cut at 4 MiB, and then it has no version. Git-ignored files are marked in lists and left out of searches. An operator can read them, but a managed agent cannot, because they often hold secrets. This limits the API only: an agent's own shell keeps the access of its user.

## Planned crates

`keymap`, `theme` and `agent` are tracked in their own issues and will be added to the table and to `scripts/check-deps.py` when they land.

## The network island

`net` keeps the daemon synchronous: threads, locks and the single SQLite writer stay as they are. With the `net` feature off, the daemon links no async runtime. With it on, `Net::start` runs one `current_thread` runtime on its own thread and connects it to the daemon through two bounded queues. A full outbound queue refuses frames; a daemon that stops reading makes the bridge stop reading the link, so memory stays bounded. Only `netd` (the network helper, below) may depend on `net`; `daemon`, `cli`, `tui` and `holder` never link it. The transport itself (iroh or integrated WireGuard) is decided in #237; the `Transport` trait here is replaced by the common `PeerTransport` of #153.

The `iroh` feature of `net` (always on in `netd`) adds a real transport: QUIC with TLS 1.3 between Ed25519 public keys, optional relays, and NAT hole punching. The list of allowed peers is closed: a connection from any other key is rejected right after the handshake, before it can deliver a frame, and an empty list admits nobody. `netd::mesh::Mesh::start` is the only entry point, called by the helper when the daemon says `Start`. The worker speaks the common peer protocol of [docs/protocol/peer.md](../protocol/peer.md): it negotiates version, read-only operations and frame limit first, refuses everything outside the agreement and forwards allowed requests to the daemon, whose `PeerReads` serves the four read operations under the peer's grant (see the peer protocol document). The user turns it on with `[mesh] enabled = true` in the user configuration (project files cannot); the daemon then starts the helper, and `poimen mesh id` prints this machine's peer id.

### The network helper (`poimen-net`)

The network is a separate binary, `poimen-net` (crate `netd`), run by the daemon as a child process over a socket pair (`poimen_protocol::netd`). The `poimen` binary that the daemon, every holder and every client share links no iroh: with it, that binary grew from 12.6 to 39 MB and the six-session baseline from 101.9 to 127.1 MiB, over the 118.66 MiB goal. The helper holds the transport, the membership, the heartbeats and the pairing, and keeps its network in its own private file (`mesh-network.json`, mode 0600); the daemon keeps SQLite, the grants and the reads, forwards the operator's `mesh` requests to the helper, and tells it the grants, the number of sessions and the free memory. The daemon restarts the helper (2 s doubling to 60 s) if it dies; the helper exits when the socket closes. It is looked for next to `poimen`, then on the `PATH`. `cargo run --release -p poimen-netd --example mesh_memory` measures a daemon with the link on.

An open endpoint hears from anyone, so `poimen-net::accept_limit` decides from the cheapest signals whether an incoming attempt costs anything at all (#239). An address that has not proved it can receive traffic gets a stateless QUIC `Retry` and nothing else, so spoofed sources cost one packet each and fill no table. A validated source (or a machine arriving through a relay) has a token bucket (2 handshakes per second after a burst of 8); a global bucket caps handshakes at 50 per second whatever the sources; and the per-source table has a fixed size, swept at most once a second. Attempts over a limit are ignored without answering. The peer list still rejects a key it does not know right after the handshake, before any frame reaches the daemon; the limits bound how many of those handshakes a stranger can start. Measured on loopback with 200 simultaneous attempts from fresh stranger endpoints over 8.5 s: 30 handshakes completed with the limits and 199 without. A source that shares an address with a listed peer (a NAT) shares its bucket, so a flood from it can delay the peer by seconds, not lock it out.

Measured under a real flood (#239, `scripts/measure-flood.py` with the `flood` test tool): 1000 handshake attempts per second from keys that are not on the list, against a running daemon and `poimen-net` on one machine (13th Gen Intel i7-13650HX, 20 threads, release build, attacker on the same computer), 12 seconds each. From one source address 9 of 12000 attempts completed a handshake; from 50 source addresses (so each is within its own allowance) 352 of 12000 did. The daemon's CPU stayed at 0.1 to 0.4% of a core, the same as idle; the helper rose from 0.0 to 0.1% idle to 4.8% (one source) and 5.8% (fifty) of a core. The echo of a terminal (a holder running `cat`, one byte every 50 ms) had p95 0.53 to 0.66 ms idle and 0.62 to 0.65 ms during the floods, maximum 0.80 ms. Resident memory afterwards: helper 24 MiB, daemon 12 MiB. Not covered: a flood from real separate machines, a link with a relay, or a slower CPU.

Measured (before the helper became a process of its own) with the `mesh_memory` example (a daemon in the example process, nine runs): resident memory of 9.8 MiB with the network off, +7.2 MiB with an idle endpoint and no relay, +10.7 MiB connected to a relay. The A29 budget is 15 MiB extra; with the full `poimen` binary and a relay, the daemon grew from 12.5 to 23.6 MiB (+11.1 MiB). Those daemons already linked iroh; a daemon without it takes about 7 MiB, and the network now costs its own process. The PTY echo was measured with `scripts/baseline.py` in twelve interleaved runs per mode, pinned to six cores: P95 median 0.199 ms with the network off and 0.200 ms on (range 0.12 to 0.34 ms, all runs under the 0.5 ms goal), P50 0.042 ms in both. An earlier run on a busy host was too noisy to tell the modes apart.

## Checks

```sh
cargo metadata --locked --format-version 1 >/dev/null
cargo check --workspace --locked
python3 scripts/check-deps.py
```

`scripts/check-deps.py` fails when a crate adds a dependency edge that is not in the table, or when a crate uses a PTY or OS process crate outside the boundaries above. The license is `LicenseRef-Pending` until the license decision is made; the minimum supported Rust version is not declared yet.

The CLI end-to-end tests use `poimen-vt` as a dev-dependency to decode fragmented PTY frames. The CLI runtime dependency list stays unchanged.
