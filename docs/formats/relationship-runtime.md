# Runtime contract for #592

Pin the validated Flow v3 revision and call `poimen_config::patterns::compile_relationship_plan(&flow, &config)`. The resulting `RelationshipPlan` is deterministic and contains only executable agents. Use the pinned node's role, permission ceiling, attempt limit and timeout at admission. Config validation requires a delegating role to have `can_spawn`.

- Evaluate `activation[node].eligible(event, received)` only for a dormant node. Persist the eligible transition once per run and node. The coordinator waits for explicit run start. Each other agent waits for every listed port. A selected alternative compiles to exactly one named port.
- Index deliveries by run, destination and input. Match event, source node, output port, format and channel. A delegation requires an owner assignment with a scoped payload and attempt identity. A feed requires an accepted message, structured value or artifact reference.
- On successful child completion, deliver `reports[child]` to its owner attempt. This route has no activation input. Replayed completion cannot start the owner.
- A consultation is a correlated side conversation between eligible peers. Scope its counter to run and directed node pair across attempts. Persist the request ID, one-based iteration and deadline before sending. A duplicate request reuses the receipt. Match the reply to the request ID. Pause on timeout or `IterationLimit`; neither result releases an input. Cancellation wins over late replies.
- Legacy executors call `require_supported_version(VERSION_V2)` before launch. Until the runtime consumes this plan, v3 supports validation and preview only. Opening, compiling and reading notes allocate zero workers.
