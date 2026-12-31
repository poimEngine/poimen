# Run an agent workflow from the terminal

Use a saved flow when several agents need to collaborate on a task or repeat a review. The flow document defines who produces each input and which agent consumes it. The local daemon owns the saved revision, execution state and recovery. The terminal and desktop edit the same document.

## Open and edit a flow

1. Start `poimen tui` inside the project. Open the task view and press `P` to select a flow for the current task. Use `/` to search the library. Personal flows are available across local workspaces. Project overrides live in `.poimen/patterns`.
2. In Patterns Studio, press `b` for the dotted canvas. Arrow keys pan. Shift and an arrow move the selected node. Press `c` on the source and target and choose the ports to connect. Press `M` to inspect the selected node in the TOML source. The graph and source share undo history.
3. For a proposed edit, press `P` inside Studio, select a configured account and review the outgoing text. Press `S` to send, inspect the diff, then `A` to apply it to the draft. Press `w` to save a revision. The run starts only after a separate review and confirmation.

The CLI can also save, duplicate, restore and delete revisions. A stale save reports a conflict so both edits can be reviewed. [Flow library commands](../flow-library.md)

```mermaid
sequenceDiagram
    actor User
    participant Studio as TUI or desktop
    participant Library as Local flow library
    participant Runtime as Local daemon
    participant Host as Admitting host
    User->>Studio: Edit graph or apply a reviewed proposal
    Studio->>Library: Save against the previous revision
    Library-->>Studio: Immutable revision
    User->>Studio: Select task and review run
    Studio->>Runtime: Preview the pinned revision and bindings
    Runtime-->>Studio: Accounts, models, permissions and routes
    User->>Studio: Confirm this review
    Studio->>Runtime: Start with the review fingerprint
    Runtime->>Host: Offer a ready node
    alt Host admits the work
        Host-->>Runtime: Receipt and scoped outputs
    else Capacity unavailable
        Runtime-->>Studio: Queued ticket and reason
    end
```

## Choose where each agent runs

A node specifies its role, model requirements, skill requirements and maximum permissions. The operator selects accounts on the current machine. Review the selected model, effective tool permissions and data crossing provider boundaries before confirming. A change to the reviewed inputs requires another confirmation. Keep an interactive shell beside the chat with `F6` to move focus, `F7` to detach the chat, `F8` to reopen it and `F9` to view accounts. Available sign-in methods depend on the adapter. [Native accounts and billing](../providers/native-accounts.md)

The daemon queues a node until its inputs are ready and the governor admits the work. Open the run in Ops Studio to inspect waiting inputs, approvals, the owning thread and its output. Reopening a running flow uses its pinned revision even if its library entry has since changed or been deleted. [Run inspection and recovery](../formats/relationship-runtime.md) · [Admission and storage budgets](../flow-limits.md)

## Share a flow

Pair and authorize the other device, grant the relevant library scope, then synchronize. A receiving machine can reopen an already synchronized revision offline. Offline edits can retain two heads for review. Account credentials and profile paths stay on the machine where the operator configured them. Granting another device permission to read a flow is separate from authorizing it to run an agent. [Pairing, grants and replication](../flow-library.md)

## Exercise a local build

The following fixture uses temporary account profiles and controlled provider adapters. It starts real daemon processes, drives a reviewed multi-agent run, and exercises restart and cancellation. Each invocation creates its own temporary workspace.

```sh
cargo build --locked -p poimen-cli --bin poimen
python3 tests/flows/native_threads.py target/debug/poimen
python3 tests/flows/native_threads.py target/debug/poimen restart
python3 tests/flows/native_threads.py target/debug/poimen cancel
```
