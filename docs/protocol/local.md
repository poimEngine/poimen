# Local session control protocol, version 1

## Unix authentication

The CLI, TUI and SDK use `poimen-local` to check that the server UID is
the caller's effective UID. Daemon and holder check the connecting UID
before dispatch. Linux uses `SO_PEERCRED`. The macOS implementation uses
`getpeereid` and `LOCAL_PEERPID`. An unavailable peer identity fails closed.

A listener generates a fresh 32-byte value from the OS at bind time. It
publishes the binary value in `daemon.auth` or `holder.auth` alongside the
socket in the private runtime directory. The file is owner-only (`0600`).
A private `daemon.bind` lock serializes daemon startup. The daemon checks
for a live listener and publishes its new credential before making the
socket connectable. A competing launcher leaves the running credential intact.
The first `hello` includes a top-level `credential` array of 32 bytes.
Subsequent frames keep their v1 shape. Never log the handshake or copy
these files to a project, another host, an incident report or a backup.

The CLI reports that daemon startup has begun. Use a successful `poimen list`
from the same runtime as the readiness check. An existing socket alone does
not establish readiness. A failed bind, store open or reconciliation releases
the socket and credential of that launch. The private `daemon.bind` lock file
can remain on disk. Its descriptor releases the lock.

The holder reserves `meta.json.tmp` and obtains the PTY descriptors before
starting the program. It publishes `meta.json` without replacing an earlier
record. If initialization fails after launch, the holder closes input and
runs the same bounded process cleanup used by an explicit stop. An incomplete
cleanup is reported as such. A daemon timeout waiting for a holder is still
ambiguous. Reconcile the original attempt before requesting a new one.

A client in a managed PTY is associated with its pane through the Unix
session ID of the connecting process. The daemon checks the workspace,
message sender, mailbox, acknowledgements and wait ownership against
that pane. Changing the CLI flags or `POIMEN_*` variables does not select
another identity. An external authenticated operator may manage the team.

**Trust boundary.** A local shell with unrestricted access to the owner's
files has that user's trust. Neither a runtime file nor the Unix session
ID isolates hostile code running as the same user. Run untrusted agents
under a different OS identity with a restricted bridge, or decline to run
them. This release does not provide that bridge.

**Upgrade.** Update local clients, daemon and holder together. Finish
sessions on legacy holders before switching versions. Old clients lacking
the credential cannot complete the handshake. If a surviving holder
cannot authenticate, the daemon preserves the session directory and
reports the error. Restore the matching build to finish the session.


Transport-independent: the same messages run over a Unix socket, an SSH tunnel or a private network. Types live in `crates/protocol`; fixtures for every message are in `tests/fixtures/protocol/`.

## Framing

A frame is a 4-byte big-endian length followed by that many bytes of UTF-8 JSON. The payload limit is 64 KiB (`MAX_FRAME_LEN`). The length is checked before any buffer is allocated. An oversized incoming length cannot be skipped safely. The receiver replies `frame_too_large` with ID 0, then closes the connection. Malformed JSON returns `invalid_request` with ID 0. If an outgoing response exceeds the frame budget the server substitutes `frame_too_large` with the original request ID and accepts more requests on the same connection. Terminal traffic uses the [holder protocol](holder.md).

## Lookup by pane ID

A successful `hello_ok` may include `capabilities: ["resolve_pane"]`. Missing capabilities mean legacy v1. Older clients ignore this additive field. Capability names are scoped to this authenticated connection. The [extended hello](../../tests/fixtures/protocol/res-hello-capabilities.json) and [old hello](../../tests/fixtures/protocol/res-hello-ok.json) are both supported.

On a capable connection the client sends [`resolve_pane`](../../tests/fixtures/protocol/req-resolve-pane.json). The daemon looks up the pane index, checks the selected holder without the registry lock and rechecks the mapping and running state. The reply is an ordinary `info` or `unknown_session`. The CLI maps the latter to `unknown_pane`. A managed caller can resolve panels in its own workspace. The SDK rejects a mismatched pane or a different workspace in the reply.

This operation is read-only. Only a v1 peer missing the capability takes the paginated `list` path on the same connection. Never issue a broader query after a refusal, a protocol error or a broken connection. The peer may have changed state before a subsequent lookup.

## Session and mailbox pages

An agent payload is limited to 8,192 UTF-8 bytes before JSON encoding. Even 8,192 escaped control bytes use at most 49,152 bytes for the text. The daemon checks this before writing the message to SQLite. Existing records remain intact.

Start with `list` or `read_messages`. Single and final pages use the original v1 response. Intermediate pages include a numeric cursor. A client reading an intermediate page issues the next request with a fresh request ID.

| First request | Intermediate response | Next request | Last response |
| --- | --- | --- | --- |
| `list` | `sessions_page` | `list_after` | `sessions` |
| `read_messages` | `messages_page` | `read_messages_after` | `messages` |

`cursor.after` is the last returned ID, exclusive. `cursor.through` is the high watermark of the first page, inclusive. Use both unchanged. New IDs go into the next independent read. Deletions, state changes and acknowledgements may become visible between pages. The cursor conveys no access rights. Every mailbox request repeats `workspace`, `pane`, `unread_only` and the remaining optional `limit`. The daemon counts eligible rows after filtering. A zero limit returns no messages.

Each page counts the JSON encoding of its records and the separating commas. It reserves 192 bytes for the envelope and cursor. The page ceiling including the four-byte prefix is 65,519 bytes. A record too large to fit alone yields `frame_too_large`. Other RPCs keep the local 64 KiB JSON ceiling. This sizing leaves room for a future transport. It does not activate networking.

The CLI, TUI and `PoimenClient::call` collect continuations and surface an error if a page fails. Use `PoimenClient::call_page` for a single page. See the [request](../../tests/fixtures/protocol/req-read-messages-after.json) and [response](../../tests/fixtures/protocol/res-messages-page.json) examples. Upgrade clients together for large lists. An older client can still read a single v1 page.

## Workspace and tab directory

Use `list_topology` after the handshake. A `topology` response lists a root for each workspace followed by one entry for each tab, in numeric order. A root has no `tab` field. Join the entries to live sessions by their stable IDs and to `list_labels` for names. An empty workspace or tab is a valid target for `create`. See the [request](../../tests/fixtures/protocol/req-list-topology.json) and [response](../../tests/fixtures/protocol/res-topology.json).

Pages contain up to 512 entries. Only bounded numeric identifiers are serialized. Pass `next` unchanged as `cursor` until it is absent. The cursor holds the last key and both exclusive counter limits captured on the first read. This excludes newly allocated IDs. `PoimenClient::list_topology` assembles the directory. Use `call_page` to consume a page at a time.

When the handshake advertises `close_empty_v1`, an external operator can retire an empty target with `close_empty`. The `target` field uses the same workspace and optional tab as a directory entry. Include `tabs` with the confirmed tab IDs in numeric order, including empty tabs. For a single tab this list contains only its own ID. The daemon checks the list and rejects live bindings while holding the registry lock. Success returns `closed` with the same target. Closing a tab preserves its workspace. Closing a workspace retires its tabs too. IDs remain reserved.

Clients must check the capability before stopping sessions for a group close. The TUI verifies the selected IDs against a fresh directory and session list after confirmation, then stops the confirmed sessions individually. A failed stop leaves the directory intact. Earlier stops cannot be rolled back.

The private `topology.json` alongside `state.db` stores each workspace ID and its numeric tab IDs under `workspaces`. Counters stay global and monotonic. The daemon syncs a temporary file, renames it and syncs its directory before reporting success. An allocation that fails to publish is removed from the live directory. The daemon rejects duplicate IDs, zero IDs and entries at or above the corresponding counters. Restore this file and the matching database from a consistent copy if validation fails.

On startup the daemon loads the directory before reconciling live panes. A legacy file without `workspaces` supplies counters only. Surviving sessions can recover their own relationships. Empty targets that were never recorded cannot be inferred. Clients and daemon should be upgraded together. A legacy daemon rewrites only counters. Export the directory and preserve an offline copy before a downgrade. Reconcile any newer allocations before restoring either file.

## Handshake

The [local resource contract](schema/README.md) negotiates v2 on a dedicated connection. Session clients and holders continue to offer only v1.

The first request on a connection is `hello` with the versions the client speaks. The daemon answers `hello_ok` with the highest version both sides support, or `error` with `unsupported_version`. Any other request before `hello` gets `handshake_required`.

## Requests and responses

Every request carries a client-chosen numeric `id`; the response echoes it. Requests: `hello`, `create`, `list`, `inspect`, `attach`, `detach`, `stop`. Session ids are strings such as `s42`. An unknown `type`, a malformed id or a missing field is `invalid_request`.

Errors: `unsupported_version`, `handshake_required`, `invalid_request`, `frame_too_large`, `unknown_session`, `permission_denied`, `invalid_state`, `internal`. Every error has a stable `code` and a human-readable `message`; clients match on `code`.

### Grant recovery

The daemon reserves each grant ID in `state.db` before contacting the
holder. Only a holder acknowledgement makes the grant active. Revocation
records the intent first and reports success after the holder confirms.
After a daemon restart the live holder retains its access table. The
daemon withdraws interrupted grants and finishes pending revocations for
adopted sessions before accepting clients. A failed withdrawal remains
pending. A repeated delivery cannot clear a revocation or change a role.

This covers a daemon restart with the same runtime directory and database.
Grants from earlier versions that only held them in RAM cannot be recovered.
End those sessions before upgrading if they have outstanding grants.

## Deadlines and partial replies

For one operation, pass the same monotonic `Instant` to `PoimenClient::connect_until`, `resolve_pane_until` or `call_until` and the [holder output reader](holder.md#output-revisions). This covers a full listen backlog, both authenticated hellos, all page continuations and partial frame reads and writes. The convenience methods have a ten-second budget per call. `pane wait-output` sets its own end-to-end budget, five seconds by default. Zero requests one snapshot with a one-second transport limit.

The transport retries interrupted system calls and transient unavailability within this budget. A partial exchange closes the stream. Reconnect and negotiate capabilities again. Do not retry a refusal or automatically replay an ambiguous write. If a safe retry is needed, keep the original deadline. A frame ID alone cannot deduplicate a command.

## Which operations can be retried

| Request | Retry after a lost reply | Why |
| --- | --- | --- |
| `hello`, `list`, `inspect`, `resolve_pane` | Yes | Read-only |
| `attach` | Yes | The daemon answers `invalid_state` if the client is already attached; treat that as success |
| `detach` | Yes | Detaching an absent client is a no-op |
| `stop` | Yes | A second stop on a stopping session is accepted |
| `create` | Reuse the same optional `request_id` and arguments | A durable receipt identifies the session. The frame `id` alone only correlates the reply. |

### Create receipts

Clients retrying after lost replies should supply `request_id` on the first
request. The daemon serializes concurrent calls sharing this identifier
through startup. They resolve to the same session and its current status.
A changed command, argument order, working directory, destination or
environment returns `idempotency_conflict`. Clients matching v1 errors
exhaustively need to recognize that code. A capacity wait before allocation
does not create a durable receipt.

New in-flight receipts and their argument digests are committed in the
same SQLite transaction. The digest covers the JSON tuple containing
`poimen-create-v1`, program, arguments, optional cwd, optional workspace
and tab IDs as strings, and the environment sorted by key. Only the digest
is stored for this comparison. Pre-upgrade receipts keep their original
recovery semantics because their arguments cannot be reconstructed.
An ambiguous result requires inspection before submitting a fresh ID.
The CLI forwards `poimen start --request-id ID -- PROGRAM` as the existing
optional v1 field. A duplicate key never authorizes a second launch.
A verified late reply can resolve the original receipt. See
[holder recovery](holder.md#where-a-holder-lives-and-how-it-is-found-again).


## Not covered yet

Authorization of writers and observers (#27), terminal output streaming (#50) and input (#26) are separate. This version defines no message for them.

### Optional v1 policy probe

After `hello`, a client can probe the daemon's governor. The request uses positive `u32` values in MiB. They describe a worker on an empty synthetic host with total and available memory equal to the budget. The daemon calls `ResourceGovernor::admit`. The governor may record the decision in its audit log. The probe creates no queue entries, sessions or reservations.

```json
{"id":2,"type":"policy_probe","estimate_mib":64,"budget_mib":1024}
```

```json
{"id":2,"type":"policy_probe","active":"community","decision":"allow","reason":null}
```

`decision` is `allow`, `queue` or `deny`. The latter two include a reason string. `compiled` is added by the client when printing JSON. Prior requests and replies are unchanged. Older daemons can reject the unknown request. Treat this as a failed probe, never as permission to launch. Downstream Rust consumers matching either enum exhaustively need a new arm.

### Memory of the machine and its sessions

`{"id":2,"type":"resources"}` answers what admission would measure now: the total and what sets it (`limited_by` is `machine` or `cgroup_v2`), available memory, budget, the memory of the daemon, its plugins and the holders, and what is left of the budget and of the available memory. Each session that has not ended carries its use, `source` (`cgroup_v2` or `rss`), reservation, the part of it not in use yet, and the age of the reading. A session is charged the larger of its use and its reservation.

`null` is unknown, never zero, and `problem` says why. While any session is unknown, `budget_left_bytes` and `available_left_bytes` are `null` too. The request takes no admission lock, does not touch the cached readings of admission and reserves nothing. It covers every workspace, so an agent's pane is refused. Older daemons cannot read it and answer `invalid_request` with id 0.

### Reading session state

`list` returns the last confirmed state of every session and schedules a
background refresh. Repeated requests coalesce. Use `inspect` to request a
fresh reading of one session. A slow holder can delay that inspection while
other clients continue working with other sessions.

An IPC timeout, refused connection or truncated reply alone cannot end a
session. The daemon keeps the previous state until it receives an exit
status or confirms that the holder process is gone. Loss of the holder
without a child exit status is reported as `failed`. An unacknowledged
`stop` reports an error and leaves the session available for reconciliation.

### Capacity when creating a session

All clients use `create`. Each new attempt joins a bounded SQLite FIFO
before sampling. The ticket contains the attempt UID, optional key, digest
and deadline. A client can reclaim a waiting position across a restart
within the original deadline by resubmitting the same key and payload.

1. The head copies the non-final sessions and their reservations. It releases
   the admission gate, registry and store before polling up to four holders
   concurrently. Other clients can register, cancel or query sessions meanwhile.
2. A session observation is reusable for less than 100 ms of monotonic time.
   The cache binds the session, attempt, holder and child to their process
   identities, including birth times. Each fresh probe checks the socket peer,
   metadata and child. Host and cgroup headroom and infrastructure RSS are
   measured each round. If adding another 64 MiB would hit the role budget
   or the physical headroom floor, the daemon repeats a cached round with
   fresh probes. The margin never raises the reservation.
3. Before granting a start the daemon checks the ticket again, compares
   identities, states and outstanding reservations with the registry, checks
   sample age and evaluates the governor and the core limits. The registry
   remains locked through insertion of the new `Starting` reservation.
   The durable reservation and ticket removal share a transaction. An
   uncertain launch with a bound holder waits for reconciliation.

Unknown memory or a changed identity cannot supply free capacity. The
waiting window is 750 ms, subject to I/O and scheduling delay. A disconnected
waiting client cannot leave an autonomous launch behind. A `resource_capacity`
error ends the call without scheduling future work. Retry after releasing memory.
A `resource_denied` error is an explicit refusal. The request shape and
success reply are unchanged. Clients with exhaustive error enums must
update before they can decode these two new v1 errors.

See [public beta compatibility](compatibility.md) for the PR checks and the procedure for changing a supported fixture.
