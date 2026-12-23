# Protocol between machines

Defined in `crates/protocol/src/peer.rs` (P11, #153). It only describes messages and the decision; it never opens a socket, so the transport (iroh, WireGuard, SSH) can be replaced. The transport seam is the `Transport` trait of `poimen-net`: asynchronous, frame-oriented and implemented by the simulated link and by iroh, with no dependency on either.

## Messages

Frames are JSON, at most 64 KiB (`MAX_PEER_FRAME`). `PeerMessage` has five variants, tagged by `type`: `hello` (an `Offer`), `accepted` (an `Agreement`), `rejected` (a `Rejection`), `request` (a `v2::Request`) and `response` (a `v2::Response`). Unknown fields are refused.

## Negotiation

Each side sends an `Offer { versions, capabilities, max_frame }` and the receiver runs `negotiate`:

- **Version:** the highest in both lists, or `NoCommonVersion` with both lists so the peer can see why.
- **Frame limit:** the smaller of both, never above 64 KiB. Under 1 KiB the peer is refused (`FrameLimitTooSmall`).
- **Operations:** only those that the peer offers, the local offer lists **and** `PEER_CAPABILITIES` allows. What the peer asked for beyond that goes to `Agreement.ignored` and enables nothing. With nothing in common the answer is `NoCommonCapabilities`.
- **Malformed offers** (empty or more than 16 versions, more than 64 operations, names that are not lowercase letters and underscores or are longer than 64 bytes) get `Malformed`.

`PEER_CAPABILITIES` is read-only observation: `list_resources`, `get_resource`, `watch`, `cancel_watch`. Mutations (`apply`, `cancel`, `pattern_*`, `work_*`) and `resolve_pane` are never offered, and the holder protocol is not part of it: a test fails if a holder operation name appears in the list.

## Enforcement

`Agreement::gate` checks every `request` against the agreement before anything runs it; an operation outside it gets `NotAllowed`. Before an agreement exists nothing is allowed. A peer cannot send `accepted`, `rejected` or `response` messages that change anything: the daemon ignores them. An allowed request goes to the function the daemon supplies (`PeerReads`, below); without one it gets a `not_implemented` error.

## Compatibility

New and additive: no protected fixture changes, so the compatibility version does not move. A change to `PEER_VERSIONS` or to the allowed operations needs a new peer version.

## What a peer may observe (P11a, #154)

Being in `[mesh] allowed` only lets a machine connect. What it may see is a per-peer grant stored in the daemon's SQLite (`peer_grants`): one peer, one workspace and, optionally, the resource kinds it may read. `Store::peer_scope` turns a requested selector into the `Scope` of the read, or refuses it:

- No grant for that peer and workspace: `NoGrant`.
- A grant that lists kinds: the request must name one of them. A request with no kind would mean every kind, so it is refused (`Kind`). A peer can narrow its selector, never widen it.
- A grant with no kinds covers the workspace.

The scope carries the principal (the peer id) and `peer_epoch`, a counter that goes up on every grant, narrowing or revocation (also when a revocation removes nothing) and never goes down, including across restarts. A cursor or an open reader made under an older epoch fails at once: a revoked peer gets `Forbidden`, its local view is cleared, and a cursor issued to one peer does not work for another. Narrowing a grant cuts off readers of the removed kind, and content of that kind created later never reaches the narrower scope. `poimen mesh grant|grants|revoke` manage grants (operator only, refused from an agent's pane). Granting also admits the peer to connect on the live link, and a daemon that restarts admits every peer that holds a grant. Revoking a peer's last grant closes its connection and stops admitting it: `Net::revoke` and `Net::allow` queue the change for the bridge, which applies it on its own future so a slow send never delays a revocation.

## Serving reads (P12, #155)

`PeerReads` (`crates/daemon/src/peer_reads.rs`) answers `list_resources`, `get_resource`, `watch` and `cancel_watch` from the daemon's own store, under the scope of the peer's grant. Everything else is refused. Details that matter:

- `watch` is one read with no waiting. A write the peer may not see only moves its cursor (a bookmark carrying no document, name or kind).
- `get_resource` answers `not_found` for a resource that is missing, in another workspace or machine, or of a kind outside the grant, with the same message, so a peer cannot probe for what exists.
- Paged lists keep up to four open readers per peer; a reader made under an older grant epoch is dropped, so a continuation after a narrowing fails.
- An answer that does not fit the agreed frame is replaced by `frame_too_large`, never cut.
- `daemon::serve_until_with_net` starts the network helper `poimen-net` (its own process) and answers, with `PeerReads` over the daemon's store, the reads the helper forwards (`poimen_protocol::netd`: `FromNetd::Serve` / `ToNetd::Served`). The store's mutex is taken for the duration of one read.
