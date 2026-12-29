# Local control v2

The public Rust types in [protocol/v2](../../../crates/protocol/src/v2/mod.rs) define the [request](request.json), [response](response.json) and [positive and negative examples for each method](examples.json). The examples use illustrative local clock values and cursor placeholders. A real request needs a fresh deadline and the exact cursor returned to the caller. The wire encoding is a four-byte big-endian length and at most 65,536 bytes of UTF-8 JSON. The decoder rejects a larger length before allocating the body.

External client installations reach these operations through a separate listener, with per-operation rights: see [External clients](../clients.md).

## Negotiation

Use a dedicated Unix connection and the [authenticated v1 hello](../local.md#unix-authentication) with `versions: [2, 1]`. Check the returned version and `capabilities` on this connection. The daemon selects v2 for resource control and still selects v1 for a client offering only v1. Existing session and holder APIs keep using v1 on their own sockets. The holder's numeric output revision and the resource stream's opaque cursor belong to different protocols.

`poimen_sdk::ControlClient::connect_until` negotiates once. Pass an `Operation` to `call_until` and match its `Reply`. An older daemon can negotiate v1. Only `resolve_pane` then has a legacy read path. All other resource methods return `ControlError::UnsupportedVersion` before sending a request. Missing v2 capabilities return `MissingCapability`. An unknown or unavailable wire method returns `unsupported_capability`. Do not retry a refusal with another method.

The daemon derives the machine and principal from its own topology and authenticated Unix peer. An operator can create or cancel local graphs in existing workspaces. A managed PTY can read its own workspace and control its own observations. A bound pattern agent can submit its own output and record its own consultations. Its identity comes from the kernel session, even during startup. The local permission epoch is fixed at zero. There is no remote delegation in this contract. The [same-user trust boundary](../local.md#unix-authentication) applies.

## Operations

Each request has a numeric correlation `id`, an absolute `deadline_ms` and an `operation` containing `method`. A response contains the same `id` and a typed `result`. Invalid envelopes or oversized incoming frames use ID zero. An oversized input closes the stream.

| Method | Input and behavior | Success |
| --- | --- | --- |
| `client_manage` | Local operator and workspace. Use `list`, `invite` with the authenticated endpoint to expect, explicit rights and SHA-256 verifier, or `revoke` with a grant ID. | `clients` returns the workspace, listener fingerprint when available and matching entries. |
| `list_resources` | Selector with `workspace` and optional `kind`, `phase`, `target`. Keep the connection and selector for continuations. | `resources` with a page and either `next.continue` or `next.watch` |
| `get_resource` | Workspace and resource UID. A different scope cannot return that document. | `resource` with the current owner projection |
| `watch` | Same selector, opaque cursor, distinct `watch_id` and `wait_ms` from 0 to 15,000. | `watched` with at most one frame, or `frame: null` at the end of a quiet slice |
| `cancel_watch` | Same principal and workspace, watching request's `watch_id`, separate connection. | `watch_cancelled` with `found`. The interrupted observer receives an error with code `watch_cancelled`. |
| `apply` | Workspace, UUIDv7 `request_id` and immutable task plan with UUIDv7 identifiers. Reject malformed or cyclic graphs. | `committed` with the run UID, generation and resource version |
| `cancel` | Workspace, fresh UUIDv7 `request_id`, `run_uid` and `expected_version`. | `committed`. A run with active attempts waits for confirmed stops. |
| `resolve_pane` | The canonical panel ID. Only the matching live session is eligible. | `panel` with panel, session, tab, workspace and machine |
| `pattern_start` | Operator, existing workspace, UUIDv7 request ID, absolute canonical cwd, v1 flow, goal and input revision. The daemon resolves approved roles and stores a launch profile. The request ID doubles as the Run UID. | `committed` |
| `pattern_submit` | Bound agent, attempt UID, input revision, format, exact UTF-8 payload (up to 8192 bytes) and lowercase SHA-256. A changed duplicate fails. | `pattern_submitted` with attempt UID and digest |
| `pattern_output` | Operator, workspace, Run UID, node name. Only retained results are visible. | `pattern_value` with payload, format, revision, attempt UID and SHA-256 |
| `pattern_consult` | Bound agent, attempt UID, UUIDv7 request ID and evidence reference. A third distinct consultation pauses the run. | `committed` |
| `pattern_resume` | Operator, workspace, Run UID, UUIDv7 request ID and expected version. | `committed` |
| `work_ask` | Active managed attempt, UUIDv7 request ID and one line of text. The request ID is also the question UID. | `committed` for the Run |
| `work_question` | Workspace and question UID. Operator or the bound active attempt only. | `question` with node, phase, text and optional answer |
| `work_answer` | Operator, workspace, question UID, UUIDv7 request ID and one line of text. Only a pending question accepts an answer. | `committed` for the Run |
| `git_open` | Workspace and `root`, an absolute directory in base64. The operator gets every worktree of the repository around it. A managed agent omits `root` and gets only the worktree it was launched in. | `git_worktrees`. Outside a repository the list is empty. |
| `git_status` | Workspace and a worktree ID from `git_open`. Repeat with `page` while `next` is present. | `git_status` with the branch, changes and a `version` of HEAD and the index |
| `git_diff` | Worktree ID, relative path in base64, section and `max_bytes` (up to 4 MiB). Repeat the same arguments with `page` while `next` is present. | `git_diff` with up to 32 KiB of base64 data per page |
| `git_stage`, `git_unstage` | Operator. Worktree ID, the `version` from the status being acted on, relative path and optional `renamed_from`. | `git_changed` with the new version |
| `git_commit` | Operator. Worktree ID, `version`, UUIDv7 `request_id`, message (up to 16 KiB) and `env`. Answers once Git starts. | `git_commit` with phase `running` |
| `git_commit_status` | Operator. `request_id` and `wait_ms` from 0 to 15,000. | `git_commit` with the current phase |
| `git_commit_cancel` | Operator. `request_id`. Ask for the status to learn how it ended. | `git_commit` |
| `pull_prepare` | Operator. Worktree ID, optional `remote`, `base`, `title` and `description`, and `env`. Sends nothing to the provider's repository. | `pull_draft` with the commits, the text, the open pull request if there is one, and a `version` of all of it |
| `pull_publish` | Operator. The draft's worktree ID, `version`, remote, base, title and description, a UUIDv7 `request_id`, `draft` and `env`. Answers once the work starts. | `pull_publication` with phase `running` |
| `pull_publish_status` | Operator. `request_id` and `wait_ms` from 0 to 15,000. | `pull_publication` with the current phase |
| `pull_publish_cancel` | Operator. `request_id`. Ask for the status to learn how it ended. | `pull_publication` |
| `pull_propose` | Worktree ID, title and description. A managed agent can call it for its own worktree. Replaces the branch's previous proposal. | `pull_proposed` |
| `pull_links` | Operator. Worktree ID and optional web addresses to `add` and `remove`. | `pull_links` with the pull requests and issues linked to the branch |
| `thread_create` | Operator. Workspace, UUIDv7 `request_id`, absolute `cwd` in base64 and optional `title` (one line, up to 1024 bytes), `role` and `mode`. The request ID is also the thread UID. Repeating it returns the same thread. | `thread` |
| `thread_get`, `thread_rename` | Operator. Thread UID, and the new `title`. | `thread` with its title, folder, phase, last event number and size |
| `thread_list` | Operator. Optional `workspace`, and `before` with the `next` of the previous page. | `threads`, newest first, and the storage used by all of them |
| `thread_read` | Operator. Thread UID, `after` and `wait_ms` from 0 to 15,000. | `thread_events` with the events after that number, or none at the end of a quiet wait |
| `thread_delete` | Operator. Thread UID. | `thread_deleted` |
| `attachment_begin` | Operator. File `uid`, future message UUIDv7 `message_uid`, byte `size` and 32 SHA-256 bytes. Reserve up to 512 KiB per file, 704 KiB per message and 64 MiB per user. | `attachment_offset` with the file UID and confirmed byte count. Repeat after interruption with identical metadata. Unused uploads expire after 24 hours of inactivity. |
| `attachment_append` | Operator. File `uid`, confirmed `offset` and standard base64 `data` for exactly 32 KiB or the remaining tail. | `attachment_offset` after commit. A final checksum mismatch discards the upload. |
| `thread_send_attached` | Operator. Same fields as `thread_send` plus 1–16 distinct ordered `attachments` UIDs uploaded for that request. | `thread_message` acknowledges acceptance or queuing. Follow thread events for capability or encoding failures before dispatch. Never retry as plain text. |
| `thread_send` | Operator. Thread UID, UUIDv7 `request_id`, `text` up to 60 KiB as JSON and `vendor`, which the first message needs. | `thread_message` with its state, version and how many go before it |
| `thread_queue` | Operator. Thread UID, `after` with the `next` of the previous page, and `seen` with `wait_ms` to wait for another version. | `thread_queue` with the waiting messages in order |
| `thread_message_edit`, `thread_message_remove` | Operator. Thread and message UID. To edit, also the `version` of the message and the new `text`. | `thread_message` |
| `thread_queue_clear`, `thread_queue_resume` | Operator. Thread UID and the `version` of the queue. | `thread_queue` |
| `thread_interrupt` | Operator. Thread UID and the UID of the `turn`. | `thread_message` |
| `thread_steer` | Operator. Thread UID, the UID of the `turn`, UUIDv7 `request_id` and `text` up to 60 KiB as JSON. | `thread_message` |
| `thread_checkpoints` | `thread`. | `thread_checkpoints` with the last 100 checkpoints, oldest first: `edge` `start` or `end`, `state` `saved`, `failed`, `skipped` (the repository is over its limit) or `none` (not in Git), and the reference under `refs/poimen/checkpoints/` |
| `thread_restore` | Operator. `thread`, `source` (turn UUID for `start` or `end`, backup UUID for `undo`), `edge`, optional UTF-8 repository-relative file `path`. Omit `confirm` to preview. | Review `write`, `remove`, `staged`, `skipped` and `warning`. Repeat with the returned `confirm` token to apply. A changed tree or index invalidates the preview. On success `backup` identifies the pre-write state. Check `thread_checkpoints.backups` (newest 100 first) after an interrupted request. |
| `thread_diff` | Operator. `thread` and `turn`. | `thread_diff` with `stat` and `patch` (40 KiB at most, `cut` when longer) between the two checkpoints of the turn. It says what changed during the turn, not who changed it. `checkpoint_missing` without both |
| `thread_continue` | Operator. `thread` and optional `text` (a default message otherwise). | `thread` with `limit` in state `scheduled`. Only for a usage limit whose end the provider gave as a time that has not come (`reset_unknown` otherwise); the same `text` again is the same, another is `conflict`. At that time the daemon sends `text` once, also after a restart. `thread_send`, `thread_interrupt` and `thread_close` cancel it |
| `thread_fork` | Operator. `thread`, `request_id` for the new one, optional `turn` (the last turn it copies; it must be over), `title` and `worktree` (a new Git worktree from `HEAD`). | `thread` with `forked_from`. The source does not change. Repeating `request_id` returns the same fork; with another source it is `conflict` |
| `thread_handoff` | Operator. `thread`, target ACP profile `vendor`. Omit `submit` for a preview. | `thread_handoff` with the suggested context, native permission mode, warning and confirmation token. Submit `{request_id, confirm, text}` for a `thread_message` starting a fresh session with exactly that text. Requires an idle thread, a closed agent and an empty queue. A stale preview returns `conflict`. |
| `thread_context` | Local operator only. `thread` and `command` with action `preview`, `approve`, `status`, `fetch` or `revoke`. | `thread_context` with the pinned scope, manifest, grant state, bytes served and optional result notice. See [remote context](../context.md). |
| `thread_usage` | `thread`. | `thread_usage` with each turn as the provider reported it (the last 100, `omitted` counts the rest) and `totals` by vendor, account and model. A field that is absent is unknown, never zero. |
| `thread_requests` | Operator. Optional `thread`, `resolved` to include the ones that are over, `after` with a `place`, and `wait_ms` from 0 to 15,000. | `thread_requests` with what the agents ask, oldest first, or none at the end of a quiet wait |
| `thread_answer` | Operator. Thread and `request` UID, UUIDv7 `request_id`, and `answer`: `{"kind":"option","id":…}`, `{"kind":"form","content":{…}}` or `{"kind":"reject"}`. | `thread_request` with the decision |
| `thread_access` | Operator. Thread UID and, before the first message, optional `vendor`. | `thread_access` with the mode that applies, who limits it and the ones that can be chosen |
| `thread_set_mode` | Operator. Thread UID and `mode`: `deny`, `ask`, `edit` or `full`. | `thread_access` |
| `attention_read` | Operator. Workspace and the UID of an `Attention` resource. List and follow them with `list_resources` and `watch`, kind `Attention`: `spec.target` is the thread, `spec.reason` is `permission`, `question`, `done` or `failed`, and `spec.request` names a pending request. They carry no conversation text. A request's notice goes when it is answered or cancelled, and an ending's when the next turn starts or the thread is deleted. | `resource` with `status.phase` `read`, for every client |
| `thread_close` | Operator. Thread UID. Answers once the stop begins. | `thread`. The process is gone when `agent` is false |

## External clients

The local operator negotiates `client_manage` over v2. An older daemon lacks this capability. There is no v1 fallback. Only a user-configured `mesh.client_bind` starts the separate listener. Remove that setting and restart to disable it. The additional SQLite tables can remain in place on rollback.

Each external connection uses a separate iroh identity and one bidirectional stream. Send one UTF-8 JSON request of at most 4096 bytes and finish the sending half. The authenticated endpoint comes from QUIC. The application cannot supply a different identity.

- `poimen/client-pair/v1` accepts only `pair` with a single-use code of 64 lowercase hex characters. The verifier hashes the ASCII string without the trailing newline. The host checks both endpoint fingerprints and consumes the invitation atomically.
- `poimen/client/v1` accepts only `watch` with a workspace. Each authorization checks the explicit `observe` right. This initial stream reports grant status only. It accepts no commands.

The `method` field selects the request. Each reply starts with a four-byte big-endian length and carries JSON with `status` equal to `denied`, `limited` or `granted`. A successful reply includes `grant`. A watch repeats the check every three seconds without extending the five-minute lease. A changed grant ends the stream. Revocation interrupts connections directly and discards pending authorization replies.

## Conversations

A `Thread` is a conversation in a workspace and a `Turn` is one message with everything it causes. Both are resources, so `list_resources` and `watch` show their UID, phase and changes. A `Turn` has its thread in `spec.target`. A thread's UID belongs to Poimen and is never the provider's session ID. Titles, folders and text appear only in the `thread_*` replies.

Phases are `idle`, `working` and `cancel_pending` for a thread, and `working`, `cancel_pending`, `done`, `failed` and `cancelled` for a turn. A thread has at most one turn in progress. An idle thread has in `reason` how its last turn ended.

**Reading.** Each thread numbers its events from 1 without gaps. Send in `after` the number of the last event you saved, starting with 0. The number stays valid after a disconnection or a daemon restart, also in the middle of a message. A long message comes as several `item_text` events: join them in order. While the last number received is lower than `last`, read again. An `item` name is unique in its turn. `cursor_expired` means that `after` is ahead of the thread, which can happen after restoring a backup: read again from 0.

**Order.** The daemon stores each frame of an agent with its number in one transaction. A repeated frame changes nothing, and a frame that arrives before its predecessor is refused until that one comes. A tool result keeps up to 64 KiB, its beginning and its end, with an `item_omitted` event between them.

**Space.** All the threads share a quota, 256 MiB unless [`threads.quota_mib`](../../configuration/schema.md) says otherwise. `nearly_full` is true from 80 %. When it is full no turn starts, the current one can finish, and nothing is deleted on its own.

**Deletion.** `thread_delete` removes the title, the folder and the text from the database and from its write-ahead log. Only the UIDs stay. It answers `conflict` while a turn or an agent process is active: use `thread_close` first. `busy` means that the thread is gone but another reader delayed the cleanup of the log: repeat the request. Otherwise the daemon completes it when it starts. Backups and the provider's own records are not touched. The text is not in the event log either, so a store rebuilt only from that log has no conversations.

**Access.** Only the operator can use these methods, even when the workspace no longer exists. A managed panel and a remote peer do not see conversations, nor in `list_resources` or `watch`.

**Sending.** The `request_id` of a message is also the UID of its turn. Repeat the request after a lost reply: it returns what became of the message and never sends it twice, even if it was edited or removed. The same ID with another text is a `conflict`. The first message names the vendor, which has to be in the user's own configuration with `acp_mode`, and only an explicit `thread_handoff` can change it. The [provider contract](../../providers/contract.md) says how its agent runs.

**Permission modes.** `deny` only reads and plans, `ask` asks before each action, `edit` edits files and asks before the rest, and `full` does everything. The agent applies its mode to its own tools, together with its own settings, so a mode does not isolate the file system. The mode that applies is the lowest of three: `threads.permission_ceiling` of the user, the ceiling of the thread's `role` and the chosen `mode`, or the `acp_mode` of the vendor when nobody chose one. A role with `read_only_default` has the ceiling `deny`. The project in the folder of the thread can lower the ceiling of a role and never raise it. The role is fixed when the thread is created and gives it nothing but its ceiling. `acp_modes` in the vendor says what the agent calls each mode. If it lacks the one that applies, nothing is sent and the answer is `mode_unavailable`: Poimen does not choose another one or approve on behalf of the user. `mode_unclassified` means that there is a ceiling and `acp_mode` is not in `acp_modes`. A change applies from the next turn on, also to the messages that already wait, and `applies` says so. The turn in progress keeps the mode in `current`: interrupt it to stop what it does. A queue that cannot go on because of its mode is paused, with the code in the `reason` of the thread.

**Queue.** While a turn is in progress a message waits, up to 50 per thread. The daemon gives the order, and every client reads the same one. A waiting message starts when the turn before it ends well. The queue is paused when a turn is interrupted or fails, when there is no space left and when the daemon restarts. `thread_queue_resume` lets it go on. A message sent while it is paused and no turn is in progress starts at once, and the older ones keep waiting. An edit needs the version of the message, and clearing or resuming needs the version of the queue: `conflict` means that someone changed it after you read it. The other orders name what they change, so repeating them is harmless.

**Correcting.** `thread_steer` gives the agent more text while it works on a turn. It is for agents that announce it: `steering` in the thread says so once the agent is ready, and otherwise the answer is `steering_unsupported`. It is `not_ready` while the agent starts, and a `conflict` when that turn is not the one in progress. A correction is never queued. It appears in the turn as the item `steer:` followed by the `request_id`, saved before it is sent. The item ends as `done` when the agent takes the text and as `failed` when it refuses, or when the turn ends without an answer. Repeating the request returns its state: `delivering`, `delivered`, `failed` or `cancelled`.

**Requests.** An agent can ask for permission before it uses a tool, and waits. `thread_requests` gives the command or the changes in `detail` and the options of the agent with their own names. A long `detail` keeps its beginning and its end, and `omitted` says how many bytes are missing. `kind` says what the agent means with an option: `allow_always` can outlive the conversation, because the agent decides where it remembers it. `thread_answer` takes the `id` of one option, or `reject`, which is always possible. The daemon saves the first answer and then sends it. Any other one gets `conflict`, with the first `decision` in the error. Repeating the same `request_id` with the same answer returns the decision and sends nothing. A decision keeps the option, who decided and when, and is deleted with its thread. An agent can also ask a question. Its `ask` has a `schema`, the form as the agent sent it, and the answer is a `form` with a value for each field in `content`. The daemon refuses with `invalid_answer` an unknown field, a missing required one and any value outside the list, the type or the limits of its field. It leaves `pattern` and `format` to the agent. The decision does not keep what the user wrote. Poimen never answers for the user and adds no time limit. A request becomes `cancelled`, and nobody can approve it, when the turn is interrupted or ends and when the agent withdraws it or its process is gone. It survives a restart of the daemon, which goes on with the same agent. An answer that was saved but not sent leaves then, and one that the agent already had is not repeated. An answer that was sent is confirmed when the tool of the request ends or the agent ends the turn. If the agent is lost before that, the state of the request is `unconfirmed`: the decision stays, the turn fails and nothing is sent again, so look at what the agent did. In the events it is an item of kind `request`, open while it waits: `done` if it was allowed, `failed` if it was rejected and `cancelled` otherwise. An agent cannot use these methods. This is a check of who calls and not a sandbox: another program of the same user can answer.

**Stopping.** `thread_interrupt` asks the agent to stop. The turn stays in `cancel_pending` until the agent answers. It can still end as `done` or `failed`. A message that had not left yet is not sent, and its turn ends as `cancelled` at once. An idle agent stays open for the next message. `thread_close` stops its process, also when it ignores an interruption. The next process does not remember the conversation, although its text stays here. If the daemon restarts, the agent and its turn go on, and a message that had not left yet is sent once. The turn fails when the process of the agent or its holder is gone, or when another version of the daemon cannot go on with it.

## Git reads

Paths are base64 because Git accepts names that are not UTF-8. A worktree ID belongs to the principal and workspace that opened it, and stops working if its directory is replaced. IDs live in memory: on `not_found`, for example after a daemon restart, call `git_open` again. The daemon refuses absolute paths, `..` and anything under `.git`. It opens untracked files without following symbolic links and does not return ignored files.

Pages come from one snapshot, kept on its connection for up to 30 seconds. A status lists at most 4096 changes. `truncated` marks a list or a diff that was cut. At most four Git processes run at a time. Each one is killed, along with its helpers, when the deadline passes or the client disconnects. A plain panel receives `forbidden`, and remote peers cannot call these methods.

## Git writes

Only the operator can write. The daemon runs one change at a time per worktree. If HEAD or the index is not at the `version` sent, it answers `conflict` and changes nothing: read the status again before deciding. Another program can still run Git between that check and the change. Git's own `index.lock` keeps the index whole in that case.

A commit runs apart from the request because a hook can take longer than a request may last. It ends as `committed`, `failed`, `cancelled` or `unknown`, and is stopped after 10 minutes. `unknown` means that it was interrupted, for example by a daemon restart, and may exist: read HEAD before trying again. Repeating a `request_id` with the same worktree, version and message returns the same commit. With other arguments it fails with `idempotency_conflict`. The daemon keeps the last 1024 requests in `state.db` without their messages. `output` holds the last 8 KiB from Git and its hooks and is lost on restart.

Hooks and signing run in the daemon's environment. `env` can replace only `PATH`, `GPG_TTY`, `SSH_AUTH_SOCK` and the author and committer names and emails. Any other name is rejected.

## Pull requests

The daemon asks GitHub through the user's `gh` and never reads or stores a token. `env` can set only `PATH`, `SSH_AUTH_SOCK`, `GH_CONFIG_DIR` and `DBUS_SESSION_BUS_ADDRESS`. Token variables that the daemon inherited are dropped. The remote's address is reduced to its host and repository, so credentials written in it are never shown. A draft lists the 30 newest commits and counts all of them, compared with the base as last fetched.

A title is one line of up to 256 characters and a description takes up to 16 KiB. Proposals and links belong to the branch of a repository, are stored in `state.db` and survive the worktree. The daemon keeps the last 1024 proposals and up to 32 links per branch.

`pull_publish` prepares the draft again and answers `conflict` if its `version` is no longer the same. Then it pushes that exact commit to the branch, never by force and without tags or submodules, and looks for an open pull request before creating one. An existing one keeps its title and description. One publication runs at a time per branch (`already_running`). It ends as `published`, `failed`, `cancelled` or `unknown`. A cancelled or failed one may have pushed the branch. `unknown` means that the answer was lost, for example by a daemon restart: prepare a new draft, whose `existing` tells whether the pull request is there. `request_id` works as in a commit. The push stops after 10 minutes. Git and SSH cannot ask for a password.

Errors say what is missing: `gh_missing`, `gh_signed_out`, `gh_forbidden`, `gh_failed`, `no_branch`, `no_remote`, `unsupported_remote`, `branch_is_base`, `base_unknown`, `nothing_to_publish`, `invalid_text` and `invalid_link`.

Questions and answers have a limit of 8192 UTF-8 bytes each. The private payload and the public `Consultation` status share a single SQLite transaction. Workspace List and Watch expose a reference and the phase (`waiting`, `satisfied` or `cancelled`). The bound agent retrieves the private text separately. An unanswered question blocks that attempt's result. It consumes one of the node's three consultation rounds. A replay with the same principal, request ID and arguments reuses the original receipt.

See [managed flows](../../formats/flow.md#ejecutar-un-flujo-local). The capability advertises a method, while each call must also pass the authenticated pane or operator check. Unsupported methods never fall back to a classic launch.

Applying a plan stores a queued execution. The trusted controller owns process startup, status observations and evidence validation. The public methods cannot assert process exit or accept an artifact. See the [execution lifecycle](../../manual/ejecucion-durable.md).

## Pull and replay

1. List on a dedicated connection. Keep partial pages private until the final cursor arrives. The daemon keeps one snapshot per connection, for up to 30 seconds from the first page. A different selector replaces that snapshot. Each page contains at most 100 resources and reserves space for its enclosing response.
2. Watch from the final cursor. The reader checks the durable change log, then waits for a writer notification when caught up. A generation counter closes the gap between the read and the wait. Up to 64 watches can be active per daemon. The handler also checks disconnection while waiting. A slow observer holds no writer lock.
3. Save the updated projection and its cursor together. A frame's `change.op` is `added`, `modified`, `deleted`, `bookmark` or `heartbeat`. A bookmark can advance past filtered events. A heartbeat or empty slice requires no change to the view. Repeat with the returned cursor and a fresh wait ID. A reconnect can replay the last frame. Consumers must tolerate duplicates.
4. On `cursor_expired`, discard the partial view and relist. On `forbidden` discard the unauthorized projection. `cancel_watch` only stops observation. It never requests work cancellation.

## Deadlines and retries

Local processes use the host's `CLOCK_MONOTONIC` in milliseconds. Use a single absolute `Instant` in the SDK for the operation, including connection, authentication and continuations. Individual exchanges are capped at 60 seconds. Never forward a local clock value between machines. Use a separate budget for the next independent watch.

A request whose deadline expired is rejected. The writer checks again after obtaining SQLite's write transaction and immediately before commit. Expiration before that check rolls back both effects and receipts. A connection can still fail after commit. Reconnect and use the exact same actor, `request_id` and payload to recover the receipt. Reusing the key with other arguments yields `idempotency_conflict`. On `conflict`, reread the resource before making a new decision. An expired deadline, malformed frame or partial write must never cause an automatic mutation replay.

## Regeneration and rollback

```sh
POIMEN_UPDATE_SCHEMA=1 cargo test --locked -p poimen-protocol --features schema --test schema
scripts/check/compat
cargo test --locked -p poimen-cli --test control_v2
```

Schemars is an optional dependency used during generation. The compatibility job checks all committed examples without rewriting them. For rollback, stop new producers, close observation connections and reconcile outstanding work. Keep a consistent copy of the complete SQLite store. Restore the earlier client and daemon together. Session v1 continues to work. An older daemon cannot serve the v2 control methods. The holder format and database version are unchanged.
