//! Single-binary `poimen` CLI: `daemon`, `holder`, and session client commands (`start`, `list`, `inspect`, `attach`, `stop`).

mod attach;
mod client;

use crate::attach::run_attach;
use crate::client::{DaemonClient, fmt_daemon_error};
use poimen_daemon::{
    Config as DaemonConfig, current_uid, default_runtime_dir, read_meta, serve as serve_daemon,
    session_dir, socket_path,
};
use poimen_domain::session::SessionId;
use poimen_holder::pty::Size;
use poimen_holder::{Config as HolderConfig, serve as serve_holder};
use poimen_protocol::{ExitInfo, RequestBody, ResponseBody, StateInfo};
use std::path::{Path, PathBuf};
use std::time::Duration;

const USAGE: &str = "\
poimen — persistent runtime for coding agents and shells

USAGE:
  poimen [--runtime-dir <DIR>] <COMMAND> [OPTIONS]

COMMANDS:
  tui [--ascii]                Open the interactive workspace TUI (auto-starts daemon)
  daemon                       Run the per-user daemon
  start [--cwd <DIR>] [-- <CMD> [ARGS...]]
                               Start a new shell or command session
  list                         List sessions managed by the daemon
  inspect <SESSION>            Show session details and PIDs
  attach <SESSION>             Attach to a running session (Ctrl-] to detach)
  stop <SESSION>               Terminate a session and its process tree
  holder --session <ID> --dir <DIR> [--cwd <DIR>] [--rows N] [--cols N] -- <CMD> [ARGS...]
                               Internal mode launched by the daemon to own one PTY
  version                      Print version
  help                         Show this help

ENVIRONMENT:
  POIMEN_RUNTIME_DIR           Overrides the runtime directory (default: $XDG_RUNTIME_DIR/poimen)";

pub fn run<I>(args: I) -> Result<(), String>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter().peekable();
    let mut runtime_override: Option<PathBuf> = None;

    while let Some(arg) = iter.peek() {
        match arg.as_str() {
            "--runtime-dir" => {
                iter.next();
                let dir = iter
                    .next()
                    .ok_or_else(|| "--runtime-dir requires a path".to_string())?;
                runtime_override = Some(PathBuf::from(dir));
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
        "holder" => run_holder(&rest),
        "tui" => {
            let (runtime, rest) = extract_runtime_dir(runtime_override, rest)?;
            let ascii_only = rest.iter().any(|a| a == "--ascii");
            let exe =
                std::env::current_exe().map_err(|e| format!("cannot locate poimen binary: {e}"))?;
            poimen_tui::run_tui(&runtime, &exe, ascii_only)
        }
        "daemon" => {
            let runtime = resolve_runtime_dir(runtime_override, &rest)?;
            run_daemon(&runtime)
        }
        "start" => {
            let (runtime, rest) = extract_runtime_dir(runtime_override, rest)?;
            run_start(&runtime, &rest)
        }
        "list" => {
            let (runtime, _) = extract_runtime_dir(runtime_override, rest)?;
            run_list(&runtime)
        }
        "inspect" => {
            let (runtime, rest) = extract_runtime_dir(runtime_override, rest)?;
            let id = parse_session_arg(&rest, "inspect")?;
            run_inspect(&runtime, id)
        }
        "attach" => {
            let (runtime, rest) = extract_runtime_dir(runtime_override, rest)?;
            let id = parse_session_arg(&rest, "attach")?;
            run_attach(&runtime, id)
        }
        "stop" => {
            let (runtime, rest) = extract_runtime_dir(runtime_override, rest)?;
            let id = parse_session_arg(&rest, "stop")?;
            run_stop(&runtime, id)
        }
        other => Err(format!(
            "unknown command {other:?}\nrun `poimen --help` for usage"
        )),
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
    default_runtime_dir().map_err(|e| e.to_string())
}

fn parse_session_arg(args: &[String], cmd: &str) -> Result<SessionId, String> {
    let raw = args
        .first()
        .ok_or_else(|| format!("usage: poimen {cmd} <session-id>"))?;
    raw.parse::<SessionId>()
        .map_err(|_| format!("invalid session id {raw:?} (expected e.g. s1)"))
}

fn run_daemon(runtime_dir: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate poimen binary: {e}"))?;
    let owner_uid = current_uid().map_err(|e| format!("cannot determine uid: {e}"))?;
    eprintln!(
        "poimen daemon listening on {} (pid {})",
        socket_path(runtime_dir).display(),
        std::process::id()
    );
    serve_daemon(DaemonConfig {
        runtime_dir: runtime_dir.to_path_buf(),
        holder_program: exe,
        holder_args: vec!["holder".to_string()],
        owner_uid,
    })
    .map_err(|e| format!("daemon exited with error: {e}"))
}

fn run_holder(args: &[String]) -> Result<(), String> {
    let mut session: Option<SessionId> = None;
    let mut dir: Option<PathBuf> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut rows: u16 = 24;
    let mut cols: u16 = 80;
    let mut linger_ms: u64 = 2000;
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
            "--" => {
                cmd_slice = &args[i + 1..];
                break;
            }
            other => return Err(format!("unknown holder option {other:?}")),
        }
    }

    let session = session.ok_or_else(|| "holder requires --session <id>".to_string())?;
    let dir = dir.ok_or_else(|| "holder requires --dir <path>".to_string())?;
    let (program, prog_args) = cmd_slice
        .split_first()
        .ok_or_else(|| "holder requires `-- <program> [args...]`".to_string())?;

    serve_holder(HolderConfig {
        session,
        dir,
        program: program.clone(),
        args: prog_args.to_vec(),
        cwd,
        size: Size { rows, cols },
        linger: Duration::from_millis(linger_ms),
    })
    .map_err(|e| format!("holder error: {e}"))
}

fn run_start(runtime_dir: &Path, args: &[String]) -> Result<(), String> {
    let mut cwd: Option<String> = None;
    let mut cmd_slice: &[String] = &[];
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--cwd" => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| "--cwd requires a path".to_string())?;
                cwd = Some(v.clone());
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

    let mut client = DaemonClient::connect(runtime_dir)?;
    match client.call(RequestBody::Create {
        program,
        args: prog_args,
        cwd,
    })? {
        ResponseBody::Created { info } => {
            let pid_str = read_meta(&session_dir(runtime_dir, info.id))
                .map(|m| m.child_pid.to_string())
                .unwrap_or_else(|_| "-".to_string());
            println!(
                "{} (pid {}, state {})",
                info.id,
                pid_str,
                fmt_state(&info.state)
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
                let pid = read_meta(&session_dir(runtime_dir, s.id))
                    .map(|m| m.child_pid.to_string())
                    .unwrap_or_else(|_| "-".to_string());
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

fn run_inspect(runtime_dir: &Path, id: SessionId) -> Result<(), String> {
    let mut client = DaemonClient::connect(runtime_dir)?;
    match client.call(RequestBody::Inspect { session: id })? {
        ResponseBody::Info { info } => {
            println!("id: {}", info.id);
            println!("owner: {}", info.owner);
            println!("state: {}", fmt_state(&info.state));
            println!("attached_clients: {}", info.attached_clients);
            if let Ok(meta) = read_meta(&session_dir(runtime_dir, info.id)) {
                println!("holder_pid: {}", meta.holder_pid);
                println!("child_pid: {}", meta.child_pid);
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
