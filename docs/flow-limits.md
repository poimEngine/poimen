# Flow limits

Set these values in the TOML configuration under `[flow]`. A project may tighten any numeric user ceiling and disable demand-driven scheduling. Inspect the effective configuration with `poimen config show` or the source of one value with `poimen config explain flow.max_ready`.

| Setting | Default | Inclusive range | Unit |
|---|---:|---:|---|
| `demand_driven` | false | false, true | opt in to demand-driven launches |
| `max_ready` | 128 | 1 to 65,536 | ready tickets |
| `max_concurrent` | 4 | 1 to 1,024 | simultaneous admissions |
| `topic_ttl_secs` | 3,600 | 1 to 2,592,000 | seconds |
| `max_attempts` | 3 | 1 to 64 | attempts per ticket |
| `max_turns` | 32 | 1 to 4,096 | turns per agent |
| `stream_buffer_bytes` | 65,536 | 1,024 to 16,777,216 | bytes per stream |
| `artifact_quota_bytes` | 1,073,741,824 | 1,024 to 1,099,511,627,776 | bytes of artifacts |
| `retention_days` | 30 | 1 to 3,650 | days of history |

A new run freezes its attempt ceiling. A lower node-specific limit still applies. Legacy runs keep their authored retry budget unless the operator explicitly configures a ceiling.

Topic lifetime starts when a run reaches a terminal state. The collector removes up to 128 delivered message rows per transaction. A pending group lease keeps its unread offsets, and a paused run retains its topics. Pre-existing runs retain their original policy. The durable recovery journal has a separate retention lifecycle.
