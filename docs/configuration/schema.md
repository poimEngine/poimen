# Configuration schema, version 1

A TOML document with `schema_version = 1`. The `config` crate parses it and returns validated values; unknown keys, a missing or unsupported version, wrong types and out-of-range numbers are rejected. Errors name the file and, where the key is known, the key. Examples are in `tests/fixtures/config/` (`minimal.toml`, `full.toml` and one `bad-*.toml` per rejected case).

| Key | Type | Unit and range | Default |
| --- | --- | --- | --- |
| `schema_version` | integer | must be `1` | required |
| `session.default_shell_profile` | string | name of a `shell_profiles` entry | none |
| `session.max_concurrent` | integer | sessions at once, `1..=256` | `32` |
| `agents.default_provider` | string | 1 to 64 letters, digits, `-` or `_` | none |
| `terminal.scrollback_lines` | integer | lines per terminal, `0..=1000000` | `10000` |
| `terminal.max_paste_bytes` | integer | bytes, `1..=16777216` | `262144` |
| `shell_profiles.<name>.program` | string | non-empty path, no NUL | required |
| `shell_profiles.<name>.args` | array of strings | passed one by one, never joined into a shell string | `[]` |

Profile names use 1 to 64 letters, digits, `-` or `_`.

## Not decided here

Which provider ids are supported is checked when profiles and agents are configured (#19). Which scopes may set which keys, and how a project file may tighten a user limit, is the resolution step (#18); this document describes a single file.
