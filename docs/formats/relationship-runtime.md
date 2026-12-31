# Runtime contract for #592

Pin the validated Flow v3 revision and call `poimen_config::patterns::compile_relationship_plan(&flow, &config)`. The resulting `RelationshipPlan` is deterministic and contains only executable agents. Use the pinned node's role, permission ceiling, attempt limit and timeout at admission. Config validation requires a delegating role to have `can_spawn`.

- Evaluate `activation[node].eligible(event, received)` only for a dormant node. Persist the eligible transition once per run and node. The coordinator waits for explicit run start. Each other agent waits for every listed port. A selected alternative compiles to exactly one named port.
- Index deliveries by run, destination and input. Match event, source node, output port, format and channel. A delegation requires an owner assignment with a scoped payload and attempt identity. A feed requires an accepted message, structured value or artifact reference.
- On successful child completion, deliver `reports[child]` to its owner attempt. This route has no activation input. Replayed completion cannot start the owner.
- A consultation is a correlated side conversation between eligible peers. Scope its counter to run and directed node pair across attempts. Persist the request ID, one-based iteration and deadline before sending. A duplicate request reuses the receipt. Match the reply to the request ID. Pause on timeout or `IterationLimit`; neither result releases an input. Cancellation wins over late replies.
- Project and user limits default to eager v2 execution. Set `[flow]
demand_driven = true` in the user TOML, then start a saved v3 graph with `poimen pattern run <name> <goal> --workspace <id> --confirm`. For a saved v3 graph, Patterns Studio sends the library item ID, revision, task and request ID to the daemon. Retrying a confirmed start reuses its request ID. The older managed `pattern start` command accepts v1/v2 graphs.

## Work from a task in Patterns Studio

Press `P` in the task view, search with `/`, then press Enter on the gallery selection to remember the pattern for that task. In the Guide (`g`), check its scope, revision, account bindings and most recent recorded workspace use. From a personal pattern, `w` shows the project override destination before saving. Use `D` to delete an override and `R` to restore its retained revision.

Press `b` for the dotted canvas. Arrows pan, Shift–arrows move the selected agent, `+` and `-` zoom, and `f` fits the graph. Use `c` on the source and target to select the connection and its ports. Submitting an existing connection removes it. Press `M` to jump to the selection in TOML, then `i` to type. Ctrl–Z and Ctrl–Y traverse the same edit history in both views.

In Studio, `P` opens an assistant proposal. Select an account, review the outgoing prompt, then press `S` to send it. Review the returned diff and press `A` to apply it to the draft. Save with `w`; `r` opens the explicit run form.

## Inspect and complete a run

`poimen pattern status <run-uuid> --workspace <id>` returns admission tickets, holders, and named routes. Each route identifies its producing node and output, receiving node and input, channel, and format. The SQLite transaction for launch pins the authored graph, installs all subscriptions and queues only the coordinator. Editing a source file leaves that run attached to its saved graph.

In the TUI run view, `[` and `]` select a member. Press `o` for its conversation or terminal, `A` for accepted artifact evidence, or `P` to edit a future revision seeded from the running graph. Press `x`, then `y`, to stop outstanding work.

Inside a worker, `poimen agent coord task-context` exposes its route descriptors. Publish a JSON envelope on the declared output topic. For example, a correction question on a text port can carry `{"format":"text","value":"Which field failed?"}`. Structured ports carry an object or array. Artifact ports carry a UUID reference. Resolve artifact content through the authorized artifact store. An actor can consume its declared inputs and produce its own declared outputs.

A reply includes the UUID of its request as the routing key. The daemon records the request deadline, rejects unexpected or late replies, and stops admission when a consultation times out or exhausts its iteration budget. A replay with an identical message UUID, body and routing key reuses its receipt. A node publishes each required output and its report before calling `poimen agent coord report-done --summary <text>`. This releases a completed child's holder. The coordinator can finalize after all child completions and outstanding replies.

Run the two offline PTY scenarios with a locally built CLI:

```sh
python3 tests/flows/demand_driven.py target/debug/poimen
python3 tests/flows/demand_driven.py target/debug/poimen --relations
```

### Inspect a running node

In the Runs panel, use the bracket keys to select a member. Press `o` to open the thread that owns the selected attempt and `A` to see its accepted outputs. A permission request or provider reset updates the live map. A stopped attempt keeps its chat and prior evidence available for inspection.

`poimen pattern observe RUN --workspace W` returns up to twelve changed members and a cursor. Pass `--after CURSOR` before the workspace flag to continue polling. Reconnect with the last cursor or start at zero to reconstruct the map. `poimen pattern evidence RUN MEMBER --workspace W` returns up to eight accepted output previews. Native delivery references identify their thread turn, attempt, and content digest. Eviction of a retained topic message removes its delivery reference. A completed native attempt retains its completion summary with its own digest.
