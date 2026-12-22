# Daemon to holder control channel, version 1

## Local control

Use the [authenticated handshake](local.md#unix-authentication) with
`holder.auth` for each connection, including subscriptions. An unverified
connection has no access to the session. A PTY child cannot use the owner
path on its own holder to write without a grant, grant or revoke access,
or inject a terminal reply. Grant-bearing input is checked at admission
and again before the write. Keep runtime files private.


One holder process owns one session: a PTY, its child and everything the child starts. The daemon starts the holder as a separate process and talks to it over a Unix socket, so a daemon restart does not end the session. Types live in `crates/protocol/src/holder.rs`; fixtures are `tests/fixtures/protocol/holder-*.json`.

Framing, the 64 KiB frame limit and version negotiation are the same as in [local.md](local.md). Terminal bytes travel inside the JSON as standard base64, so every byte value survives. A chunk is at most `MAX_CHUNK_BYTES` (32 KiB), which always fits one frame.

## Where a holder lives and how it is found again

Each session has a directory `<runtime>/poimen/sessions/<session id>/` with mode `0700`, where `<runtime>` is `$XDG_RUNTIME_DIR` (a directory only the user can enter). It holds the socket `holder.sock` (mode `0600`) and `meta.json`, written by the holder when it starts, with the session id, the holder's process id and the child's process id.

After a daemon restart the daemon lists `sessions/`, and for each directory:

1. Reads `meta.json`. A missing or unreadable file means the record is stale.
2. Connects to `holder.sock` and sends `hello` with the session id it expects.
3. Accepts the holder only if it answers `hello_ok` with the same `child_pid` as `meta.json`. A holder that serves another session answers `unknown_session`. A socket nobody answers on, or a `child_pid` that does not match, is a stale record and the daemon removes the directory.

A stale record never causes a second shell to be started: starting a session is a separate request (`create`), and the daemon will not create one for a request id it already recorded (poimen#61).

## Who may connect

Only the owning user: the directory is `0700` and the socket `0600`. The holder does **not** yet check the connecting process's user id. That needs an operating-system call this workspace keeps out of every crate except `holder` (see `docs/architecture/workspace.md`), so it is left for the daemon work and tracked there.

## Messages

| Request | Reply | Effect |
| --- | --- | --- |
| `hello` | `hello_ok` or `error` | Version and session check |
| `status` | `status` | pid, size, bytes of output so far, last applied input, exit |
| `write` | `done` or `duplicate` | Input for the child, applied in the order received |
| `resize` | `done` | Terminal size through the master side; the child gets `SIGWINCH` |
| `terminate` | `done` | Kill every process in the child's session, then exit |
| `snapshot` | `snapshot` | Recent output with its byte offset |
| `screen` | `screen` | Current rendered VT screen (styled runs, cursor, alt-screen, sequence) |
| `subscribe` | `snapshot`, then pushed `output` and finally `exited` | Replay from an offset, then follow |

Responses echo the request `id`. Pushed `output` and `exited` messages use id `0`. `exited` is sent after the last `output`, and the holder keeps running briefly afterwards so the daemon can read the exit status.

## Input ordering

Every `write` carries `input_seq`, which the daemon increases by one per write for the whole session. The holder applies writes in the order received on a connection and remembers the highest `input_seq` applied. A `write` whose number was already applied is answered `duplicate` and not sent to the child again. This makes a retry after a lost reply safe. A number that skips ahead is accepted and the gap is the daemon's to explain; the holder does not reorder.

## Output offsets

Output is numbered by byte offset from the start of the session. The holder keeps the last `RING_BYTES` (64 KiB) of output. `snapshot` and `subscribe` report the offset of the first byte they return. If it is greater than the requested `from`, older bytes were dropped and the client should repaint from the screen state instead of appending. A slow subscriber never blocks the child: the holder drains the PTY into the ring regardless.

## What can be repeated

| Request | Safe to repeat |
| --- | --- |
| `hello`, `status`, `snapshot`, `subscribe`, `resize`, `terminate` | Yes |
| `write` | Yes, with the same `input_seq` |

## Not covered yet

The peer user check above; streaming to several clients with backpressure and a full screen snapshot (#50); input priority for terminal replies (#26); descendants that start their own session escape `terminate` (see EXP-0004 and ADR-0005).

## Session environment at startup

The daemon validates the `extra_env` mapping in `Create` before allocating a session. Keys must be nonempty and cannot contain `=` or NUL. Values can contain newlines and `=` but cannot contain NUL. Errors omit the submitted values.

For a nonempty mapping, the daemon connects one end of a private Unix socket pair to the new holder's standard input and passes `--env-stdin`. It writes one length-prefixed JSON frame with the usual 64 KiB limit, then closes the sender. The holder reads and validates the mapping before creating the PTY. The child receives the mapping in its environment, with the reserved topology fields supplied by Poimen. The mapping is absent from the startup argument list. Command arguments supplied by the caller are still visible. Keep secrets out of the command itself.

The launcher and holder must come from the same binary revision. This changes their internal startup contract, leaving the v1 socket messages unchanged. Existing running holders do not need another startup frame.

## Process accounting

The daemon retains the child handles of the holders it launches and checks for completion every 250 ms. Surviving holders adopted after a restart belong to a different parent. Cleanup signals individual attributed PIDs directly, without invoking a command from the session's search path.

A missing RSS observation remains absent in `HolderStatus`. A readable `VmRSS: 0 kB` is a measured zero. If any live member lacks a sample, the aggregate RSS is unknown. A delegated cgroup's `memory.current` takes precedence when available. The holder reports reclaimed bytes only if both observations are available.
