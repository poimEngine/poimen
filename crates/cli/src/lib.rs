//! Single-binary `poimen` CLI: `daemon`, `holder`, and session client commands (`start`, `list`, `inspect`, `attach`, `stop`).

mod accounts;
mod attach;
mod backlog;
mod capacity;
mod client;
mod clients;
mod commands;
mod fanout;
mod issue;
pub mod json_cli;
mod library;
mod mesh_help;
mod pattern_control;
mod plugin;
mod pr;
pub mod roles_cli;
mod ssh;
mod thread;
mod topic;
mod tunnel;
mod validation;
mod work;
mod worktree;

use crate::attach::run_attach;
use crate::client::{DaemonClient, fmt_daemon_error};
pub use crate::json_cli::CliError;
use poimen_config::{
    Source, config_root, explain_key, load as load_config, user_file, user_lua_file,
    write_default_user_config, write_default_user_lua,
};
use poimen_daemon::{
    Config as DaemonConfig, current_uid, default_runtime_dir, read_meta, session_dir, socket_path,
};
use poimen_domain::session::SessionId;
use poimen_domain::topology::{MachineId, PaneContext, PaneId, TabId, WorkspaceId};
use poimen_holder::pty::Size;
use poimen_holder::{
    Config as HolderConfig, serve_frames_with_budget, serve_with_history as serve_holder,
};
use poimen_protocol::{ExitInfo, RequestBody, ResponseBody, StateInfo};
use poimen_sdk::{CommunityGovernor, ResourceGovernor};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, atomic::AtomicBool};
use std::time::{Duration, Instant};

const USAGE: &str = "\
poimen — persistent runtime for coding agents and shells

USAGE:
  poimen [--runtime-dir <DIR>] [--safe-mode] <COMMAND> [OPTIONS]

  --safe-mode                  Ignore init.lua and start no plugins, for this command only

COMMANDS:
  tui [--ascii]                Open the interactive workspace TUI (auto-starts daemon)
  daemon                       Run the per-user daemon
  validate --input FILE [--timeout-ms N] [--exclusive] [--strict|--adaptive|
           --workers N --max-concurrent N] -- CMD [ARGS...]
                               Run a finite job under shared per-user limits (JSON)
  run-checks [--cwd DIR] [--timeout-ms MS] [--max-output-bytes N] [--input FILE]...
           -- CMD [ARGS...]    Run verification checks over `validate`: PASSED/FAILED by exit code with trimmed output
  control capabilities        Show the negotiated resource protocol and allowed methods
  control list <WORKSPACE>      Print resource pages, one JSON object per line
  control get <WORKSPACE> <UID>
  control watch <WORKSPACE> <CURSOR>
                               Read one resource or wait for one change (JSON)
  control attention <WORKSPACE> | read <WORKSPACE> <UID>
                               List threads that need you, or mark one notice read for every client
  policy [ESTIMATE_MIB BUDGET_MIB]
                               Probe the daemon's worker policy on an empty synthetic host (JSON)
  resources [--json]           Show memory use and reservations as admission counts them
  start [--request-id <ID>] [--cwd <DIR>] [-- <CMD> [ARGS...]]
                               Start a new shell or command session
  list                         List sessions managed by the daemon
  inspect <SESSION>            Show session details and PIDs
  attach <SESSION>             Attach to a running session (Ctrl-] to detach)
  stop <SESSION>               Terminate a session and its process tree
  workspace <list|new>         Scriptable JSON workspace commands
  tab <list|new>               Scriptable JSON tab commands
  pane <list|resolve|split|run|read|wait-output|send-keys>
                               Scriptable JSON pane commands (0 ok, 1 runtime, 2 usage)
  mcp [--schema]               Run local coordination tools on stdio inside an agent\n  agent coord <OP> [OPTIONS]   Operate as the authenticated agent (JSON)\n  agent <whoami|start|list|prompt|wait|read|send|inbox|ack|register-wait|resolve-wait|cancel-wait|waits>
                               Scriptable JSON agent control and inter-agent bus commands
  topic <list|create|publish|subscribe|tail|replay|groups>
                               Partitioned topic bus, consumer groups, lag and replay (JSON)
  catalog list [role|skill|pattern] | show KIND NAME | export KIND NAME FILE
  catalog import role FILE | import skill|pattern NAME FILE | copy KIND SOURCE NAME
  catalog assign PATTERN NODE ROLE
                               Review edits with [--project] then repeat with --accept RECEIPT
  account <add|list|check|default|rename|unlink|login>
                               Register provider accounts and check their sign-in
  vendor <list>                List built-in and configured agent CLI vendors
  role <list|show|create|add-skill|remove-skill|delete|export|import>
                               Manage built-in and custom agent roles
  skill <list|show|create|attach|global|disable|reset|explain>
                               Manage 3-tier agent skills (project > user > built-in)
  machine <list>               List local and configured private WireGuard machines
  client id | pair HOST ADDRESS | watch HOST ADDRESS WORKSPACE
  client terminals HOST ADDRESS WORKSPACE | terminal HOST ADDRESS WORKSPACE TARGET [--write]
  client invite WORKSPACE ENDPOINT RIGHTS --out FILE | list WORKSPACE | revoke WORKSPACE UUID
  mesh id                      Print this machine's peer id for the network link (needs poimen-net)
  mesh capacity preview|submit|show|watch|cancel   Place a new task or inspect its queue state
  mesh fleet [--json]          Show the other machines of the network: state, route, latency and load
  mesh enable [--relay URL]... [--port PORT] [--bind IP] [--advertise IP:PORT]... | disable   Switch the network link on or off in your configuration
  mesh relay --host HOST [--contact EMAIL]   Print the configuration of a relay for your own machines
  mesh tunnel [--allow ID]...  Run a relay for your machines behind a temporary Cloudflare address
  mesh doctor                  Say why two machines do not connect, step by step
  mesh grant PEER WORKSPACE [--kind KIND]...  Let a remote machine observe a workspace (all kinds by default)
  mesh quota PEER MIB SESSIONS | PEER off     Offer or withdraw remote execution capacity for a peer (zero by default)
  mesh revoke PEER [WORKSPACE] Withdraw a remote machine's access, effective on its next read
  mesh grants [PEER]           List what remote machines may observe, administer, or run
  pr show [--remote NAME] [--base BRANCH] [--json]   Review what a pull request from this branch would publish
  pr create [--title TEXT] [--description-file FILE|-] [--draft] [--accept RECEIPT]
                               Push this branch and open its pull request, after you confirm
  pr propose --title TEXT [--description-file FILE|-]   Suggest its text (agents can do this)
  pr link [URL | --remove URL] [--json]   Link pull requests and issues to this branch
  fanout start W --attempt VENDOR[:ACCOUNT][@ROLE]... -- TASK...   Give one task to several agents
  fanout list [W] | show/cancel ID | pick ID N | discard ID [N...]   Compare, publish or remove attempts
  work submit FILE|@NAME --workspace W --revision REV [--request-id UUIDv7] -- GOAL...
  work list W | show/cancel/resume W RUN | wait W RUN [--timeout-ms N]
  work ask [--request-id UUIDv7] -- QUESTION... | question W UID [--wait-ms N]
  work answer W UID [--request-id UUIDv7] -- TEXT... | result W RUN NODE
  thread create W [--cwd DIR] [--title TEXT] [--role ROLE] [--mode MODE] | list [W]
  thread show/close THREAD | rename THREAD TITLE | mode THREAD [deny|ask|edit|full]
  thread send THREAD [--vendor V] [-- TEXT...] | read/follow THREAD [--after N] | delete THREAD --yes
  thread steer THREAD [-- TEXT...] | stop THREAD | queue <list|edit|remove|clear|resume> THREAD
  thread requests [THREAD] | answer THREAD REQUEST (--option ID | --form JSON|- | --reject)
                               Talk with an agent whose vendor has `acp_mode` (JSON)
  pattern <list|show|new|duplicate|validate|delete|plan|run>
                               Manage, validate, preview or launch patterns (project > user > built-in)
  library WORKSPACE (--user | --project ROOT) ACTION
                               Read, edit and restore immutable flow revisions
  pattern start FILE|@NAME --workspace W --revision REV [--request-id UUIDv7] -- GOAL...
  pattern <status|cancel|resume> W RUN
  pattern output W RUN NODE    Read a verified node result
  pattern submit               Submit this managed attempt's result from stdin
  pattern consult REF [--request-id UUIDv7]  Record a consultation before asking
  spawn <ROLE> [--skill NAME|--no-skill NAME]... [TASK...] [--vendor <ID>] [--no-worktree] [--no-prompt-paste]
                               Launch a role with private skills. Use --vendor simulator for offline use
  config <init|path|show|check|explain>
                               Manage and validate user configuration (~/.config/poimen/config.toml)
  plugin <list [--json] | check ID | enable ID [--yes FINGERPRINT] | disable ID | reload ID>
                               Review, approve and stop local Lua plugins
  worktree <scripts | approve | revoke | run | cleanup>
                               Review, approve, run and safely clean up project worktree scripts
  issue <preview | start | comment | assign | close>
                               Inspect an issue, review role/prompt and start a thread with separate mutation confirmation
  holder --session <ID> --dir <DIR> [--cwd <DIR>] [--rows N] [--cols N] -- <CMD> [ARGS...]
                               Internal mode launched by the daemon to own one PTY
  plugin-host                  Internal mode launched by the daemon to run one plugin
  version                      Print version
  help                         Show this help

ENVIRONMENT:
  POIMEN_RUNTIME_DIR           Overrides the runtime directory (default: $XDG_RUNTIME_DIR/poimen;
                               on macOS without it, the private folder of the user)";

pub fn run<I>(args: I) -> Result<(), String>
where
    I: IntoIterator<Item = String>,
{
    run_cli(args).map_err(|e| match e {
        CliError::Message(m)
        | CliError::JsonRuntime { message: m, .. }
        | CliError::Usage { message: m, .. } => m,
    })
}

pub fn run_cli<I>(args: I) -> Result<(), CliError>
where
    I: IntoIterator<Item = String>,
{
    dispatch(args, Box::<CommunityGovernor>::default())
}

fn dispatch<I>(args: I, governor: Box<dyn ResourceGovernor>) -> Result<(), CliError>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter().peekable();
    let mut runtime_override: Option<PathBuf> = None;

    while let Some(arg) = iter.peek() {
        match arg.as_str() {
            "--runtime-dir" => {
                iter.next();
                let dir = iter.next().ok_or_else(|| CliError::Usage {
                    json: false,
                    message: "--runtime-dir requires a path".to_string(),
                })?;
                runtime_override = Some(PathBuf::from(dir));
            }
            "--safe-mode" => {
                iter.next();
                poimen_config::enter_safe_mode();
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("poimen {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            _ => break,
        }
    }

    let Some(cmd) = iter.next() else {
        println!("poimen {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    };
    let rest: Vec<String> = iter.collect();

    match cmd.as_str() {
        "help" | "-h" | "--help" => {
            println!("{USAGE}");
            Ok(())
        }
        "version" => {
            println!("poimen {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "validate" => validation::launch(&rest),
        "run-checks" => validation::launch_checks(&rest),
        "holder" => run_holder(&rest, governor.as_ref()).map_err(CliError::Message),
        "plugin-host" => poimen_daemon::plugins::run_host().map_err(CliError::Message),
        "tui" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(CliError::Message)?;
            let ascii_only = rest.iter().any(|a| a == "--ascii");
            let exe = std::env::current_exe()
                .map_err(|e| CliError::Message(format!("cannot locate poimen binary: {e}")))?;
            poimen_tui::run_tui(&runtime, &exe, ascii_only).map_err(CliError::Message)
        }
        "daemon" => {
            let runtime =
                resolve_runtime_dir(runtime_override, &rest).map_err(CliError::Message)?;
            run_daemon(&runtime, governor).map_err(CliError::Message)
        }
        "mcp" if rest == ["--schema"] => {
            println!("{:#}", poimen_mcp::schema());
            Ok(())
        }
        "mcp" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(CliError::Message)?;
            if !rest.is_empty() {
                return Err(CliError::Message("usage: poimen mcp".into()));
            }
            poimen_mcp::serve(socket_path(&runtime)).map_err(CliError::Message)
        }
        "control" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(|message| CliError::Usage {
                    json: true,
                    message,
                })?;
            json_cli::run_control(&runtime, &rest)
        }
        "policy" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(|message| CliError::Usage {
                    json: true,
                    message,
                })?;
            json_cli::run_policy(&runtime, &rest, governor.name())
        }
        "resources" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(CliError::Message)?;
            run_resources(&runtime, &rest)
        }
        "start" => run_start(runtime_override, &rest).map_err(CliError::Message),
        "list" => {
            let (runtime, _) =
                extract_runtime_dir(runtime_override, rest).map_err(CliError::Message)?;
            run_list(&runtime).map_err(CliError::Message)
        }
        "inspect" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(CliError::Message)?;
            let id = parse_session_arg(&rest, "inspect").map_err(CliError::Message)?;
            run_inspect(&runtime, id).map_err(CliError::Message)
        }
        "attach" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(CliError::Message)?;
            let id = parse_session_arg(&rest, "attach").map_err(CliError::Message)?;
            run_attach(&runtime, id).map_err(CliError::Message)
        }
        "stop" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(CliError::Message)?;
            let id = parse_session_arg(&rest, "stop").map_err(CliError::Message)?;
            run_stop(&runtime, id).map_err(CliError::Message)
        }
        "workspace" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(|m| CliError::Usage {
                    json: true,
                    message: m,
                })?;
            json_cli::run_workspace(&runtime, &rest)
        }
        "tab" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(|m| CliError::Usage {
                    json: true,
                    message: m,
                })?;
            json_cli::run_tab(&runtime, &rest)
        }
        "pane" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(|m| CliError::Usage {
                    json: true,
                    message: m,
                })?;
            json_cli::run_pane(&runtime, &rest)
        }
        "agent" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(|m| CliError::Usage {
                    json: true,
                    message: m,
                })?;
            json_cli::run_agent(&runtime, &rest)
        }
        "task" | "topic" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(|m| CliError::Usage {
                    json: true,
                    message: m,
                })?;
            if cmd == "task" {
                backlog::run(&runtime, &rest)
            } else {
                topic::run(&runtime, &rest)
            }
        }
        "catalog" => roles_cli::run_catalog(&rest, false),
        "client" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(CliError::Message)?;
            clients::run(&runtime, &rest)
        }
        "mesh" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(CliError::Message)?;
            run_mesh(&runtime, &rest).map_err(CliError::Message)
        }
        "plugin" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(CliError::Message)?;
            plugin::run(&runtime, &rest).map_err(CliError::Message)
        }
        "worktree" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(CliError::Message)?;
            worktree::run(&runtime, &rest).map_err(CliError::Message)
        }
        "issue" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(CliError::Message)?;
            issue::run(&runtime, &rest).map_err(CliError::Message)
        }
        "account" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(CliError::Message)?;
            accounts::run(&runtime, &rest)
        }
        "vendor" => roles_cli::run_vendor(&rest),
        "role" => roles_cli::run_role(&rest),
        "skill" => roles_cli::run_skill(&rest),
        "machine" => roles_cli::run_machine(&rest),
        "pr" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(CliError::Message)?;
            pr::run(&runtime, &rest)
        }
        "fanout" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(CliError::Message)?;
            fanout::run(&runtime, &rest)
        }
        "work" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(|message| CliError::Usage {
                    json: true,
                    message,
                })?;
            work::run(&runtime, &rest)
        }
        "thread" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(|message| CliError::Usage {
                    json: true,
                    message,
                })?;
            thread::run(&runtime, &rest)
        }
        "library" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(|message| CliError::Usage {
                    json: true,
                    message,
                })?;
            library::run(&runtime, &rest)
        }
        "pattern"
            if matches!(
                rest.first().map(String::as_str),
                Some("plan" | "list" | "show" | "new" | "duplicate" | "validate" | "delete")
            ) =>
        {
            if rest[0] == "plan" {
                roles_cli::plan_pattern(&rest[1..])
            } else {
                let runtime = resolve_runtime_dir(runtime_override, &[]).unwrap_or_default();
                roles_cli::run_pattern(&runtime, &rest)
            }
        }
        "pattern" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(|m| CliError::Usage {
                    json: true,
                    message: m,
                })?;
            if matches!(
                rest.first().map(String::as_str),
                Some("start" | "output" | "submit" | "consult" | "cancel")
            ) || (matches!(rest.first().map(String::as_str), Some("status" | "resume"))
                && rest.len() >= 3
                && rest[2] != "--workspace")
            {
                pattern_control::run(&runtime, &rest)
            } else {
                roles_cli::run_pattern(&runtime, &rest)
            }
        }
        "spawn" => {
            let (runtime, rest) =
                extract_runtime_dir(runtime_override, rest).map_err(|m| CliError::Usage {
                    json: true,
                    message: m,
                })?;
            roles_cli::run_spawn(&runtime, &rest)
        }
        "config" => run_config(&rest).map_err(CliError::Message),
        other => Err(CliError::Usage {
            json: false,
            message: format!("unknown command {other:?}\nrun `poimen --help` for usage"),
        }),
    }
}

fn extract_runtime_dir(
    initial: Option<PathBuf>,
    args: Vec<String>,
) -> Result<(PathBuf, Vec<String>), String> {
    let mut runtime = initial;
    let mut kept = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--" {
            kept.extend_from_slice(&args[i..]);
            break;
        }
        if args[i] == "--runtime-dir" {
            let val = args
                .get(i + 1)
                .ok_or_else(|| "--runtime-dir requires a path".to_string())?;
            runtime = Some(PathBuf::from(val));
            i += 2;
            continue;
        }
        kept.push(args[i].clone());
        i += 1;
    }
    let dir = resolve_runtime_dir(runtime, &[])?;
    Ok((dir, kept))
}

fn resolve_runtime_dir(explicit: Option<PathBuf>, args: &[String]) -> Result<PathBuf, String> {
    if let Some(dir) = explicit {
        return Ok(dir);
    }
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--runtime-dir" {
            let val = args
                .get(i + 1)
                .ok_or_else(|| "--runtime-dir requires a path".to_string())?;
            return Ok(PathBuf::from(val));
        }
        i += 1;
    }
    if let Some(env_dir) = std::env::var_os("POIMEN_RUNTIME_DIR")
        && !env_dir.is_empty()
    {
        return Ok(PathBuf::from(env_dir));
    }
    if let Some(sock_raw) = std::env::var_os("POIMEN_SOCKET")
        && !sock_raw.is_empty()
        && let Some(parent) = Path::new(&sock_raw).parent()
        && !parent.as_os_str().is_empty()
    {
        return Ok(parent.to_path_buf());
    }
    default_runtime_dir().map_err(|e| e.to_string())
}

fn parse_session_arg(args: &[String], cmd: &str) -> Result<SessionId, String> {
    let raw = args
        .first()
        .ok_or_else(|| format!("usage: poimen {cmd} <session-id>"))?;
    raw.parse::<SessionId>()
        .map_err(|_| format!("invalid session id {raw:?} (expected e.g. s1)"))
}

fn run_daemon(runtime_dir: &Path, governor: Box<dyn ResourceGovernor>) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate poimen binary: {e}"))?;
    let owner_uid = current_uid().map_err(|e| format!("cannot determine uid: {e}"))?;
    eprintln!(
        "poimen daemon starting at {} (pid {})",
        socket_path(runtime_dir).display(),
        std::process::id()
    );
    let config = DaemonConfig {
        runtime_dir: runtime_dir.to_path_buf(),
        holder_program: exe,
        holder_args: vec!["holder".to_string()],
        owner_uid,
    };
    let shutdown = Arc::new(AtomicBool::new(false));
    let served = poimen_daemon::serve_until_with_net(config, shutdown, governor, net_settings());
    served.map_err(|e| format!("daemon exited with error: {e}"))
}

fn run_holder(args: &[String], governor: &dyn ResourceGovernor) -> Result<(), String> {
    let mut session: Option<SessionId> = None;
    let mut dir: Option<PathBuf> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut machine: Option<MachineId> = None;
    let mut workspace: Option<WorkspaceId> = None;
    let mut tab: Option<TabId> = None;
    let mut pane: Option<PaneId> = None;
    let mut socket: Option<String> = None;
    let mut rows: u16 = 24;
    let mut cols: u16 = 80;
    let mut linger_ms: u64 = 2000;
    let mut env_stdin = false;
    let mut frames = false;
    let mut frame_budget = None;
    let mut cmd_slice: &[String] = &[];

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--session" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--session requires a value".to_string())?;
                session = Some(v.parse().map_err(|_| format!("invalid session id {v:?}"))?);
                i += 2;
            }
            "--dir" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--dir requires a path".to_string())?;
                dir = Some(PathBuf::from(v));
                i += 2;
            }
            "--cwd" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--cwd requires a path".to_string())?;
                cwd = Some(PathBuf::from(v));
                i += 2;
            }
            "--machine" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--machine requires a value".to_string())?;
                machine = Some(v.parse().map_err(|e| format!("invalid --machine: {e}"))?);
                i += 2;
            }
            "--workspace" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--workspace requires a value".to_string())?;
                workspace = Some(v.parse().map_err(|e| format!("invalid --workspace: {e}"))?);
                i += 2;
            }
            "--tab" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--tab requires a value".to_string())?;
                tab = Some(v.parse().map_err(|e| format!("invalid --tab: {e}"))?);
                i += 2;
            }
            "--pane" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--pane requires a value".to_string())?;
                pane = Some(v.parse().map_err(|e| format!("invalid --pane: {e}"))?);
                i += 2;
            }
            "--socket" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--socket requires a path".to_string())?;
                socket = Some(v.clone());
                i += 2;
            }
            "--rows" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--rows requires a number".to_string())?;
                rows = v
                    .parse()
                    .map_err(|_| format!("invalid --rows value {v:?}"))?;
                i += 2;
            }
            "--cols" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--cols requires a number".to_string())?;
                cols = v
                    .parse()
                    .map_err(|_| format!("invalid --cols value {v:?}"))?;
                i += 2;
            }
            "--linger-ms" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--linger-ms requires a number".to_string())?;
                linger_ms = v
                    .parse()
                    .map_err(|_| format!("invalid --linger-ms value {v:?}"))?;
                i += 2;
            }
            // An agent on pipes instead of a terminal.
            "--frames" => {
                frames = true;
                i += 1;
            }
            "--frame-buffer-bytes" if frame_budget.is_none() => {
                let bytes = args
                    .get(i + 1)
                    .and_then(|s| s.parse::<u64>().ok())
                    .filter(|v| (1024..=16 * 1024 * 1024).contains(v))
                    .ok_or("invalid frame buffer budget")?;
                frame_budget = Some(bytes);
                i += 2;
            }
            "--env-stdin" if !env_stdin => {
                env_stdin = true;
                i += 1;
            }
            "--" => {
                cmd_slice = &args[i + 1..];
                break;
            }
            other => return Err(format!("unknown holder option {other:?}")),
        }
    }

    if frame_budget.is_some() && !frames {
        return Err("frame buffer requires --frames".into());
    }
    let extra_env = if env_stdin {
        poimen_protocol::read_frame(&mut std::io::stdin().lock())
            .map_err(|_| "invalid session environment frame".to_string())?
    } else {
        std::collections::BTreeMap::new()
    };
    if !poimen_domain::session::valid_environment(&extra_env) {
        return Err("invalid session environment".into());
    }
    let session = session.ok_or_else(|| "holder requires --session <id>".to_string())?;
    let dir = dir.ok_or_else(|| "holder requires --dir <path>".to_string())?;
    let (program, prog_args) = cmd_slice
        .split_first()
        .ok_or_else(|| "holder requires `-- <program> [args...]`".to_string())?;

    let context = match (machine, workspace, tab, pane, socket) {
        (Some(m), Some(w), Some(t), Some(p), Some(sock)) => {
            Some(PaneContext::new(m, w, t, p, sock))
        }
        (None, None, None, None, None) => None,
        _ => {
            return Err(
                "holder topology flags (--machine, --workspace, --tab, --pane, --socket) must be passed together"
                    .to_string(),
            );
        }
    };

    let runtime = dir.parent().and_then(Path::parent).map(Path::to_owned);
    let state = |name| {
        runtime
            .as_deref()
            .map(|r| poimen_daemon::state_db_path(r).with_file_name(name))
    };
    let config = HolderConfig {
        session,
        dir,
        program: program.clone(),
        args: prog_args.to_vec(),
        cwd,
        size: Size { rows, cols },
        linger: Duration::from_millis(linger_ms),
        context,
        extra_env,
    };
    if frames {
        let journal = state("frames").ok_or("holder --frames needs a session directory")?;
        poimen_daemon::current_uid()
            .and_then(|uid| poimen_daemon::ensure_owned_dir(&journal, uid))
            .and_then(|()| serve_frames_with_budget(config, &journal, frame_budget))
    } else {
        let history = state("history").and_then(|path| governor.history_store(&path, session));
        serve_holder(config, history)
    }
    .map_err(|e| format!("holder error: {e}"))
}

fn run_start(mut runtime_override: Option<PathBuf>, args: &[String]) -> Result<(), String> {
    let mut request_id = None;
    let mut cwd: Option<String> = None;
    let mut workspace: Option<WorkspaceId> = None;
    let mut tab: Option<TabId> = None;
    let mut cmd_slice: &[String] = &[];
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            // After the program name, every flag belongs to the child.
            "--runtime-dir" => {
                let dir = args.get(i + 1).ok_or("--runtime-dir requires a path")?;
                runtime_override = Some(PathBuf::from(dir));
                i += 2;
            }
            "--request-id" => {
                if request_id.is_some() {
                    return Err("duplicate --request-id".into());
                }
                request_id = Some(
                    args.get(i + 1)
                        .ok_or("--request-id requires a value")?
                        .clone(),
                );
                i += 2;
            }
            "--cwd" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--cwd requires a path".to_string())?;
                cwd = Some(v.clone());
                i += 2;
            }
            "--workspace" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--workspace requires a workspace id (e.g. w1)".to_string())?;
                workspace = Some(v.parse().map_err(|e| format!("invalid --workspace: {e}"))?);
                i += 2;
            }
            "--tab" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--tab requires a tab id (e.g. w1:t1)".to_string())?;
                tab = Some(v.parse().map_err(|e| format!("invalid --tab: {e}"))?);
                i += 2;
            }
            "--" => {
                cmd_slice = &args[i + 1..];
                break;
            }
            _ => {
                cmd_slice = &args[i..];
                break;
            }
        }
    }

    let (program, prog_args) = if let Some((first, rest)) = cmd_slice.split_first() {
        (first.clone(), rest.to_vec())
    } else {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "sh".to_string());
        (shell, Vec::new())
    };

    let runtime_dir = resolve_runtime_dir(runtime_override, &[])?;
    let mut client = DaemonClient::connect(&runtime_dir)?;
    match client.call(RequestBody::Create {
        program,
        args: prog_args,
        cwd,
        workspace,
        tab,
        request_id,
        extra_env: Default::default(),
    })? {
        ResponseBody::Created { info } => {
            let pid_str = read_meta(&session_dir(&runtime_dir, info.id))
                .map(|m| m.child_pid.to_string())
                .unwrap_or_else(|_| "-".to_string());
            let pane_suffix = info
                .topology
                .as_ref()
                .map(|t| format!(", pane {}", t.pane))
                .unwrap_or_default();
            println!(
                "{} (pid {}, state {}{})",
                info.id,
                pid_str,
                fmt_state(&info.state),
                pane_suffix
            );
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(fmt_daemon_error(code, &message)),
        other => Err(format!("unexpected reply to create: {other:?}")),
    }
}

fn run_list(runtime_dir: &Path) -> Result<(), String> {
    let mut client = DaemonClient::connect(runtime_dir)?;
    match client.call(RequestBody::List)? {
        ResponseBody::Sessions { sessions } => {
            if sessions.is_empty() {
                println!("no sessions");
                return Ok(());
            }
            println!("{:<8} {:<16} {:<10} PID", "ID", "STATE", "ATTACHED");
            for s in sessions {
                let pid = matches!(s.state, StateInfo::Running | StateInfo::Stopping)
                    .then(|| read_meta(&session_dir(runtime_dir, s.id)).ok())
                    .flatten()
                    .map(|m| m.child_pid.to_string())
                    .unwrap_or_else(|| "-".into());
                println!(
                    "{:<8} {:<16} {:<10} {}",
                    s.id.to_string(),
                    fmt_state(&s.state),
                    s.attached_clients,
                    pid
                );
            }
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(fmt_daemon_error(code, &message)),
        other => Err(format!("unexpected reply to list: {other:?}")),
    }
}

fn run_resources(runtime_dir: &Path, args: &[String]) -> Result<(), CliError> {
    let json = match args {
        [] => false,
        [flag] if flag == "--json" => true,
        _ => {
            return Err(CliError::Usage {
                json: false,
                message: "usage: poimen resources [--json]".into(),
            });
        }
    };
    let mut client = DaemonClient::connect(runtime_dir).map_err(CliError::Message)?;
    let reply = client.call(RequestBody::Resources).map_err(|e| {
        // A request the daemon cannot read is answered without its id.
        CliError::Message(if e.ends_with("got 0") {
            "the running daemon does not know this command: restart it with this version".into()
        } else {
            e
        })
    })?;
    let (machine, sessions) = match reply {
        ResponseBody::Resources { machine, sessions } => (machine, sessions),
        ResponseBody::Error { code, message } => {
            return Err(CliError::Message(fmt_daemon_error(code, &message)));
        }
        other => return Err(CliError::Message(format!("unexpected reply: {other:?}"))),
    };
    if json {
        println!(
            "{}",
            serde_json::json!({ "ok": true, "machine": machine, "sessions": sessions })
        );
        return Ok(());
    }
    let unknown = || "unknown".to_string();
    let mib = |bytes: Option<u64>| bytes.map_or_else(unknown, |b| format!("{} MiB", b >> 20));
    println!("limit      {}", machine.limited_by.unwrap_or_else(unknown));
    println!("total      {}", mib(machine.total_bytes));
    println!(
        "available  {}, {} after reservations",
        mib(machine.available_bytes),
        mib(machine.available_left_bytes)
    );
    println!(
        "budget     {}, {} left",
        mib(machine.budget_bytes),
        mib(machine.budget_left_bytes)
    );
    println!("poimen     {}", mib(machine.overhead_bytes));
    if let Some(why) = machine.problem {
        println!("problem    {why}");
    }
    if sessions.is_empty() {
        println!("no open sessions");
        return Ok(());
    }
    println!(
        "\n{:<8} {:<9} {:<7} {:>10} {:<9} {:>9} {:>9} {:>7}",
        "SESSION", "STATE", "ROLE", "USED", "SOURCE", "RESERVED", "PENDING", "AGE"
    );
    for s in sessions {
        println!(
            "{:<8} {:<9} {:<7} {:>10} {:<9} {:>9} {:>9} {:>7}",
            s.id.to_string(),
            fmt_state(&s.state),
            s.role,
            mib(s.used_bytes),
            s.source.unwrap_or_else(unknown),
            mib(Some(s.reserved_bytes)),
            mib(s.pending_bytes),
            s.age_ms.map_or_else(unknown, |ms| format!("{ms} ms")),
        );
        if let Some(why) = s.problem {
            println!("         {why}");
        }
    }
    Ok(())
}

fn run_inspect(runtime_dir: &Path, id: SessionId) -> Result<(), String> {
    let mut client = DaemonClient::connect(runtime_dir)?;
    match client.call(RequestBody::Inspect { session: id })? {
        ResponseBody::Info { info } => {
            println!("id: {}", info.id);
            println!("owner: {}", info.owner);
            println!("state: {}", fmt_state(&info.state));
            println!("attached_clients: {}", info.attached_clients);
            if let Some(ref t) = info.topology {
                println!("machine: {}", t.machine);
                println!("workspace: {}", t.workspace);
                println!("tab: {}", t.tab);
                println!("pane: {}", t.pane);
            }
            if let Some(d) = info.drain {
                let outcome = match d.outcome {
                    poimen_protocol::holder::DrainOutcome::Complete => "complete",
                    poimen_protocol::holder::DrainOutcome::HeldOpen => "held_open",
                    poimen_protocol::holder::DrainOutcome::Error => "error",
                    poimen_protocol::holder::DrainOutcome::Unknown => "unknown",
                };
                println!("drain: {outcome} ({} bytes after exit)", d.bytes_after_exit);
            }
            if matches!(info.state, StateInfo::Running | StateInfo::Stopping)
                && let Ok((meta, status)) =
                    poimen_daemon::probe_holder(&session_dir(runtime_dir, info.id), info.id)
            {
                println!("holder_pid: {}", meta.holder_pid);
                println!("child_pid: {}", meta.child_pid);
                let (usage, source) = match (status.cgroup_memory_bytes, status.rss_bytes) {
                    (Some(bytes), _) => (bytes.to_string(), "cgroup_v2"),
                    (_, Some(bytes)) => (bytes.to_string(), "rss"),
                    _ => ("unknown".to_string(), "unknown"),
                };
                println!("memory_bytes: {usage}");
                println!("memory_source: {source}");
                let descendants = status
                    .descendant_count
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "unknown".into());
                println!("descendant_count: {descendants}");
                use poimen_protocol::holder::HolderCleanupCapability;
                let cleanup = match status.cleanup_capability {
                    Some(HolderCleanupCapability::CgroupV2Delegated) => "cgroup_v2_delegated",
                    Some(HolderCleanupCapability::ProcessGroupLimited { .. }) => {
                        "process_group_limited"
                    }
                    None => "unknown",
                };
                println!("cleanup_capability: {cleanup}");
                if let Ok(Some(report)) = poimen_local::cleanup::read(
                    &session_dir(runtime_dir, info.id),
                    &info.id.to_string(),
                    meta.holder_pid,
                    meta.child_pid,
                ) && !report.complete()
                {
                    println!("cleanup_status: incomplete");
                    println!("cleanup_survivors: {}", report.surviving_pids.len());
                    println!("cleanup_retry: poimen stop {}", info.id);
                }
                if let Some(h) = status.history {
                    println!("history_lines: {}", h.lines);
                    println!("history_grid_bytes: {}", h.grid_bytes);
                    println!("history_saved_lines: {}", h.saved_lines);
                    println!("history_disk_bytes: {}", h.disk_bytes);
                    println!("history_trimmed_lines: {}", h.trimmed_lines);
                    println!(
                        "history_rss_reclaimed_bytes: {}",
                        h.rss_reclaimed_bytes
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "unknown".into())
                    );
                    if let Some(message) = h.last_error {
                        println!("history_error: {message}");
                    }
                }
            }
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(fmt_daemon_error(code, &message)),
        other => Err(format!("unexpected reply to inspect: {other:?}")),
    }
}

fn run_stop(runtime_dir: &Path, id: SessionId) -> Result<(), String> {
    let mut client = DaemonClient::connect(runtime_dir)?;
    match client.call(RequestBody::Stop { session: id })? {
        ResponseBody::Stopping { info } => {
            println!("stopping {} (state {})", info.id, fmt_state(&info.state));
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(fmt_daemon_error(code, &message)),
        other => Err(format!("unexpected reply to stop: {other:?}")),
    }
}

fn run_config(args: &[String]) -> Result<(), String> {
    let sub = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| "usage: poimen config <init [--force]|path|show>".to_string())?;
    let root = config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(|e| e.to_string())?;

    match sub {
        "path" => {
            println!("toml: {}", user_file(&root).display());
            println!("lua:  {}", user_lua_file(&root).display());
            Ok(())
        }
        "init" => {
            let force = args.iter().any(|a| a == "--force");
            let lua = args.iter().any(|a| a == "--lua");
            let path = if lua {
                write_default_user_lua(&root, force).map_err(|e| e.to_string())?
            } else {
                write_default_user_config(&root, force).map_err(|e| e.to_string())?
            };
            println!("wrote {}", path.display());
            Ok(())
        }
        "check" => {
            let euid = current_uid().map_err(|e| e.to_string())?;
            let project = std::env::current_dir()
                .ok()
                .map(|d| d.join(".poimen").join("config.toml"))
                .filter(|p| p.exists());
            let _ = load_config(&root, project.as_deref(), euid).map_err(|e| e.to_string())?;
            roles_cli::validate_all_roles_and_skills()?;
            println!("config ok");
            Ok(())
        }
        "explain" => {
            let key = args
                .get(1)
                .ok_or_else(|| "usage: poimen config explain <key>".to_string())?;
            let euid = current_uid().map_err(|e| e.to_string())?;
            let project = std::env::current_dir()
                .ok()
                .map(|d| d.join(".poimen").join("config.toml"))
                .filter(|p| p.exists());
            let resolved =
                load_config(&root, project.as_deref(), euid).map_err(|e| e.to_string())?;
            let (value, source) = explain_key(&resolved, key)?;
            let src_label = match source {
                Source::Default => "default".to_string(),
                Source::User(f) => format!("user ({f})"),
                Source::Project(f) => format!("project ({f})"),
            };
            println!("{key} = {value} (source: {src_label})");
            Ok(())
        }
        "show" => {
            let euid = current_uid().map_err(|e| e.to_string())?;
            let project = std::env::current_dir()
                .ok()
                .map(|d| d.join(".poimen").join("config.toml"))
                .filter(|p| p.exists());
            let resolved =
                load_config(&root, project.as_deref(), euid).map_err(|e| e.to_string())?;
            let c = &resolved.config;
            println!("config_toml: {}", user_file(&root).display());
            println!("init_lua: {}", user_lua_file(&root).display());
            println!("session.max_concurrent: {}", c.session.max_concurrent);
            println!(
                "session.default_shell_profile: {}",
                c.session.default_shell_profile.as_deref().unwrap_or("-")
            );
            println!("terminal.scrollback_lines: {}", c.terminal.scrollback_lines);
            println!("terminal.max_paste_bytes: {}", c.terminal.max_paste_bytes);
            for key in poimen_config::FlowLimits::KEYS {
                let (value, _) = explain_key(&resolved, key)?;
                println!("{key}: {value}");
            }
            println!("tui.sidebar_open: {}", c.tui.sidebar_open);
            println!(
                "tui.sidebar_width: {}",
                c.tui
                    .sidebar_width
                    .map(|w| w.to_string())
                    .unwrap_or_else(|| "auto".to_string())
            );
            println!("tui.border_style: {}", c.tui.border_style.as_str());
            println!("tui.ascii_only: {}", c.tui.ascii_only);
            println!("theme.preset: {}", c.theme.preset.as_str());
            println!("keymap.prefix: {}", c.keymap.prefix);
            println!(
                "keymap.actions: new={} detach={} sidebar={} nav={} next={} prev={} stop={} reload={} vsplit={} hsplit={} next_pane={} zoom={}",
                c.keymap.new_session,
                c.keymap.detach,
                c.keymap.toggle_sidebar,
                c.keymap.focus_nav,
                c.keymap.next_session,
                c.keymap.prev_session,
                c.keymap.stop_session,
                c.keymap.reload_config,
                c.keymap.split_vertical,
                c.keymap.split_horizontal,
                c.keymap.next_pane,
                c.keymap.zoom_pane
            );
            println!("sources:");
            for (k, src) in &resolved.sources {
                let label = match src {
                    Source::Default => "default".to_string(),
                    Source::User(f) => format!("user ({f})"),
                    Source::Project(f) => format!("project ({f})"),
                };
                println!("  {k}: {label}");
            }
            Ok(())
        }
        other => Err(format!(
            "unknown config subcommand {other:?} (expected init, path, or show)"
        )),
    }
}

fn fmt_state(s: &StateInfo) -> String {
    match s {
        StateInfo::Starting => "starting".to_string(),
        StateInfo::Running => "running".to_string(),
        StateInfo::Stopping => "stopping".to_string(),
        StateInfo::Exited {
            status: ExitInfo::Code(c),
        } => format!("exited({c})"),
        StateInfo::Exited {
            status: ExitInfo::Signal(sig),
        } => format!("exited(sig {sig})"),
        StateInfo::Terminated {
            status: ExitInfo::Code(c),
        } => format!("terminated({c})"),
        StateInfo::Terminated {
            status: ExitInfo::Signal(sig),
        } => format!("terminated(sig {sig})"),
        StateInfo::Failed => "failed".to_string(),
    }
}

/// Run all executable modes with one compiled governor, preserving the CLI exit contract.
pub fn main_with_governor(governor: Box<dyn ResourceGovernor>) -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("__validation-supervisor") => return validation::supervise(governor.as_ref()),
        Some("__validation-exec") => return validation::execute(),
        _ => {}
    }
    match dispatch(std::env::args().skip(1), governor) {
        Ok(()) => ExitCode::SUCCESS,
        Err(CliError::Message(msg)) => {
            eprintln!("error: {msg}");
            ExitCode::from(1)
        }
        Err(CliError::JsonRuntime { code, message }) => {
            let err = serde_json::json!({
                "ok": false,
                "error": { "code": code, "message": message },
            });
            eprintln!("{err}");
            ExitCode::from(1)
        }
        Err(CliError::Usage {
            json: true,
            message,
        }) => {
            let err = serde_json::json!({
                "ok": false,
                "error": { "code": "usage_error", "message": message },
            });
            eprintln!("{err}");
            ExitCode::from(2)
        }
        Err(CliError::Usage {
            json: false,
            message,
        }) => {
            eprintln!("usage: {message}");
            ExitCode::from(2)
        }
    }
}

/// The network link: off unless the user's `[mesh] enabled = true`, and then it is run by the
/// helper `poimen-net`, which has to be installed next to `poimen` or on the `PATH`. A problem here
/// never stops the local daemon: it is reported and the daemon runs without a network.
fn net_settings() -> Option<poimen_daemon::NetSettings> {
    let cfg = mesh_config()?;
    let Some(program) = poimen_daemon::find_helper() else {
        eprintln!(
            "poimen: [mesh] enabled = true, but the network helper poimen-net was not found (put it next to poimen)"
        );
        return None;
    };
    let paths = poimen_daemon::default_key_path()
        .and_then(|k| Ok((k, poimen_daemon::default_state_path()?)));
    match paths {
        Ok((key_path, state_path)) => Some(poimen_daemon::NetSettings {
            program,
            key_path,
            state_path,
            relays: cfg.relays,
            relay_ca: cfg.relay_ca,
            allowed: cfg.allowed,
            port: cfg.port,
            bind: cfg.bind,
            advertise: cfg.advertise,
            announce_secs: None,
            door: None,
            client_door: None,
            ssh_port: cfg.ssh_port,
        }),
        Err(e) => {
            eprintln!("poimen network link not started: {e}");
            None
        }
    }
}

/// The user's `[mesh]` section when it is enabled.
fn mesh_config() -> Option<poimen_config::Mesh> {
    let cfg = poimen_config::config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .ok()
    .and_then(|root| poimen_config::load(&root, None, current_uid().ok()?).ok())?
    .config
    .mesh;
    cfg.enabled.then_some(cfg)
}

const MESH_USAGE: &str = "usage: poimen mesh id | grant PEER WORKSPACE [--kind KIND]... | terminals PEER WORKSPACE observe|write|off | ssh PEER on|off | ssh PEER [USER] [SSH_ARGS]... | quota PEER MIB SESSIONS | quota PEER off | terminal PEER SESSION [--write] | sessions PEER | revoke PEER [WORKSPACE] | grants [PEER] | create NETWORK | invite MEMBER | join INVITATION|- [--wait SECS] | remove MEMBER | members | fleet [--json] | capacity preview|submit|show|cancel|watch ... | propose --memory-mib MIB [--role worker|lead] [--transfer-bytes N] [--transfer-files N] [--quota PEER=MIB[:SESSIONS]]... [--max-rtt-ms MS] [--json] | enable [--relay URL]... [--port PORT] [--bind IP] [--advertise IP:PORT]... | disable | relay --host HOST [--contact EMAIL] | tunnel [--allow ID]... | doctor | pair | pending | approve ID@CODE|CODE|ID | deny ID@CODE|CODE|ID";

fn run_mesh(runtime_dir: &Path, args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("id") if args.len() == 1 => {
            print!("{}", machine_id()?);
            Ok(())
        }
        Some("sessions") => match args {
            [_, peer] => attach::run_remote_sessions(runtime_dir, peer),
            _ => Err(MESH_USAGE.to_string()),
        },
        Some("terminal") => match args {
            [_, peer, target] => attach::run_remote_terminal(runtime_dir, peer, target, false),
            [_, peer, target, flag] if flag == "--write" => {
                attach::run_remote_terminal(runtime_dir, peer, target, true)
            }
            _ => Err(MESH_USAGE.to_string()),
        },
        // `ssh PEER on|off` is the grant; `ssh PEER [USER] [ARGS...]` logs in through the tunnel.
        Some("ssh")
            if args.len() >= 2
                && !(args.len() == 3 && matches!(args[2].as_str(), "on" | "off")) =>
        {
            ssh::run_ssh(runtime_dir, &args[1], &args[2..])
        }
        Some("ssh-proxy") => match args {
            [_, peer] => ssh::run_proxy(runtime_dir, peer),
            _ => Err(MESH_USAGE.to_string()),
        },
        Some("grant" | "terminals" | "ssh" | "quota" | "revoke" | "grants") => {
            mesh_access(runtime_dir, args)
        }
        Some("fleet") => mesh_fleet(runtime_dir, args),
        Some("capacity") => capacity::run(runtime_dir, &args[1..]),
        Some("propose") => mesh_propose(runtime_dir, args),
        Some("enable" | "disable") => mesh_switch(args),
        Some("relay") => mesh_relay(runtime_dir, args),
        Some("tunnel") => {
            let mut allow = Vec::new();
            let mut rest = args[1..].iter();
            while let Some(flag) = rest.next() {
                match (flag.as_str(), rest.next()) {
                    ("--allow", Some(id)) => allow.push(id.clone()),
                    _ => return Err(MESH_USAGE.to_string()),
                }
            }
            tunnel::run(runtime_dir, machine_id()?.trim().to_owned(), allow)
        }
        Some("doctor") if args.len() == 1 => mesh_doctor(runtime_dir),
        Some("pair" | "approve" | "deny") => mesh_network(runtime_dir, args),
        Some("pending") if args.len() == 1 => mesh_pending(runtime_dir),
        Some("create" | "invite" | "join" | "remove" | "members") => {
            mesh_network(runtime_dir, args)
        }
        _ => Err(MESH_USAGE.into()),
    }
}

/// `poimen mesh enable [--relay URL]... [--port PORT] [--bind IP] [--advertise IP:PORT]...` and
/// `disable`: switch the link on or off in the user's configuration, which the daemon reads when it
/// starts.
fn mesh_switch(args: &[String]) -> Result<(), String> {
    let on = args.first().is_some_and(|c| c == "enable");
    let mut patch = poimen_config::mesh::MeshPatch {
        enabled: on,
        ..Default::default()
    };
    let mut rest = args[1..].iter();
    while let Some(flag) = rest.next() {
        match (on, flag.as_str(), rest.next()) {
            (true, "--relay", Some(url)) => {
                patch.relays.get_or_insert_with(Vec::new).push(url.clone())
            }
            (true, "--port", Some(raw)) => {
                let port: u16 = raw
                    .parse()
                    .map_err(|_| format!("invalid --port {raw:?}: expected 1..=65535"))?;
                patch.port = Some(port);
            }
            (true, "--bind", Some(ip)) => patch.bind = Some(ip.clone()),
            (true, "--advertise", Some(addr)) => patch
                .advertise
                .get_or_insert_with(Vec::new)
                .push(addr.clone()),
            _ => return Err(MESH_USAGE.to_string()),
        }
    }
    let root = config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(|e| e.to_string())?;
    let path = user_file(&root);
    let written =
        poimen_config::mesh::set_mesh_options_in_toml(&path, patch).map_err(|e| e.to_string())?;
    println!(
        "network link {} in {}",
        if written.enabled {
            "switched on"
        } else {
            "switched off"
        },
        path.display()
    );
    if written.enabled {
        let direct_configured =
            written.port.is_some() || written.bind.is_some() || !written.advertise.is_empty();
        if written.relays.is_empty() {
            if direct_configured {
                println!(
                    "direct mode configured (no relay): {}",
                    mesh_help::direct_summary(
                        written.bind.as_deref(),
                        written.port,
                        &written.advertise
                    )
                );
            } else {
                println!("no relay set: only machines that reach each other directly will connect");
                println!(
                    "  for a VPS with public IP or WireGuard (no relay): poimen mesh enable --port 7845 [--bind <ip>]"
                );
                println!(
                    "  or with a relay: poimen mesh enable --relay https://<your relay host>  (see: poimen mesh relay)"
                );
            }
        } else if written
            .relays
            .iter()
            .any(|r| r.contains(mesh_help::PUBLIC_RELAY_MARK))
        {
            println!("warning: that relay is a public one for tests; run your own for real use");
        }
    }
    println!("restart the daemon to apply it; your terminals keep running");
    Ok(())
}

/// `poimen mesh relay --host H [--contact E]`: the configuration of a relay for your own machines.
fn mesh_relay(runtime_dir: &Path, args: &[String]) -> Result<(), String> {
    let (mut host, mut contact) = (None, None);
    let mut it = args[1..].iter();
    while let Some(flag) = it.next() {
        match (flag.as_str(), it.next()) {
            ("--host", Some(v)) => host = Some(v.clone()),
            ("--contact", Some(v)) => contact = Some(v.clone()),
            _ => return Err(MESH_USAGE.to_string()),
        }
    }
    let host = host.ok_or_else(|| MESH_USAGE.to_string())?;
    // The members of the network, when the daemon is there to say: their ids go in the allow list.
    let members = DaemonClient::connect(runtime_dir)
        .ok()
        .and_then(|mut c| c.call(RequestBody::MeshStatus).ok())
        .map(|r| match r {
            ResponseBody::MeshNetwork { members, .. } => members,
            _ => Vec::new(),
        })
        .unwrap_or_default();
    print!(
        "{}",
        mesh_help::relay_config(&host, contact.as_deref(), &members)?
    );
    Ok(())
}

fn user_mesh() -> poimen_config::Mesh {
    config_root(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .ok()
    .and_then(|root| load_config(&root, None, current_uid().ok()?).ok())
    .map(|r| r.config.mesh)
    .unwrap_or_default()
}

/// `poimen mesh doctor`: why two machines might not connect, in the order a person would check.
fn mesh_doctor(runtime_dir: &Path) -> Result<(), String> {
    let mesh = user_mesh();
    let daemon = DaemonClient::connect(runtime_dir).ok().map(|mut c| {
        let network = match c.call(RequestBody::MeshStatus) {
            Ok(ResponseBody::MeshNetwork { role, members, .. }) => Ok((role, members.len())),
            Ok(ResponseBody::Error { message, .. }) => Err(message),
            _ => Err("no answer about the network".to_string()),
        };
        let fleet = match (&network, c.call(RequestBody::MeshFleet)) {
            (Ok(_), Ok(ResponseBody::MeshFleet { rows })) => rows,
            _ => Vec::new(),
        };
        mesh_help::DaemonView { network, fleet }
    });
    let checks = mesh_help::diagnose(&mesh_help::Inputs {
        helper_found: poimen_daemon::find_helper().is_some(),
        enabled: mesh.enabled,
        relays: &mesh.relays,
        port: mesh.port,
        bind: mesh.bind.as_deref(),
        advertise: &mesh.advertise,
        interfaces: &poimen_local::interfaces::addresses(),
        daemon,
    });
    for check in &checks {
        println!("{}", check.line());
    }
    if mesh_help::healthy(&checks) {
        Ok(())
    } else {
        Err("some checks failed: fix them in the order shown".into())
    }
}

/// For an open invitation, print the code this machine will show to the person at the other
/// one, before waiting. The authority shows the same code next to the request. Returns whether
/// the invitation was open.
fn announce_pairing_code(invitation: &str) -> bool {
    let Some(code) = poimen_tui::network::pairing_code(invitation) else {
        return false;
    };
    println!("pairing code: {code}");
    println!("Verify the code and machine ID independently with the operator.");
    println!("Waiting for approval (poimen mesh pending on the other machine)...");
    true
}

/// Read one private line without putting the invitation in shell history or argv.
fn read_invitation() -> Result<String, String> {
    use std::io::{BufRead, IsTerminal, Read};
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(
            "pipe the private invitation to mesh join - or use Join network in Hosts".into(),
        );
    }
    let mut line = String::new();
    stdin
        .lock()
        .take(16385)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    if line.len() > 16384 || line.trim().is_empty() {
        return Err("expected one invitation line on stdin".into());
    }
    Ok(line.trim().to_owned())
}

/// Run the network helper to get the public machine ID.
fn machine_id() -> Result<String, String> {
    let key = poimen_daemon::default_key_path().map_err(|e| e.to_string())?;
    helper(&["id", "--key", &key.display().to_string()])
}

fn helper(args: &[&str]) -> Result<String, String> {
    let program = poimen_daemon::find_helper().ok_or_else(|| {
        "the network helper poimen-net was not found: put it next to poimen".to_string()
    })?;
    let out = std::process::Command::new(program)
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// The requests to join that wait for a person, with the code to compare for each.
fn mesh_pending(runtime_dir: &Path) -> Result<(), String> {
    let mut client = DaemonClient::connect(runtime_dir)?;
    match client.call(RequestBody::MeshPending)? {
        ResponseBody::MeshPending { rows } => {
            if rows.is_empty() {
                println!("no requests waiting");
                return Ok(());
            }
            println!("{:<72} {:>5}", "MACHINE ID@CODE", "AGE");
            for r in rows {
                println!("{:<72} {:>4}s", r.selector(), r.age_secs);
            }
            println!("Verify the full ID and code with the other operator independently.");
            for line in poimen_tui::network::PAIRING_SCOPE {
                println!("{line}");
            }
            println!("poimen mesh approve ID@CODE spends the invitation for this machine.");
            println!(
                "poimen mesh deny ID@CODE rejects this request and keeps the invitation valid."
            );
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(fmt_daemon_error(code, &message)),
        other => Err(format!("unexpected reply: {other:?}")),
    }
}

/// The other machines of the network: state, how each is reached and how old its last signal is.
/// Plain ASCII, one line per machine, so it reads in 80 columns and in a script.
fn mesh_fleet(runtime_dir: &Path, args: &[String]) -> Result<(), String> {
    let json = match args {
        [_] => false,
        [_, flag] if flag == "--json" => true,
        _ => return Err(MESH_USAGE.to_string()),
    };
    let mut client = DaemonClient::connect(runtime_dir)?;
    match client.call(RequestBody::MeshFleet)? {
        ResponseBody::MeshFleet { rows } => {
            if json {
                for row in &rows {
                    println!("{}", serde_json::to_string(row).map_err(|e| e.to_string())?);
                }
                return Ok(());
            }
            if rows.is_empty() {
                println!("no other machines");
                return Ok(());
            }
            println!(
                "{:<12} {:<8} {:<7} {:>7} {:>7} {:>8} {:>13}",
                "MACHINE", "STATE", "VIA", "RTT", "AGE", "SESSIONS", "MEM FREE/ALL"
            );
            for r in rows {
                let dash = || "-".to_string();
                println!(
                    "{:<12} {:<8} {:<7} {:>7} {:>7} {:>8} {:>13}",
                    &r.id[..12.min(r.id.len())],
                    r.state,
                    r.transport.clone().unwrap_or_else(dash),
                    r.rtt_ms.map_or_else(dash, |v| format!("{v} ms")),
                    r.age_secs.map_or_else(dash, |v| format!("{v} s")),
                    r.sessions.map_or_else(dash, |v| v.to_string()),
                    match (r.mem_available_mib, r.mem_total_mib) {
                        (Some(a), Some(t)) => format!("{a}/{t} MiB"),
                        _ => dash(),
                    },
                );
            }
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(fmt_daemon_error(code, &message)),
        other => Err(format!("unexpected reply: {other:?}")),
    }
}

/// Deterministic placement proposal over the local daemon's live telemetry and connected mesh
/// fleet (P22 / #168, A23). Plain ASCII (<= 80 columns) or `--json`; never starts or migrates
/// processes.
fn mesh_propose(runtime_dir: &Path, args: &[String]) -> Result<(), String> {
    use poimen_domain::placement::{
        CandidateMachine, PlacementDemand, PlacementRole, TransferSummary, propose_machine,
    };

    let mut memory_mib: Option<u64> = None;
    let mut role = PlacementRole::Worker;
    let mut transfer_bytes: u64 = 0;
    let mut transfer_files: u32 = 0;
    let mut max_rtt_ms: Option<u64> = None;
    let mut json = false;
    // Peer quotas supplied explicitly for remote machines: (hex_prefix_lower, mem_mib, max_sessions).
    let mut peer_quotas: Vec<(String, u64, u32)> = Vec::new();

    let mut rest = args[1..].iter();
    while let Some(flag) = rest.next() {
        match flag.as_str() {
            "--json" => json = true,
            "--memory-mib" => {
                let raw = rest.next().ok_or_else(|| MESH_USAGE.to_string())?;
                memory_mib = Some(
                    raw.parse::<u64>()
                        .map_err(|_| format!("invalid --memory-mib value {raw:?}"))?,
                );
            }
            "--role" => {
                let raw = rest.next().ok_or_else(|| MESH_USAGE.to_string())?;
                role = match raw.as_str() {
                    "worker" => PlacementRole::Worker,
                    "lead" => PlacementRole::Lead,
                    _ => return Err(format!("invalid --role {raw:?}: expected worker or lead")),
                };
            }
            "--transfer-bytes" => {
                let raw = rest.next().ok_or_else(|| MESH_USAGE.to_string())?;
                transfer_bytes = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --transfer-bytes value {raw:?}"))?;
            }
            "--transfer-files" => {
                let raw = rest.next().ok_or_else(|| MESH_USAGE.to_string())?;
                transfer_files = raw
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --transfer-files value {raw:?}"))?;
            }
            "--max-rtt-ms" => {
                let raw = rest.next().ok_or_else(|| MESH_USAGE.to_string())?;
                max_rtt_ms = Some(
                    raw.parse::<u64>()
                        .map_err(|_| format!("invalid --max-rtt-ms value {raw:?}"))?,
                );
            }
            "--quota" => {
                let raw = rest.next().ok_or_else(|| MESH_USAGE.to_string())?;
                let (peer, spec) = raw.split_once('=').ok_or_else(|| {
                    format!("invalid --quota {raw:?}: expected PEER=MIB[:SESSIONS]")
                })?;
                let (mib_s, sess_s) = match spec.split_once(':') {
                    Some((m, s)) => (m, Some(s)),
                    None => (spec, None),
                };
                let mib: u64 = mib_s
                    .parse()
                    .map_err(|_| format!("invalid memory MiB in --quota {raw:?}"))?;
                let sess: u32 = match sess_s {
                    Some(s) => s
                        .parse()
                        .map_err(|_| format!("invalid sessions in --quota {raw:?}"))?,
                    None => 1,
                };
                peer_quotas.push((peer.trim().to_ascii_lowercase(), mib, sess));
            }
            _ => return Err(MESH_USAGE.to_string()),
        }
    }

    let mem_mib = memory_mib.ok_or_else(|| "missing required --memory-mib MIB".to_string())?;
    let demand = PlacementDemand {
        memory_bytes: mem_mib.saturating_mul(1024 * 1024),
        cpu_millis: None,
        disk_bytes: None,
        gpu_required: false,
        provider: None,
        role,
        transfer: TransferSummary {
            files: transfer_files,
            bytes: transfer_bytes,
            manifest_valid: true,
            contains_secrets: false,
        },
        max_cost_cents: None,
        max_rtt_ms,
    };

    let mut client = DaemonClient::connect(runtime_dir)?;
    let (local_mem, local_sessions) = match client.call(RequestBody::Resources)? {
        ResponseBody::Resources { machine, sessions } => (machine, sessions),
        ResponseBody::Error { code, message } => return Err(fmt_daemon_error(code, &message)),
        other => return Err(format!("unexpected reply: {other:?}")),
    };

    let local_id = machine_id()
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".into());
    let local_managed_used = local_mem.budget_bytes.and_then(|b| {
        local_mem
            .budget_left_bytes
            .map(|left| b.saturating_sub(left))
    });
    let local_unconsumed: u64 = local_sessions.iter().filter_map(|s| s.pending_bytes).sum();

    let mut candidates = vec![CandidateMachine {
        machine_id: local_id,
        is_local: true,
        online: true,
        execution_authorized: true,
        sample_age_secs: Some(0),
        quota_memory_free_bytes: None,
        quota_max_sessions: None,
        active_sessions: local_sessions.len() as u32,
        budget_bytes: local_mem.budget_bytes,
        managed_used_bytes: local_managed_used,
        host_available_bytes: local_mem.available_bytes,
        unconsumed_reservations_bytes: local_unconsumed,
        cpu_available_millis: None,
        disk_available_bytes: None,
        gpu_available: None,
        available_providers: Vec::new(),
        estimated_cost_cents: None,
        rtt_ms: Some(0),
        deadline_feasible: true,
    }];

    // Add connected mesh peers if the network link is running.
    if let Ok(ResponseBody::MeshFleet { rows }) = client.call(RequestBody::MeshFleet) {
        for r in rows {
            let id_lower = r.id.to_ascii_lowercase();
            let matched_quota = peer_quotas
                .iter()
                .find(|(prefix, _, _)| !prefix.is_empty() && id_lower.starts_with(prefix));
            let total_bytes = r.mem_total_mib.map(|m| m.saturating_mul(1024 * 1024));
            let avail_bytes = r.mem_available_mib.map(|m| m.saturating_mul(1024 * 1024));
            let est_budget = total_bytes.map(|t| t.saturating_mul(70).saturating_div(100));
            candidates.push(CandidateMachine {
                machine_id: r.id,
                is_local: false,
                online: r.state == "online",
                execution_authorized: matched_quota.is_some(),
                sample_age_secs: r.age_secs,
                quota_memory_free_bytes: matched_quota
                    .map(|(_, mib, _)| mib.saturating_mul(1024 * 1024)),
                quota_max_sessions: matched_quota.map(|(_, _, sess)| *sess),
                active_sessions: r.sessions.unwrap_or(0),
                budget_bytes: est_budget,
                managed_used_bytes: est_budget.map(|_| 0),
                host_available_bytes: avail_bytes,
                unconsumed_reservations_bytes: 0,
                cpu_available_millis: None,
                disk_available_bytes: None,
                gpu_available: None,
                available_providers: Vec::new(),
                estimated_cost_cents: None,
                rtt_ms: r.rtt_ms,
                deadline_feasible: true,
            });
        }
    }

    let proposal = propose_machine(&demand, &candidates);
    if json {
        let mut output = serde_json::to_value(&proposal).map_err(|e| e.to_string())?;
        output["estimate"] = serde_json::Value::Bool(true);
        println!(
            "{}",
            serde_json::to_string_pretty(&output).map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    println!("ESTIMATE ONLY  Manual quota hints cannot authorize a launch.");

    match &proposal.selected {
        Some(win) => {
            let short = &win.machine_id[..12.min(win.machine_id.len())];
            let where_s = if win.is_local { "local" } else { "remote" };
            println!(
                "PROPOSE  {short} ({where_s}) | margin {} MiB | sessions {}",
                win.margin_bytes >> 20,
                win.active_sessions
            );
        }
        None => {
            println!("PROPOSE  NONE (keep local or wait)");
        }
    }
    println!("REASON   {}", proposal.tie_break_detail);
    println!(
        "DATA     {} bytes ({} files) | confirm: manual | no live migration",
        proposal.data_to_move.bytes, proposal.data_to_move.files
    );
    if !proposal.candidates.is_empty() {
        println!(
            "\n{:<12} {:<6} {:>10} {:>8} {:<8}",
            "ELIGIBLE", "LOC", "MARGIN", "SESS", "LIMIT"
        );
        for c in &proposal.candidates {
            println!(
                "{:<12} {:<6} {:>7} MiB {:>8} {:<8}",
                &c.machine_id[..12.min(c.machine_id.len())],
                if c.is_local { "local" } else { "remote" },
                c.margin_bytes >> 20,
                c.active_sessions,
                format!("{:?}", c.bottleneck).to_ascii_lowercase(),
            );
        }
    }
    if !proposal.excluded.is_empty() {
        println!("\n{:<12} {:<20} REASON", "EXCLUDED", "CODE");
        for e in &proposal.excluded {
            let tag = if e.refresh_telemetry {
                " [refresh]"
            } else {
                ""
            };
            println!(
                "{:<12} {:<20} {}{tag}",
                &e.machine_id[..12.min(e.machine_id.len())],
                format!("{:?}", e.code).to_ascii_lowercase(),
                e.reason
            );
        }
    }
    Ok(())
}

/// Create a network, invite a machine, join one, remove a member, or show the network. Like the
/// access commands they go through the daemon and the daemon refuses them from an agent's pane.
fn mesh_network(runtime_dir: &Path, args: &[String]) -> Result<(), String> {
    let usage = || MESH_USAGE.to_string();
    let request = match args {
        [cmd, id] if cmd == "create" => RequestBody::MeshCreate {
            network_id: id.clone(),
        },
        [cmd, member] if cmd == "invite" => RequestBody::MeshInvite {
            member: member.clone(),
        },
        [cmd, member] if cmd == "remove" => RequestBody::MeshRemove {
            member: member.clone(),
        },
        [cmd] if cmd == "members" => RequestBody::MeshStatus,
        [cmd] if cmd == "pair" => RequestBody::MeshPair,
        [cmd, who] if cmd == "approve" => RequestBody::MeshApprove { who: who.clone() },
        [cmd, who] if cmd == "deny" => RequestBody::MeshDeny { who: who.clone() },
        [cmd, invitation, rest @ ..] if cmd == "join" => {
            // An open invitation waits for a person on the other side: say which code to compare, now.
            let invitation = if invitation == "-" {
                read_invitation()?
            } else {
                invitation.clone()
            };
            let open = announce_pairing_code(&invitation);
            let wait = match rest {
                [] if open => 120,
                [] => 30,
                [flag, secs] if flag == "--wait" => secs.parse::<u32>().map_err(|_| usage())?,
                _ => return Err(usage()),
            };
            RequestBody::MeshJoin {
                invitation,
                wait_ms: wait.saturating_mul(1000),
            }
        }
        _ => return Err(usage()),
    };
    // The daemon answers within what a join was given plus 15 s: outwait it, so that its answer is
    // the one shown and not a time-out of this end.
    let wait_ms = match &request {
        RequestBody::MeshJoin { wait_ms, .. } => *wait_ms,
        _ => 0,
    };
    let patience = Duration::from_millis(u64::from(wait_ms)) + Duration::from_secs(20);
    let mut client = DaemonClient::connect(runtime_dir)?;
    let reply = client
        .0
        .call_until(request, Instant::now() + patience)
        .map_err(|e| e.to_string())?;
    match reply {
        ResponseBody::MeshNetwork {
            role,
            network_id,
            epoch,
            authority,
            members,
            invitation,
        } => {
            if let Some(text) = invitation {
                println!("{text}");
                if args.first().is_some_and(|c| c == "pair") {
                    eprintln!("Share privately. The invitation works once for 15 minutes.");
                    eprintln!(
                        "Review poimen mesh pending and compare the ID and code independently."
                    );
                } else {
                    eprintln!(
                        "Share privately with the verified ID. It works once for 15 minutes."
                    );
                    eprintln!("This ID can join without further approval.");
                    for line in poimen_tui::network::PAIRING_SCOPE {
                        eprintln!("{line}");
                    }
                }
                return Ok(());
            }
            match network_id {
                None => println!("no network"),
                Some(id) => {
                    println!("network {id} role {role} epoch {epoch}");
                    if let Some(a) = authority {
                        println!("authority {a}");
                    }
                    for m in members {
                        println!("member {m}");
                    }
                }
            }
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(fmt_daemon_error(code, &message)),
        other => Err(format!("unexpected reply: {other:?}")),
    }
}

/// Operator commands for what remote machines may observe. They go through the daemon, which owns
/// the store, and the daemon refuses them when they come from inside an agent's pane.
fn mesh_access(runtime_dir: &Path, args: &[String]) -> Result<(), String> {
    let usage = || MESH_USAGE.to_string();
    let request = match args {
        [cmd, peer, workspace, rest @ ..] if cmd == "grant" => {
            let mut kinds = Vec::new();
            let mut it = rest.iter();
            while let Some(flag) = it.next() {
                match (flag.as_str(), it.next()) {
                    ("--kind", Some(kind)) => kinds.push(kind.clone()),
                    _ => return Err(usage()),
                }
            }
            RequestBody::PeerGrant {
                peer: peer.clone(),
                workspace: workspace.clone(),
                kinds,
            }
        }
        [cmd, peer, workspace, level] if cmd == "terminals" => RequestBody::PeerTerminals {
            peer: peer.clone(),
            workspace: workspace.clone(),
            access: match level.as_str() {
                "observe" => Some(poimen_protocol::terminal::Access::Observe),
                "write" => Some(poimen_protocol::terminal::Access::Write),
                "off" => None,
                _ => return Err(usage()),
            },
        },
        [cmd, peer, level] if cmd == "ssh" => RequestBody::PeerSsh {
            peer: peer.clone(),
            allow: match level.as_str() {
                "on" => true,
                "off" => false,
                _ => return Err(usage()),
            },
        },
        [cmd, peer, level] if cmd == "quota" && level == "off" => RequestBody::PeerQuota {
            peer: peer.clone(),
            memory_mib: 0,
            max_sessions: 0,
        },
        [cmd, peer, mib, sessions] if cmd == "quota" => {
            let memory_mib: u64 = mib.parse().map_err(|_| usage())?;
            let max_sessions: u32 = sessions.parse().map_err(|_| usage())?;
            if memory_mib == 0 || max_sessions == 0 {
                return Err(usage());
            }
            RequestBody::PeerQuota {
                peer: peer.clone(),
                memory_mib,
                max_sessions,
            }
        }
        [cmd, peer] if cmd == "revoke" => RequestBody::PeerRevoke {
            peer: peer.clone(),
            workspace: None,
        },
        [cmd, peer, workspace] if cmd == "revoke" => RequestBody::PeerRevoke {
            peer: peer.clone(),
            workspace: Some(workspace.clone()),
        },
        [cmd] if cmd == "grants" => RequestBody::PeerGrants { peer: None },
        [cmd, peer] if cmd == "grants" => RequestBody::PeerGrants {
            peer: Some(peer.clone()),
        },
        _ => return Err(usage()),
    };
    let revoking = matches!(request, RequestBody::PeerRevoke { .. });
    let granting = matches!(
        request,
        RequestBody::PeerGrant { .. } | RequestBody::PeerTerminals { .. }
    );
    let ssh_switch = match &request {
        RequestBody::PeerSsh { allow, .. } => Some(*allow),
        _ => None,
    };
    let quota_set = match &request {
        RequestBody::PeerQuota {
            memory_mib,
            max_sessions,
            ..
        } => Some((*memory_mib, *max_sessions)),
        _ => None,
    };
    let mut client = DaemonClient::connect(runtime_dir)?;
    match client.call(request)? {
        ResponseBody::PeerAccess {
            grants,
            changed,
            ssh,
            quotas,
            ..
        } => {
            if let Some(allow) = ssh_switch {
                println!("ssh {}", if allow { "on" } else { "off" });
                return Ok(());
            }
            if let Some((mib, sessions)) = quota_set {
                if mib == 0 {
                    println!("quota off");
                } else {
                    println!("quota {mib} MiB {sessions} sessions");
                }
                return Ok(());
            }
            if revoking {
                println!("revoked {changed} grant(s)");
            } else if granting {
                println!("granted");
            } else if grants.is_empty() && ssh.is_empty() && quotas.is_empty() {
                println!("no peer grants");
            }
            if !revoking {
                for g in grants {
                    // What it reads, then what it may do in the terminals: "-" is nothing.
                    let kinds = if !g.reads {
                        "-".to_string()
                    } else if g.kinds.is_empty() {
                        "all".to_string()
                    } else {
                        g.kinds.join(",")
                    };
                    let terminals = match g.terminals {
                        Some(poimen_protocol::terminal::Access::Observe) => "terminals:observe",
                        Some(poimen_protocol::terminal::Access::Write) => "terminals:write",
                        None => "terminals:-",
                    };
                    println!("{} {} {} {}", g.peer, g.workspace, kinds, terminals);
                }
                for peer in ssh {
                    println!("{peer} ssh");
                }
                for q in quotas {
                    println!(
                        "{} quota {} MiB {} sessions",
                        q.peer, q.memory_mib, q.max_sessions
                    );
                }
            }
            Ok(())
        }
        ResponseBody::Error { code, message } => Err(fmt_daemon_error(code, &message)),
        other => Err(format!("unexpected reply: {other:?}")),
    }
}
