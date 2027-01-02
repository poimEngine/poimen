# Provider adapter contract v1

The adapter reports the capabilities connected to this version of Poimen.
`launch` and `cancel` use the existing holder lifecycle. `instructions` means
the adapter accepts a private file. `structured_output` means a conversation
without a terminal, as in ACP. `resume`, `usage` and `mcp` are reserved until each integration implements them. Check all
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

## Agent Client Protocol

`poimen_providers::acp` translates ACP version 1 between lines and the items of
a conversation. It owns no process and no file. The daemon runs the agent on
pipes, saves each message and only then confirms or answers it. Clients start
turns with the [`thread_*` methods](../protocol/schema/README.md#conversations).

A vendor with `acp_mode` uses this adapter. It declares `launch`, `cancel` and
`structured_output`, which every agent of version 1 has, and nothing that would
depend on a particular agent. It cannot run in a terminal.

* **Start.** `initialize`, `session/new` and `session/set_mode`, in this order.
  A prompt is possible only after the agent answered with version 1, listed the
  chosen permission mode and confirmed it. A later change of mode is a fault,
  except the one that the user accepts (see below).
* **Before the first turn.** A vendor whose program is not there is refused with
  `agent_not_found` before the message is saved, and a queue waits for it. The
  adapters of Claude and Codex say their name and version in `agentInfo`: one
  older than the version that was tried, or without a version, fails the turn
  with the version to install. A later one is accepted. Error `-32000` means that
  the agent has no account, and the turn says what to do. Poimen asks the agent
  and never looks for credentials.
* **Change of mode.** Only between turns. `session/set_mode` goes to the open
  agent before the turn is saved, and the prompt waits for its confirmation.
* **Client capabilities.** Only `elicitation.form`. Requests under `fs/` and `terminal/` get error
  `-32601` and stay in the conversation as refused. The agent still has its own
  tools, so this does not isolate it.
* **Permissions.** A request waits for the user, up to 32 in a turn, and the
  agent gets the `optionId` that they chose. When the tool is of the kind
  `switch_mode`, as a plan to accept, an option that allows it also lets the
  agent change its mode once in that turn, to one of the `acp_modes` within the
  limits. Any other mode is a fault. The next turn goes back to the mode of the
  conversation. A rejection uses its `reject_once`,
  or `cancelled` if there is none. After `session/cancel` every request that
  waits gets `cancelled`. `$/cancel_request` withdraws one. Two options with the
  same ID, an unknown `kind` or more than 16 KiB of options are a fault, because
  the user could not know what they choose.
* **Questions.** `elicitation/create` with a form waits like a permission and
  gets `accept` with the content, or `decline`. A form over 48 KiB is a fault.
  Without a turn, and for a page to open (`url`), the answer is `cancel`.
* **End of a turn.** Only `end_turn` completes it. `cancelled` counts only after
  a cancellation or a rejection of the user. Every other reason, an error, or the end of the
  process fails the turn. If the user had already asked for the end, the end of
  the process cancels it.
* **Corrections.** Not part of version 1. An agent offers the extension with
  `_meta.steering.supported` in its answer to `initialize`, and gets the text as
  `_session/steering`. Poimen always asks it not to start a turn of its own. An
  answer that says it did is a fault.
* **Process.** One agent serves a thread, turn after turn, and counts for
  admission like any session. After a fault it is stopped before the thread takes
  another turn. It has 60 seconds to get ready. An idle agent stays open until the user closes
  it. A change of its vendor's configuration applies to the next one.
* **Restart of the daemon.** The agent goes on with the new daemon, with or
  without a turn. The state of the connection is saved before any line leaves,
  so every message, answer and order arrives once. If the new version cannot
  read that state, the turn fails and the agent is stopped.
* **Lost process.** The turn fails and nothing is sent again. If only the holder
  is gone, the agent can go on until it notices that its pipes are closed.
* **Unknown messages.** A notification with an unknown method is ignored, because
  nobody waits for an answer. An unknown request or update of the conversation
  fails the turn. A request whose method starts with `_` is an extension and gets
  error `-32601`.
* **Content.** Text, tools with their results, and plans. The output of a command
  is also taken from `_meta.terminal_output_delta`, where Codex puts it. Images, audio and
  reasoning leave only a mark in their place.
* **Errors** have a fixed text and the numeric code. The words of the agent and
  its error output are never copied, because they can contain credentials.

### Agents that were tried

On 2026-12-26, Linux x86-64, Node 25.9. The model was a server on the same machine, so
the agents are real and the model is not. Codex was also tried with an account.

| | Claude | Codex |
| --- | --- | --- |
| Adapter | `claude-agent-acp` 0.119.2 | `codex-acp` 2.18.0 |
| Agent | the one it brings, and Claude Code 2.1.358 | 0.180.0, which it brings, and 0.179.0 |
| Turn with a tool and its output | yes | yes |
| Permission: accept and reject | yes; after a rejection the turn goes on | yes; a rejection ends the turn |
| Interruption | yes, the command stops too | yes, the command stops too |
| Correction during a turn | yes | yes |
| New daemon while a permission waits | yes, same process, runs once | yes, same process, runs once |
| `deny` | `plan`: asks before it writes a file or runs a command | not there |
| `ask` | asks for both | asks for both |
| `edit` | writes, and also runs simple commands on files, such as `touch` | writes, asks for commands that leave its sandbox |
| `full` | does both | does both |
| Plan to accept | yes | not there |
| Without an account | refused before the message leaves | refused before the message leaves |
| Launch in a terminal | yes | yes |
| With a real account | not tried | tool, permission, interruption and new daemon |
| Memory (PSS) with a permission waiting | 249 to 259 MiB, 2 processes | 256 to 258 MiB, 2 processes |

Claude needs an API key: run its adapter with `--hide-claude-auth`, so that it does not
offer a subscription. Codex uses the session of its own command. The memory is that of the
adapter with its agent and is not part of what Poimen uses.

To repeat it, or to try another version:

```sh
npm install --prefix DIR --ignore-scripts \
  @agentclientprotocol/claude-agent-acp@0.119.2 @agentclientprotocol/codex-acp@2.18.0
python3 -B tests/fixtures/real-agents/certify.py target/release/poimen DIR/node_modules
```

It needs Linux, about 900 MiB of disk and a minute. It is never part of CI. `--claude PATH`
and `--codex PATH` choose the agent. `--account codex` spends the quota of your account.
`--record DIR` writes the conversations. Those in `tests/fixtures/real-agents/recorded` were
read before they were added: the folders are not real and lists of commands and models are
empty. `cargo test --locked -p poimen-providers --test recorded` repeats them in CI.

`tests/fixtures/fake-agent/acp SCENARIO` is an offline agent that speaks this
protocol. `cargo test --locked -p poimen-providers --test acp` runs it.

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

## Accounts, Quotas & Explicit Capabilities Matrix (#480)

Launch-only adapters (`Adapter::Generic`) continue working unchanged even when no
account or quota probe exists. Account identification, profile isolation, and quota
queries are declared explicitly per `(product, version, execution_mode)` in
`poimen_providers::capabilities` and are **never** inferred from PTY terminal text or
project-scoped configuration (`.poimen/config.toml`).

### Product Distinction: Antigravity (`agy`) vs. Gemini CLI

Poimen's built-in `gemini` vendor currently invokes `agy` (Antigravity) to preserve
existing roles. `ProductKind::detect` distinguishes:
- **`Antigravity` (`agy`)**: any vendor whose executable basename is `agy` (including the
  built-in `gemini` vendor) or vendor name is `antigravity`/`agy`.
- **`GeminiCli`**: a separate installation whose executable is `gemini` / `gemini-cli`.

Sharing a model name between Antigravity and Gemini CLI never authorizes sharing quota
readings or account attribution between the two products.

### Capability Matrix

| Product | Mode | Profile isolation | Account verify | Concurrent profiles | Plan quota | Windows / Resets | Spend / Credits | Turn tokens / cost |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Claude Code | PTY / CLI | `CLAUDE_CONFIG_DIR` | Yes | Yes | Supported | Yes (`5h`, `7d`) | Yes | No (PTY) |
| Claude Code | ACP | `CLAUDE_CONFIG_DIR` | Yes | Yes | Supported | Yes (`5h`, `7d`) | Yes | Tokens + Cost |
| Codex | PTY / CLI | `CODEX_HOME` | Yes | Yes | Supported | Yes (App Server) | Yes | No (PTY) |
| Codex | ACP | `CODEX_HOME` | Yes | Yes | Supported | Yes (App Server) | Yes | Tokens (cost N/A) |
| Antigravity (`agy >= 1.6`) | PTY / CLI | Global only (no env override) | Via `agy usage --json` | No | Supported | Yes (model groups) | Yes | ACP tokens only |
| Antigravity (`agy < 1.0`) | PTY / CLI | No | No | No | Unavailable | No | No | No |
| Gemini CLI (`gemini`) | PTY / ACP | No | No | No | Unavailable | No | No | ACP tokens only |
| API-only vendor | PTY / ACP | N/A | No | Yes | Unavailable | No | Currency / period / budget | ACP tokens + cost |
| Local runtime (`ollama`) | PTY / ACP | N/A | No | Yes | **Not applicable** («No aplica») | No | No | ACP tokens only |
| Custom / Generic | PTY | No | No | No | Unavailable | No | No | No |

### Safety & Resource Bounds

- Structured channels only: PTY screen text never declares account identity, quota, or spend.
- User scope only: project configuration cannot register accounts, inject probe commands, or override the effective account.
- Hard probe bounds: stdout capped at `MAX_PROBE_BYTES` (128 KiB), wall-clock timeout capped (`DEFAULT_PROBE_TIMEOUT`, 15 s), and unforced refreshes throttled (`MIN_PROBE_INTERVAL_MS`, 5 s).
- Run offline conformance tests without secrets or network via `cargo test --locked -p poimen-providers --test quota_conformance`.
