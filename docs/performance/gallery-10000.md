# Patterns Studio gallery at 10,000 entries

The acceptance timer runs from the public `P` key in navigation mode until the terminal shows both `aaa-graph` and `item-00001`. Search must show the project result `item-09999` and remove the previous graph. Each repetition uses a fresh daemon, project and ordinary shell. The harness imports all 10,000 project files through the real library, restarts the daemon, and drives the TUI in detached tmux. The warm-open threshold is 100 ms for **each** observation.

## Results

All 16 warm opens finished in under 100 ms on NixOS x86-64 with an Intel Core i9-13900H, tmux 3.7b and Rust 1.96.1. Each terminal size had two fresh repetitions, eight warm opens and six warm searches. With these sample sizes, nearest-rank p95 equals the slowest observation.

| Terminal | Warm open p95 on `696b4d6` | Warm open p95 on this build | Warm search p95 | Cold visible opens | Opens ≥100 ms when warm |
|---|---:|---:|---:|---:|---:|
| 80×24 | 1,372.71 ms | 58.98 ms | 20.20 ms | 979–993 ms | 0/8 |
| 160×48 | 1,521.54 ms | 30.30 ms | 18.59 ms | 934–1,108 ms | 0/8 |

The previous gallery figures come from `docs/canvas/library-installed.json` in the benchmark repository pinned below. The `studio` control in the new record uses the older file-based implementation at `146d1c6`. Compare the `library-ui` rows to measure the visible indexed gallery.

The original benchmark stopped after nine cases, including every visible-gallery measurement. The remaining indexed CLI case ran separately with `--only indexed --runs 1`. Both runs used identical binaries, harness scripts, host configuration and probe count. The record preserves the restart timestamp and repetition mapping under `resumed`, omits local path prefixes and uses the harness’s `evaluate` function on the combined ten cases. All thresholds passed on that combined record. The CLI warm first-page p95 was 7.50 ms. The sampler saw zero fixture-adapter RSS after browsing in every case.

## Implementation

The SDK negotiates `flow_gallery`. The daemon returns up to 16 current heads per page, the matching count, the scope revision, and the rank of an optional named selection. The rank lets a task open a saved flow beyond the first page. Search covers names, roles, tags and summaries. Studio combines project, personal and bundled scopes in precedence order. Within each scope it orders event-driven graphs first and then sorts by name.

Studio keeps a 48-row navigation window. Only the selected document goes through SDK source download, TOML draft creation and layout. Across overlay closes it caches up to 16 metadata pages and two clean previews for the active workspace, daemon socket and project. It checks cached pages through the SDK change cursor. A mutable draft and its undo history belong to the editor that opened it.

On Linux, Studio subscribes to changes before its first reconciliation. It passes changed filenames to the daemon's existing lookup and import path. Directory replacement, event overflow, a failed watch or failed reconciliation triggers a full refresh. The first open can still take about a second for a large directory. Platforms without the Linux watcher use a full reconciliation. Older daemons use the negotiated legacy library path. Standalone file-based Studio remains available.

## Reproduction

Use the editor worktree at base `9b51a648e5b93f972e39d027e20f48647f2f7e43` with these changes. The benchmark harness is `poimen-bench` at `4a2b484e3658b79ba833c6c6bab55720315c9015`. Place that checkout at `../bench` and run the commands from the Core repository. The [raw record](gallery-10000.json) includes executable and driver hashes, host load, timings, threshold misses and process observations.

```sh
export CARGO_TARGET_DIR="$PWD/target/editor-test"
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
# Build the older Studio control once if it is not already cached.
if [ ! -x ../bench/target/products/studio-146d1c6 ]; then
  bash ../bench/canvas_bench/build-product.sh "$PWD" 146d1c6712dd5e5ab0591fc496106dde70ae0a09 dev
  cp ../bench/target/products/146d1c6712dd5e5ab0591fc496106dde70ae0a09-dev ../bench/target/products/studio-146d1c6
fi
cargo build --offline --locked -p poimen-cli
cp "$CARGO_TARGET_DIR/debug/poimen" target/gallery-final-poimen
pin=$(git ls-files -co --exclude-standard -z -- Cargo.toml Cargo.lock rust-toolchain.toml crates tests |
  LC_ALL=C sort -zu | xargs -0 sha256sum | sha256sum | cut -d' ' -f1)
PYTHONDONTWRITEBYTECODE=1 python3 ../bench/canvas_bench/run.py library \
  --poimen-bin "$PWD/target/gallery-final-poimen" --source-pin "9b51a64+sha256:$pin" \
  --studio-bin "$PWD/../bench/target/products/studio-146d1c6" \
  --studio-pin 146d1c6712dd5e5ab0591fc496106dde70ae0a09 \
  --build-profile dev-debug0 --product-toolchain rustc-1.96.1 \
  --runs 2 --probes 3 --gate --out-json target/gallery-final.json
```

## Regression checks

These commands ran against an isolated test state directory and offline provider fixtures.

```sh
export CARGO_TARGET_DIR="$PWD/target/editor-test"
export XDG_STATE_HOME="$PWD/target/canvas-test-home/state"
cargo test --locked --offline -p poimen-tui --test changes_and_tasks --test patterns_studio --test ops_studio -- --nocapture
cargo test --locked --offline -p poimen-daemon --lib store::
cargo test --locked --offline -p poimen-sdk --tests
cargo test --locked --offline -p poimen-protocol --features schema --test schema
cargo test --locked --offline -p poimen-cli --test agent_turns accounts::canvas_
cargo test --locked --offline -p poimen-cli --test event_pattern_runs
python3 tests/flows/demand_driven.py "$PWD/target/gallery-final-poimen" --relations --library
python3 tests/flows/native_threads.py "$PWD/target/gallery-final-poimen" restart
python3 tests/flows/native_threads.py "$PWD/target/gallery-final-poimen" cancel
```

The task and library regression covers a personal pattern, project override, deletion, restore, rename, task lookup on a later page, paging in both directions, and a rejected search retaining the selected draft. Between gallery opens it creates, rewrites, renames and deletes external files, including a same-length edit on the same inode. The store regression covers old metadata backfill, event-first ordering, anchored rank, role search, scope isolation and tombstones. A separate 80×24 PTY smoke test browsed and searched using a daemon at `696b4d6` that advertises only the older library capability. In another 80×24 PTY, the new-pattern form created a project flow from the 65th template by name and preserved its identifying description.

Ten browse-and-select cycles against the daemon produced zero worker sessions and zero fixture adapter starts. The authoring tests cover invalid source recovery, ordered undo, formatting-preserving graph edits, named ports, compiler-backed wiring and agreement between manual and proposed edits. On the 140×40 Ratatui backend, the 128-node, 512-edge graph measured 2.64 ms p95 for selection and paint and 0.43 ms mean for full relayout. The native restart fixture recovered three threads and completed six admitted turns. The cancellation fixture reattached after a daemon restart and verified that the stopped native attempt stayed stopped. The library restart fixture recovered the pinned revision after source deletion.

The stock `cargo test --locked --offline -p poimen-cli --test canvas_bindings` fails on both this build and the unmodified base. Its v3 reviewer requests a deny ceiling for Codex, and its fixture does not configure a matching ACP mode. The daemon returns the preflight diagnostic `unsupported_native_mode` and the test subsequently indexes `plan.nodes`. A separate replay using the fixture’s Codex executable as the native backend and an explicit deny mode passed the remaining assertions, including the cross-provider input routes and immutable-revision launch. The checked-in fixture remains with the bindings lane.
