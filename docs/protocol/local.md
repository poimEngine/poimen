# Local session control protocol, version 1

Transport-independent: the same messages run over a Unix socket, an SSH tunnel or a private network. Types live in `crates/protocol`; fixtures for every message are in `tests/fixtures/protocol/`.

## Framing

A frame is a 4-byte big-endian length followed by that many bytes of UTF-8 JSON. The payload limit is 64 KiB (`MAX_FRAME_LEN`). The length is checked before any buffer is allocated. A frame over the limit cannot be skipped safely, so the receiver sends `frame_too_large` and closes the connection. Terminal bytes will use their own channel and are not part of this protocol.

## Handshake

The first request on a connection is `hello` with the versions the client speaks. The daemon answers `hello_ok` with the highest version both sides support, or `error` with `unsupported_version`. Any other request before `hello` gets `handshake_required`.

## Requests and responses

Every request carries a client-chosen numeric `id`; the response echoes it. Requests: `hello`, `create`, `list`, `inspect`, `attach`, `detach`, `stop`. Session ids are strings such as `s42`. An unknown `type`, a malformed id or a missing field is `invalid_request`.

Errors: `unsupported_version`, `handshake_required`, `invalid_request`, `frame_too_large`, `unknown_session`, `permission_denied`, `invalid_state`, `internal`. Every error has a stable `code` and a human-readable `message`; clients match on `code`.

## Which operations can be retried

| Request | Retry after a lost reply | Why |
| --- | --- | --- |
| `hello`, `list`, `inspect` | Yes | Read-only |
| `attach` | Yes | The daemon answers `invalid_state` if the client is already attached; treat that as success |
| `detach` | Yes | Detaching an absent client is a no-op |
| `stop` | Yes | A second stop on a stopping session is accepted |
| `create` | **Only with the same request `id` on the same daemon** | Creating twice starts two processes. Deduplication by request id is specified in poimen#61 and is not implemented yet; until then a client must `list` before retrying |

## Not covered yet

Authorization of writers and observers (#27), terminal output streaming (#50) and input (#26) are separate. This version defines no message for them.

### Optional v1 policy probe

After `hello`, a client can probe the daemon's governor. The request uses positive `u32` values in MiB. They describe a worker on an empty synthetic host with total and available memory equal to the budget. The daemon calls `ResourceGovernor::admit`. The governor may record the decision in its audit log. The probe creates no queue entries, sessions or reservations.

```json
{"id":2,"type":"policy_probe","estimate_mib":64,"budget_mib":1024}
```

```json
{"id":2,"type":"policy_probe","active":"community","decision":"allow","reason":null}
```

`decision` is `allow`, `queue` or `deny`. The latter two include a reason string. `compiled` is added by the client when printing JSON. Prior requests and replies are unchanged. Older daemons can reject the unknown request. Treat this as a failed probe, never as permission to launch. Downstream Rust consumers matching either enum exhaustively need a new arm.
