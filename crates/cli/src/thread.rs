//! JSON commands for conversations with an agent. The daemon owns every rule;
//! this only turns arguments into its operations.
use crate::{
    CliError,
    json_cli::control_error,
    pattern_control::{self, call},
};
use poimen_protocol::v2::{MAX_WAIT_MS, Operation, Reply, Uuid, git::GitPath, threads::*};
use poimen_sdk::{ControlClient, ControlError};
use serde_json::{Value, to_value};
use std::io::{IsTerminal, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

const USAGE: &str = "usage: poimen thread create W [--cwd DIR] [--title TEXT] [--role ROLE] [--mode MODE] [--account ALIAS|ID] [--request-id UUIDv7]
  list [W] [--before THREAD] | show/close/usage/checkpoints THREAD | rename THREAD TITLE | delete THREAD --yes
  context preview THREAD < selection.json | context approve THREAD ATTEMPT CONFIRM
  context approve-library THREAD ATTEMPT CONFIRM SCOPE REVISION NODE [FLOW_TICKET [--when-busy POLICY]]
  context status|revoke THREAD ATTEMPT | context fetch THREAD ATTEMPT PATH
  diff THREAD TURN
  restore THREAD SOURCE start|end|undo [--path FILE] [--confirm TOKEN]
  mode THREAD [deny|ask|edit|full] [--vendor V]
  fork THREAD [--turn UID] [--title TEXT] [--worktree] [--request-id UUIDv7]
  continue THREAD [-- TEXT]   go on once when its usage limit ends
  handoff THREAD --vendor PROFILE [--confirm TOKEN [--request-id UUIDv7] [-- TEXT...]]
  send THREAD [--vendor V] [--request-id UUIDv7] [--attach FILE]... [-- TEXT...]
  steer THREAD [--turn UID] [--request-id UUIDv7] [-- TEXT...] | stop THREAD [--turn UID]
  read THREAD [--after N] [--wait-ms N] | follow THREAD [--after N]
  queue list THREAD [--after N] | queue remove THREAD MESSAGE
  queue edit THREAD MESSAGE --version N [-- TEXT...] | queue clear/resume THREAD --version N
  requests [THREAD] [--all] [--after N] [--wait-ms N]
  answer THREAD REQUEST (--option ID | --form JSON|- | --reject) [--request-id UUIDv7]
Without -- the text comes from stdin.";
/// How long `follow` looks for a daemon that restarts.
const RECONNECT: Duration = Duration::from_secs(15);

fn usage() -> CliError {
    CliError::Usage {
        json: true,
        message: USAGE.into(),
    }
}
fn failed(e: impl std::fmt::Display) -> CliError {
    CliError::JsonRuntime {
        code: "io_error".into(),
        message: e.to_string(),
    }
}
fn number<T: std::str::FromStr>(text: &str) -> Result<T, CliError> {
    text.parse().map_err(|_| usage())
}

/// Options and positional arguments. Only --attach can be repeated.
struct Args<'a> {
    options: Vec<(&'a str, &'a str)>,
    rest: Vec<&'a str>,
    text: Option<String>,
}
impl<'a> Args<'a> {
    /// `known` has the options with a value, `switches` those without one.
    fn new(args: &'a [String], known: &[&str], switches: &[&str]) -> Result<Self, CliError> {
        let end = args.iter().position(|a| a == "--");
        let text = end.map(|at| args[at + 1..].join(" "));
        let mut args = args[..end.unwrap_or(args.len())].iter();
        let (mut options, mut rest) = (vec![], vec![]);
        while let Some(arg) = args.next().map(String::as_str) {
            let value = match arg {
                _ if known.contains(&arg) => args.next().ok_or_else(usage)?,
                _ if switches.contains(&arg) => "",
                _ if arg.starts_with('-') => return Err(usage()),
                _ => {
                    rest.push(arg);
                    continue;
                }
            };
            if arg != "--attach" && options.iter().any(|(name, _)| *name == arg) {
                return Err(usage());
            }
            options.push((arg, value));
        }
        Ok(Self {
            options,
            rest,
            text,
        })
    }
    fn get(&self, name: &str) -> Option<&'a str> {
        let found = self.options.iter().find(|(option, _)| *option == name);
        found.map(|(_, value)| *value)
    }
    fn parse<T: std::str::FromStr>(&self, name: &str) -> Result<Option<T>, CliError> {
        self.get(name).map(number).transpose()
    }
    fn request(&self) -> Result<Uuid, CliError> {
        let id = self.get("--request-id");
        let args = id.map(|id| ["--request-id".to_owned(), id.to_owned()]);
        pattern_control::request(args.as_ref().map_or(&[], |a| a)).map_err(|_| usage())
    }
    /// What goes after `--`, or everything in stdin.
    fn text(&self) -> Result<String, CliError> {
        let text = match &self.text {
            Some(text) => text.clone(),
            None if std::io::stdin().is_terminal() => return Err(usage()),
            None => stdin()?,
        };
        (!text.trim().is_empty()).then_some(text).ok_or_else(usage)
    }
}

fn stdin() -> Result<String, CliError> {
    let mut text = String::new();
    // More than any message can have, so the daemon still says why.
    let most = MAX_MESSAGE as u64 * 2;
    let mut input = std::io::stdin().lock().take(most);
    input.read_to_string(&mut text).map_err(failed)?;
    Ok(text)
}

/// JSON leaves DEL, C1 and the marks that reorder text as they are, and a
/// terminal obeys them. They only occur inside strings, where an escape means
/// the same.
fn safe(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        match c {
            '\u{61c}' | '\u{200e}' | '\u{200f}' => {}
            '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            _ if c.is_control() => {}
            _ => {
                out.push(c);
                continue;
            }
        }
        out += &format!("\\u{:04x}", c as u32);
    }
    out
}

fn print(mut value: Value) -> Result<(), CliError> {
    if let Some(thread) = value.get_mut("thread") {
        readable(thread);
    }
    let all = value.pointer_mut("/page/threads");
    let all = all.and_then(Value::as_array_mut).into_iter().flatten();
    all.for_each(readable);
    let mut out = std::io::stdout().lock();
    writeln!(out, "{}", safe(&value.to_string())).map_err(failed)?;
    out.flush().map_err(failed)
}

/// The protocol carries the folder as base64. Show its path, unless it is not text.
fn readable(thread: &mut Value) {
    let Some(cwd) = thread.get_mut("cwd") else {
        return;
    };
    let path = serde_json::from_value::<GitPath>(cwd.clone()).ok();
    let path = path.and_then(|p| String::from_utf8(p.bytes()?).ok());
    match path {
        Some(path) => *cwd = path.into(),
        None => {
            let bytes = cwd.take();
            thread["cwd_base64"] = bytes;
        }
    }
}

pub(crate) fn run(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    let (command, rest) = args.split_first().ok_or_else(usage)?;
    let operation = match command.as_str() {
        "follow" => {
            let args = Args::new(rest, &["--after"], &[])?;
            let ([thread], None) = (&args.rest[..], &args.text) else {
                return Err(usage());
            };
            return follow(
                runtime,
                number(thread)?,
                args.parse("--after")?.unwrap_or(0),
            );
        }
        "context" => {
            use poimen_protocol::v2::context::Command;
            let [action, thread, tail @ ..] = rest else {
                return Err(usage());
            };
            let command = match (action.as_str(), tail) {
                ("preview", []) if !std::io::stdin().is_terminal() => Command::Preview {
                    selection: serde_json::from_str(&stdin()?).map_err(|_| usage())?,
                },
                ("approve-library", [id, confirm, scope, revision, node, tail @ ..])
                    if tail.len() <= 1 || (tail.len() == 3 && tail[1] == "--when-busy") =>
                {
                    Command::ApproveLibrary {
                        attempt: number(id)?,
                        confirm: confirm.clone(),
                        ticket: tail.first().map(|id| number(id)).transpose()?,
                        when_busy: tail.get(2).cloned(),
                        node: poimen_protocol::library_mesh::NodeRef {
                            scope: poimen_protocol::library_mesh::Scope::parse(scope)
                                .map_err(|_| usage())?,
                            revision: revision.clone(),
                            node: node.clone(),
                        },
                    }
                }
                ("approve", [id, confirm]) => Command::Approve {
                    attempt: number(id)?,
                    confirm: confirm.clone(),
                },
                ("status", [id]) => Command::Status {
                    attempt: number(id)?,
                },
                ("revoke", [id]) => Command::Revoke {
                    attempt: number(id)?,
                },
                ("fetch", [id, path]) => Command::Fetch {
                    attempt: number(id)?,
                    path: path.clone(),
                },
                _ => return Err(usage()),
            };
            Operation::ThreadContext {
                thread: number(thread)?,
                command,
            }
        }
        "queue" => queue(rest)?,
        _ => operation(runtime, command, rest)?,
    };
    print(to_value(call(runtime, operation)?).map_err(failed)?)
}

fn upload(runtime: &Path, message: Uuid, paths: Vec<&str>) -> Result<Vec<Uuid>, CliError> {
    if paths.len() > MAX_ATTACHMENTS {
        return Err(usage());
    }
    let deadline = Instant::now() + RECONNECT;
    let mut client = ControlClient::connect_until(&poimen_daemon::socket_path(runtime), deadline)
        .map_err(control_error)?;
    if !client.supports("thread_send_attached") {
        return Err(control_error(ControlError::MissingCapability(
            "thread_send_attached",
        )));
    }
    let mut ids = Vec::new();
    for (index, path) in paths.into_iter().enumerate() {
        if !Path::new(path).is_file() {
            return Err(failed("attachment must be a regular file"));
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .map_err(failed)?
            .take(MAX_ATTACHMENT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(failed)?;
        if bytes.is_empty() || bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(failed("attachment must be between 1 byte and 512 KiB"));
        }
        ids.push(
            client
                .upload_attachment_until(message, index as u32, &bytes, deadline)
                .map_err(control_error)?,
        );
    }
    Ok(ids)
}

fn operation(runtime: &Path, command: &str, args: &[String]) -> Result<Operation, CliError> {
    let (known, switches): (&[&str], &[&str]) = match command {
        "create" => (
            &[
                "--cwd",
                "--title",
                "--role",
                "--mode",
                "--account",
                "--request-id",
            ],
            &[],
        ),
        "list" => (&["--before"], &[]),
        "show" | "close" | "rename" | "usage" | "checkpoints" | "diff" => (&[], &[]),
        "restore" => (&["--path", "--confirm"], &[]),
        "delete" => (&[], &["--yes"]),
        "handoff" => (&["--vendor", "--confirm", "--request-id"], &[]),
        "send" => (&["--vendor", "--request-id", "--attach"], &[]),
        "mode" => (&["--vendor"], &[]),
        "fork" => (&["--turn", "--title", "--request-id"], &["--worktree"]),
        "continue" => (&[], &[]),
        "steer" => (&["--turn", "--request-id"], &[]),
        "stop" => (&["--turn"], &[]),
        "read" => (&["--after", "--wait-ms"], &[]),
        "requests" => (&["--after", "--wait-ms"], &["--all"]),
        "answer" => (&["--option", "--form", "--request-id"], &["--reject"]),
        _ => return Err(usage()),
    };
    let args = Args::new(args, known, switches)?;
    if args.text.is_some() && !matches!(command, "send" | "steer" | "continue" | "handoff") {
        return Err(usage());
    }
    let after = || Ok::<_, CliError>(args.parse("--after")?.unwrap_or(0));
    let wait_ms = || Ok::<_, CliError>(args.parse("--wait-ms")?.unwrap_or(0));
    Ok(match (command, &args.rest[..]) {
        ("handoff", [thread]) => {
            let submit = match args.get("--confirm") {
                Some(token) => Some(HandoffSubmit {
                    request_id: args.request()?,
                    confirm: token.to_owned(),
                    text: args.text()?,
                }),
                None if args.text.is_none() && args.get("--request-id").is_none() => None,
                None => return Err(usage()),
            };
            Operation::ThreadHandoff {
                thread: number(thread)?,
                vendor: args.get("--vendor").ok_or_else(usage)?.to_owned(),
                submit,
            }
        }
        ("create", [workspace]) => {
            let cwd = args.get("--cwd").unwrap_or(".");
            let cwd = Path::new(cwd).canonicalize().map_err(failed)?;
            Operation::ThreadCreate {
                workspace: workspace.to_string(),
                request_id: args.request()?,
                title: args.get("--title").unwrap_or_default().into(),
                cwd: GitPath::new(cwd.as_os_str().as_bytes()),
                role: args.get("--role").map(str::to_owned),
                mode: args.get("--mode").map(mode).transpose()?,
                account: args.get("--account").map(str::to_owned),
            }
        }
        ("list", workspace @ ([] | [_])) => Operation::ThreadList {
            workspace: workspace.first().map(|w| w.to_string()),
            before: args.parse("--before")?,
        },
        ("continue", [thread]) => Operation::ThreadContinue {
            thread: number(thread)?,
            text: args.text.clone(),
        },
        ("fork", [thread]) => Operation::ThreadFork {
            thread: number(thread)?,
            request_id: args.request()?,
            turn: args.parse("--turn")?,
            title: args.get("--title").unwrap_or_default().into(),
            worktree: args.get("--worktree").is_some(),
        },
        ("restore", [thread, source, edge]) => Operation::ThreadRestore {
            thread: number(thread)?,
            source: number(source)?,
            edge: match *edge {
                "start" => RestoreEdge::Start,
                "end" => RestoreEdge::End,
                "undo" => RestoreEdge::Undo,
                _ => return Err(usage()),
            },
            path: args.get("--path").map(str::to_owned),
            confirm: args.get("--confirm").map(str::to_owned),
        },
        ("diff", [thread, turn]) => Operation::ThreadDiff {
            thread: number(thread)?,
            turn: number(turn)?,
        },
        ("rename", [thread, title]) => Operation::ThreadRename {
            thread: number(thread)?,
            title: title.to_string(),
        },
        ("mode", [thread, level]) if args.get("--vendor").is_none() => Operation::ThreadSetMode {
            thread: number(thread)?,
            mode: mode(level)?,
        },
        ("requests", thread @ ([] | [_])) => Operation::ThreadRequests {
            thread: thread.first().map(|t| number(t)).transpose()?,
            resolved: args.get("--all").is_some(),
            after: after()?,
            wait_ms: wait_ms()?,
        },
        ("answer", [thread, request]) => Operation::ThreadAnswer {
            thread: number(thread)?,
            request: number(request)?,
            request_id: args.request()?,
            answer: answer(&args)?,
        },
        (_, [thread]) => {
            let thread = number(thread)?;
            match command {
                "show" => Operation::ThreadGet { thread },
                "usage" => Operation::ThreadUsage { thread },
                "checkpoints" => Operation::ThreadCheckpoints { thread },
                "mode" => Operation::ThreadAccess {
                    thread,
                    vendor: args.get("--vendor").map(str::to_owned),
                },
                "close" => Operation::ThreadClose { thread },
                "delete" if args.get("--yes").is_some() => Operation::ThreadDelete { thread },
                "read" => Operation::ThreadRead {
                    thread,
                    after: after()?,
                    wait_ms: wait_ms()?,
                },
                "send" if args.get("--attach").is_some() => {
                    let request_id = args.request()?;
                    let text = args.text()?;
                    let paths = args
                        .options
                        .iter()
                        .filter(|(k, _)| *k == "--attach")
                        .map(|(_, v)| *v);
                    let attachments = upload(runtime, request_id, paths.collect())?;
                    Operation::ThreadSendAttached {
                        thread,
                        request_id,
                        vendor: args.get("--vendor").map(str::to_owned),
                        text,
                        attachments,
                    }
                }
                "send" => Operation::ThreadSend {
                    thread,
                    request_id: args.request()?,
                    vendor: args.get("--vendor").map(str::to_owned),
                    text: args.text()?,
                },
                "steer" => {
                    let (request_id, text) = (args.request()?, args.text()?);
                    Operation::ThreadSteer {
                        thread,
                        turn: turn(runtime, thread, &args)?,
                        request_id,
                        text,
                    }
                }
                "stop" => Operation::ThreadInterrupt {
                    thread,
                    turn: turn(runtime, thread, &args)?,
                },
                _ => return Err(usage()),
            }
        }
        _ => return Err(usage()),
    })
}

fn mode(text: &str) -> Result<PermissionMode, CliError> {
    PermissionMode::parse(text).ok_or_else(usage)
}

fn queue(args: &[String]) -> Result<Operation, CliError> {
    let (command, args) = args.split_first().ok_or_else(usage)?;
    let known: &[&str] = match command.as_str() {
        "list" => &["--after"],
        "edit" | "clear" | "resume" => &["--version"],
        "remove" => &[],
        _ => return Err(usage()),
    };
    let args = Args::new(args, known, &[])?;
    if args.text.is_some() && command != "edit" {
        return Err(usage());
    }
    let version = || args.parse("--version")?.ok_or_else(usage);
    Ok(match (command.as_str(), &args.rest[..]) {
        ("list", [thread]) => Operation::ThreadQueue {
            thread: number(thread)?,
            after: args.parse("--after")?.unwrap_or(0),
            seen: None,
            wait_ms: 0,
        },
        ("edit", [thread, message]) => Operation::ThreadMessageEdit {
            thread: number(thread)?,
            message: number(message)?,
            version: version()?,
            text: args.text()?,
        },
        ("remove", [thread, message]) => Operation::ThreadMessageRemove {
            thread: number(thread)?,
            message: number(message)?,
        },
        ("clear", [thread]) => Operation::ThreadQueueClear {
            thread: number(thread)?,
            version: version()?,
        },
        ("resume", [thread]) => Operation::ThreadQueueResume {
            thread: number(thread)?,
            version: version()?,
        },
        _ => return Err(usage()),
    })
}

fn answer(args: &Args) -> Result<RequestAnswer, CliError> {
    let reject = args.get("--reject").is_some();
    match (args.get("--option"), args.get("--form"), reject) {
        (Some(id), None, false) => Ok(RequestAnswer::Option { id: id.into() }),
        (None, Some(form), false) => {
            let form = match form {
                "-" => stdin()?,
                form => form.into(),
            };
            let content = serde_json::from_str(&form).map_err(|_| usage())?;
            Ok(RequestAnswer::Form { content })
        }
        (None, None, true) => Ok(RequestAnswer::Reject),
        _ => Err(usage()),
    }
}

/// The turn that the user named, or the one of the last event. If that one
/// ended meanwhile, the daemon refuses the order instead of using another.
fn turn(runtime: &Path, thread: Uuid, args: &Args) -> Result<Uuid, CliError> {
    if let Some(turn) = args.parse("--turn")? {
        return Ok(turn);
    }
    let last = match call(runtime, Operation::ThreadGet { thread })? {
        Reply::Thread { thread } => thread.last,
        _ => return Err(control_error(ControlError::InvalidReply)),
    };
    let read = Operation::ThreadRead {
        thread,
        after: last.saturating_sub(1),
        wait_ms: 0,
    };
    match call(runtime, read)? {
        Reply::ThreadEvents { page } => {
            page.events
                .last()
                .map(|e| e.turn)
                .ok_or_else(|| CliError::JsonRuntime {
                    code: "conflict".into(),
                    message: "the conversation has no turn".into(),
                })
        }
        _ => Err(control_error(ControlError::InvalidReply)),
    }
}

/// Print each event until the agent has nothing more to do. It keeps its place
/// while the daemon restarts.
fn follow(runtime: &Path, thread: Uuid, mut after: u64) -> Result<(), CliError> {
    let socket = poimen_daemon::socket_path(runtime);
    let soon = || Instant::now() + Duration::from_millis(u64::from(MAX_WAIT_MS) + 5_000);
    let connect = || ControlClient::connect_until(&socket, Instant::now() + RECONNECT);
    let mut client = connect().map_err(control_error)?;
    let mut lost: Option<Instant> = None;
    // The first time only what there is, in case nothing is going on.
    let mut wait_ms = 0;
    loop {
        let read = Operation::ThreadRead {
            thread,
            after,
            wait_ms,
        };
        let step = client.call_until(read, soon()).and_then(|events| {
            let info = client.call_until(Operation::ThreadGet { thread }, soon())?;
            Ok((events, info))
        });
        let (page, info) = match step {
            Ok((Reply::ThreadEvents { page }, Reply::Thread { thread })) => (page, thread),
            Ok(_) => return Err(control_error(ControlError::InvalidReply)),
            Err(e @ ControlError::Transport(_)) => {
                if lost.get_or_insert_with(Instant::now).elapsed() > RECONNECT {
                    return Err(control_error(e));
                }
                std::thread::sleep(Duration::from_millis(200));
                if let Ok(new) = connect() {
                    client = new;
                }
                continue;
            }
            Err(e) => return Err(control_error(e)),
        };
        lost = None;
        wait_ms = MAX_WAIT_MS;
        for event in &page.events {
            print(to_value(event).map_err(failed)?)?;
            after = event.seq;
        }
        let waiting = info.queued > 0 && !info.paused;
        if after >= info.last && info.phase == "idle" && !waiting {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_terminal_obeys_is_escaped_and_nothing_is_lost() {
        let text = "a\u{1b}[2J\u{7f}\u{9b}2J\u{202e}\u{2066}\u{200f}ñ🙂\n\"";
        let json = safe(&serde_json::to_string(text).unwrap());
        let bad = |c: char| c.is_control() || !(c.is_ascii() || "ñ🙂".contains(c));
        assert!(!json.contains(bad), "{json}");
        assert_eq!(serde_json::from_str::<String>(&json).unwrap(), text);
    }
}
