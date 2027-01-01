# Poimen

Poimen is a local-first Rust runtime for coding agents and shells. Run agents in parallel in separate Git worktrees, watch their terminals side by side, and reconnect to the same running sessions after you detach. The keyboard-driven terminal UI is built for interactive work. The JSON CLI and Rust SDK let scripts and other tools join the workflow.

Use it when a task outlives a terminal window, two agents need to edit the same repository independently, or a reviewer needs a handoff they can find later. This repository contains the terminal runtime and its clients. Native desktop development lives in [Poimen App](https://github.com/poimEngine/poimen-app).

[Try Poimen](#try-poimen) · [See how sessions stay alive](#how-sessions-stay-alive) · [Contribute](#contribute)

## Try Poimen

Poimen runs on Linux x86-64 and macOS arm64.

With Git, rustup and a C build toolchain installed, build the pinned revision of the dependencies and open the terminal UI:

```sh
git clone https://github.com/poimEngine/poimen.git
cd poimen
cargo +1.96.1 build --release --locked --bin poimen
./target/release/poimen tui
```

**Try detaching before you add an agent.** At the shell prompt inside Poimen, run the first line below. Press `Ctrl-b`, release it, then press `d`. From your original terminal, reopen `./target/release/poimen tui` and run the second line in the same pane.

```sh
export POIMEN_DEMO="the shell is still here"
printf '%s\n' "$POIMEN_DEMO"
```

The message is still there because you reattached to the original shell. Press `Ctrl-b` then `v` to split the terminal and open a second pane. The [first-session guide](https://github.com/poimEngine/poimen/wiki/Primera-sesion) and [shortcut reference](https://github.com/poimEngine/poimen/wiki/Atajos) cover navigation and session controls in Spanish.

## Try an agent handoff

From a second terminal in the cloned repository, try the built-in simulator. This exercises the launch path locally without requiring a provider account.

```sh
./target/release/poimen spawn coder --vendor simulator "Add a regression test for the parser"
./target/release/poimen agent list
```

The simulator demonstrates how Poimen launches and tracks a role. Inspect the launch response for the worktree path and branch, then switch to the agent’s pane in the TUI. When working with a real provider, give the reviewer the commit and test command so they can reproduce the result in their own checkout. The [agent guide](docs/manual/agentes.md) covers provider selection and worktree behavior. The [coordination guide](docs/manual/coordinacion.md) explains addressing, durable messages and waits.

| When you want to… | What to use |
| --- | --- |
| Resume an agent conversation | In the TUI, press `Ctrl-\` then `C`. Open a [thread](docs/manual/tui-threads.md), use `F1` to find actions, `Tab` to switch between Terminal and Chat, or `Ctrl-O` to attach files. |
| See which agent needs attention | Open the TUI’s Agents panel. Use `Ctrl-b` then `!` to jump to an agent that needs attention. |
| Keep two editing tasks independent | Launch a role configured for a Git worktree. Each checkout starts from the repository’s committed state. |
| Coordinate a repeatable workflow | Inspect the available patterns with `poimen pattern list` and `poimen pattern show feature-flow`. |
| Integrate another tool | Use the JSON CLI for scripts or the public Rust SDK for a typed client. |

## How sessions stay alive

The `poimen` executable runs in several modes. A daemon under your user account tracks sessions and access. A separate holder owns each pseudo-terminal (PTY), its running child and the screen state maintained by the VT engine (`alacritty_terminal` and `vte`).

```mermaid
flowchart LR
    tui["Terminal UI"] -->|"Find a session"| daemon["Per-user daemon"]
    cli["CLI or SDK client"] -->|"Find a session"| daemon
    daemon -->|"Start or rediscover"| holder["Session holder"]
    tui <-->|"Attach and interact"| holder
    holder <-->|"PTY input and output"| shell["Shell or coding agent"]
    daemon -->|"Record coordination state"| db[("Local SQLite database")]
```

Detaching closes the view. The holder continues running, so the next client can reattach to the same live shell and screen. If the daemon restarts, it can rediscover surviving holders. Live terminal output stays with the holder. Coordination records such as agent messages and waits persist in SQLite. [Session recovery](docs/manual/recuperar-sesiones.md) · [Local state](docs/manual/estado-local.md)

## Developer references

| Area | Documentation |
| --- | --- |
| Using Poimen | [Wiki](https://github.com/poimEngine/poimen/wiki), [installation](https://github.com/poimEngine/poimen/wiki/Instalar-Poimen), [agent setup](https://github.com/poimEngine/poimen/wiki/Agentes), [messaging](https://github.com/poimEngine/poimen/wiki/Mensajes), [CLI commands](https://github.com/poimEngine/poimen/wiki/Comandos) and [technical manual](docs/manual/README.md) |
| Agent workflows | [Edit and run a flow in the terminal](docs/manual/orchestration-canvas.md) |
| Design and crate ownership | [Architecture and behavior diagrams](docs/architecture/v1.md) and [workspace boundaries](docs/architecture/workspace.md) |
| TOML and Lua configuration | [Configuration schema](docs/configuration/schema.md) and [scope resolution](docs/configuration/resolution.md) |
| Client and holder communication | [Local protocol](docs/protocol/local.md) and [daemon–holder protocol](docs/protocol/holder.md) |
| Resource management | [Public SDK and resource policy contract](docs/sdk/resource-policy.md) |

## Contribute

Start a topic branch from `main` and [open the PR against staging](docs/development/branches.md).
Include one plain `Closes #N` line for each [core issue the PR resolves](docs/development/resolved-issues.md).
Use ordinary links for dependencies and work tracked in other repositories.

Start with a workflow you can reproduce. For terminal or session behavior, include the command, OS, revision and what you saw before and after detaching. For a change to the Rust workspace, run the dependency check and the affected crate’s tests. For example, when working on the SDK:

```sh
python3 scripts/check-deps.py
cargo +1.96.1 test --locked -p poimen-sdk
```

- [Core issues](https://github.com/poimEngine/poimen/issues) cover sessions, terminals, local coordination, configuration and the SDK.
- [Poimen App](https://github.com/poimEngine/poimen-app) tracks the native desktop interface and core integration.
- [Community adapters](https://github.com/poimEngine/poimen-adapters-community) is the place to propose provider manifests and integration contracts.
- [Poimen Docs](https://github.com/poimEngine/poimen-docs) welcomes ideas for public guides and translations. [Homebrew tap](https://github.com/poimEngine/homebrew-tap) tracks packaging work.
