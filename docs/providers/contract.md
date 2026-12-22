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

## Role delivery v1

The optional role key `required_capabilities` is an array of the capability
names above, empty by default. Unknown names fail during configuration.
The project may add requirements. An explicit executable or a fallback
shell uses the generic adapter. The provider selection and preflight are
shared by the CLI and the TUI.

`spawn` and the current agent's `whoami` expose the private `delivery.json`
snapshot as `delivery`. Older agents or queries about other panes may return
null. Consumers should tolerate absent or additional fields. No session
database migration or changes to local request frames are required.

```json
{
  "version": 1,
  "adapter": "simulator",
  "capabilities": ["launch", "cancel", "instructions"],
  "required": ["instructions"],
  "name": "inspector-1",
  "role": "inspector",
  "skills": [
    {"name": "code-review", "source": "built-in", "shadowed": [],
     "reasons": ["role"], "sha256": "<64 lowercase hexadecimal digits>"}
  ]
}
```

The digest covers the exact rendered `SKILL.md` bytes. The manifest is limited
to 1 MiB. Role instructions and the objective are separate data in `TASK.json`.
The appended system guide includes only trusted built-in communication text
and skill references. Environment variables and bundle files do not authorize
operations. See [the user guide](../manual/agentes.md) for the delivery modes.

`cargo test --locked -p poimen-cli --test spawn_role` runs offline with a
recording executable and the built-in simulator. Optionally install Claude
Code and run `python3 -B tests/fixtures/fake-agent/claude_loopback.py target/release/poimen`
after a release build. The fixture uses an isolated home, synthetic key,
disabled tools and a loopback endpoint. It checks the outgoing system guide
and returns HTTP 400 before any model response.
