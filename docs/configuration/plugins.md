# Plugin manifest, API 1

Poimen validates local Lua plugins and runs, each in its own process, the ones that the operator approved. Use `poimen plugin` to review and approve them.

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

## Commands

| Command | What it does |
| --- | --- |
| `poimen plugin check ID` | Validates the files and prints the permissions and the fingerprint. It runs nothing and needs no daemon |
| `poimen plugin list [--json]` | Shows every plugin with its state, permissions and last error |
| `poimen plugin enable ID` | Shows what the plugin may do and asks before approving and starting it |
| `poimen plugin enable ID --yes FINGERPRINT` | The same without a question, for scripts. It only approves that version |
| `poimen plugin reload ID` | Runs the files as they are now, if they are approved |
| `poimen plugin disable ID` | Stops the plugin and withdraws its approval |

The states are `off`, `needs-approval`, `running`, `running-old` (the files changed and the approved version is still running), `stopped` (see its error) and `invalid`.

**Safe mode:** `poimen --safe-mode COMMAND` does not read `init.lua` and starts no plugins, for that command only. If a plugin or `init.lua` causes trouble, stop the daemon, start it with `poimen --safe-mode daemon`, and use `poimen plugin disable ID`. The sessions go on. `poimen --safe-mode tui` also starts the daemon in this mode, but does not change one that is already running.

## In the TUI

`:plugins` lists the same plugins, with their state, permissions, SHA-256 fingerprint and last error. Move with `j` and `k`.

| Key | What it does |
| --- | --- |
| `e` or `Enter` | Shows what the plugin may do and asks. `y` approves and starts it, `n` cancels |
| `r` | Reloads the plugin |
| `d` | Stops the plugin and withdraws its approval |
| `Esc` | Closes the list |

A notice appears in the status line as `[plugin session] text`, for example `[aviso s2] ...`. The TUI shows only the notices that arrive while it is open. If several arrive together, it shows the last one and how many more there were.

## Turning a plugin on

```toml
# <root>/poimen/config.toml
[plugins.aviso]
enabled = true
```

Without an entry the plugin is off. This is only a request: a plugin stays inactive until the operator approves it on this machine. Only the user TOML can make the request. A project file, `init.lua` or another machine cannot.

## Approval

An approval belongs to one user on one machine. The daemon keeps it in its private database: the plugin id, its permissions and a **fingerprint**, the SHA-256 of `plugin.toml` and `main.lua`, each after its length as eight big-endian bytes.

- **What runs is what was approved.** The daemon reads the files once, compares the fingerprint and runs those same bytes. Changing either file, even a comment, needs a new approval.
- **A running plugin keeps its approved version** when its files change. A reload runs the files as they are now only if they are approved. If the new version is not approved or does not start, the old process goes on.
- **Approving** starts the plugin first. Only if it starts does the daemon write `enabled = true` in the user file, record the approval and replace the old process.
- **Revoking** stops the process, removes the approval and the notices, and writes `enabled = false`. It works even if the user file is broken; then the daemon says that the file was not changed.
- **Only the operator decides.** Requests from inside a pane are refused, and other machines have no way to ask.

When the daemon starts, it starts the plugins that are both enabled and approved. A plugin that was stopped by a failure stays stopped until a reload or a restart. Without running plugins there are no plugin processes. Lowmem counts the memory of each one.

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

Repeat it with `crates/cli/examples/plugin_cost.rs`. On macOS arm64, three rounds on a virtual machine gave a start p95 of 5.4 to 8.8 ms, a call p95 of about 0.09 ms and 3.7 MiB RSS per process. The machines are different, so this does not compare the platforms.

What plugins add to six idle shells and one client on the same machine, two rounds each. CPU is the share of one core over 8 seconds. PSS divides each shared page among the processes that use it.

| Active plugins | `poimen` processes, PSS | CPU, six holders | CPU, daemon |
| --- | --- | --- | --- |
| Before plugins existed (`51da942`) | 19.5 and 19.6 MiB | 2.3 and 1.5 % | 0.0 and 0.1 % |
| 0 | 20.9 and 20.8 MiB | 1.4 and 1.6 % | 0.1 and 0.1 % |
| 1 | 23.2 and 23.2 MiB | 1.3 and 1.9 % | 0.0 and 0.3 % |
| 3 | 25.5 and 25.4 MiB | 2.1 and 1.8 % | 0.1 and 0.3 % |

The first two rows are builds with other changes between them too. The echo of a key did not get slower in a way that this test can see.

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

The daemon publishes each terminal as a `Session` resource whose `name` is the session, such as `s1`, and whose phase is `Starting`, `Running`, `Stopping`, `Exited`, `Terminated` or `Failed`. It has no program, path or output. `Exited` means that the program ended by itself. `Terminated` is a session stopped from Poimen, and `Failed` a start that did not work or a lost holder: neither is an event.

A `Session` is only given to a reader that asks for that kind by name. A grant to another machine without `--kind` does not include it: use `poimen mesh grant PEER WORKSPACE --kind Session`.

While a plugin runs, the daemon looks once per second for programs that ended, so a notice can take about two seconds. It keeps the last 64 notices in memory, with the plugin and the session. They are lost when the daemon stops.

## Using the crate

`plugins::check` validates one id and `plugins::discover` validates each directory with its own result, so a broken plugin neither hides the others nor stops the configuration from loading. Errors carry the file, the key when it is known, and the cause. The returned `Plugin` holds the exact text that was validated; approval and execution must use that text and not read the files again.

To go back to an older build, remove `[plugins]` from `config.toml` first: older versions reject unknown tables.
