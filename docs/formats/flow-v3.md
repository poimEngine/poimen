# Flow v3 authoring format

Set `version = 3` for a relationship graph. TOML and JSON share the same fields. The [branched example](../../tests/fixtures/flows/relationships-v3.toml) delegates a brief to a coder and sends it to a tester. Review waits for both outputs. Inspect the exact activation and delivery rules offline with the following command.

```sh
poimen pattern plan tests/fixtures/flows/relationships-v3.toml --revision example -- "Review the change"
```

## Nodes and ports

The coordinator is the single run-start node. Every other agent needs a directed activation path from it. Each node retains its stable ID, role, position, execution limits and role restrictions. The primary output port is named `result` and its type is `output` (default `text`). Declare additional named ports in `outputs` and delivery destinations in `inputs`, each as a list of `{name, format}`. Port names are unique within a direction. Types match exactly, including the schema identifier.

| Channel | Port formats | Payload |
| --- | --- | --- |
| Message | `text`, `markdown` | A scoped message |
| Artifact | `file`, `diff`, `pr`, `issue` | A reference to an artifact |
| Structured | `json`, `json:<schema-id>`, `table/v1` | A value of the declared format |

The compiler derives the channel from the format. A schema ID uses the legacy format identifier alphabet. The entire format is at most 128 bytes.

## Relations and joins

| `relations[].kind` | Required fields | Scheduling rule |
| --- | --- | --- |
| `delegates` | `from`, `output`, `to`, `input` | An explicit task assignment supplies the parent's named output to the child's named input. The child has one delegating owner. Its existing timeout and attempt bounds apply. |
| `feeds` | `from`, `output`, `to`, `input` | Acceptance of the producer's typed output supplies the target port. |
| `reports` | `from`, `output`, `to` | Successful child completion delivers its named result to the owning attempt. The default for each delegation returns the child's `result`. An explicit reverse route overrides the result port. A report never restarts the parent. |
| `consults` | `from`, `to`, `request_output`, `reply_output`, `max_iterations`, `timeout_secs` | A correlated peer turn carries the requester's output and returns the peer's output. A directed pair has a per-run budget of 1–32 requests and a per-request deadline of 1–7200 seconds. Exhaustion pauses for intervention. A reply completes the side conversation. |

Use `join = {kind = "all"}` (the default) to wait for every input. Use `join = {kind = "selected", input = "patch"}` to pin one of two or more wired alternatives in the saved revision. Earlier arrival on another input has no effect. Each declared input has exactly one producer. A delegated child must include its assignment in the effective join. All declared feed and delegation paths must be acyclic.

Store annotations in `notes` with a unique `id`, printable `text` up to 1024 bytes, and optional `position = {x, y}`. Notes have no role or ports and are excluded from the executable plan.

## Validation and compatibility

The 1 MiB document budget, 128 total agents and notes, and 512 relations apply. Flow v3 uses the DAG kind. Legacy edges, topic subscriptions and replica groups have their own v1/v2 execution rules. Existing documents retain their versions on export. Ordered config templates retain their original step sequence.

`Flow::diagnostics()` and config validation return severity, code, message and field path. For example, a mismatched producer appears at `relations[2].input` with `incompatible_format`. Other structural codes include `missing_producer`, `unknown_output`, `invalid_join`, `dependency_cycle`, `unreachable_required_node`, `invalid_report_owner` and `invalid_consult_limit`. Role validation reports `delegation_forbidden` when the source role lacks delegation rights. Unknown wire variants and fields fail deserialization. Unknown versions report `unsupported_version`; v3 relations labeled as v1/v2 report `requires_v3`.

Read and preview require no daemon. Existing launchers reject v3 before dispatch. Clients must preserve the version on exchange and advertise or check supported execution semantics before starting a run. See the [runtime handoff](relationship-runtime.md).
