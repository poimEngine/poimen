# Configuration schema, version 1

A TOML document with `schema_version = 1`. The `config` crate parses it and returns validated values; unknown keys, a missing or unsupported version, wrong types, invalid colors, colliding keymaps and out-of-range numbers are rejected. Errors name the file and, where the key is known, the key. Examples are in `tests/fixtures/config/` (`minimal.toml`, `full.toml` and one `bad-*.toml` per rejected case).

| Key | Type | Unit and range | Default |
| --- | --- | --- | --- |
| `schema_version` | integer | must be `1` | required |
| `session.default_shell_profile` | string | name of a `shell_profiles` entry | none |
| `session.max_concurrent` | integer | sessions at once, `1..=256` | `32` |
| `validation.mode` | string, user scope only | `"strict"`, `"adaptive"` or `"explicit"` for `poimen validate` | `"strict"` |
| `validation.workers` | integer, user scope only | workers per job, `1..=65535`, required only in explicit mode and forbidden otherwise | omitted |
| `validation.max_concurrent` | integer, user scope only | simultaneous jobs, `1..=65535`, required only in explicit mode and forbidden otherwise | omitted |
| `agents.default_provider` | string | 1 to 64 letters, digits, `-` or `_` | none |
| `terminal.scrollback_lines` | integer | lines per terminal, `0..=1000000` | `10000` |
| `terminal.max_paste_bytes` | integer | bytes, `1..=16777216` | `262144` |
| `threads.quota_mib` | integer, user scope only | MiB that all the conversations can take on disk, `1..=1048576`. Read when the daemon starts | `256` |
| `threads.permission_ceiling` | string (user scope only) | the most that any conversation can do: `"deny"`, `"ask"`, `"edit"` or `"full"`. With a limit, the `acp_mode` of each vendor also has to be in its `acp_modes` | `"full"` |
| `shell_profiles.<name>.program` | string | non-empty path, no NUL | required |
| `shell_profiles.<name>.args` | array of strings | passed one by one, never joined into a shell string | `[]` |
| `tui.sidebar_open` | bool | show sidebar on startup | `true` |
| `tui.sidebar_width` | integer | columns, `16..=60` | auto (`22`/`28`) |
| `tui.border_style` | string | `"rounded"`, `"plain"` or `"ascii"` | `"rounded"` |
| `tui.ascii_only` | bool | disable colors and Unicode box drawing | `false` |
| `tui.show_top_bar` | bool | show top status bar | `true` |
| `tui.show_footer` | bool | show bottom key-hint / clickable action bar | `true` |
| `tui.attention_notify` | bool | terminal notification (OSC 9) when an agent you are not looking at starts waiting; it carries only the pane's name | `true` |
| `tui.mouse` | bool | enable clickable mouse support in TUI (panes, sidebar, action bar, and inner app forwarding) | `true` |
| `theme.preset` | string | `"dark"`, `"light"` or `"ansi"` | `"dark"` |
| `theme.<slot>` | string | `#RRGGBB` hex override (`bar_bg`, `bar_fg`, `accent_pty`, `accent_nav`, `accent_prefix`, `border_inactive`, `selection_bg`, `selection_fg`) | from preset |
| `keymap.prefix` | string | `ctrl-<a-z>` or `ctrl-space` (`ctrl-c` forbidden) | `"ctrl-b"` |
| `keymap.<action>` | string | single key after prefix (`new_session`, `detach`, `toggle_sidebar`, `focus_nav`, `next_session`, `prev_session`, `stop_session`, `reload_config`, `split_vertical`, `split_horizontal`, `next_pane`, `zoom_pane`); no collisions allowed | `n`, `d`, `b`, `tab`, `j`, `k`, `x`, `r`, `v`, `s`, `o`, `z` |
| `vendors.<name>` | table (user scope only) | custom agent CLI (`command`, `args`, `default_model`, `model_flag`, `skills_mode`: `"native"`/`"instructions"`/`"prompt"`, `acp_mode`, `acp_modes`, `disabled`). `acp_mode` marks an agent that speaks the Agent Client Protocol and names the permission mode that it uses unless another one is chosen, as the agent calls it. `acp_modes` is a table that says what the agent calls each level: `deny`, `ask`, `edit` and `full`. A level that is missing is not offered. Such a vendor cannot run in a terminal: use it with `poimen thread` or `:chat`. Forbidden in project `.poimen/config.toml`. | built-ins: `claude`, `codex`, `gemini` |
| `roles.<name>` | table | agent role (`vendor`, `model`, `fallback`, `must_differ_from`, `worktree`, `can_spawn`, `resource_role`: `"lead"`/`"active"`/`"worker"`/`"idle"`, `permission_ceiling`: `"deny"`/`"ask"`/`"edit"`/`"full"`, `read_only_default`: bool, `skills`, `prompt`). Project files may only tighten permissions, never widen them. | built-ins: `brain`, `coder`, `reviewer`, `auditor`, `tester`, `researcher`, `docs`, `architect` |
| `skills.global` | array of strings | user settings only, skill names attached to every role | `[]` |
| `skills.disabled` | array of strings | skill names excluded from every role | `[]` |
| `skills.auto_detect_language` | bool | auto-attach `lang-rust`/`lang-ts`/`lang-python`/`lang-go` from repo manifests | `true` |
| `machines.<name>` | table (user scope only) | remote Poimen peer over private WireGuard VPN (`address`: private VPN IP only — public IPs rejected, `port`, `role`: `"hub"`/`"spoke"`, `user`, `wireguard_iface`, `remote_poimen_bin`). Forbidden in `.poimen/config.toml`. | `{}` |
| `patterns.<name>` | table | reusable multi-role pattern (`description`, `steps`: array of `{ role, task_hint }`) | built-ins: `feature-flow`, `bugfix-fast`, `audit-hardening` |
| `plugins.<id>.enabled` | bool, user TOML only | ask to turn a plugin on; not an approval (see [plugins](plugins.md)). Forbidden in `init.lua` and `.poimen/config.toml` | `false` |
| `worktree.timeout_secs` | integer | default timeout in seconds for worktree scripts (`1..=3600`). Project files may tighten, never raise above user limit | `300` |
| `worktree.<setup\|run\|cleanup>` | table (`program`, `args`, optional `timeout_secs`) | lifecycle scripts for Git worktrees (`P70`). Project scripts never run until the operator approves their SHA-256 fingerprint (`poimen worktree approve`); changing config or referenced repo files invalidates approval. Scripts run in managed sessions with memory admission and process cleanup. `cleanup` refuses worktrees with unsaved changes or unpublished commits. | none |

Profile names use 1 to 64 letters, digits, `-` or `_`. Generate a starter file with `poimen config init` and inspect effective values with `poimen config show`.

## Neovim-style Lua layer (user scope only)

An optional `~/.config/poimen/init.lua` file is evaluated after `config.toml` at user scope only (generate a starter with `poimen config init --lua`). It accepts `poimen.setup({ ... })` calls and/or a returned Lua table using the same validated fields (`session`, `validation`, `agents`, `terminal`, `shell_profiles`, `tui`, `theme`, `keymap`, `vendors`, `roles`, `skills`). Project files (`.poimen/`) never execute Lua and cannot define `[vendors]`.

### SSH machine fields

Use ASCII letters, numbers, underscores, dots or hyphens for `user` and
`wireguard_iface`. Names cannot start with a hyphen or be `.` or `..`.
`remote_poimen_bin` accepts a single executable name or a slash-separated
path with the same component rules, for example `/opt/bin/poimen`.
Use a path without spaces or shell expressions. Poimen passes the login
separately with `-l` and terminates options before the private IP address.

## Skill files and scope

Each `SKILL.md` must be a regular UTF-8 file of at most 64 KiB including frontmatter. Symbolic links are rejected at the managed configuration, skills, skill directory and file levels. A project may override an ordinary skill. A global skill comes from the built-in or user catalog and cannot be replaced by a project.

Use `poimen skill global NAME` for a reviewed user skill. A project's `.poimen/skills/_global` and `[skills].global` are rejected. The project may disable additional skills. It cannot remove a user exclusion or re-enable language detection disabled by the user. Run `poimen config check` in the project directory before starting agents.
