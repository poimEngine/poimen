# Daemon to holder control channel, version 1

## Local control

Use the [authenticated handshake](local.md#unix-authentication) with
`holder.auth` for each connection, including subscriptions. An unverified
connection has no access to the session. The holder checks the peer's session and ancestry once per
connection. Descendants of a managed PTY cannot use owner operations on their
own holder or its peers in the same runtime. These operations cover resize,
termination, history management, grants, terminal replies and ungranted input.
Grant-bearing input is checked at admission and again before the write.

Before starting a PTY, each managed holder takes a POSIX record lock at its PID
offset in `sessions/.holders.lock` (mode `0600`). A holder probes ancestor PIDs
with `F_GETLK` and checks its own PID directly. The kernel releases each lock
when its holder exits. This requires local filesystem locking. The lock only
restricts operations. It cannot confer a grant. Older running holders acquire
this protection when their sessions are recreated. The local user and processes
that can freely modify runtime files remain trusted.

One holder process owns one session: a PTY, its child and everything the child starts. The daemon starts the holder as a separate process and talks to it over a Unix socket, so a daemon restart does not end the session. Types live in `crates/protocol/src/holder.rs`; fixtures are `tests/fixtures/protocol/holder-*.json`.

Framing, the 64 KiB frame limit and version negotiation are the same as in [local.md](local.md). Terminal bytes travel inside the JSON as standard base64, so every byte value survives. A chunk is at most `MAX_CHUNK_BYTES` (32 KiB), which always fits one frame.

## Where a holder lives and how it is found again

Each session has a directory `<runtime>/poimen/sessions/<session id>/` with mode `0700`, where `<runtime>` is `$XDG_RUNTIME_DIR` (a directory only the user can enter). It holds the socket `holder.sock` (mode `0600`) and `meta.json`, written by the holder when it starts, with the session id, the holder's process id and the child's process id.

Before sending the private environment frame, the daemon commits the attempt UID, session, reservation and holder identity. Without that frame the new holder cannot run the PTY child. The frame uses the existing `--env-stdin` path even for an empty map.

On restart, the daemon loads outstanding reservations before scanning directories. A missing socket, timeout or inconsistent reply keeps a live attempt in `starting`. A delayed controller retries observation. It never respawns a holder. A verified exit or a different process birth releases the reservation once. An unresolved create receipt still blocks a second launch.

The socket peer PID must match `meta.json`. The authenticated `hello_ok` and `status` must identify the expected child and session. A tracked attempt must also match its stored process birth and any previously confirmed child. A live directory survives failed verification. Older sessions without attempt records use the metadata and socket checks. See [create receipts](local.md#create-receipts).

## Who may connect

The local transport checks Unix peer credentials and `holder.auth`. The private directory is `0700` and the socket is `0600`. Before sending `terminate` the daemon checks holder identity and the PTY child on that same connection.

## Messages

| Request | Reply | Effect |
| --- | --- | --- |
| `hello` | `hello_ok` or `error` | Version and session check |
| `status` | `status` | pid, size, bytes of output so far, last accepted input, exit, drain |
| `write` | `done` or `duplicate` | Queue input for the child in arrival order |
| `resize` | `done` | Terminal size through the master side; the child gets `SIGWINCH` |
| `terminate` | `done` or `error` | Confirm the child exit and the end of all observed session processes |
| `snapshot` | `snapshot` | Recent output with its byte offset |
| `wait_revision` | `revision` | Compare a holder-local revision and wait for output, resize or exit |
| `screen` | `screen` | Current rendered VT screen (styled runs, cursor, alt-screen, sequence) |
| `subscribe` | `snapshot`, then pushed `output` and finally `exited` | Replay from an offset, then follow |

The explicit stop and the normal PTY reaper are serialized. During a partial stop the holder keeps the socket open and withholds the exit notification. A retry observes the same scope without signaling previously recorded PIDs. A complete stop requires a reaped child, no observed survivors and a published receipt. The daemon checks the acknowledgement ID and keeps the reservation while cleanup is incomplete, including across a daemon restart.

The holder replaces `cleanup.json` atomically in its private session directory. This local record carries the session, holder and child identities, observation revision, capability, reaped and surviving PIDs, optional measured memory delta, note and exit. It grants no authority to target processes. The daemon forwards each new observation from its stop request to the governor. An unavailable delta credits zero bytes and is marked in the note. Unchanged retries do not increment the counters. The policy counters are process-local and are not replayed after a daemon crash. Older v1 holders still return `done` without a receipt and supply no cleanup metrics.

Responses echo the request `id`. Pushed `output` and `exited` messages use id `0`. `exited` is sent after the last `output`, and the holder keeps running briefly afterwards so the daemon can read the exit status.

After a natural exit, `exited` and `status` may carry an optional `drain` (`outcome`, `bytes_after_exit`) saying how reading the terminal ended. `complete`: the terminal closed and every byte was read. The session leader's exit sends SIGHUP to the foreground process group, so descendants there usually end with it. `held_open`: the terminal did not close within 500 ms, usually because a descendant survived the exit (it ignores SIGHUP or runs in another process group), so later output may be missing. `error`: reading failed. Readers map an unknown outcome to `unknown`. An explicit stop reports no `drain`, and older holders omit it; readers must accept both.

## Output revisions

On an authenticated holder connection, `hello_ok.capabilities` may contain `wait_revision`. Use a dedicated connection for RPCs so subscription pushes cannot interleave with the replies. The SDK's `OutputReader` keeps this connection open.

1. Send [`wait_revision`](../../tests/fixtures/protocol/holder-req-wait-revision.json) with `after: null` and `timeout_ms: 0`. Save the [revision](../../tests/fixtures/protocol/holder-res-revision.json). It belongs to this holder and is independent of the output byte offset.
2. Check both `snapshot` and `screen`. A visible match takes priority over an observed exit.
3. Otherwise pass the saved revision as `after`. The holder compares and sleeps under the same mutex used for output, resize and exit. A change between steps 1 and 3 returns immediately. On exit, check the last output once more. An unchanged revision means the wait slice expired.
4. Renew waits in slices of at most 30,000 ms under the [original deadline](local.md#deadlines-and-partial-replies). There are at most 64 active revision waits per holder. Excess requests return `resource_capacity`. The holder checks for disconnection every 100 ms while idle.

The holder keeps no additional output queue for a waiter. Fast output can still roll out of both the recent buffer and the screen. A revision indicates change, without guaranteeing delivery of every byte. For byte streaming use `subscribe`. Only a v1 holder lacking the capability uses the 25 ms polling fallback, bounded by the same deadline. A zero-timeout CLI lookup skips revision waits and reads a single pair of snapshots.

## Terminal geometry

Initial geometry and `resize` must fit 1–256 rows, 1–512 columns and at most 32,768 cells. The CLI and TUI constrain the physical terminal before requesting a resize. Invalid wire requests return `invalid_request` without changing the PTY or the screen. The holder checks the visible grid before taking a snapshot. If a styled `screen` exceeds 64 KiB of JSON, the holder retries with plain text. If that still exceeds the limit, `frame_too_large` carries the original request ID. Reduce the pane size and retry on the same connection. Text is never silently cut to fit.

## Input ordering

`write` uses a positive, session-wide `input_seq`. `done` acknowledges admission into the ordered queue. It does not guarantee delivery to the child. An authorized retry at or below `last_input_seq` receives `duplicate`. Gaps are allowed. A rejected write leaves the sequence unchanged. To retry a full queue, keep the same number and do not send later writes ahead of it.

The holder reserves 1 MiB for user data and 64 KiB for `terminal_reply`. Each queue also has a 4,096-record limit. Saturation returns `resource_capacity`. Grant identifiers are limited to 256 bytes. One writer uses nonblocking PTY writes and waits for readiness outside the admission lock. A partly written chunk finishes before the next reply. Replies take priority over new user chunks. `revoke_access` cancels all remaining bytes for the grant, including the suffix of a partial write. Bytes already accepted by the kernel cannot be recalled.

## Output offsets

Output is numbered by byte offset from the start of the session. The holder keeps the last `RING_BYTES` (64 KiB) of output. `snapshot` and `subscribe` report the offset of the first byte they return. If it is greater than the requested `from`, older bytes were dropped and the client should repaint from the screen state instead of appending. A slow subscriber never blocks the child: the holder drains the PTY into the ring regardless.

### Subscription lifetime

A holder serves up to 64 concurrent subscriptions. Each has a 512 KiB queue (32 blocks of 16 KiB) beyond the replay and the current frame. The socket write timeout is 500 ms. A second `subscribe` on the same connection cancels and joins its previous sender before the new snapshot. The holder registers the live continuation while capturing the ring to keep offsets contiguous. Socket writes run outside the session lock.

If the queue fills or a socket write fails, the holder closes that connection. Reconnect, authenticate, then subscribe from the next expected byte. Compare the returned offset before appending. An EOF without `exited` calls for a status check. The TUI reads `screen` on reattachment. The CLI reports a lost stream and prints the command to reconnect.

Run `cargo test --locked -p poimen-cli --test holder_pressure` on Linux for stopped-child, saturation, resubscription, descriptor and replay checks against a real PTY.

## Sessions without a terminal

`poimen holder --frames` runs an agent with its standard input and output on pipes. `hello_ok.capabilities` then contains `frames`. The process leads its own session, so the scope, the memory accounting and `terminate` are those of a PTY. No client starts this mode yet.

A frame is one line. The holder numbers each line from 1 and never interprets it.

| Request | Reply | Effect |
| --- | --- | --- |
| `read_frame` | `frame` or `frames` | Up to 32 KiB of a frame. Waits up to 30,000 ms for it. `frames` means that it has not arrived |
| `confirm_frames` | `done` | Release every frame up to `seq`. Store them first |
| `write_frame` | `done` or `duplicate` | Send one line in consecutive parts on one connection. Nothing is queued until `last` |
| `frame_status` | `frames` | The range held, its size, why reading stopped and whether the agent ended |

Read from the frame after the last one stored. After a crash of the daemon, the holder still has everything that was not confirmed.

- **Storage:** 32 MiB and 65,536 frames per session, in `frames/` beside the state database, because the runtime directory is often in memory. The file has no name after it is created. It disappears with the holder, so a crash of the holder loses the unconfirmed frames.
- **Full journal or disk:** the holder stops reading and the agent waits. `stall` is `full`, `storage_full` or `storage_failed`. Reading resumes after a confirmation or when space returns.
- **`kind`:** `complete`, `partial` when the output ended before a newline, or `too_large` over 8 MiB. The last one keeps its number and size without its content.
- **Input:** a message has at most 1 MiB, counting the newline that the holder adds. `input_seq` follows the rules of [`write`](#input-ordering). `done` means queued, not read by the agent.
- **Agent's log:** `snapshot` returns the last bytes of its standard error. It is never read as frames.
- **End:** once the agent has ended, the holder stays until every frame is confirmed or `terminate` arrives.

Requests about the terminal answer `invalid_state`. No process managed by Poimen can use these requests or the log, not even the agent itself, because they carry a conversation.

## What can be repeated

| Request | Safe to repeat |
| --- | --- |
| `hello`, `status`, `snapshot`, `subscribe`, `resize`, `terminate` | Yes |
| `write`, `write_frame` | Yes, with the same `input_seq` |
| `read_frame`, `confirm_frames`, `frame_status` | Yes |

## Not covered yet

Descendants that start their own session can escape `terminate` on the process-group fallback. See EXP-0004 and ADR-0005.

## Session environment at startup

The daemon validates the `extra_env` mapping in `Create` before allocating a session. Keys must be nonempty and cannot contain `=` or NUL. Values can contain newlines and `=` but cannot contain NUL. Errors omit the submitted values.

For a nonempty mapping, the daemon connects one end of a private Unix socket pair to the new holder's standard input and passes `--env-stdin`. It writes one length-prefixed JSON frame with the usual 64 KiB limit, then closes the sender. The holder reads and validates the mapping before creating the PTY. The child receives the mapping in its environment, with the reserved topology fields supplied by Poimen. The mapping is absent from the startup argument list. Command arguments supplied by the caller are still visible. Keep secrets out of the command itself.

The launcher and holder must come from the same binary revision. This changes their internal startup contract, leaving the v1 socket messages unchanged. Existing running holders do not need another startup frame.

## Access acknowledgements and recovery

The daemon accepts `done` only for the matching access request ID. If grant delivery or activation fails, it withdraws that grant. A failed withdrawal schedules another attempt for the same session and grant. A retry verifies the holder identity and PTY child, then sends only `revoke_access`. A delayed grant cannot reactivate a cancelled ID.

One due withdrawal runs per recovery pass. A retry starts with a 250 ms delay and backs off with jitter up to 30 s. Only failed withdrawals enter this queue. Unrelated grants may still be awaiting their first reply. SQLite retains the intent for recovery across daemon restarts. A grant is marked revoked only after the holder acknowledges withdrawal.

## Process accounting

The daemon retains the child handles of the holders it launches and checks for completion every 250 ms. Surviving holders adopted after a restart belong to a different parent. Cleanup signals individual attributed PIDs directly, without invoking a command from the session's search path.

A missing RSS observation remains absent in `HolderStatus`. A readable `VmRSS: 0 kB` is a measured zero. If any live member lacks a sample, the aggregate RSS is unknown. A delegated cgroup's `memory.current` takes precedence when available. The holder reports reclaimed bytes only if both observations are available.

## Optional pressure controller

A holder can include `history` in `status`. Its `generation` identifies the current holder incarnation and `revision` changes with output, input, focus and reclamation. An older status without this object is ineligible. A session is also excluded while it has attached clients, an alternate screen, a pending archive or a role that could not be recovered after adoption.

`reclaim_history` requires both values and one action, either `{"kind":"compact","target_bytes":65536}` or `{"kind":"spill"}`. The daemon checks the holder and child PIDs and registry eligibility again. The holder checks its live state and both counters before touching the grid. The PTY child cannot issue these requests as the owner. Policies can propose at most one action for each sample. The live controller never sends an eviction.

`restore_history` stages off-screen cells in a bounded grid. The holder keeps the parser, visible rows, cursor, subscriber offsets and the 64 KiB output ring. The store verifies a complete stream and the original file receipt. Only then does the holder swap in the grid, retaining newer rows within the normal line cap. It acknowledges installation before retiring the archive. Failed retirement retries only the acknowledgement. On invalid input the live grid is unchanged. Subscribe, focus and resize also request restoration.

The internal VT stream uses `PMNGRID1`, column and line counts checked against the live session, then runs per row. A run contains a nonzero 16-bit count and a 32-bit value. A set high bit encodes a plain Unicode scalar. Otherwise the value is the byte size of a JSON cell with style and optional combining characters. Numbers are little endian. Bounds are 10,000 rows, 64 KiB per styled cell and 64 MiB for grid storage. The store must also cap file input. No frame transports a history buffer. Only the session's own holder may install the data. A new process cannot adopt another holder's file as its history.
