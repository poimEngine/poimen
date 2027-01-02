# Claude Code Accounts & Quota Isolation (#477)

## Profile Isolation (`CLAUDE_CONFIG_DIR`)

- Poimen sets `CLAUDE_CONFIG_DIR` exclusively on the launched Claude Code or probe child process; it never mutates global environment variables or switches shared logins.
- On Linux, profile credentials live inside the selected `CLAUDE_CONFIG_DIR` (or the user's keyring when enabled by Claude Code). On macOS, Claude Code may use Keychain entries scoped to the config directory; Poimen verifies the **effective** identity with `claude auth status --json` inside that exact `CLAUDE_CONFIG_DIR` and hashes `email|orgId|authMethod` into a non-reversible SHA-256 fingerprint.
- If `claude auth status --json` reports `loggedIn: false` or an identity fingerprint that disagrees with a recorded statusline snapshot, Poimen blocks quota attribution (`status: "unavailable"`) and instructs the user to run `poimen account login <ALIAS>`.

## Subscription vs. API Key Separation

- **Subscription accounts (`access = "subscription"`):** Consume official Claude Code `statusLine` structured fields `rate_limits.five_hour` and `rate_limits.seven_day` independently. If `seven_day` is missing while `five_hour` is present, `five_hour` remains visible with `status: "partial"` explaining what is missing.
- **API key accounts (`access = "api_key"` or `authMethod = "api_key"`):** Monetary spend (`cost.total_cost_usd` / `extra_usage`) is exposed in `spend` separately and is **never** converted into subscription plan percentages.
- **Zero billable probes:** Before a first response arrives or when limits are missing, Poimen reports `status: "no_data"` explaining what is missing and never sends a paid message to elicit a reading.

## Opt-in Official `statusLine` Bridge

Poimen never scrapes rendered PTY text. To capture Claude Code's structured `statusLine` JSON for an isolated profile:

```bash
poimen account claude-statusline install <ALIAS> --yes
```

- Requires explicit `--yes` consent.
- Backs up any existing `statusLine` entry in `<CLAUDE_CONFIG_DIR>/settings.json` to `poimen-statusline.prev.json` and chains the original stdin payload to the user's previous `statusLine` command.
- Writes only structured `rate_limits`, `extra_usage`, `cost`, `identity_fingerprint`, and `observed_at_ms` into `<CLAUDE_CONFIG_DIR>/poimen-statusline.json` (mode `0600`).
- Remove cleanly at any time while restoring the previous `statusLine`:

```bash
poimen account claude-statusline remove <ALIAS>
```

## Verified Versions & Modes

| Mode | Verified Against | Notes |
| --- | --- | --- |
| Offline simulated Claude CLI (`cargo test --locked -p poimen-cli --test claude_quota`) | Simulated `claude` (`auth status --json` + `statusLine` bridge) | Covers 2 concurrent profiles with identical ACP label + 1 subscription profile, missing 7d window preserving 5h, logged-out profile, identity mismatch blocking, API-key separation, and custom `statusLine` chaining/removal. |
| ACP recorded conformance (`cargo test --locked -p poimen-providers --test recorded`) | `claude-agent-acp` 0.119.2 / Claude Code 2.1.358 | Verifies ACP turn context, model, and monetary cost stay separate from subscription plan percentages. |
