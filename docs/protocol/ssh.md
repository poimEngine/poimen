# SSH between machines

Defined in `crates/protocol/src/ssh.rs`. This is the contract only: the opening messages and the decision, no socket and no grant lookup. Nothing serves it yet; the grant, the host, the stream over iroh and the `poimen mesh ssh` command come in later changes.

## What it is

A tunnel from one machine to the `sshd` of another, as an emergency way in that does not depend on the other machine's address. It travels on its own stream (`ALPN = "poimen/ssh/v1"`) and needs its own grant, apart from the reads and the terminals.

It is a tunnel, not a proxy. The peer never names a host or a port: `open` has no fields, and unknown fields are refused. The host connects only to the `sshd` its owner configured on its own loopback.

## Shape of a stream

1. The peer sends one frame: `open {}`.
2. The host answers one frame: `opened {}` or `refused { reason }`.
3. Only after `opened`, the stream is the raw bytes of the SSH connection both ways, with no framing, until either side ends it.

SSH keeps its own encryption and authentication. The tunnel adds neither: who may log in on the host is still decided by the host's `sshd` (keys, users). The grant only decides whether the peer may reach it.

Frames are the usual length-prefixed JSON (`MAX_FRAME_LEN` 64 KiB).

## Refusals

`no_access` (no grant), `too_many` (a peer holds at most 2 tunnels), `unavailable` (SSH is off on the host or its `sshd` did not answer), `malformed` (the first message is not valid).

## Taking access back

When the grant is taken back while a tunnel is open, the host ends the stream with the application error code `STOP_REVOKED` (21); `STOP_HOST_STOPPING` (22) is for a host that is shutting down or a peer that left the network. Neither is 7, the code the transport uses for a machine that is not a member.

## The grant (the daemon)

Stored apart from the resource and terminal grants (`peer_ssh`: one row per peer, not tied to a workspace). The operator sets it with `poimen mesh ssh PEER on|off`; an agent's pane can never do it. Every change, including taking it back, moves `peer_epoch`. A machine with this grant is admitted to connect like one with another grant; `poimen mesh grants` lists it as `PEER ssh`, and `poimen mesh revoke PEER` (without a workspace) takes it away with the rest and disconnects the machine when nothing is left. The answer to the access requests carries the list as `ssh` (absent when empty).

## Not done yet

The host side, the stream over iroh, the client command and tests on real machines.
