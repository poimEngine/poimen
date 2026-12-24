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

## The host (the daemon)

`crates/daemon/src/ssh_host.rs` serves one conversation per stream and decides everything; the transport only carries bytes. It uses the daemon's door (`terminals.sock`): the hello `{token, peer, kind}` has `kind: "ssh"` (absent means a terminal), and a wrong secret gets silence for either kind. After the hello the stream is the `open` frame, the answer, and then `Chunk`s: `data` (bytes of the SSH connection in base64, at most 32 KiB) and, from the host only, `stop { reason }` with `ended`, `revoked` (stop code 21) or `host_stopping` (22). The network helper turns chunks into the raw bytes of the iroh stream and a `stop` into that code; the peer never sees chunks.

- The port of the `sshd` is `[mesh] ssh_port` in the user's `config.toml` (user file only; a project file cannot set it). The host connects to `127.0.0.1` on that port and nowhere else. Without it, or when nothing answers within 3 seconds, the answer is `unavailable`.
- The grant is read when the tunnel opens and again whenever `peer_epoch` moves, so taking it back cuts the tunnel within a fraction of a second even when it is quiet (`stop revoked`). A change that leaves the grant alone does not cut it.
- A peer with no grant gets `no_access` whatever listens on the port. A peer holds at most 2 tunnels (`too_many`); the place is given back when the tunnel ends, however it ends.
- When the `sshd` closes the connection, or the peer goes away, the tunnel ends (`stop ended`).

## Not done yet

The stream over iroh in `poimen-net` (the helper still refuses `poimen/ssh/v1`), the client command and tests on real machines.
