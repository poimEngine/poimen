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

## Taking access back

Access can be revoked while a stream is open. The host closes it and says why (`closed { reason }`): `access_revoked` (all access gone), `write_revoked` (typing gone; the peer may open it again to watch), `host_stopping` (the peer left the network or the host is shutting down). Other reasons: `exited`, `requested`, `violation` (an oversized message, or input without write access).

## Bounds

A terminal is 1 to 500 columns and 1 to 200 rows. A peer holds at most 4 terminals open (`TooMany`). A malformed first message is `Malformed`. `ToHost::check` holds the checks that need no state.

## Granting access (the daemon)

The grant is stored apart from the resource grant (`peer_terminals`: peer, workspace, `observe` or `write`), so a machine can have either or both, and a terminals-only grant never opens the reads (the read path still answers `NoGrant`). The operator sets it with `poimen mesh terminals PEER WORKSPACE observe|write|off`; an agent's pane can never do it. Every change, including taking it back, moves `peer_epoch`, which is what an open stream will check to close itself with `access_revoked` or `write_revoked`. A machine with a terminal grant is admitted to connect like one with a read grant, and `poimen mesh revoke PEER` takes both grants away and disconnects it when nothing is left.
