# Plugin manifest, API 1

Poimen can validate local Lua plugins has the isolated process that will run them (#176) and can turn session changes into events for them (#177). **The daemon does not start any plugin yet**: approval, `poimen plugin` and `:plugins` are #178.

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

## The plugin process

Each running plugin gets its own process: the same binary as `poimen plugin-host`, with a private socket as its only channel. `poimen_daemon::plugins::Host` starts and stops it.

| Limit | Value | Enforced by |
| --- | --- | --- |
| Lua memory | 8 MiB | the Lua allocator |
| Start | 500 ms | the supervisor, which kills the process |
| One call | 50 ms | the supervisor, which kills the process |

- **Available:** `assert`, `error`, `ipairs`, `next`, `pairs`, `select`, `tonumber`, `tostring`, `type`, `math`, `string`, `table`, `utf8`, `poimen.on(event, handler)` and `poimen.notify(text)`. API 1 has one event, `session.exited`, and one handler per event.
- **Not available:** `io`, `os`, `debug`, `package`, `require`, `load`, `pcall`, coroutines and metatables. The process has no environment variables, terminal or open files of the daemon.
- **Any failure stops the plugin** and keeps the cause: a limit, an error in its code or the end of the process. Nothing starts it again by itself. Other plugins, the daemon and the sessions go on.
- **No leftovers:** when the channel closes, because the daemon stopped or died, the process ends even in the middle of a loop.

The memory limit covers what Lua allocates, not the whole process. The isolation is the restricted Lua environment and a separate process of the same user. It is not an operating system sandbox.

Measured on Linux x86-64 with a release build, 50 plugins and 5,000 calls. "Busy" means 40 busy loops on 20 hardware threads.

| | Idle | Busy |
| --- | --- | --- |
| Start, p95 and maximum | 2.4 and 5.3 ms | 12.7 and 23.8 ms |
| Call, p95 and maximum | 0.04 and 1.7 ms | 0.03 and 15 ms |
| Memory per process, median | 6.3 to 7.2 MiB RSS, 4.2 to 5.0 MiB PSS | the same |

Repeat it with `crates/cli/examples/plugin_cost.rs`. macOS has not been measured.

## Events

`poimen_daemon::plugins::Subscription` follows the `Session` resources of one workspace of this machine through List and Watch. It needs `sessions.read`.

`session.exited` means that a session was seen in another phase and then changed to `Exited`. The handler gets three strings and nothing else:

| Field | Content |
| --- | --- |
| `uid` | the UID of the session resource |
| `phase` | `Exited` |
| `key` | an opaque key of the change; do not parse it |

- **At most once:** a repeated change is ignored, and an event is not sent again after a failure.
- **64 waiting events per plugin.** With one more, or when the cursor is no longer valid, the waiting events are dropped and the view is read again. Exits that happened before that are not announced, so events can be lost but not repeated.
- **`poimen.notify(text)`** needs `ui.notify`, works only inside a handler and once per event. The text is reduced to its first line, without control characters and with at most 256 characters. Breaking these rules, except the length and the characters, stops the plugin.

Not connected yet: the daemon does not publish its sessions as `Session` resources, nothing reads these events, and no notice is shown. That has to arrive together with the approval in #178.

## Using the crate

`plugins::check` validates one id and `plugins::discover` validates each directory with its own result, so a broken plugin neither hides the others nor stops the configuration from loading. Errors carry the file, the key when it is known, and the cause. The returned `Plugin` holds the exact text that was validated; approval and execution must use that text and not read the files again.

To go back to an older build, remove `[plugins]` from `config.toml` first: older versions reject unknown tables.
