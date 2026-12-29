# Delegated context v1

The origin remains the only writer of the source conversation. Local operators use
`poimen_sdk::ControlClient::call_until(Operation::ThreadContext { thread, command }, deadline)`.
The advertised capability is `thread_context`. The generated JSON schemas describe
the selection and replies. See the [operator example](../manual/hilos.md#delegar-una-revisión-del-chat).

1. Preview resolves explicit text references, selected worktree files and verified
   attachment blocks. It freezes the bytes under a new assignment and attempt.
   The thread sequence, repository base and SHA-256 of the serialized v1 manifest
   identify the snapshot. The confirmation hashes the exact serialized scope.
   Possession of this hash grants no read access.
2. Approve consumes a live preview once. The origin offers and claims the normal
   assignment, recording the manifest digest in the assignment input revision.
   A distinct `context_launch` variant on the authenticated delegation v1 stream
   carries the scope without input bytes. Legacy deserializers reject it as
   malformed. The origin reports `context_incompatible` and never retries as plain
   `prepare_launch`. There is no provider fallback or automatic placement retry.
3. After quota and exact vendor profile checks, the destination requests
   `context_read` with no path on a reverse authenticated stream. The origin
   compares the transport identity, full scope, live claim and expiry. The worker
   checks the manifest and reserved space before pulling missing 32 KiB artifact
   blocks. Only a verified complete digest can be reused. A deferred input also
   needs an explicit origin `fetch` decision and successful `context_check` for
   that path, even on a cache hit. Unknown paths fail closed.
4. The worker verifies and seals the selected files with ArtifactStager and gives
   the adapter a path to the inputs. Missing blocks fail preparation with the
   missing reference. Interrupted block reads retry at the confirmed offset.
   The normal prepared reply, durable fenced commit and start permit still apply.
   The worker checks the live grant again before launching.
5. `context_revoke` withdraws a lease. The daemon retains a tombstone through its
   original expiry. Periodic retention checks detect missed revocations. A
   retention check alone never authorizes staging. Marked entries survive a crash
   until staged paths are removed, then the last reference releases the blob.
6. A background poll and operator status both reuse the durable result receipt.
   An unacknowledged receipt stays eligible for another acknowledgement. A
   receipt without a notice stays eligible for projection. The notice and
   projection marker commit together. The note names the source turn and
   sequence even if another turn has begun. A missing, unauthorized or revoked
   source receives no notice. Raw evidence never appears in context replies,
   resource events or the chat. The audit ring records identifiers, timestamps
   and decisions only.

Lease checks and result polling run independently of local expiry. Each has
two workers. A worker takes one due attempt at a time, ordered by deadline
and attempt, with a single in-flight lookup per peer in each pool. A failed
lookup delays that peer for 3 to 48 seconds. Restart drops outstanding socket
reservations while retaining retry deadlines.
