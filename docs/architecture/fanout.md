# Fan-out: one task, several agents, keep the best (#628)

Status: implemented (see "Changes during implementation"); design approved by the owner on 2027-01-01 (approach A; pick opens a pull request). Epic #634.

## Intent

An operator sends the same task to several agents at once, often different providers or accounts. Each works in its own Git worktree from the same revision. The operator compares the attempts side by side, publishes the winner as a pull request and discards the rest. This is the core of Orca. It answers "which agent did this best, and at what cost?" with evidence instead of guesswork.

## Goals

- Start 2 to 8 attempts of one task. Each attempt has its own provider (vendor), optional account, optional role and optional permission mode. All start from the same base revision.
- Each attempt is a structured **thread** (`poimen thread`) in its own worktree. It can be watched and continued in `:chat` like any other thread.
- A comparison shows per attempt:
  - the state (running, finished, failed, stopped);
  - changed files and lines against the base;
  - the result of an optional check command (`run-checks`);
  - the duration;
  - the tokens and cost the provider reported.
- **Pick** publishes the winner as a **pull request** against the base branch, through the existing `poimen pr` flow, after a confirmation bound to its exact content.
- **Discard** removes attempts only after a confirmation that lists what would be deleted.
- **Cancel** stops every running attempt. A failing attempt never blocks the others.
- The fan-out survives a daemon restart.
- The same actions exist in the CLI (`poimen fanout`) and in the TUI (`:fanout`).

## Non-goals (for now)

- Attempts as terminal agents in panes, which works with any CLI agent. That is approach B below. It can be added later as a mode over the same comparison.
- Choosing the winner automatically, for example with an AI judge.
- Placing attempts on other machines. Capacity placement (`mesh capacity`) is a later step.
- Orchestrating several turns. The operator can continue any attempt in `:chat`, and the comparison reflects its current state.

## Anti-goals (failure even if it "works")

- Losing work silently: no worktree, branch or uncommitted change is removed without an explicit, content-bound confirmation.
- Publishing without a confirmation, or publishing something other than what the operator saw.
- One attempt's failure, hang or quota exhaustion stopping the rest.
- Spending from an agent pane without the operator: a fan-out multiplies cost, so managed agent panes cannot start one.

## Constraints

- **TUI:** contracts 09 (80×24, ASCII fallback, no mouse dependency) and 10 (shortcuts: `Ctrl+\` escape, `?` help) in `poimen-context`.
- **Protocol v2:** changes are additive only, and the existing compatibility checks must still pass.
- **Permissions:** the user configuration applies to each attempt's thread, as for any thread: role ceilings, the vendor's `acp_mode` and account resolution (#474). A project file cannot widen them.
- **Providers:** only vendors with a structured (ACP) adapter can run an attempt. Others are refused when the fan-out starts, with a clear code.
- **Base checkout:** uncommitted changes in the base are not part of `HEAD`, so attempts would not see them. A fan-out refuses to start on a dirty base and says why. This is my call; `--allow-dirty` can come later if needed.
- **Base branch:** the base must be on a branch, because a detached HEAD gives the pull request no base.
- **GitHub:** pick needs what `poimen pr create` needs: GitHub, `gh` with a session, and a push remote. Without them the preview says why and nothing is published. Running, comparing and discarding work without GitHub.

## Approaches

| | Approach | Trade-off |
|---|---|---|
| **A (chosen)** | One **thread** per attempt, in its own worktree | Reuses per-thread usage and cost, diff per turn (#463), reliable interrupt and a final phase, so the comparison has real data. Only vendors with a structured adapter. |
| B | One **terminal agent** per attempt (`spawn` on a role with a worktree) | Closest to Orca, works with any CLI. No structured result, usage or cost; "finished" must be inferred from the status mark. Possible later as a mode. |
| C | A Flow v2 **pattern with replicas** | Reuses runs and the live diagram, but replicas share one role and provider, which is the opposite of comparing providers. Rejected. |

The owner chose **A** on 2027-01-01.

## Design

### Records (daemon store, durable)

`fanouts`:
- `uid` (UUIDv7, also the request id, so a repeated start returns the same fan-out);
- `workspace`, `base_cwd` (the repository top level), `base_rev` (full SHA) and `base_branch`;
- `task` (text, at most 64 KiB);
- `checks` (argv, optional);
- `state`: `running`, `done`, `picked`, `cancelled` or `discarded`;
- `winner` (attempt index, optional);
- `created_ms` and `updated_ms`.

`fanout_attempts`, one row per attempt, keyed by (`fanout`, `index`):
- `thread` (UUID), `worktree` (path) and `branch`;
- `vendor`, `account`, `role` and `mode`;
- `state`: `starting`, `running`, `finished`, `failed`, `stopped` or `discarded`;
- `reason` (short code);
- `checks_state`: `none`, `running`, `passed`, `failed` or `error`, with `checks_summary` (exit code and duration; output is not stored);
- `started_ms` and `finished_ms`.

The records hold what the controller must not lose across a restart. File counts, lines and usage are computed when read, from Git and from the thread, so they can never go stale.

### Lifecycle (daemon controller)

1. **Start.** The controller:
   - validates every attempt (vendor has an adapter, account resolves, role exists), the base (clean, not unborn) and the limits (2 to 8 attempts, task size);
   - records the fan-out;
   - for each attempt, creates a worktree from `base_rev`, not from a moving `HEAD`. `maybe_create_git_worktree` gains a revision argument and uses the name `fanout-<short uid>-<index>`, where the short uid is the last 8 hex digits of the fan-out uid (the first 8 are its timestamp);
   - creates the thread with `ThreadCreate`, `cwd` set to the worktree, and its request id derived from (fan-out uid, index), so a retry after a crash creates nothing twice;
   - sends the task with `ThreadSend`, `vendor` as given and the same derived request id.

   A worktree or thread error marks only that attempt `failed`, with a reason.
2. **Running.** The controller follows each attempt's thread phase through the existing thread events. When a turn ends, the attempt becomes `finished` (ended normally), `stopped` (interrupted) or `failed` (adapter error or exit). If a user keeps the attempt going in `:chat`, it goes back to `running` and ends again.
3. **Checks.** When an attempt reaches `finished` and `checks` is set, the controller runs it with the existing `RunChecks` in the worktree, with a timeout. Checks run one at a time across all attempts, so they don't fight over CPU or ports. The result is recorded.
4. **Done.** When no attempt is `starting` or `running`, the fan-out becomes `done`.
5. **Cancel.** The controller sends `ThreadInterrupt` to every running attempt and sets the fan-out to `cancelled`. Worktrees and threads are kept.
6. **Restart.** After a daemon restart, running fan-outs are reconciled from the thread phases. Attempts stuck in `starting` retry with their derived request ids.

### Comparison (computed on read)

For each attempt:
- files and lines: `git diff --numstat <base_rev>` in the worktree, plus untracked files not ignored by Git;
- usage: the totals from `ThreadUsage`; a provider that reports no cost shows `-`, never `0`;
- duration: `finished_ms - started_ms`, or the elapsed time while running;
- checks: as recorded.

The diff of one attempt uses the existing Git diff view. It is read-only.

### Pick (publish the winner as a pull request)

The owner decided on 2027-01-01 that a pick opens a pull request rather than merging locally. It reuses `poimen pr` (`PullPrepare` / `PullPublish`): one draft, a receipt bound to the text, commits and target, a push without force, and recovery after a cut.

1. The **preview** commits nothing. It returns:
   - the attempt's change summary;
   - the **pull request draft** for the winner's branch against `base_branch`. The title defaults to the first line of the task. The description holds the task, the comparison table of all attempts, and the winner's provider, account, checks and cost;
   - a **confirmation token**: a hash of the winner's tree, including uncommitted changes, and of the draft.
2. **Confirm with the token.** The controller:
   - refuses with `conflict` if the token no longer matches, because the attempt or the draft changed;
   - commits the worktree's pending changes on its branch with `GitCommit`, message `fanout <short uid>: attempt <n> (<vendor>)`;
   - publishes with the `PullPublish` flow for that exact commit.

   The result is the pull request's URL. A push or GitHub failure is reported, the commit stays on the branch, and a repeated pick finds the same pull request instead of opening another. This is what `poimen pr create` already does.
3. After a successful publication, the fan-out is `picked`, with its `winner` and the pull request's URL. The PR is linked to the winner's thread, so `poimen pr watch` can bring CI feedback back to it. The other attempts are **not** removed automatically; the TUI then offers Discard.

Merging the pull request stays with the normal review flow, outside Poimen.

### Discard

- The **preview** lists, per attempt: the worktree path, the branch, whether it has uncommitted or unmerged work, and the thread, which is closed but stays in history. A worktree already gone from disk is listed as missing. It returns a token bound to that list and to the work in it. A running fan-out, or one being picked, answers `conflict`.
- **Confirm with the token** removes the listed worktrees and branches. It may force-remove only what the preview listed, and marks them `discarded`. The winner's branch backs its pull request, so discarding the winner removes only its worktree, never its branch.
- Without confirmation, nothing is removed. The existing `discard_unused_worktree` stays as the safe path for attempts with no changes.

### Protocol v2 (additive)

Requests:
- `FanoutStart { workspace, request_id, task, attempts: [{vendor, account?, role?, mode?}], checks? }`
- `FanoutGet { fanout }`, which returns the record plus the comparison
- `FanoutList { workspace? }`
- `FanoutCancel { fanout }`
- `FanoutPick { fanout, attempt, confirm?, title?, description? }`: without `confirm` it previews the pull request draft, with it it commits and publishes. `title` and `description` override the generated draft.
- `FanoutDiscard { fanout, attempts?, confirm? }`

Replies are new `Fanout*` variants. A watch resource `fanout` lets the TUI refresh without polling.

All of these are operator actions. A principal from a managed agent pane gets `forbidden`, the same rule as other actions that spend.

### CLI

```
poimen fanout start W --attempt claude --attempt codex:trabajo --attempt claude@reviewer [--checks 'cargo test'] [--mode edit] -- TASK...
poimen fanout list [W] | show ID | cancel ID
poimen fanout pick ID N [--title T] [--description-file F] [--draft] [--confirm TOKEN]
poimen fanout discard ID [N...] [--confirm TOKEN]
```

The attempt syntax is `VENDOR[:ACCOUNT][@ROLE]`. Every command supports `--json`, following the CLI JSON contract.

### TUI

- `:fanout` in the palette, with aliases `compare` and `race`, opens the list of fan-outs of the workspace and a **New** form. The form has a task text area, attempt rows that can be added and removed (vendor, account and role chosen from the configured ones) and an optional check command.
- The **comparison view** at 80 columns has one row per attempt. An example, in ASCII:

  ```
  Fan-out 01a2… "add retry to fetch"  base main@3f2c1a   done
   #  provider          state     files  +/-      checks  time   cost
   1  claude            finished      3  +42/-7   pass    2m10s  $0.31
   2  codex:trabajo     finished      5  +88/-20  fail    3m02s  $0.54
   3  claude@reviewer   stopped       1  +4/-0    -       0m40s  $0.05
  Enter open in :chat  d diff  p pick  x discard  c cancel  r refresh  ? help
  ```

  At 140 columns the same table adds the account, the reason and the check duration.
- `p` shows the pull request draft (title, description, branch and target), and `y` publishes it. `x` does the same for discard. Both show what will happen before it happens.
- Mouse support is optional and never required.

### Errors (codes)

- `fanout_attempts` (fewer than 2 or more than 8 attempts)
- `fanout_vendor_unsupported` (vendor has no structured adapter)
- `account_*` (the existing #474 codes)
- `fanout_base_dirty`
- `fanout_base_unborn`
- `fanout_base_detached`
- `worktree_failed` (per attempt)
- `conflict` (stale confirmation token)
- the existing `poimen pr` codes (no `gh` session, remote not on GitHub, branch advanced remotely, and the rest)
- `forbidden`
- `not_found`

## Changes during implementation

Where these differ from the design above, these are what shipped.

- A missing or disabled vendor is `unknown_vendor` (not `fanout_vendor_unsupported`); a vendor without a structured adapter is `not_structured`.
- There is no `fanout` watch resource: the TUI refreshes the shown fan-out every 2 s.
- `FanoutStart` carries `cwd`; the base is that directory's repository.
- Worktree, branch and commit-message names use the last 8 hex digits of the uid (the random part).
- A pick is allowed only after every attempt ended (the fan-out is done or cancelled).
- Agent panes get `unsupported_capability`; remote clients get `client_forbidden`.
- `publish_failed` is a new error code.
- `DiscardItem` has `missing`.
- Attempts record the duration of their checks in `checks_ms`.

## Testing

Daemon and CLI integration tests with the fake ACP agent (`tests/fixtures/fake-agent/acp`):

- three attempts with different vendors (`complete`, `cancel`, `exit_in_turn`) give `finished`, `stopped` and `failed`, and none blocks another;
- checks pass on one attempt and fail on another;
- restarting the daemon mid-run reconciles, with no duplicate threads or worktrees;
- a stale token is refused; pick publishes exactly the previewed commit and draft; a repeated pick reuses the same pull request. Tests replace GitHub with the fake `gh` and a local bare remote that the `poimen pr` tests already use;
- discard removes only what was listed; an agent pane gets `forbidden`; a dirty base is refused.

For the TUI, rendering tests at 80×24 and 140 columns, plus an ASCII check.

## Documentation

This is user-facing, so it needs a new section in both user manuals (`docs/manual/README.md` and the Obsidian [[Manual de uso de Poimen]]), with a changelog row.

## Left to the builder

- Exact table and column names, and the indexes.
- Where the controller lives under `crates/daemon/src/server/`.
- How untracked files count toward the line totals.
- The wording of messages, within the contract's style.
- Whether the `fanout` watch resource reuses the thread watch machinery or gets its own.
