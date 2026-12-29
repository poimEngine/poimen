# Network membership

Rules in `crates/net/src/membership.rs` (#241, A25 and A26 of the v1 guide). This document covers the rules and how the daemon applies them.

## Authority

The machine that creates a network is its authority, and its key is the network's identity. It alone signs the **membership list**: `version`, `network_id`, `epoch`, `authority`, sorted unique `members` and sorted unique `revoked` ids (64 lowercase hexadecimal characters each). The list travels as the exact signed text plus an Ed25519 signature over `poimen/membership/v1\0` and that text. Unknown fields, unsorted or duplicate ids, a member that is also revoked, an authority that is not a member, or an `epoch` of 0 make a list malformed.

## Joining

`Authority::invite` makes a one-use token valid for 15 minutes. The authority stores only its SHA-256, so a copy of its state cannot be used to join. `Authority::join` checks the token, the expiry and the new member's id, then removes the token, adds the member, raises the epoch and signs, all under one lock: two joins with one token cannot both succeed (tested with 100 races). A request that is invalid or names an existing member does not burn the token. A revoked id can never be invited again.

The invitation also carries the network id and the authority's id. The joining machine pins that authority and should compare its fingerprint by another channel (A26). `Registry::join` then accepts the first list only if the authority and the network match.

## What a peer accepts

`Registry::accept` takes a list from anyone: only the signature decides. A peer refuses:

- a list not signed by the pinned authority, or altered after signing (`BadSignature`);
- another network or another authority (`WrongNetwork`, `WrongAuthority`);
- an older epoch (`Rollback`) and a different list at the epoch it already holds (`Conflict`); the same list again is a no-op;
- a list that brings back a revoked id (`Unrevoked`), whatever its epoch;
- anything malformed.

Epochs may skip ahead. Because a revoked id stays in every later list and a peer never goes back, a machine that was removed is refused by every peer that has seen the list, including when the authority is offline: a peer can pass the newest list it holds to any other peer.

## Revoking

`Authority::revoke` removes a machine for good and records it even if it never joined, so it can never be invited. The authority cannot revoke itself. A revoked machine that returns needs a new key and a new invitation.

## If the authority disappears

The network keeps working: every peer keeps the last list, so current members stay members and revoked machines stay out. What stops is changing it: no new members and no new revocations. Two ways forward, chosen by whether the authority's key is still available:

1. **The key survives (planned move or replacement hardware).** The authority is its key. Copy the key file and the authority state (`AuthorityState`, which holds only hashes of open invitations) to the new machine with a private channel, start it as the authority, and retire the old machine. The network id, the epoch and every member stay. Delete the key from the old machine afterwards: two machines holding it can sign conflicting lists, which peers refuse at the same epoch but cannot arbitrate.
2. **The key is lost.** Nobody can sign a valid list, by design: there is no vote and no takeover, so a machine that has seen the network cannot claim it. Create a new network (new key, new network id) and invite the members again. Machines of the old network stop trusting it by being removed from their configuration.

Planned authority change with the old key in hand but a different identity is not supported: the list pins one authority for the life of the network.

## In the daemon

`crates/daemon/src/network.rs` keeps the machine's role (none, authority, member, or joining) and saves it in the daemon's SQLite after every change. A member's saved lists are verified again on load, so an edited or damaged file is refused; the authority's state holds no secret.

Three peer messages carry it (`poimen-protocol::peer`): `join` (a machine asks the authority to add it, with the invitation's token), `joined` (the signed list that includes it) and `membership` (a signed list pushed to a peer). Rules the daemon enforces beyond the list itself:

- A join is accepted only when the key on the connection is the key it asks to add, and only from a machine the invitation was made for; a refused join does not burn the token.
- A `joined` answer counts only from the invitation's authority and only while this machine is joining.
- The authority never takes a list from a peer; a peer that holds an older one is sent the current list. A member that receives a bad list answers with its own newest one.
- A list that removes a machine closes its connection and stops admitting it; a list that adds one admits it. A new list is passed on to the other members, so it reaches machines the authority cannot reach.
- The invitation also admits its machine to connect, and an invitation that expires unused stops admitting it. A removed machine is never invited again.
- Membership admits a machine to connect; what it may read is still decided by its grants.

Catching up and removal notices:

- Every member announces its newest list to the others at start-up (after 3 seconds) and every 60 seconds. A machine that was off therefore learns what changed without waiting for someone to speak to it: it sends its old list to a peer that knows better, and that peer (the authority always) answers with the current one. A member keeps where the authority was last reachable (the invitation's addresses) in its saved state, so it finds the authority again after a restart.
- Announcing is one machine at a time and bounded: a send waits at most one dial timeout (5 seconds), and a member that does not answer is left alone for 30 seconds, doubling up to 10 minutes.
- Before the authority closes a removed machine's connection it sends it the new list, so the machine learns why. A machine that hears it was removed keeps that list (role `removed`), closes every network connection, admits nobody and passes nothing on; it can then create or join another network with a new invitation.

Limit today: a removed machine that was offline when it was removed learns it the next time it announces to a machine that still talks to it; the authority no longer admits it, so in practice it learns from a member that still has a path to it. Handing the authority over has no command yet.

## Presence and signal (#158)

Every member sends the others a `signal` every 15 seconds (a quarter of the announcement period): sessions open, memory total and available, and nothing else: no terminal output, no file names. A machine believes a signal only from a current member and keeps the last one with the time it arrived. Presence is read from the age of that sample: `online` below 75 seconds, `unknown` from 75, `offline` from 300 (A25). A machine keeps its last valid sample and its age after it goes quiet, there is one row per machine however often it goes and comes back, and a machine never heard from is `unknown` with no figures. How a member is reached comes from the link, not from what the member says: `Net::path` reports whether the selected path is direct or through a relay and its round-trip time. `poimen mesh fleet` shows it. The memory is what admission works with: inside a container with a limit it is that limit and what is left of it, not the memory of the machine around it. A total of zero means the sender could not measure it, or has not heard from its daemon for 30 seconds, and it is shown as unknown (`null`, `-`), never as a figure.

## Pairing without an id (open invitations)

`poimen mesh invite <id>` needs the other machine's key beforehand. `poimen mesh pair` does not: `Authority::invite_open` makes a one-use invitation that is not for any key (`member` is empty). Rules:

- A machine holding the line sends `join` as usual. The authority calls `Authority::request`, which checks the token, the expiry, that the key is valid, not revoked and not already a member, and **consumes nothing**. The request waits (at most 16, each for the life of the invitation) and the machine is told `pending` with a six-digit code.
- The code is derived from the token, the authority and the joining key (`pairing_code`). The joining machine computes it itself before asking and prints it; the authority shows the same one in `poimen mesh pending`. Compare the code and the full public machine ID over an independent channel. The six-digit code alone can collide.
- Hosts and `mesh pending` use `FULL_ID@CODE` in the existing local `who` string for approval and denial. The authority checks both values against the same live request under the role lock. Code alone and unambiguous ID prefixes of at least six characters remain valid for older clients. Older helpers reject the combined selector. A request expires with the invitation even if it just arrived.
- `approve` calls `Authority::join`, which spends the invitation and adds the machine, sends it the signed list and tells every other request made with that line that it was used. `deny` removes the request and tells the machine; the invitation stays valid.
- An invitation made for one key still joins directly, without approval, and `request` refuses it.
- While an open invitation is unused the link lets unlisted machines connect (`Net::guests`), only to ask to join: anything else they send gets no answer, as for any machine with no grant. The authority may answer them over the connection they opened. The door closes by itself with the heartbeat when no open invitation is left, and then disconnects the guests that were not admitted meanwhile. Handshakes from unlisted machines still pass through the rate limits of `accept_limit`.
