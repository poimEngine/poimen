//! Interactive attach over the holder control channel.
//!
//! POC limitation: raw terminal mode and terminal size detection use `stty` because OS `termios`
//! dependencies are restricted to `poimen-holder` in `scripts/check-deps.py`.

use crate::client::{DaemonClient, fmt_daemon_error};
use poimen_daemon::session_dir;
use poimen_domain::session::SessionId;
use poimen_local::write_request;
use poimen_protocol::holder::{
    HolderRequest, HolderRequestBody, HolderResponse, HolderResponseBody,
};
use poimen_protocol::{ExitInfo, FrameError, RequestBody, ResponseBody, read_frame};
use std::io::{self, IsTerminal, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

/// `Ctrl-]` (GS, 0x1d) detaches from an attached session without stopping it.
pub const DETACH_BYTE: u8 = 0x1d;

struct RawModeGuard {
    saved: Option<String>,
}

impl RawModeGuard {
    fn enter_if_tty() -> Self {
        if !io::stdin().is_terminal() {
            return Self { saved: None };
        }
        let saved = Command::new("stty")
            .arg("-g")
            .stdin(Stdio::inherit())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty());
        if saved.is_some() {
            let _ = Command::new("stty")
                .args(["raw", "-echo"])
                .stdin(Stdio::inherit())
                .stderr(Stdio::null())
                .status();
        }
        Self { saved }
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if let Some(ref state) = self.saved {
            let _ = Command::new("stty")
                .arg(state)
                .stdin(Stdio::inherit())
                .stderr(Stdio::null())
                .status();
        }
    }
}

pub(crate) fn current_tty_size() -> Option<(u16, u16)> {
    if !io::stdin().is_terminal() {
        return None;
    }
    let out = Command::new("stty")
        .arg("size")
        .stdin(Stdio::inherit())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut parts = text.split_whitespace();
    let rows = parts.next()?.parse().ok()?;
    let cols = parts.next()?.parse().ok()?;
    if rows > 0 && cols > 0 {
        Some((rows, cols))
    } else {
        None
    }
}

fn send_holder(w: &Mutex<UnixStream>, id: u64, body: HolderRequestBody) -> Result<(), FrameError> {
    let mut guard = w.lock().unwrap_or_else(|e| e.into_inner());
    write_request(&mut guard, &HolderRequest { id, body })
}

pub fn run_attach(runtime_dir: &Path, session: SessionId) -> Result<(), String> {
    let mut daemon = DaemonClient::connect(runtime_dir)?;
    match daemon.call(RequestBody::Attach { session })? {
        ResponseBody::Attached { .. } => {}
        ResponseBody::Error { code, message } => return Err(fmt_daemon_error(code, &message)),
        other => return Err(format!("unexpected daemon reply to attach: {other:?}")),
    }

    let sock_path = session_dir(runtime_dir, session).join("holder.sock");
    let mut holder_read = UnixStream::connect(&sock_path)
        .map_err(|e| format!("cannot connect to holder at {}: {e}", sock_path.display()))?;

    // Handshake and fetch last_input_seq so writes after reattach never collide with earlier seqs.
    write_request(
        &mut holder_read,
        &HolderRequest {
            id: 1,
            body: HolderRequestBody::Hello {
                versions: vec![1],
                session,
            },
        },
    )
    .map_err(|e| format!("holder hello failed: {e:?}"))?;
    match read_frame::<_, HolderResponse>(&mut holder_read)
        .map_err(|e| format!("holder hello reply failed: {e:?}"))?
        .body
    {
        HolderResponseBody::HelloOk { version: 1, .. } => {}
        HolderResponseBody::Error { code, message } => {
            let _ = daemon.call(RequestBody::Detach { session });
            return Err(format!("holder rejected hello ({code:?}): {message}"));
        }
        other => {
            let _ = daemon.call(RequestBody::Detach { session });
            return Err(format!("unexpected holder hello reply: {other:?}"));
        }
    }

    write_request(
        &mut holder_read,
        &HolderRequest {
            id: 2,
            body: HolderRequestBody::Status,
        },
    )
    .map_err(|e| format!("holder status failed: {e:?}"))?;
    let next_input_seq = match read_frame::<_, HolderResponse>(&mut holder_read)
        .map_err(|e| format!("holder status reply failed: {e:?}"))?
        .body
    {
        HolderResponseBody::Status { status } => status.last_input_seq + 1,
        HolderResponseBody::Error { code, message } => {
            let _ = daemon.call(RequestBody::Detach { session });
            return Err(format!("holder status error ({code:?}): {message}"));
        }
        other => {
            let _ = daemon.call(RequestBody::Detach { session });
            return Err(format!("unexpected holder status reply: {other:?}"));
        }
    };

    if let Some((rows, cols)) = current_tty_size() {
        let (rows, cols) = poimen_protocol::holder::fit_geometry(rows, cols);
        let _ = write_request(
            &mut holder_read,
            &HolderRequest {
                id: 3,
                body: HolderRequestBody::Resize { rows, cols },
            },
        );
        let _ = read_frame::<_, HolderResponse>(&mut holder_read);
    }

    if io::stderr().is_terminal() {
        eprintln!("attached to {session} (press Ctrl-] to detach)");
    }

    let _raw_guard = RawModeGuard::enter_if_tty();

    write_request(
        &mut holder_read,
        &HolderRequest {
            id: 4,
            body: HolderRequestBody::Subscribe { from: Some(0) },
        },
    )
    .map_err(|e| format!("holder subscribe failed: {e:?}"))?;

    let holder_write = Arc::new(Mutex::new(
        holder_read
            .try_clone()
            .map_err(|e| format!("clone holder stream: {e}"))?,
    ));
    let detached = Arc::new(AtomicBool::new(false));

    let w_in = holder_write.clone();
    let d_in = detached.clone();
    thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0u8; 4096];
        let mut seq = next_input_seq;
        let mut req_id = 100u64;
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let slice = &buf[..n];
                    if let Some(pos) = slice.iter().position(|&b| b == DETACH_BYTE) {
                        if pos > 0 {
                            let _ = send_holder(
                                &w_in,
                                req_id,
                                HolderRequestBody::Write {
                                    input_seq: seq,
                                    data: slice[..pos].to_vec(),
                                    grant_id: None,
                                },
                            );
                        }
                        d_in.store(true, Ordering::SeqCst);
                        let guard = w_in.lock().unwrap_or_else(|e| e.into_inner());
                        let _ = guard.shutdown(Shutdown::Both);
                        break;
                    }
                    if send_holder(
                        &w_in,
                        req_id,
                        HolderRequestBody::Write {
                            input_seq: seq,
                            data: slice.to_vec(),
                            grant_id: None,
                        },
                    )
                    .is_err()
                    {
                        break;
                    }
                    seq += 1;
                    req_id += 1;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });

    let mut stdout = io::stdout();
    let mut exit_status: Option<ExitInfo> = None;
    loop {
        match read_frame::<_, HolderResponse>(&mut holder_read) {
            Ok(HolderResponse {
                body: HolderResponseBody::Snapshot { data, .. },
                ..
            })
            | Ok(HolderResponse {
                body: HolderResponseBody::Output { data, .. },
                ..
            }) => {
                if !data.is_empty() {
                    let _ = stdout.write_all(&data);
                    let _ = stdout.flush();
                }
            }
            Ok(HolderResponse {
                body: HolderResponseBody::Exited { exit, .. },
                ..
            }) => {
                exit_status = Some(exit);
                break;
            }
            Ok(HolderResponse {
                body: HolderResponseBody::Done | HolderResponseBody::Duplicate,
                ..
            }) => {}
            Ok(HolderResponse {
                body: HolderResponseBody::Error { code, message },
                ..
            }) => {
                drop(_raw_guard);
                let _ = daemon.call(RequestBody::Detach { session });
                return Err(format!("holder error ({code:?}): {message}"));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }

    drop(_raw_guard);
    // Daemon may have been killed while we were attached; ignore detach errors cleanly.
    let _ = daemon.call(RequestBody::Detach { session });

    if detached.load(Ordering::SeqCst) {
        if io::stderr().is_terminal() {
            eprintln!("\r\ndetached from {session}");
        }
    } else if exit_status.is_none() {
        return Err(format!(
            "lost session stream for {session}. Check `poimen inspect {session}` and reconnect with `poimen attach {session}`"
        ));
    } else if let Some(exit) = exit_status
        && io::stderr().is_terminal()
    {
        match exit {
            ExitInfo::Code(c) => eprintln!("\r\nsession {session} exited with code {c}"),
            ExitInfo::Signal(s) => eprintln!("\r\nsession {session} terminated by signal {s}"),
        }
    }
    Ok(())
}

/// Watch (or, with `write`, also type in) a terminal on another machine of the network.
/// `target` is the session id the other machine lists. Ctrl-] leaves; the terminal keeps running.
/// `poimen mesh sessions PEER`: the terminals that machine lets this one open, one per line:
/// terminal id, workspace, tab, pane and what is allowed (`observe` or `write`).
pub fn run_remote_sessions(runtime_dir: &Path, peer: &str) -> Result<(), String> {
    use poimen_daemon::terminal_client::Remote;
    use poimen_protocol::terminal::Access;
    let mut daemon = DaemonClient::connect(runtime_dir)?;
    let (door, ticket) = match daemon.call(RequestBody::TerminalTicket {
        peer: peer.to_owned(),
    })? {
        ResponseBody::TerminalTicket { path, ticket } => (path, ticket),
        ResponseBody::Error { code, message } => return Err(fmt_daemon_error(code, &message)),
        other => return Err(format!("unexpected daemon reply: {other:?}")),
    };
    let terminals = Remote::list(&door, &ticket)?;
    if terminals.is_empty() {
        println!("that machine lets you open no terminal");
    }
    for t in terminals {
        let access = match t.access {
            Access::Observe => "observe",
            Access::Write => "write",
        };
        println!(
            "{}\t{}\t{}\t{}\t{access}",
            t.target, t.workspace, t.tab, t.pane
        );
    }
    Ok(())
}

pub fn run_remote_terminal(
    runtime_dir: &Path,
    peer: &str,
    target: &str,
    write: bool,
) -> Result<(), String> {
    use poimen_daemon::terminal_client::Remote;
    use poimen_protocol::terminal::Mode;
    let mut daemon = DaemonClient::connect(runtime_dir)?;
    let (door, ticket) = match daemon.call(RequestBody::TerminalTicket {
        peer: peer.to_owned(),
    })? {
        ResponseBody::TerminalTicket { path, ticket } => (path, ticket),
        ResponseBody::Error { code, message } => return Err(fmt_daemon_error(code, &message)),
        other => return Err(format!("unexpected daemon reply: {other:?}")),
    };
    let (rows, cols) = current_tty_size().unwrap_or((24, 80));
    let mode = if write { Mode::Write } else { Mode::Observe };
    let (remote, opened, reader) = Remote::connect(&door, &ticket, target, mode, cols, rows)?;
    follow_remote(remote, opened, reader, target, &peer[..12.min(peer.len())])
}

/// Show a terminal opened on another machine until it ends or Ctrl-] leaves it.
pub fn follow_remote(
    remote: poimen_daemon::terminal_client::Remote,
    opened: poimen_daemon::terminal_client::Opened,
    mut reader: std::os::unix::net::UnixStream,
    target: &str,
    on: &str,
) -> Result<(), String> {
    use poimen_protocol::terminal::{CloseReason, FromHost, Mode};
    if io::stderr().is_terminal() {
        eprintln!(
            "{} {target} on {on} (press Ctrl-] to leave)",
            if opened.mode == Mode::Write {
                "attached to"
            } else {
                "watching"
            },
        );
    }
    let _raw = RawModeGuard::enter_if_tty();
    let remote = Arc::new(Mutex::new(remote));
    let typing = opened.mode == Mode::Write;
    let sender = remote.clone();
    thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0u8; 4096];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let slice = &buf[..n];
                    let leave = slice.iter().position(|&b| b == DETACH_BYTE);
                    let keys = &slice[..leave.unwrap_or(n)];
                    let mut r = sender.lock().unwrap_or_else(|e| e.into_inner());
                    // A watcher sends no keys: the other machine would end the stream.
                    if typing && !keys.is_empty() && r.input(keys).is_err() {
                        break;
                    }
                    if leave.is_some() {
                        r.close();
                        break;
                    }
                }
            }
        }
    });
    let mut out = io::stdout();
    let why = loop {
        match read_frame::<_, FromHost>(&mut reader) {
            Ok(FromHost::Output { data }) => {
                let _ = out.write_all(&data);
                let _ = out.flush();
            }
            Ok(FromHost::Closed { reason }) => break Some(reason),
            Ok(_) => {}
            Err(_) => break None,
        }
    };
    drop(_raw);
    let text = match why {
        Some(CloseReason::Exited) => "the program in that terminal ended",
        Some(CloseReason::AccessRevoked) => "that machine took your access to terminals back",
        Some(CloseReason::WriteRevoked) => {
            "that machine revoked interactive write control (remote process stays running under local authority); open it again without --write to watch"
        }
        Some(CloseReason::HostStopping) => "that machine stopped serving the terminal",
        Some(CloseReason::Requested) => "",
        Some(CloseReason::Violation) => "the other machine ended the terminal (protocol error)",
        None => "the connection to that machine ended",
    };
    if !text.is_empty() {
        eprintln!("\r\n{text}");
    }
    Ok(())
}
