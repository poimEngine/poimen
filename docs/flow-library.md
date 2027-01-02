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

## Durability and collection

SQLite records the head, source digest, parent revision, searchable metadata and pending filesystem operation together. Projection publishes private files atomically. A restart retries pending operations. If the on-disk digest diverges, the daemon reports a projection conflict. Refresh imports the on-disk edit as a revision and retains the earlier bytes. The existing `pattern new`, `pattern duplicate` and `pattern delete` commands use the daemon when a workspace is running. They still work offline. If multiple workspaces are open, name the target with `poimen library WORKSPACE`. An offline or external edit reaches the library through discovery, refresh or a subsequent write that touches the same name.

Use `stats` to inspect logical occupied bytes and reclaimable bytes. Use `collect` to reclaim eligible content. Source digests can be shared across revisions and scopes. A run started by library revision pins the source until its history is purged. Managed output above 4 KiB uses verified content-addressed files under the local state directory for the instance. Smaller and older inline results remain readable. A crash before acknowledgement leaves a bounded reservation that can be retried or reclaimed. Existing per-result size limits still apply.

Set `[flow].retention_days` and `[flow].artifact_quota_bytes` in configuration. A per-library `limits DAYS BYTES` override can only narrow the configured ceilings. A lower quota blocks new allocations while retained revisions, active results and shared references stay readable.
