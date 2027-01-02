# Fan-out (#628) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Send one task to 2–8 structured threads, each in its own worktree from the same base revision, compare them, publish the winner as a pull request and discard the rest. All actions are in the daemon, the CLI and the TUI.

**Architecture:**
- **Daemon:** a `fanouts` store, and a controller thread that reconciles attempts from thread phases, the same way `capacity_tasks` runs.
- **Protocol v2:** additive `Fanout*` operations and replies, restricted to the operator.
- **Pick:** reuses the daemon's pull request draft and publish code for the winner's worktree.
- **Comparison:** computed on read, from Git and from the thread's usage.

**Tech Stack:** Rust (workspace crates `poimen-protocol`, `poimen-daemon`, `poimen-sdk`, `poimen-cli`, `poimen-tui`), SQLite through `rusqlite`, the fake ACP agent and the fake `gh` already used by the tests.

**Spec:** `docs/architecture/fanout.md` (approved 2027-01-01).

## Global Constraints

- 2 to 8 attempts per fan-out. The task text is at most 64 KiB.
- The attempt syntax is `VENDOR[:ACCOUNT][@ROLE]`.
- Worktrees are named `fanout-<last 8 hex of uid>-<index>`, under the existing `<repo_parent>/_worktrees/`. Branches are `poimen/fanout-<last 8 hex of uid>-<index>`.
- The winner's commit message is `fanout <last 8 hex of uid>: attempt <n> (<vendor>)`.
- Every `Fanout*` operation goes through `thread_operator()`. A managed agent pane gets `unsupported_capability`: its session does not offer the `fanout_*` capabilities.
- Error codes:
  - `fanout_attempts`
  - `fanout_base_dirty`
  - `fanout_base_unborn`
  - `fanout_base_detached`
  - `unknown_vendor`, the existing code, used instead of the spec's `fanout_vendor_unsupported`
  - `worktree_failed`
  - `conflict`
  - `forbidden`
  - `not_found`
  - the existing `poimen pr` codes
- Protocol v2 changes are additive, and the schema is regenerated with `POIMEN_UPDATE_SCHEMA=1`.
- TUI: fits 80×24, has an ASCII fallback and needs no mouse (contract 09). It uses `Ctrl+\` and `?` as contract 10 says.
- A provider that reports no cost shows `-`, never `0`.
- Rust 1.96.1 (`~/.cargo/bin`). Build `poimen-net` before running the CLI integration tests.

## Review Focus

1. **Two attempts with the same vendor and account at once.** Expected: both run and end independently, and neither waits for the other. Pinned in Task 4.
2. **A task over 64 KiB, or empty.** Expected: refused before any worktree is created. Pinned in Task 4.
3. **A worktree directory already exists**, left over from a crash. Expected: the attempt gets the next free suffix, never someone else's directory. Pinned in Task 1.
4. **An attempt's worktree deleted by hand mid-run.** Expected: that attempt becomes `failed` with reason `worktree_missing`, the others continue, and discard skips it without error. Pinned in Tasks 4 and 7.
5. **Untracked new files an agent created.** Expected: they count in the attempt's file and line totals, and they are committed on pick. Pinned in Tasks 5 and 6.

---

### Task 1: Create a worktree at a given revision

**Files:**
- Modify: `crates/daemon/src/adapters/mod.rs` (`maybe_create_git_worktree`, around line 428)
- Test: the `#[cfg(test)]` module of the same file, or `crates/daemon/tests/worktree_discard.rs` if the adapter tests live there

**Interfaces:**
- Produces: `pub fn create_git_worktree_at(base_cwd: &Path, name: &str, rev: &str) -> Result<(PathBuf, String), String>`. It returns the worktree path and the branch, and fails outside Git.
- `maybe_create_git_worktree(base_cwd, agent_name)` keeps its behavior. It calls the shared code with `rev = "HEAD"` and keeps returning `Ok(None)` outside Git.

- [ ] **Step 1: Write the failing tests**
  - `worktree_at_revision_starts_from_that_commit`: in a repo with commits A, then B, creating at A's SHA gives a worktree whose `HEAD` is A.
  - `existing_directory_gets_the_next_suffix`: pre-create `_worktrees/poimen-fanout-aaaaaaaa-1`. Creating the same name returns a path ending in `-1-1`, and branch `poimen/fanout-aaaaaaaa-1-1`.
  - `outside_git_is_an_error`: `create_git_worktree_at` in a plain directory returns `Err`.
- [ ] **Step 2: Run** `cargo test -p poimen-daemon worktree_at` and expect a compile failure or FAIL.
- [ ] **Step 3: Implement.** Extract the body of `maybe_create_git_worktree` into `create_git_worktree_at`, passing `rev` to `git worktree add -b <branch> <path> <rev>`.
- [ ] **Step 4: Run** the three new tests and the existing `worktree_discard` tests. All pass.
- [ ] **Step 5: Commit** with `feat(daemon): create a worktree at a given revision (#628)`.

### Task 2: Protocol v2 types and operations

**Files:**
- Create: `crates/protocol/src/v2/fanout.rs`
- Modify:
  - `crates/protocol/src/v2/mod.rs`, with the new `Operation` and `Reply` variants next to the `Thread*` ones
  - `crates/daemon/src/server/clients.rs`, where every `Fanout*` requires `Admin`
- Test: `crates/protocol/tests/schema.rs` (regenerated) and a serde round-trip in `fanout.rs`

**Interfaces (produced):**

Types in `fanout.rs`, all `Serialize`, `Deserialize`, `Clone`, `Debug`, `PartialEq`, with `schemars` behind the `schema` feature:
- `AttemptSpec { vendor: String, account: Option<String>, role: Option<String>, mode: Option<PermissionMode> }`
- `FanoutState`: `Running | Done | Picked | Cancelled | Discarded`, serialized in `snake_case`.
- `AttemptState`: `Starting | Running | Finished | Failed | Stopped | Discarded`.
- `ChecksState`: `None | Running | Passed | Failed | Error`.
- `AttemptInfo`, with fields:
  - `index: u8`
  - `spec: AttemptSpec`
  - `thread: Option<Uuid>`
  - `worktree: Option<String>`
  - `branch: Option<String>`
  - `state: AttemptState`
  - `reason: String`
  - `checks: ChecksState`
  - `checks_exit: Option<i32>`
  - `started_ms: Option<i64>`
  - `finished_ms: Option<i64>`
  - `files: Option<u32>`, `added: Option<u64>` and `removed: Option<u64>`
  - `tokens: Option<u64>`
  - `cost_micros: Option<u64>`: `None` means "not reported"
- `FanoutInfo`, with fields:
  - `fanout: Uuid`
  - `workspace: String`
  - `base_rev: String`
  - `base_branch: String`
  - `task: String`
  - `checks: Vec<String>`
  - `state: FanoutState`
  - `winner: Option<u8>`
  - `pull_request: Option<String>`
  - `created_ms: i64`
  - `attempts: Vec<AttemptInfo>`

Operations:
- `FanoutStart { workspace, request_id: Uuid, task: String, attempts: Vec<AttemptSpec>, checks: Vec<String> }`
- `FanoutGet { fanout: Uuid }`
- `FanoutList { workspace: Option<String> }`
- `FanoutCancel { fanout: Uuid }`
- `FanoutPick { fanout: Uuid, attempt: u8, confirm: Option<String>, title: Option<String>, description: Option<String>, draft: bool }`
- `FanoutDiscard { fanout: Uuid, attempts: Vec<u8>, confirm: Option<String> }`: an empty `attempts` means every attempt that was not picked.

Replies:
- `Fanout { fanout: Box<FanoutInfo> }`
- `Fanouts { fanouts: Vec<FanoutInfo> }`
- `FanoutPickPreview { draft: Box<PullDraft>, confirm: String }`
- `FanoutDiscardPreview { items: Vec<DiscardItem>, confirm: String }`, with `DiscardItem { index: u8, worktree: String, branch: String, dirty: bool, unmerged: bool }`
- `FanoutPicked { fanout: Box<FanoutInfo>, url: String }`

- [ ] **Step 1: Write the failing test.** `fanout_operations_round_trip`: serialize and deserialize one of each `Fanout*` operation and reply, and check `FanoutState::Picked` serializes as `"picked"`.
- [ ] **Step 2: Run** `cargo test -p poimen-protocol fanout` and expect a compile failure.
- [ ] **Step 3: Implement** the types and variants. In `clients.rs`, map every `O::Fanout*` to `&[Admin]`.
- [ ] **Step 4: Regenerate the schema** with `POIMEN_UPDATE_SCHEMA=1 cargo test -p poimen-protocol --test schema --all-features`. Then run `cargo test -p poimen-protocol --all-features`: PASS, and `git diff` shows only added schema entries.
- [ ] **Step 5: Commit** with `feat(protocol): add fan-out operations (#628)`.

### Task 3: Fan-out store

**Files:**
- Create: `crates/daemon/src/store/fanouts.rs`, with `pub(crate) const SCHEMA` and `impl Store`
- Modify: `crates/daemon/src/store.rs`, adding `mod fanouts;` and `conn.execute_batch(fanouts::SCHEMA)` next to `capacity::SCHEMA`
- Test: the `#[cfg(test)]` module in `fanouts.rs`, on a temporary store, the way other store modules test

**Interfaces:**
- Consumes: the Task 2 types.
- Produces these `Store` methods:
  - `create_fanout(&self, new: &NewFanout) -> io::Result<bool>`: `false` when the uid already exists, which makes a repeated start idempotent.
  - `fanout(&self, uid: Uuid) -> io::Result<Option<FanoutRow>>`
  - `fanouts(&self, workspace: Option<&str>) -> io::Result<Vec<FanoutRow>>`, newest first.
  - `active_fanouts(&self) -> io::Result<Vec<FanoutRow>>`: states `running`, or `done` with checks still pending.
  - `update_attempt(&self, uid: Uuid, index: u8, change: AttemptChange) -> io::Result<()>`
  - `set_fanout(&self, uid: Uuid, state: FanoutState, winner: Option<u8>, pull_request: Option<&str>) -> io::Result<()>`
- `NewFanout` carries: `uid`, `workspace`, `base_cwd`, `base_rev`, `base_branch`, `task`, `checks` and the attempts' `AttemptSpec`s.
- `FanoutRow` is the stored record: `FanoutInfo` minus the computed `files`/`added`/`removed`/`tokens`/`cost_micros`, plus `base_cwd`.
- `AttemptChange` is an enum:
  - `Provisioned { thread, worktree, branch }`
  - `State { state, reason, at_ms }`
  - `Checks { state, exit }`
- Tables `fanouts` and `fanout_attempts` hold the fields the spec lists. Their primary keys are `uid` and `(fanout_uid, idx)`.

- [ ] **Step 1: Write the failing tests.**
  - `a_fanout_is_stored_once`: a second `create_fanout` with the same uid returns `false`.
  - `attempt_changes_are_kept`: provisioned, then running, then finished, then checks passed, read back.
  - `active_lists_only_unfinished`
- [ ] **Step 2: Run** `cargo test -p poimen-daemon fanouts` and expect FAIL.
- [ ] **Step 3: Implement** the schema and methods.
- [ ] **Step 4: Run** the tests: PASS.
- [ ] **Step 5: Commit** with `feat(daemon): store fan-outs and their attempts (#628)`.

### Task 4: Start, follow and cancel (controller)

**Files:**
- Create:
  - `crates/daemon/src/server/fanout.rs`, the controller
  - `crates/daemon/src/server/control/fanout.rs`, the operation handlers
- Modify:
  - `crates/daemon/src/server.rs`, to call `fanout::start(Arc::downgrade(&shared))?` next to `capacity_tasks::start`
  - `crates/daemon/src/server/control.rs`, to dispatch `FanoutStart`, `FanoutGet`, `FanoutList` and `FanoutCancel`
- Test: `crates/cli/tests/fanout.rs`, a new integration test. It reuses the daemon and fake-ACP setup of `agent_turns.rs`: a temporary git repo, vendors `complete`, `cancel` and `exit_in_turn` pointing at `tests/fixtures/fake-agent/acp`. It sends operations through `poimen_sdk::ControlClient`.

**Interfaces:**
- Consumes:
  - `create_git_worktree_at` (Task 1)
  - the `Store` fan-out methods (Task 3)
  - `Control::thread_create`, `thread_send` and `thread_interrupt` (existing, `control/threads.rs`)
  - the `RunChecks` execution (existing)
- Produces:
  - `pub(crate) fn start(shared: Weak<Shared>) -> io::Result<()>`: a named thread, `poimen-fanout`, that reconciles once a second.
  - `pub(super) fn fanout_start(&self, deadline: u64, workspace: &str, request_id: Uuid, task: &str, attempts: Vec<AttemptSpec>, checks: Vec<String>) -> Outcome<Reply>`, and the same for `fanout_get`, `fanout_list` and `fanout_cancel`, on `Control`.
  - `fn attempt_request_id(fanout: Uuid, index: u8) -> Uuid`: UUIDv5 of the fan-out uid with the index appended. It is used for both `ThreadCreate` and `ThreadSend`.
- Phase mapping, from the thread's `phase` and `reason`:
  - `working` or `cancel_pending` becomes `running`;
  - `idle` with reason `done` becomes `finished`;
  - `idle` with `cancelled` becomes `stopped`;
  - `idle` with `failed` becomes `failed`.
- Checks run one at a time across all fan-outs, with a 10-minute timeout, and only on `finished` attempts.

- [ ] **Step 1: Write the failing tests** in `crates/cli/tests/fanout.rs`:
  - `three_attempts_end_independently`: vendors `complete`, `cancel` and `exit_in_turn`. Stop the `cancel` attempt's thread. The states become `finished`, `stopped` and `failed`; the fan-out is `done`; and each attempt's worktree `HEAD` equals `base_rev`.
  - `same_vendor_twice_runs_both` (Review Focus 1): two `complete` attempts both reach `finished`.
  - `checks_run_on_finished_attempts`: `checks = ["sh","-c","test -f ok"]`. The agent variant that writes files makes `ok` in attempt 1 only, so attempt 1 gets `passed` and attempt 2 `failed`.
  - `start_is_refused_before_anything_is_created`, with no worktree directory appearing for any of these:
    - 1 attempt or 9 attempts: `fanout_attempts`;
    - a 64 KiB + 1 task, or an empty one: `invalid_request` (Review Focus 2);
    - a dirty base: `fanout_base_dirty`;
    - a detached base: `fanout_base_detached`;
    - an unknown vendor: `unknown_vendor`.
  - `a_repeated_start_returns_the_same_fanout`: the same `request_id` gives the same uid, and no extra threads or worktrees.
  - `restart_mid_run_reconciles`: kill the daemon while attempts are `starting` or `running`, restart it, and end up with the same attempt count and thread uids.
  - `cancel_stops_running_attempts`: the `cancel` vendor becomes `stopped`, the fan-out `cancelled`, and the worktrees still exist.
  - `deleted_worktree_fails_only_that_attempt` (Review Focus 4): `rm -rf` one worktree mid-run. That attempt gets `failed` with `worktree_missing`; the other reaches `finished`.
  - `agent_pane_cannot_start`: from a managed pane principal, the answer is `forbidden`.
- [ ] **Step 2: Run** `cargo test -p poimen-cli --test fanout` and expect FAIL.
- [ ] **Step 3: Implement** the handlers and the controller loop. Validation runs in the handler before any side effect. Provisioning, following and checks run in the controller.
- [ ] **Step 4: Run** `cargo test -p poimen-cli --test fanout` and `cargo test -p poimen-daemon`: PASS.
- [ ] **Step 5: Commit** with `feat(daemon): start, follow and cancel fan-outs (#628)`.

### Task 5: Comparison on read

**Files:**
- Modify: `crates/daemon/src/server/control/fanout.rs`, to fill the computed `AttemptInfo` fields in `fanout_get` and `fanout_list`
- Test: `crates/cli/tests/fanout.rs`

**Interfaces:**
- Produces `fn compare(worktree: &Path, base_rev: &str) -> (u32, u64, u64)`:
  - it runs `git diff --numstat <base_rev>` and adds `git ls-files --others --exclude-standard`;
  - an untracked text file counts its lines as added, and a binary file counts as 1 file with 0 lines;
  - tokens and cost come from the thread's usage totals (`thread_usage`).

- [ ] **Step 1: Write the failing test** `comparison_counts_changes_and_usage`. Attempt 1 edits a tracked file (+2/−1) and creates a new 3-line untracked file (Review Focus 5). Expect `files = 2`, `added = 5` and `removed = 1`. `tokens` equals the total in that attempt's `ThreadUsage` reply, whatever the fake reports (`None` if it reports nothing), and `cost_micros` is `None` when no cost was reported.
- [ ] **Step 2: Run** the test and expect FAIL.
- [ ] **Step 3: Implement** `compare` and the usage lookup.
- [ ] **Step 4: Run** the test: PASS.
- [ ] **Step 5: Commit** with `feat(daemon): compare fan-out attempts (#628)`.

### Task 6: Pick publishes the winner as a pull request

**Files:**
- Modify:
  - `crates/daemon/src/server/control/fanout.rs`, adding `fanout_pick`
  - `crates/daemon/src/server/control/pulls.rs`, exposing to the fan-out module the draft and publish steps that `pull_prepare` and `pull_publish` use, with no change in their behavior
  - `control.rs` dispatch
- Test: `crates/cli/tests/fanout.rs`, reusing the fake `gh` and the local bare remote setup from `crates/cli/tests/pull_requests.rs` (lines 41–42 and 304)

**Interfaces:**
- Consumes:
  - the Git service `open(...)`, the same as `GitOpen`, to get a worktree UID for the winner's path;
  - the pulls draft and publish steps;
  - `GitCommit`.
- Produces `fanout_pick(&self, conn, deadline, fanout: Uuid, attempt: u8, confirm: Option<&str>, title: Option<&str>, description: Option<&str>, draft: bool) -> Outcome<Reply>`:
  - the **preview** returns `FanoutPickPreview`;
  - the **confirm** commits pending changes with the Global Constraints message, publishes, sets `Picked`, `winner` and `pull_request`, links the PR to the winner's thread, and returns `FanoutPicked`.
- The confirmation token is a hex SHA-256 over: the winner's `git write-tree` of index plus worktree (computed in a temporary index so the real one is untouched), the draft's title, description, base and remote, and the fan-out uid.
- The draft description is the task plus the comparison table: one line per attempt with provider, state, files, +/−, checks, time and cost.

- [ ] **Step 1: Write the failing tests.**
  - `pick_publishes_exactly_the_preview`: preview, confirm, and the bare remote receives branch `poimen/fanout-<8>-1` with the winner's files, including the untracked one (Review Focus 5). The fake `gh` receives one PR create with the previewed title. The reply holds the fake URL, and the state is `picked` with `winner = 1`.
  - `a_stale_token_is_refused`: edit a file in the winner after the preview, and confirm gives `conflict` with nothing pushed.
  - `a_repeated_pick_reuses_the_pull_request`: confirming twice makes one PR create call.
  - `pick_without_github_explains`: with no `gh` on `PATH`, the preview returns the `poimen pr` error code and nothing is committed.
- [ ] **Step 2: Run** the tests and expect FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test -p poimen-cli --test fanout` and `cargo test -p poimen-cli --test pull_requests`: PASS.
- [ ] **Step 5: Commit** with `feat(daemon): publish the winning attempt as a pull request (#628)`.

### Task 7: Discard

**Files:**
- Modify: `crates/daemon/src/server/control/fanout.rs`, adding `fanout_discard`, and `control.rs` dispatch
- Test: `crates/cli/tests/fanout.rs`

**Interfaces:**
- Produces `fanout_discard(&self, fanout: Uuid, attempts: &[u8], confirm: Option<&str>) -> Outcome<Reply>`:
  - the **preview** returns `FanoutDiscardPreview`, with a token that is a SHA-256 over the listed items and their dirty/unmerged flags;
  - the **confirm** runs `git worktree remove --force` and `git branch -D` for each listed item. It never deletes the winner's branch. It closes the attempt thread and marks it `discarded`.

- [ ] **Step 1: Write the failing tests.**
  - `discard_removes_only_what_was_listed`: preview attempts 2 and 3, then confirm. Their worktrees and branches are gone; attempt 1 is untouched.
  - `discard_keeps_the_winners_branch`: after a pick, discarding attempt 1 removes its worktree but keeps branch `poimen/fanout-<8>-1`.
  - `changes_after_preview_are_refused`: add a file to attempt 2 after the preview, and confirm gives `conflict`.
  - `a_missing_worktree_is_skipped` (Review Focus 4): an attempt whose worktree is already gone is listed as missing and confirmed without error.
- [ ] **Step 2: Run** the tests and expect FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the tests: PASS.
- [ ] **Step 5: Commit** with `feat(daemon): discard fan-out attempts after confirmation (#628)`.

### Task 8: SDK and CLI `poimen fanout`

**Files:**
- Create: `crates/sdk/src/fanout.rs`, thin `ControlClient` wrappers in the style of `sdk/src/pulls.rs`, and `crates/cli/src/fanout.rs`
- Modify:
  - `crates/sdk/src/lib.rs`
  - `crates/cli/src/lib.rs`, adding a `"fanout" =>` arm next to `"pr"` (line 378) and a line in the top-level `USAGE`
- Test: `crates/cli/tests/fanout.rs`, with CLI-level cases

**Interfaces:**
- The usage strings are exactly the spec's CLI block. `parse_attempt(s: &str) -> Result<AttemptSpec, String>` handles `VENDOR[:ACCOUNT][@ROLE]`.
- Text output uses the TUI's table from Task 9 (`poimen_tui::fanout::lines`) at 80 columns. `--json` prints the reply under the CLI JSON contract.
- `pick` and `discard` follow `pr create`: in a terminal they show the preview and ask; outside one they print the token and require `--confirm TOKEN`.

- [ ] **Step 1: Write the failing tests.**
  - `parse_attempt_forms`: `claude` → vendor only; `codex:trabajo` → with account; `claude@reviewer` → with role; `codex:trabajo@reviewer` → all three; `""`, `":x"` and `"a@"` → `Err`.
  - `cli_start_show_cancel_json`: `poimen fanout start w1 --attempt complete --attempt complete -- task`, then `show --json` with 2 attempts, then `cancel`.
  - `cli_pick_requires_confirm_outside_a_terminal`: without a TTY, `pick ID 1` prints a token and exits non-zero; with `--confirm` it publishes.
- [ ] **Step 2: Run** the tests and expect FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test -p poimen-cli`: PASS.
- [ ] **Step 5: Commit** with `feat(cli): add poimen fanout (#628)`.

### Task 9: TUI `:fanout`

**Files:**
- Create: `crates/tui/src/fanout/mod.rs`, with the state, key handling and renderer, following `accounts_studio/mod.rs`
- Modify:
  - `crates/tui/src/commands.rs`: `"fanout" | "compare" | "race" => PaletteCommand::OpenFanout`
  - `crates/tui/src/focus.rs` and `crates/tui/src/backend.rs`: `Action::OpenFanout` and the overlay wiring, following `OpenAccountsOverlay` (backend.rs around lines 2371, 3750 and 4580)
  - `crates/tui/src/lib.rs`
- Test: `crates/tui/src/fanout/mod.rs` tests

**Interfaces:**
- Produces `pub fn lines(info: &FanoutInfo, width: u16, ascii: bool) -> Vec<String>`. It renders the comparison exactly like the spec's example at 80 columns, and adds the account, reason and check-duration columns at 140 or more.
- Produces `FanoutStudio::handle_key(&mut self, key: KeyEvent) -> FanoutEffect`. `FanoutEffect` is:
  - `Stay`, `Close`
  - `OpenChat(Uuid)`, `ShowDiff(u8)`
  - `PreviewPick(u8)`, `ConfirmPick(String)`
  - `PreviewDiscard(Vec<u8>)`, `ConfirmDiscard(String)`
  - `Cancel`, `Refresh`
  - `Start(FanoutStartForm)`
- Keys:
  - `j`/`k` move;
  - `Enter` opens the attempt in `:chat`;
  - `d` shows its diff;
  - `p` previews the pick, then `y` confirms and `n`/`Esc` cancels;
  - `x` does the same for discard;
  - `c` cancels the fan-out, `r` refreshes, `N` opens the new-fan-out form, and `?` shows help.

- [ ] **Step 1: Write the failing tests.**
  - `table_fits_80_columns`: with 3 attempts and long provider names, every line is at most 80 characters and ASCII when `ascii = true`.
  - `wide_table_adds_columns`: at 140 columns the header contains `account` and `reason`.
  - `cost_not_reported_is_a_dash`: `cost_micros: None` renders `-`.
  - `pick_needs_two_keys`: `p` gives `PreviewPick(1)`, and after the preview is applied, `y` gives `ConfirmPick(token)`. `Esc` gives `Stay` with no confirmation.
  - `palette_aliases_open_fanout`: `fanout`, `compare` and `race` all parse to `PaletteCommand::OpenFanout`.
- [ ] **Step 2: Run** `cargo test -p poimen-tui fanout` and expect FAIL.
- [ ] **Step 3: Implement** the studio and the wiring. The backend turns effects into `Fanout*` calls, and keeps the overlay fresh with a `FanoutGet` refresh every 2 s while it is open.
- [ ] **Step 4: Run** `cargo test -p poimen-tui` and `cargo clippy --workspace --tests -- -D warnings`: PASS.
- [ ] **Step 5: Commit** with `feat(tui): compare fan-out attempts in :fanout (#628)`.

### Task 10: Documentation and the full check

**Files:**
- Modify:
  - `docs/manual/README.md`: a new section, «Enviar una tarea a varios agentes (`poimen fanout`, #628)», under section 7b, plus a changelog row
  - `docs/architecture/fanout.md`: status line, plus two notes: `unknown_vendor` replaced `fanout_vendor_unsupported`, and the TUI refreshes every 2 s instead of using a `fanout` watch resource
- Obsidian: the [[Manual de uso de Poimen]] gets the same section, through the claude-obsidian transaction workflow (`transaction inspect`, then `apply --approved-plan-sha256`, then `lint` with `issues_found == 0`).

- [ ] **Step 1: Write the manual section**, in Spanish, matching the manual's style: what it is, the CLI block, the TUI keys, what pick publishes, what discard deletes, and the limits.
- [ ] **Step 2: Run** `cargo fmt --all --check`, `cargo clippy --workspace --tests -- -D warnings`, and `cargo test --workspace` after `cargo build -p poimen-netd --bin poimen-net`. All pass.
- [ ] **Step 3: Commit** with `docs(manual): document poimen fanout (#628)`.
- [ ] **Step 4: Update the Obsidian manual** through the transaction workflow; `lint` reports `issues_found: 0`.
