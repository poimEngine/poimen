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

### Grant recovery

The daemon reserves each grant ID in `state.db` before contacting the
holder. Only a holder acknowledgement makes the grant active. Revocation
records the intent first and reports success after the holder confirms.
After a daemon restart the live holder retains its access table. The
daemon withdraws interrupted grants and finishes pending revocations for
adopted sessions before accepting clients. A failed withdrawal remains
pending. A repeated delivery cannot clear a revocation or change a role.

This covers a daemon restart with the same runtime directory and database.
Grants from earlier versions that only held them in RAM cannot be recovered.
End those sessions before upgrading if they have outstanding grants.
