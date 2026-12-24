# Resolving configuration

Poimen loads four layers in order. Built-in defaults come first, followed by user TOML, optional user Lua and project TOML.

| Layer | Path | May set |
| --- | --- | --- |
| Defaults | built in | everything |
| User | `$XDG_CONFIG_HOME/poimen/config.toml`, or `~/.config/poimen/config.toml` when `XDG_CONFIG_HOME` is unset or not absolute | everything, including `shell_profiles`, `tui`, `theme` and `keymap` |
| User Lua | `<root>/poimen/init.lua` | dynamic user-only overrides (`poimen.setup({ ... })` or returned table) on top of `config.toml`, except `plugins` |
| Project | `<workspace>/.poimen/config.toml` | `session.default_shell_profile`, `agents.default_provider`, lower values for `session.max_concurrent`, `terminal.scrollback_lines` and `terminal.max_paste_bytes`, scoped role and skill settings, and new pattern names |

A project file can tighten a limit but not raise it above the user value (or the built-in default when the user sets none). It cannot define shell profiles, cannot execute Lua, cannot configure `plugins` or `threads`, and cannot override `tui`, `theme` or `keymap`: executables, scripts, UI presentation and keybindings are trusted at user scope only, and a project may only select a profile the user already approved. Anything else is rejected with the file, the key and the reason.

`resolve` returns the final values and, for each key, the source that won (`Default`, `User(file)` or `Project(file)`). `shell_profiles` records the last user file that contributed profiles.

Poimen combines shell profiles by name. If `config.toml` defines `plain` and `init.lua` adds `login`, both remain available. If Lua redefines `plain`, the new profile replaces the entire previous entry, including its arguments. A project may select either name as its default but cannot redefine either program.

## Project roles and team patterns

A project may add a new role or a new pattern under its own name. Built-in and user-defined patterns keep their names and steps. For an existing role, a project may add skills, require additional capabilities and tighten permissions. It cannot change the role prompt, switch an existing `must_differ_from` target or turn off an enabled `worktree`. The user can set these fields in personal TOML or Lua.

To migrate a conflicting project file, use the key from `poimen config check`. Move personal overrides to the user file, or give the project role or pattern a distinct name and update its references. Review any existing project copies of personal prompts. Editing skills now updates the skill list alone and leaves previous entries intact. When creating or importing project roles, Poimen resolves the proposed file before saving. A failed import keeps the previous document.

## File safety

| Path | Required |
| --- | --- |
| Configuration root (`$XDG_CONFIG_HOME` or `~/.config`) | a directory owned by the current user, following symlinks. **Its mode is not checked**: a plain `mkdir` under `umask 0002` gives `775` on systems with user-private groups, and that is normal (poimen#69) |
| `<root>/poimen/` and `config.toml` | real directory or regular file (no symlinks), owned by the current user, **not writable by group or others**, file at most 64 KiB |
| Project file | regular file (no symlink), at most 64 KiB |

The user file can define programs, so group-writable copies are refused even when the group is private. The error says what to run, for example ``run `chmod go-w ~/.config/poimen` ``. A file you create by hand under `umask 0002` is `664` and needs that `chmod` once.

The caller passes the current user's effective id; this crate has no operating-system dependency (see `docs/architecture/workspace.md`).

## Reloading

`Current` holds the configuration in use. `reload` re-reads the files and replaces it only when the result is valid; on any error the previous configuration stays in place and the error is returned.

## Not covered yet

- Keys that relax a confirmation do not exist in schema version 1, so there is nothing to forbid in project files yet. When one is added it needs a rule here and a test.
- Profile selection snapshots and provider validation are #19.

### Lua evaluation limits

Each load starts a fresh Lua 5.4 interpreter with an 8 MiB Lua heap,
a 250,000-instruction budget and up to 64 calls to `poimen.setup`.
Use a text chunk, configuration tables, `math`, `string`, `table`, `utf8`
and basic conversions and iteration. File loading, external commands,
coroutines and protected calls are unavailable. A failed reload leaves
the previous settings active. These limits apply to the interpreter,
not to the memory of the entire terminal or the duration of native functions.
