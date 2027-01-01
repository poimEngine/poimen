# Flow library

An operator can save a flow in the personal library or a project's library. A project file is visible to Git at `.poimen/patterns/<name>.toml`. Personal files live in `$XDG_CONFIG_HOME/poimen/patterns`. Standalone JSON flows retain their original format. A saved source keeps its exact bytes, including comments and positions.

## Work with revisions

Start a local workspace and use its ID in place of `w1`. The CLI uses the same negotiated `flow_library` protocol as the SDK. List, search and open operations start no model or shell.

```sh
poimen library w1 --project "$PWD" save review ./review.toml
poimen library w1 --project "$PWD" list reviewer --limit 8
poimen library w1 --project "$PWD" open "$id" "$revision"
poimen library w1 --project "$PWD" save review ./revised.toml "$id" "$revision"
poimen library w1 --user refresh
```

A new save returns an ID and revision. An update requires the expected head. If another editor or Git has changed the file, open the latest revision, review both copies and save against the new base. Renaming preserves the ID. Duplicating creates a separate ID. Deleting records a tombstone. To restore, pass the current base and the historical revision to restore.

The first list imports existing files. Later pages contain only metadata and stay at the same snapshot even while edits arrive. Continue with `list [QUERY] --cursor SNAPSHOT AFTER_ID` using the two fields in `next`. Use `list --deleted` to include tombstones. After external additions or removals use `refresh`. A `cursor_expired` response means a fresh list is required before replaying changes.

Patterns Studio negotiates `flow_gallery` for ordered, searchable metadata pages. Each response carries the current scope revision and an optional named pattern’s rank. Studio checks that revision when assembling a window or reusing cached pages. It opens the selected source at the revision shown in the gallery. [Gallery measurements and reproduction](performance/gallery-10000.md)

## Durability and collection

SQLite records the head, source digest, parent revision, searchable metadata and pending filesystem operation together. Projection publishes private files atomically. A restart retries pending operations. If the on-disk digest diverges, the daemon reports a projection conflict. Refresh imports the on-disk edit as a revision and retains the earlier bytes. The existing `pattern new`, `pattern duplicate` and `pattern delete` commands use the daemon when a workspace is running. They still work offline. If multiple workspaces are open, name the target with `poimen library WORKSPACE`. An offline or external edit reaches the library through discovery, refresh or a subsequent write that touches the same name.

Use `stats` to inspect logical occupied bytes and reclaimable bytes. Use `collect` to reclaim eligible content. Source digests can be shared across revisions and scopes. A run started by library revision pins the source until its history is purged. Managed output above 4 KiB uses verified content-addressed files under the local state directory for the instance. Smaller and older inline results remain readable. A crash before acknowledgement leaves a bounded reservation that can be retried or reclaimed. Existing per-result size limits still apply.

Set `[flow].retention_days` and `[flow].artifact_quota_bytes` in configuration. A per-library `limits DAYS BYTES` override can only narrow the configured ceilings. A lower quota blocks new allocations while retained revisions, active results and shared references stay readable.

## Review and run a saved flow

In the TUI, use `:pattern run NAME`, pick a backlog task or type a goal, then press Ctrl-S. The review shows the active workspace directory, the saved revision, and the provider, model, permission ceiling and skills for each node. Escape cancels the launch. Enter starts the reviewed graph. Keyboard and mouse launches from the pattern list open the same form. The current project's patterns take precedence over user patterns and bundled templates.

The CLI exposes the same review for a named flow. Here `--revision` identifies the task input and `--source-revision` identifies an immutable library revision.

```sh
poimen pattern start @review --workspace w1 --revision input42 --task 7 --preview --
poimen pattern start @review --workspace w1 --revision input42 --task 7 \
  --source-revision "$FLOW_REVISION" --request-id "$REQUEST_ID" --review "$REVIEW" --
```

Use the `revision`, `request_id` and `review` values from the preview in the second command. If a binding changes after review, request a fresh preview. To review a custom goal, omit `--task` and supply the same goal after `--` in both commands. The shorter `poimen pattern run NAME --preview --workspace w1 -- GOAL` also accepts `--cwd DIR` to select a project.

## Paired libraries

First delivery requires a reachable replica with the revision. Each daemon keeps its own SQLite database. Once a pull completes, ordinary library search and open work offline.

Bind the same project ID to its local checkout on each device. Use `user` for a personal library. Grant each direction on the serving device, using the paired device's full mesh ID.

```sh
poimen mesh library bind project/team "$PWD"
# On A, allow B to fetch revisions.
poimen mesh library grant "$B" project/team read
# On B, discover and pull from A.
poimen mesh library discover "$A"
poimen mesh library pull "$A" project/team
poimen library w1 --project "$PWD" list review
```

`read` covers discovery, revision metadata and source. `write` permits offers and content uploads. `execute` permits a pinned node to use a separately approved task-context grant. `remote-account` additionally requires the destination account's authorization for that peer. A grant command replaces all four rights for that peer and scope. Use `off` to revoke them. The destination rechecks rights on each request. `mesh library status PEER SCOPE` reports the last attempted operation, including access denial and transport unavailability. Revocation stops future access. Previously delivered bytes remain available locally.

A pull or push starts with a fresh, paged list of heads, including deletion summaries. Each side requests missing parents and resumes partial source uploads from the durable receipt offset. Each page carries up to 32 entries and each chunk carries up to 32 KiB. The journal admits up to 8,192 revisions and pending offers combined and 64 MiB of source and reserved bytes, subject to the local library quota. The journal retains shared ancestry across local history collection. Repeated syncs transfer zero unchanged source bytes. Only the flow source itself, including its comments, and revision metadata are replicated. Project bindings, account records and task contexts stay outside the library transfer.

Use `mesh library list SCOPE` to inspect divergent heads. `mesh library diff SCOPE LEFT RIGHT` prints the source and metadata differences. `mesh library review SCOPE LEFT RIGHT` opens the keyboard review screen. Select a side with **1** or **2**, then confirm with **Enter**. To combine changes, use `mesh library resolve SCOPE LEFT RIGHT FILE.toml` or supply a JSON file. A file merge takes the name and tags from the left head. Pass a merged TOML or JSON path after the two IDs in `review` and press **m** to inspect the merged file before confirming it. To recover an older side later, use `mesh library restore SCOPE CURRENT_HEAD HISTORICAL_REVISION`. Selecting `left` or `right` also keeps that side's deletion state. A resolution records both parents. Push the reviewed revision to each writable peer.

The explicit dispatch command is `poimen thread context approve-library THREAD ATTEMPT CONFIRM SCOPE REVISION NODE`. It uses the existing context preview and the destination's role policy, account binding, quota and governor. After an interrupted launch use `thread context status THREAD ATTEMPT` to reconcile the same attempt. Revoke the task context with `thread context revoke THREAD ATTEMPT`.

### Delegate a queued flow node

Start a saved, immutable revision through the library. In the run status, find the target node's `attempt_uid` while its ticket is dormant or ready. Create a task-context preview from an operator chat in the same workspace and project. Review the selected files, messages, destination, role, provider and expiry. Attach that one-use authorization with the optional final ticket argument.

```text
poimen thread context approve-library THREAD CONTEXT_ATTEMPT CONFIRM SCOPE REVISION NODE FLOW_TICKET
poimen pattern status RUN --workspace WORKSPACE
poimen pattern stop RUN --workspace WORKSPACE
```

The daemon waits for the node's graph dependencies. It polls the authorized peer's current provider, slots and memory margin. A full or unreachable peer leaves the same ticket waiting. Its destination rechecks the paired device, library scope, role, account authority, model, staged task data and memory governor before starting a holder. The status exposes the peer, context attempt, assignment and phase. Local sessions for other nodes can proceed during network I/O. A committed or uncertain remote assignment retains ownership after a disconnect. Stop or context revocation fences further launches and reconciles with the peer when reachable.

A relationship node returns an explicit `poimen-flow-result.json` in its private attempt directory. It contains a `deliveries` array and a nonempty `complete` summary. The destination supplies the allowed output routes in its task brief. Each delivery names the approved topic, format and value. The origin accepts the authenticated receipt once and validates all deliveries in one transaction. A missing or malformed result stalls the run for review. The private terminal transcript stays outside these workflow deliveries.


Place `--when-busy POLICY` after the flow ticket to prefer the local machine. This requires a reviewed local binding. For nodes marked `awaiting_remote_approval`, omit the flag and approve the specific remote destination. Poimen samples host memory and applies the named autonomy policy's high/recovery thresholds, current slots, provider availability, allowed peers, transfer and concurrency limits. With inadequate capacity on both devices the same ticket waits. Once an attempt acquires an owner, reconnecting does not create another copy.

A user who only has a provider account on a second device can add `remote_nodes = ["checks"]` to the corresponding workspace in their private `canvas-bindings.toml`. Set the node's explicit vendor, model and binding requirements in the saved v3 flow. The origin review shows the node as `awaiting_remote_approval`. Confirm the library revision, preview a specific task context, then attach the approved context to the waiting ticket. The receiver checks its account's billing, provider model catalog, skills, permission ceiling and CLI configuration before materializing that context. The receiver supports Claude API-key and Codex subscription/API-key profiles for this terminal delivery. A read-only worker can emit a final line containing `POIMEN_FLOW_RESULT` followed by a space and its compact result object.
