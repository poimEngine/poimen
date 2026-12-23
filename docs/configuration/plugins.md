# Plugin manifest, API 1

Poimen can read and validate local Lua plugins. **It does not run them yet**: the isolated runtime is #176, events are #177, and approval, `poimen plugin` and `:plugins` are #178.

A plugin is a directory next to the user's `config.toml`:

```text
<root>/poimen/plugins/aviso/plugin.toml
<root>/poimen/plugins/aviso/main.lua
```

```toml
id = "aviso"
version = "1.0.0"
api = 1
entry = "main.lua"
permissions = ["sessions.read", "ui.notify"]
```

Every key is required and any other key is rejected.

| Key | Rule |
| --- | --- |
| `id` | 1 to 64 letters, digits, `-` or `_`; equal to the directory name, so two directories cannot share an id |
| `version` | a semantic version, such as `1.0.0` |
| `api` | `1`; checked before the other keys, so a manifest for a newer API says so |
| `entry` | `"main.lua"` |
| `permissions` | a list, possibly empty, of `sessions.read` and `ui.notify`, without repeats |

`plugins/`, the plugin directory and both files follow the rules of [file safety](resolution.md#file-safety): real directories and regular files, no symbolic links, owned by the current user, not writable by group or others, at most 64 KiB per file. `main.lua` must be UTF-8 source, not compiled code. Its syntax is not checked here.

## Turning a plugin on

```toml
# <root>/poimen/config.toml
[plugins.aviso]
enabled = true
```

Without an entry the plugin is off. This is only a request: a plugin stays inactive until the operator approves it on this machine (#178). Only the user TOML can make the request. A project file, `init.lua` or another machine cannot.

## Using the crate

`plugins::check` validates one id and `plugins::discover` validates each directory with its own result, so a broken plugin neither hides the others nor stops the configuration from loading. Errors carry the file, the key when it is known, and the cause. The returned `Plugin` holds the exact text that was validated; approval and execution must use that text and not read the files again.

To go back to an older build, remove `[plugins]` from `config.toml` first: older versions reject unknown tables.
