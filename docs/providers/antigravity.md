# Antigravity (`agy`) Quota & Shared Model Groups (#479)

## Product Compatibility (`gemini` -> `agy` vs. Gemini CLI)

- Poimen's built-in `gemini` vendor invokes `agy` so existing roles continue working without migration breakage.
- `is_antigravity_vendor` activates the Antigravity adapter when the configured binary basename is `agy` (including via vendor `gemini`) or the vendor is `antigravity`/`agy`, and **never** activates for a standalone `gemini` / `gemini-cli` binary.
- Sharing a model name (e.g. `gemini-2.5-pro`) between Antigravity and a separate Gemini CLI installation never shares quota readings or account attribution.

## Structured Query (`agy usage --json`)

- Poimen invokes `agy usage --json` in the effective process profile and never scrapes interactive TUI screen output.
- Versions that reject `--json` or emit plain text are flagged cleanly as `status: "unsupported"`; auth failures and timeouts report `status: "unavailable"`.
- Shared model-group pools are recorded **once** with `id = "antigravity:<pool>"`, `model_group`, and `models: [...]` — models inside a shared pool are never summed, and Antigravity quotas are never attributed to independent Claude or Codex accounts.
- Credits (`credits`) and pay-as-you-go spend (`pay_as_you_go` / `payg`) are reported independently of plan percentages.

## Isolation & Verification

- When an installed `agy` version only maintains a single global session, Poimen never fabricates isolation or overwrites another user's session; per-profile isolation requires explicit support from the CLI version.
- Offline tests (two accounts, two shared groups, single group, exhausted pool, incomplete fields, incompatible version, and `agy` vs `gemini-cli` separation):

```bash
cargo test --locked -p poimen-cli --test antigravity_quota
```
