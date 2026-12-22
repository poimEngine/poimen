# Provider adapter contract v1

The adapter reports the capabilities connected to this version of Poimen.
`launch` and `cancel` use the existing holder lifecycle. `instructions` means
the adapter accepts a private file. `structured_output`, `resume`, `usage`
and `mcp` are reserved until each integration implements them. Check all
required capabilities against the adapter actually selected, including
fallbacks, before allocating a PTY.

`Launch` keeps the executable separate from the argument vector. The holder
remains the only owner of the production child and PTY. The simulator accepts
`--instructions PATH`. The Claude adapter appends `--append-system-prompt-file PATH`.
Generic commands retain their existing argv. No changes to local IPC v1 or v2.

## Lifecycle

A controlled peer starts in `Starting`. Each frame is one JSON object. The
discriminator is `event`, with the following fields and transitions.

| Event | Fields | Accepted in | Result |
| --- | --- | --- | --- |
| `ready` | | Starting | Ready |
| `output` | `text` string | Ready | Pass through literal output |
| `completed` | | Ready, Cancelling | Completed |
| `cancelled` | | Cancelling | Cancelled |
| `failed` | `message` string | Any active state | Failed |

Local cancellation moves Starting or Ready to Cancelling once. A completion
already in flight may win that race. A failed exit or EOF without a terminal
event fails the operation. Invalid transitions are rejected without changing
state. Only a dedicated adapter channel can supply these events. A PTY-only
provider has process status and opaque terminal output. Screen text never
signals readiness, completion, permissions or message acknowledgements.

## Offline conformance

Run `cargo test --locked -p poimen-providers`. The workspace runs the same
suite in CI with `tests/fixtures/fake-agent/agent`, using Python 3 and Rust
process pipes. It requires no model, network or credentials.

To test another bridge, set `POIMEN_CONFORMANCE_PEER` to the executable
path and run the same command. It receives two literal arguments, scenario
and sample text. Emit `ready` and one `output` carrying the sample, then
follow the chosen scenario over dedicated stdout and stdin.

* `complete` emits `completed` and exits successfully.
* `cancel` waits for the line `cancel`, emits `cancelled` and exits successfully.
* `fail` emits `failed` with message `scripted failure` and exits with an error.
