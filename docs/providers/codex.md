# Codex Accounts & App Server Rate Limits (#478)

## Profile Isolation (`CODEX_HOME`)

- Poimen sets `CODEX_HOME` strictly on the launched Codex or probe process without modifying global login state or reading credential files directly.
- Each profile is differentiated from an authenticated account using the ephemeral App Server `account/read` response; logged-out profiles return `status: "unavailable"` with a prompt to run `poimen account login <ALIAS>`.

## Ephemeral Codex App Server Protocol

- Poimen launches `codex app-server` ephemerally on demand, runs `initialize` -> `account/read` -> `account/rateLimits/read`, processes any `account/rateLimits/updated` notification arriving during the exchange, and closes stdin so the process exits cleanly. No permanent background processes are kept for inactive accounts.
- Each limit preserves its `limitId`, `primary` and `secondary` slots, `usedPercent`, `windowDurationMins`, and `resetsAt`. Poimen never assumes `primary` is always 5 hours: duration and label come strictly from `windowDurationMins`.
- Global (`rateLimits`) and per-group (`rateLimitsByLimitId`) views are deduplicated by `limitId` so shared pools are never counted twice.
- ChatGPT subscription limits, credits (`credits.balance`), API spend (`apiSpend`), and ACP context occupancy (`thread_usage`, e.g. 80% context alongside 15% plan quota) remain strictly independent.

## Verification

Run offline tests without secrets or network via:

```bash
cargo test --locked -p poimen-daemon codex_quota
cargo test --locked -p poimen-cli --test codex_quota
```
