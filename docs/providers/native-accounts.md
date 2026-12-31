# Native chat accounts

Accounts Studio opens a Codex device sign-in when the operator chooses a Codex subscription and selects **Connect**. It starts the configured Codex executable in the selected profile and shows the verification address and one-time code. Escape cancels the pending attempt. A dropped or expired attempt can be started again. The provider manages the credentials in its own profile. Use a different private directory for each account.

| Registry provider | Billing setting | Chat backend | Required executable |
| --- | --- | --- | --- |
| codex | subscription | codex-acp | codex for device login and catalog, codex-acp for chat |
| codex | api_key | codex-acp | codex for catalog, codex-acp for chat |
| claude | api_key or cloud | claude-api-acp | claude-agent-acp with the selected API or cloud identity |

Register a private profile with `poimen account add codex work --profile /absolute/path/to/profile --access subscription`. List native account metadata with `poimen account capabilities`. To query the actual catalog for one profile, run `poimen account models work`. The server lists metadata without starting an adapter. A requested catalog opens a temporary local process. The Claude adapter reads session options without creating a session. Neither catalog sends a prompt. An empty catalog, missing executable or billing mismatch is visible to the caller. Quota remains separately available through `poimen account quota`.

Poimen negotiates its local control operations and ACP v1 at connection time. The reference backend versions are Codex CLI 0.180.0, codex-acp 2.18.0 and claude-agent-acp 0.119.2. ChatGPT sign-in requires the Codex app-server device-code method. The native chat consumes the existing structured thread stream, permission decisions, cancellation and durable resume. A registered native account requires billing confirmation from its running adapter before its first prompt. Claude API and cloud accounts require an explicit local profile. Use the [Codex app-server reference](https://developers.openai.com/codex/app-server) and [ACP adapter conformance record](contract.md#agents-that-were-tried) for the underlying protocols.

## Voluntary live smoke

1. Create an isolated provider profile and register it in Accounts Studio. Choose the billing mode that the operator has approved for this run.
2. For Codex subscription, open Connect, cancel once, then reconnect and complete verification in the browser. For Claude, use an authorized API or cloud profile with the matching billing setting.
3. Query its catalog, start a native thread bound to that account and send one agreed test prompt. Exercise a tool approval, a denial and a cancellation. Reopen the thread and check the saved transcript and owner.
4. Record the adapter versions, billing category, operating system and observed outcomes. Keep prompts, device codes, secrets and account identifiers out of the report. Real-account usage needs operator authorization for each billing route. Track Claude evidence in [issue 538](https://github.com/poimEngine/poimen/issues/538).

## Budgets for a flow-owned thread

The scheduler binds the reviewed model, run, and local turn and stream limits to a fresh thread before sending any message. Repeating the same binding after recovery is safe. Each new accepted message reserves one turn in the same SQLite transaction that records it. Retrying a message with its original ID reuses the reservation. A full budget returns `flow_turn_limit`. Pending approvals and cancellation are independent of turn admission. On every new or recovered adapter process, Poimen checks the model selector advertised for the session. If needed it selects the reviewed model and waits for the adapter to confirm it before sending the prompt. A missing selector, a rejected choice or a later model change stops the attempt.

A flow's non-terminal holder applies `stream_buffer_bytes` to the backlog of completed, unacknowledged frames. At the threshold it stops reading its output pipe, so the provider waits. One legal frame already in progress can finish even when that frame exceeds the backlog budget. The on-disk ring reserves up to one additional protocol frame (8 MiB) for that purpose. The input channel can still deliver a decision or cancellation. On reconnect the daemon reads unacknowledged frames in sequence. Standalone chats keep the existing holder defaults.

A flow thread persists the permission ceiling confirmed at launch. The account, node, role, workspace, host and available ACP mode constrain what can run. The mode selector, role instructions and every subsequent turn use the tighter of the recorded ceiling and current host policy. A read-only flow cancels tool permission requests automatically. Ordinary form questions remain available. Unsupported modes and required capabilities fail during review, before a run exists. On upgrade, Poimen recovers an older bound thread’s ceiling from its immutable node review when available. An unverified old grant defaults to read-only. A recovered live adapter whose saved permissions cannot be verified is closed.

If the daemon stops after admitting the first message and before recording any provider process, the flow keeps that message and its original turn budget. A paused flow waits for the operator. Resuming it starts the reviewed provider once. Stopping it cancels the turn without starting a process. If a process was already recorded, recovery uses its saved connection or reports the interruption.
