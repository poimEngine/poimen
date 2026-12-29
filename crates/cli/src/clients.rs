//! External installations have their own key and no path to mesh membership.
use crate::{json_cli::CliError, pattern_control::call};
use poimen_daemon::{
    client_verifier, find_helper,
    netd_client::{random_hex, state_dir},
};
use poimen_protocol::{
    clients::{Manage, Right},
    v2::Operation,
};
use std::{
    fs,
    io::{self, Write},
    os::unix::{fs::OpenOptionsExt, process::CommandExt},
    path::Path,
    process::Command,
};

fn error(e: impl ToString) -> CliError {
    CliError::Message(e.to_string())
}

fn helper(args: &[String]) -> Result<(), CliError> {
    let key = state_dir().map_err(error)?.join("client.key");
    let mut cmd = Command::new(find_helper().ok_or_else(|| error("poimen-net is required"))?);
    match args {
        [_] => {
            cmd.arg("id").arg("--key").arg(key);
        }
        [op, host, addr, ..] => {
            cmd.arg(format!("client-{op}"))
                .arg(key)
                .arg(host)
                .arg(addr)
                .arg(crate::user_mesh().relay_ca.unwrap_or_default())
                .args(&args[3..]);
        }
        _ => unreachable!(),
    }
    Err(error(cmd.exec()))
}

/// A stream to the host's terminals through the helper, which keeps the client's key.
fn terminal_stream(
    host: &str,
    addr: &str,
    workspace: &str,
) -> Result<(std::os::unix::net::UnixStream, std::process::Child), CliError> {
    use std::os::fd::OwnedFd;
    use std::process::Stdio;
    let key = state_dir().map_err(error)?.join("client.key");
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().map_err(error)?;
    let child = Command::new(find_helper().ok_or_else(|| error("poimen-net is required"))?)
        .arg("client-terminal")
        .arg(key)
        .arg(host)
        .arg(addr)
        .arg(crate::user_mesh().relay_ca.unwrap_or_default())
        .arg(workspace)
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .stdout(Stdio::null())
        .spawn()
        .map_err(error)?;
    Ok((ours, child))
}

fn terminals(args: &[String]) -> Result<(), CliError> {
    use poimen_daemon::terminal_client::Remote;
    use poimen_protocol::terminal::{Access, Mode};
    let (host, addr, workspace) = (&args[1], &args[2], &args[3]);
    let (stream, mut child) = terminal_stream(host, addr, workspace)?;
    let result = match args {
        [_, _, _, _] => Remote::list_on(stream).map(|list| {
            if list.is_empty() {
                println!("that host lets you open no terminal");
            }
            for t in list {
                let access = match t.access {
                    Access::Observe => "observe",
                    Access::Write => "write",
                };
                println!(
                    "{}\t{}\t{}\t{}\t{access}",
                    t.target, t.workspace, t.tab, t.pane
                );
            }
        }),
        [_, _, _, _, target, rest @ ..] => {
            let mode = match rest {
                [] => Mode::Observe,
                [flag] if flag == "--write" => Mode::Write,
                _ => return Err(error(USAGE)),
            };
            let (rows, cols) = crate::attach::current_tty_size().unwrap_or((24, 80));
            Remote::open(stream, target, mode, cols, rows).and_then(|(remote, opened, reader)| {
                crate::attach::follow_remote(
                    remote,
                    opened,
                    reader,
                    target,
                    &host[..12.min(host.len())],
                )
            })
        }
        _ => return Err(error(USAGE)),
    };
    let _ = child.kill();
    let _ = child.wait();
    result.map_err(error)
}

const USAGE: &str = "usage: poimen client id | pair HOST ADDRESS < FILE | watch HOST ADDRESS WORKSPACE | call HOST ADDRESS WORKSPACE < OPERATION.json | terminals HOST ADDRESS WORKSPACE | terminal HOST ADDRESS WORKSPACE TARGET [--write] | invite WORKSPACE ENDPOINT RIGHTS --out FILE | list WORKSPACE | revoke WORKSPACE UUID";

pub fn run(runtime: &Path, args: &[String]) -> Result<(), CliError> {
    let action = args.first().map(String::as_str);
    let mut created = None;
    let (workspace, command) = match (action, args) {
        (Some("id"), [_]) | (Some("pair"), [_, _, _]) | (Some("watch" | "call"), [_, _, _, _]) => {
            return helper(args);
        }
        (Some("terminals"), [_, _, _, _]) | (Some("terminal"), [_, _, _, _, _, ..]) => {
            return terminals(args);
        }
        (Some("list"), [_, ws]) => (ws, Manage::List),
        (Some("revoke"), [_, ws, id]) => (
            ws,
            Manage::Revoke {
                id: id.parse().map_err(error)?,
            },
        ),
        (Some("invite"), [_, ws, endpoint, rights, flag, path]) if flag == "--out" => {
            let rights = rights
                .split(',')
                .map(|s| {
                    serde_json::from_value::<Right>(s.into())
                        .map_err(|_| error("unknown client right"))
                })
                .collect::<Result<_, _>>()?;
            let code = random_hex(32).map_err(error)?;
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(path)
                .map_err(error)?;
            if let Err(e) = writeln!(file, "{code}").and_then(|_| file.sync_all()) {
                let _ = fs::remove_file(path);
                return Err(error(e));
            }
            created = Some(path);
            (
                ws,
                Manage::Invite {
                    endpoint: endpoint.clone(),
                    rights,
                    verifier: client_verifier(&code),
                },
            )
        }
        _ => return Err(error(USAGE)),
    };
    let reply = call(
        runtime,
        Operation::ClientManage {
            workspace: workspace.clone(),
            command,
        },
    );
    if reply.is_err()
        && let Some(path) = created
    {
        let _ = fs::remove_file(path);
    }
    writeln!(
        io::stdout().lock(),
        "{}",
        serde_json::to_string(&reply?).map_err(error)?
    )
    .map_err(error)
}
