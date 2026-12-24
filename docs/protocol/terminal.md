# Terminals between machines

Defined in `crates/protocol/src/terminal.rs`. This is the contract only: messages and the decision, no socket and no grant lookup. Nothing serves it yet; the stream (`poimen/terminal/v1`), the daemon side and the TUI come in later changes.

## Why a stream of its own

The control protocol ([peer.md](peer.md)) is read-only metadata. A terminal is different: it shows what a person or an agent typed and printed, and it can be typed into. So it is not in `PEER_CAPABILITIES`, it travels on its own stream (`ALPN = "poimen/terminal/v1"`), and it needs its own grant.

## Messages

Frames are the usual length-prefixed JSON (`MAX_FRAME_LEN` 64 KiB); terminal bytes are base64 in chunks of at most 32 KiB, so a full chunk always fits a frame.

- Watcher to host (`ToHost`): `open { target, mode, cols, rows }` (always first), `input { data }`, `resize { cols, rows }`, `close {}`.
- Host to watcher (`FromHost`): `opened { mode, cols, rows }`, `output { data }` (the first bytes are the screen as it is now), `refused { reason }`, `closed { reason }`.
- `target` is the terminal id as the host listed it: 1 to 128 characters of letters, digits, `-`, `_`, `.`, `:`.
- Unknown fields are refused on every message.

## Access

The owner grants a peer `Access::Observe` (see the output) or `Access::Write` (see and type). `decide(access, asked)` gives the mode: never above what was asked and never above what is granted. `Observe` cannot type however the request is worded (`ReadOnly`); with no access the answer is `NoAccess`, the same one a terminal that does not exist gets, so a peer cannot probe for what exists.

## Listing what a peer may open

A stream may start with `list` instead of `open`. The host answers one `listing` and ends the stream. The listing holds only the terminals in workspaces where the peer has terminal access, each with its target, workspace, tab, pane and the access (`observe` or `write`), sorted by workspace, tab and pane and cut at 256 entries. A peer with no access gets an empty listing, the same as a machine with nothing running, so a listing cannot be used to probe what exists. Access is read when the question is asked; nothing is cached. `poimen mesh sessions PEER` prints it, and the TUI sidebar uses it.

## Taking access back

Access can be revoked while a stream is open. The host closes it and says why (`closed { reason }`): `access_revoked` (all access gone), `write_revoked` (typing gone; the peer may open it again to watch), `host_stopping` (the peer left the network or the host is shutting down). Other reasons: `exited`, `requested`, `violation` (an oversized message, or input without write access).

## Bounds

A terminal is 1 to 500 columns and 1 to 200 rows. A peer holds at most 4 terminals open (`TooMany`). A malformed first message is `Malformed`. `ToHost::check` holds the checks that need no state.

## Granting access (the daemon)

The grant is stored apart from the resource grant (`peer_terminals`: peer, workspace, `observe` or `write`), so a machine can have either or both, and a terminals-only grant never opens the reads (the read path still answers `NoGrant`). The operator sets it with `poimen mesh terminals PEER WORKSPACE observe|write|off`; an agent's pane can never do it. Every change, including taking it back, moves `peer_epoch`, which is what an open stream will check to close itself with `access_revoked` or `write_revoked`. A machine with a terminal grant is admitted to connect like one with a read grant, and `poimen mesh revoke PEER` takes both grants away and disconnects it when nothing is left.

## The host (the daemon)

`crates/daemon/src/terminal_host.rs` serves one conversation per stream and decides everything; the transport only carries bytes. When the network helper is on, the daemon opens a door for it, `terminals.sock` in the runtime directory (mode 0600), and tells the helper a secret that exists only in memory. Each connection on the door starts with `{token, peer}` (`netd::DoorHello`) and then is the stream's messages; a wrong secret or a peer id that is not a peer id gets silence. Another process of the same user, such as an agent in a pane, can find the socket but cannot present itself as a peer.

- The first message must be `open`; the terminal is looked up by the session id it names. A terminal that does not exist and one the peer has no access to give the same refusal.
- The peer's access is read when the terminal opens and again whenever `peer_epoch` moves, so taking it back cuts the stream within a fraction of a second, also when the terminal is quiet: `access_revoked` if nothing is left, `write_revoked` if only watching is.
- Typing goes to the holder under a writer grant of the peer's own (`peer:<id>`, the same grants local clients use). The holder itself refuses input from a revoked grant, so keys sent after the revocation never reach the terminal even if the stream has not noticed yet. The grant is given back when the stream ends, however it ends.
- An observer never types (that is a `violation`) and never resizes: the terminal is somebody else's. A writer's `resize` is applied.
- The first bytes sent are the recent output the holder keeps, so the watcher starts from where the terminal is. When the program ends the stream closes with `exited`.
- A peer holds at most four terminals open (`too_many`).

## Over iroh (the network helper)

`poimen-net` offers the protocol `poimen/terminal/v1` on its own QUIC connections, next to the control one, only when the daemon gave it a door. A peer opens one bidirectional stream per terminal; the helper joins it byte for byte to a new connection to the daemon's door (`{token, peer}` first, with the peer id the transport authenticated), and the daemon's host does the rest. The helper checks nothing about what is said.

- Only listed machines: a guest that is let in while a pairing is open, so it can ask to join, is not one of them and gets its connection closed.
- A connection may hold 8 streams at once; a ninth is reset. The daemon limits a peer to 4 terminals across all its connections.
- Revoking a machine (it has no read grant and no terminal grant left) closes its terminal connections at once, with the streams on them.
- Without a door the protocol is not offered at all.

## The client (this machine watching another)

A local client never links the network. It asks the daemon for a one-use ticket (`TerminalTicket { peer }`, never from an agent's pane), takes it to the network helper's client door (`terminal-client.sock`, mode 0600) as `{ticket}` (`netd::ClientHello`), and from there the stream is the messages above, joined by the helper to a terminal stream on the other machine. A ticket works once and for 30 seconds; the helper keeps at most 64. `poimen_daemon::terminal_client::Remote` is the small piece every client uses: open, `input` (in chunks the other side accepts), `resize`, `close`, and a refusal turned into words.

`poimen mesh terminal PEER SESSION [--write]` is the command-line client: without `--write` it watches and sends no keys; Ctrl-] leaves and the terminal keeps running. When the other machine takes access back the command ends and says which part it took.

A machine in the network stays admitted when its grants are taken away: the network decides who is a member, the grants only decide what it may see. A machine that is not a member is disconnected a second after its last grant goes, so that its open terminals can end with their reason first.

## In the TUI

`:remote MACHINE SESSION [write]` opens the terminal in a modal. `MACHINE` is the start of the other machine's id, at least four characters, and must name exactly one machine of the network (the Hosts modal lists them); the modal asks the daemon for a ticket and connects in the background, so the TUI keeps drawing while the other machine is dialed. What the other terminal prints goes through a terminal emulator (`poimen-vt`, already part of the binary) and is drawn like a pane; in write mode the keys go to it as they would to any pane, and the terminal is resized to the modal. Ctrl-\ leaves (Esc too while it is still connecting), and the terminal keeps running on its machine. If the other machine ends or revokes it, the screen stays and a note under it says why. A watcher sends no keys and never resizes the other terminal.

Not done yet: remote workspaces as rows of the sidebar tree (with their panes and agents) and SSH over iroh.
