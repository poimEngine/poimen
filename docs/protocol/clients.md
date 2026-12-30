# External clients

A client installation is not a mesh peer (ADR-0023). It has its own key, talks to a separate listener and only acts through a grant for one workspace. The listener is off until the user sets `mesh.client_bind` in their own configuration. The schemas are [client-request.json](schema/client-request.json) and [client-answer.json](schema/client-answer.json).

## Transport

QUIC through `poimen-net`, authenticated by the endpoint keys. The host never trusts an identity inside a message: the daemon learns the client's endpoint only from the helper, over a private socket pair.

| ALPN | Streams | Request |
| --- | --- | --- |
| `poimen/client-pair/v1` | One | `pair` with the one-use code |
| `poimen/client/v1` | One `watch`, one `terminal` and the stream it opens, or any number of `call` streams one after another | `watch`, `terminal` or `call` |

The client writes a JSON request and finishes the stream. Each answer is a four-byte big-endian length followed by at most 65,536 bytes of JSON. An access connection that stays without a new stream for 30 seconds is closed. A client closes its connection when it is done.

## Requests and answers

- `pair {code}` answers `granted` with the grant, `denied` or `limited` (five attempts per identity and 64 in all per minute).
- `watch {workspace}` answers `granted` every three seconds while the grant holds, then `denied`. Revocation closes the connection at once.
- `call {workspace, operation, timeout_ms}` carries one operation of the [local control v2](schema/README.md) protocol. `timeout_ms` replaces the absolute deadline and is capped at 60,000. The answer is `result` with the v2 reply or error.
- `terminal {workspace}` answers `granted` when the grant holds `terminal_read` or `terminal_write`, otherwise `denied`. After `granted`, the client opens one more stream on the same connection. That stream carries the [terminal protocol](../../crates/protocol/src/terminal.rs) that peers use: `list`, or `open` with a target and a mode, then output and keys. See [Terminals](#terminals).
- A request the host cannot parse gets `unsupported {versions}` with the request versions it speaks, then the connection closes.

## Authorization

For each call, at the moment it runs, the daemon checks that:

- the grant is active;
- the operation names the grant's workspace, in `workspace` or in `selector.workspace`, or a thread in that workspace (a `thread_list` without a workspace is narrowed to it);
- the grant holds every right the operation needs.

Otherwise the result is the error `client_forbidden`. A revoked or expired grant therefore also stops calls already queued. Each authorized use renews the five-minute lease.

| Right | Operations |
| --- | --- |
| `observe` | `thread_list`, `thread_get`, `thread_read`, `thread_usage`, `thread_checkpoints`, `thread_diff`, `thread_requests`, `thread_access`, `list_resources`, `get_resource`, `watch`, `cancel_watch`, `attention_read` |
| `converse` | `thread_fork`, `thread_send`, `thread_queue`, `thread_steer`, `thread_interrupt`, `thread_message_edit`, `thread_message_remove`, `thread_queue_clear`, `thread_queue_resume`, `thread_rename`, `thread_close`, `thread_continue`, `thread_handoff` |
| `approve` | `thread_answer`, `thread_set_mode` |
| `files` | `files_open`, `files_list`, `files_find`, `files_read`, `files_save`, `thread_restore` |
| `git` | `git_open`, `git_status`, `git_diff`, `git_stage`, `git_unstage`, `git_commit`, `git_commit_status`, `git_commit_cancel` |
| `admin` | `thread_delete` |

- `thread_create` needs `converse` and `admin`, because it picks a folder of the host. With a `mode`, it also needs `approve`.
- Any other method is refused, `client_manage` included: a client can never grant rights.
- `terminal_read` lets the client list and watch the workspace's terminals; `terminal_write` also lets it type. They are checked by the terminal itself, not per call.

## Terminals

A client's terminals go through the same host as a peer's, so they share its rules:

- Only terminals of the grant's workspace can be listed or opened. One that does not exist and one the client may not open get the same refusal.
- A watcher never types or resizes. Asking for `write` without `terminal_write` is refused with `read_only`.
- There is one writer per terminal, peer or client. A second writer is refused with `read_only` while the first holds it.
- The grant is read again when any client grant changes, and at least once a minute, which renews it while the terminal is open. Revoking the client ends the stream with `access_revoked`, or `write_revoked` if only typing was taken away.

`poimen client terminals HOST ADDRESS WORKSPACE` lists them, and `poimen client terminal HOST ADDRESS WORKSPACE TARGET [--write]` opens one. Ctrl-] leaves it.

## Flow control

Each connection has one worker in the daemon. The worker keeps that connection's pages and runs its calls in order. A second call sent before the first is answered gets `client_busy`.

Following changes is pull-based. The client lists resources, then passes the `next.watch` cursor to `watch`, which waits at most `wait_ms`. `thread_read` and `thread_requests` work the same way with `after` and `wait_ms`. The daemon keeps no queue per client, so a slow client only falls behind. An expired cursor answers `cursor_expired`, and the client lists again. When a connection closes, any wait it started ends.

A reply too large for one frame becomes `frame_too_large` and leaves the other clients connected.

## Reference client and cost

`poimen client call HOST ADDRESS WORKSPACE < OPERATION.json` sends one call and prints the result. `scripts/measure-clients.py` measures what the listener costs.

On a 13th Gen Intel i7-13650HX (Linux, release build, client and host on the same machine over loopback), a 15-second window gave:

| Listener | Echo p50 | Echo p95 | Echo max | Daemon CPU | Daemon RSS | Helper CPU | Helper RSS |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Off (no helper running) | 0.23 ms | 0.35 ms | 0.60 ms | 0.2% | 13 MiB | – | – |
| On, with back-to-back calls | 0.23 ms | 0.36 ms | 0.83 ms | 2.1% | 14 MiB | 6.1% | 16 MiB |

- The echo is that of a holder running `cat`, timed every 50 ms. CPU is a share of one core.
- With the listener on, a single client ran 440 `thread_list` calls back to back. Each call was a new process and a new connection; their round trip was p50 12.8 ms, p95 17.1 ms.
- Not covered: a relay, separate machines, or many clients at once.
