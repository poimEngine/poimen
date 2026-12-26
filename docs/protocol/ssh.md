# SSH between machines

Defined in `crates/protocol/src/ssh.rs`. The contract is only the opening messages and the decision, no socket and no grant lookup; the grant, the host, the stream over iroh and the `poimen mesh ssh` command (the client) serve it.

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

## The stream over iroh (the helper)

`poimen-net` offers `poimen/ssh/v1` on its iroh endpoint whenever it has the daemon's door, and only to listed machines: a stranger or a guest let in to join a network is closed with code 7 before any stream, exactly as for terminals. A connection holds at most 4 SSH streams (the daemon holds the real cap, 2 per peer). `crates/netd/src/ssh_bridge.rs` carries each one: the peer's `open` goes to the door as it came, the host's answer goes back, and from `opened` on the peer's bytes become `data` chunks and the host's `data` chunks become raw bytes. A `stop` ends the stream with its code (`revoked` 21, `host_stopping` 22); `ended`, or the sshd closing, finishes it cleanly. A first message that is not a valid `open` is answered `malformed` without reaching the daemon, and the peer has 10 seconds to send it. Revoking the machine closes its SSH connections like its terminals.

## The client

`poimen mesh ssh PEER [USER] [ssh arguments...]` runs the system's `ssh` with two options added: `ProxyCommand` (`poimen mesh ssh-proxy PEER`, with the runtime directory) and `HostKeyAlias=poimen-<first 12 of the id>`, and the destination `[USER@]poimen-<12>`, so the machine's host key is remembered by its id and never by an address. `ssh` keeps its own keys, agent and `known_hosts`; the tunnel only replaces the TCP connection. The proxy asks the daemon for the one-use ticket the terminals use (never from an agent pane), shows it to the helper's client door with `kind: ssh`, sends `open`, reads the answer (a refusal is printed in words and `ssh` stops) and then moves stdin and stdout. The helper dials `poimen/ssh/v1` on a connection of its own to that machine, separate from its terminal connection, and joins the stream byte for byte. `mesh ssh PEER on|off` is still the grant. `poimen` leaves with the exit code of `ssh` (so the code of the remote command, or 255 when the connection failed), printing nothing of its own after it; a signal that kills `ssh` is reported as an error.

## Tried on two machines

On two pods of a cluster (different nodes, a real `openssh-server` listening only on `127.0.0.1:22` of the host, key login, no relay), from `main` at `d510131`:

- `poimen mesh ssh HOST tester hostname` reached the host's `sshd`, which saw the connection come from its own loopback; the host key was kept in `known_hosts` under the alias, not an address.
- Without the grant the proxy printed `that machine has not allowed this one to use SSH` and `ssh` stopped.
- 64 MiB sent and received through the tunnel arrived with the same SHA-256 both ways (the download took about 10 s; an informal figure, not a benchmark).
- Taking the grant back (`mesh ssh PEER off`) with a quiet session open ended it 235 ms later, measured from the command to `ssh` being gone; a new login was refused again.

## Through a relay

On a cluster with two real relays with TLS (`relay_ca`) and a `NetworkPolicy` that left the two machines no path but the relay (`mesh fleet` showed `relay`), `mesh ssh` worked, 16 MiB came back with the same SHA-256 in both directions (about 0.7 s each, `ssh` start included), and taking the grant back ended a quiet open session 90 ms later. With the first relay stopped, `mesh ssh` still worked through the second.

## Not done yet

Symmetric NAT (the relay path was tried without a direct path, but not behind distinct NATs) and throughput measurements on a real network. The host's stop code cannot reach the person: after `opened` the stream is the raw SSH connection, so nothing can be added to it without corrupting it, and `ssh` just reports `closed by remote host`.

An interactive session was checked on one machine with two private daemons and an `sshd` in a container (loopback only): window size 30x100 and, after a resize, 40x132; `TERM` and a tty on the host; Ctrl-C ends a running command and leaves the shell; `cat` echoes; and taking the grant back ends the open session with `closed by remote host`.
