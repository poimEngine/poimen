//! `poimen mesh ssh PEER`: log in on another machine of the network through the tunnel to its
//! `sshd`, with the system's own `ssh` (keys, agent and host keys stay where they are). The tunnel
//! is `ssh`'s ProxyCommand (`poimen mesh ssh-proxy PEER`), which asks the daemon for a ticket,
//! opens the stream through the network helper and then only moves bytes.
use crate::client::{DaemonClient, fmt_daemon_error};
use poimen_protocol::netd::{ClientHello, DoorKind};
use poimen_protocol::ssh::{FromHost, Refusal, ToHost};
use poimen_protocol::{RequestBody, ResponseBody, read_frame, write_frame};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// How long the other machine has to answer the `open`.
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);

fn refusal_text(reason: Refusal) -> &'static str {
    match reason {
        Refusal::NoAccess => "that machine has not allowed this one to use SSH",
        Refusal::TooMany => {
            "that machine already holds as many SSH tunnels from this one as it allows"
        }
        Refusal::Unavailable => "that machine has SSH off or its sshd did not answer",
        Refusal::Malformed => "that machine did not understand the request",
    }
}

/// A machine id is hex; anything else never reaches a command line.
fn check_peer(peer: &str) -> Result<(), String> {
    if peer.len() >= 12 && peer.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Ok(())
    } else {
        Err("invalid machine id".into())
    }
}

/// Open the tunnel and return the stream, already past the host's `opened`.
pub fn open(runtime_dir: &Path, peer: &str) -> Result<UnixStream, String> {
    check_peer(peer)?;
    let mut daemon = DaemonClient::connect(runtime_dir)?;
    let (door, ticket) = match daemon.call(RequestBody::TerminalTicket {
        peer: peer.to_owned(),
    })? {
        ResponseBody::TerminalTicket { path, ticket } => (path, ticket),
        ResponseBody::Error { code, message } => return Err(fmt_daemon_error(code, &message)),
        other => return Err(format!("unexpected daemon reply: {other:?}")),
    };
    let mut stream = UnixStream::connect(&door)
        .map_err(|e| format!("cannot reach the network helper at {door}: {e}"))?;
    let start = |e| format!("cannot start the tunnel: {e:?}");
    write_frame(
        &mut stream,
        &ClientHello {
            ticket,
            kind: DoorKind::Ssh,
        },
    )
    .map_err(start)?;
    write_frame(&mut stream, &ToHost::Open {}).map_err(start)?;
    let _ = stream.set_read_timeout(Some(OPEN_TIMEOUT));
    let answer = read_frame::<_, FromHost>(&mut stream);
    let _ = stream.set_read_timeout(None);
    match answer {
        Ok(FromHost::Opened {}) => Ok(stream),
        Ok(FromHost::Refused { reason }) => Err(refusal_text(reason).to_string()),
        Err(_) => {
            Err("could not reach that machine (is it online, and does it list this one?)".into())
        }
    }
}

/// ProxyCommand: the tunnel on stdin and stdout until either ends.
pub fn run_proxy(runtime_dir: &Path, peer: &str) -> Result<(), String> {
    let stream = open(runtime_dir, peer)?;
    let mut to_host = stream.try_clone().map_err(|e| e.to_string())?;
    // `ssh` closing our stdin is the end of its side, not of the host's last bytes.
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 16 * 1024];
        let mut stdin = io::stdin().lock();
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 || to_host.write_all(&buf[..n]).is_err() {
                break;
            }
        }
        let _ = to_host.shutdown(Shutdown::Write);
    });
    let mut from_host = stream;
    let mut out = io::stdout().lock();
    let mut buf = vec![0u8; 16 * 1024];
    while let Ok(n) = from_host.read(&mut buf) {
        if n == 0 || out.write_all(&buf[..n]).and_then(|_| out.flush()).is_err() {
            break;
        }
    }
    Ok(())
}

/// Quote for the shell that runs a ProxyCommand.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The `ssh` command line for `peer`: `args` are `[USER] [ssh arguments...]`.
pub fn command(
    exe: &Path,
    runtime_dir: &Path,
    peer: &str,
    args: &[String],
) -> Result<Vec<String>, String> {
    check_peer(peer)?;
    let (user, rest) = match args.split_first() {
        Some((first, rest)) if !first.starts_with('-') => (Some(first.trim_end_matches('@')), rest),
        _ => (None, args),
    };
    if user.is_some_and(|u| u.is_empty() || u.contains(['@', ' '])) {
        return Err("the user name is not valid".into());
    }
    let alias = format!("poimen-{}", &peer[..12]);
    let proxy = format!(
        "{} mesh ssh-proxy {peer} --runtime-dir {}",
        quote(&exe.display().to_string()),
        quote(&runtime_dir.display().to_string())
    );
    let mut line = vec![
        "-o".into(),
        format!("ProxyCommand={proxy}"),
        // The name is not a real host: keys are remembered by the machine's id, not by an address.
        "-o".into(),
        format!("HostKeyAlias={alias}"),
        match user {
            Some(u) => format!("{u}@{alias}"),
            None => alias,
        },
    ];
    line.extend(rest.iter().cloned());
    Ok(line)
}

pub fn run_ssh(runtime_dir: &Path, peer: &str, args: &[String]) -> Result<(), String> {
    let code = run_ssh_with("ssh", runtime_dir, peer, args)?;
    if code != 0 {
        // `ssh` (or the proxy) already said what went wrong, and a script wants the remote command's
        // own code, so leave with it and add nothing.
        std::process::exit(code);
    }
    Ok(())
}

/// Run `program` as `ssh` and return its exit code.
fn run_ssh_with(
    program: impl AsRef<std::ffi::OsStr>,
    runtime_dir: &Path,
    peer: &str,
    args: &[String],
) -> Result<i32, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let line = command(&exe, runtime_dir, peer, args)?;
    let status = Command::new(program)
        .args(&line)
        .status()
        .map_err(|e| format!("cannot run ssh: {e}"))?;
    // Ended by a signal: there is no code, and that is an error of its own.
    status
        .code()
        .ok_or_else(|| format!("ssh ended with {status}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEER: &str = "0123456789abcdef0123456789abcdef";

    fn line(args: &[&str]) -> Result<Vec<String>, String> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        command(
            Path::new("/opt/it's/poimen"),
            Path::new("/run/x"),
            PEER,
            &args,
        )
    }

    #[test]
    fn the_command_goes_through_the_proxy_and_names_the_machine_by_its_id() {
        let l = line(&["ana", "-p", "22", "uptime"]).unwrap();
        assert_eq!(l[0], "-o");
        assert_eq!(
            l[1],
            format!(
                "ProxyCommand='/opt/it'\\''s/poimen' mesh ssh-proxy {PEER} --runtime-dir '/run/x'"
            )
        );
        assert_eq!(l[3], "HostKeyAlias=poimen-0123456789ab");
        assert_eq!(&l[4..], ["ana@poimen-0123456789ab", "-p", "22", "uptime"]);
        // No user: the system's own default applies.
        assert_eq!(line(&[]).unwrap()[4], "poimen-0123456789ab");
        assert_eq!(&line(&["-v"]).unwrap()[4..], ["poimen-0123456789ab", "-v"]);
    }

    #[test]
    fn the_exit_code_of_ssh_is_the_one_returned() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ssh-exit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let args: Vec<String> = vec![];
        for code in [0, 7, 255] {
            let fake = dir.join(format!("ssh{code}"));
            std::fs::write(&fake, format!("#!/bin/sh\nexit {code}\n")).unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(
                run_ssh_with(&fake, Path::new("/run/x"), PEER, &args),
                Ok(code)
            );
        }
        // Killed by a signal: no code, so an error.
        let killed = dir.join("killed");
        std::fs::write(&killed, "#!/bin/sh\nkill -9 $$\n").unwrap();
        std::fs::set_permissions(&killed, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(run_ssh_with(&killed, Path::new("/run/x"), PEER, &args).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_odd_reaches_the_command_line() {
        for bad in ["a b", "x@y", "@"] {
            assert!(line(&[bad]).is_err(), "{bad}");
        }
        let args = [];
        for peer in ["", "short", "../../x; rm -rf ~ 0123456789"] {
            assert!(command(Path::new("p"), Path::new("r"), peer, &args).is_err());
        }
    }
}
