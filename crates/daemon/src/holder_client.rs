//! Client for talking to a holder process over its Unix socket and spawning new holders detached.

use crate::store::attempts::Process;
use poimen_domain::session::{ExitStatus, SessionId};
use poimen_domain::topology::{MachineId, PaneContext, PaneId, TabId, WorkspaceId};
use poimen_local::write_request;
use poimen_protocol::holder::{
    HolderRequest, HolderRequestBody, HolderResponse, HolderResponseBody, HolderRole, HolderStatus,
};
use poimen_protocol::{ExitInfo, FrameError, SessionTopology, read_frame};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HolderMeta {
    pub session: SessionId,
    pub holder_pid: u32,
    pub child_pid: u32,
    pub topology: Option<SessionTopology>,
}

pub fn read_meta(session_dir: &Path) -> io::Result<HolderMeta> {
    let raw = fs::read_to_string(session_dir.join("meta.json"))?;
    let val: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let session = val
        .get("session")
        .and_then(|v| v.as_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing session in meta.json"))?
        .parse::<SessionId>()
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bad session id {}", e.0),
            )
        })?;
    let holder_pid = val
        .get("holder_pid")
        .and_then(|v| v.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing holder_pid"))?;
    let child_pid = val
        .get("child_pid")
        .and_then(|v| v.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing child_pid"))?;
    let topology = match (
        val.get("machine")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<MachineId>().ok()),
        val.get("workspace")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<WorkspaceId>().ok()),
        val.get("tab")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<TabId>().ok()),
        val.get("pane")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<PaneId>().ok()),
    ) {
        (Some(machine), Some(workspace), Some(tab), Some(pane)) => Some(SessionTopology {
            machine,
            workspace,
            tab,
            pane,
        }),
        _ => None,
    };
    Ok(HolderMeta {
        session,
        holder_pid,
        child_pid,
        topology,
    })
}

fn frame_to_io(e: FrameError) -> io::Error {
    match e {
        FrameError::Closed => io::Error::new(io::ErrorKind::UnexpectedEof, "holder closed stream"),
        FrameError::TooLarge(n) => io::Error::new(
            io::ErrorKind::InvalidData,
            format!("holder frame too large: {n}"),
        ),
        FrameError::Io(e) => e,
        FrameError::Json(e) => io::Error::new(io::ErrorKind::InvalidData, e.to_string()),
    }
}

pub(crate) fn connect_and_hello(
    session_dir: &Path,
    expected_session: SessionId,
) -> io::Result<(UnixStream, u32)> {
    hello_with_timeout(session_dir, expected_session, Duration::from_secs(5))
}

fn hello_with_timeout(
    session_dir: &Path,
    expected_session: SessionId,
    timeout: Duration,
) -> io::Result<(UnixStream, u32)> {
    let mut stream = UnixStream::connect(session_dir.join("holder.sock"))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write_request(
        &mut stream,
        &HolderRequest {
            id: 1,
            body: HolderRequestBody::Hello {
                versions: vec![1],
                session: expected_session,
            },
        },
    )
    .map_err(frame_to_io)?;
    let res: HolderResponse = read_frame(&mut stream).map_err(frame_to_io)?;
    if res.id != 1 {
        return Err(io::Error::other("wrong hello response id"));
    }
    match res.body {
        HolderResponseBody::HelloOk {
            version: 1,
            child_pid,
        } => Ok((stream, child_pid)),
        HolderResponseBody::Error { code, message } => Err(io::Error::new(
            if code == poimen_protocol::ErrorCode::PermissionDenied {
                io::ErrorKind::PermissionDenied
            } else {
                io::ErrorKind::InvalidData
            },
            format!("holder rejected hello ({code:?}): {message}"),
        )),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected hello response: {other:?}"),
        )),
    }
}

/// Verify `meta.json` and the live `holder.sock` agree on `expected_session` and `child_pid`,
/// then return the holder's metadata and current status.
pub fn probe_holder(
    session_dir: &Path,
    expected_session: SessionId,
) -> io::Result<(HolderMeta, HolderStatus)> {
    probe_with_timeout(session_dir, expected_session, Duration::from_secs(5))
}

pub(crate) fn probe_with_timeout(
    session_dir: &Path,
    expected_session: SessionId,
    timeout: Duration,
) -> io::Result<(HolderMeta, HolderStatus)> {
    let meta = read_meta(session_dir)?;
    if meta.session != expected_session {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "meta.json session {} does not match directory {expected_session}",
                meta.session
            ),
        ));
    }
    let (mut stream, child_pid) = hello_with_timeout(session_dir, expected_session, timeout)?;
    if poimen_local::peer_pid(&stream, poimen_local::current_uid())? != meta.holder_pid {
        return Err(io::Error::other(
            "holder socket PID does not match metadata",
        ));
    }
    if child_pid != meta.child_pid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "holder child_pid {child_pid} does not match meta.json {}",
                meta.child_pid
            ),
        ));
    }
    write_request(
        &mut stream,
        &HolderRequest {
            id: 2,
            body: HolderRequestBody::Status,
        },
    )
    .map_err(frame_to_io)?;
    let res: HolderResponse = read_frame(&mut stream).map_err(frame_to_io)?;
    match res.body {
        HolderResponseBody::Status { status } if res.id == 2 && status.child_pid == child_pid => {
            Ok((meta, status))
        }
        HolderResponseBody::Error { code, message } => Err(io::Error::other(format!(
            "holder status error ({code:?}): {message}"
        ))),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected status response: {other:?}"),
        )),
    }
}

pub fn query_status(session_dir: &Path, session: SessionId) -> io::Result<HolderStatus> {
    status_with_timeout(session_dir, session, Duration::from_secs(5))
}

pub(crate) fn query_for_admission(
    session_dir: &Path,
    session: SessionId,
) -> io::Result<HolderStatus> {
    status_with_timeout(session_dir, session, Duration::from_millis(150))
}

fn status_with_timeout(
    session_dir: &Path,
    session: SessionId,
    timeout: Duration,
) -> io::Result<HolderStatus> {
    let (mut stream, _) = hello_with_timeout(session_dir, session, timeout)?;
    write_request(
        &mut stream,
        &HolderRequest {
            id: 2,
            body: HolderRequestBody::Status,
        },
    )
    .map_err(frame_to_io)?;
    let res: HolderResponse = read_frame(&mut stream).map_err(frame_to_io)?;
    match res.body {
        HolderResponseBody::Status { status } => Ok(status),
        HolderResponseBody::Error { code, message } => Err(io::Error::other(format!(
            "holder status error ({code:?}): {message}"
        ))),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected status response: {other:?}"),
        )),
    }
}

pub(crate) fn terminate_holder(
    session_dir: &Path,
    session: SessionId,
    holder: &Process,
    child: u32,
) -> io::Result<()> {
    let (mut stream, pid) = connect_and_hello(session_dir, session)?;
    holder.verify(poimen_local::peer_pid(
        &stream,
        poimen_local::current_uid(),
    )?)?;
    if pid != child {
        return Err(io::Error::other("holder child changed"));
    }
    write_request(
        &mut stream,
        &HolderRequest {
            id: 2,
            body: HolderRequestBody::Terminate,
        },
    )
    .map_err(frame_to_io)?;
    match read_frame::<_, HolderResponse>(&mut stream) {
        Ok(HolderResponse {
            id: 2,
            body: HolderResponseBody::Done,
        }) => Ok(()),
        Ok(HolderResponse {
            body: HolderResponseBody::Error { code, message },
            ..
        }) => Err(io::Error::other(format!(
            "holder terminate error ({code:?}): {message}"
        ))),
        Ok(other) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected terminate response: {other:?}"),
        )),
        Err(e) => Err(frame_to_io(e)),
    }
}

pub fn grant_holder_access(
    session_dir: &Path,
    session: SessionId,
    grant_id: &str,
    role: HolderRole,
) -> io::Result<()> {
    let (stream, _) = connect_and_hello(session_dir, session)?;
    access_call(
        stream,
        HolderRequestBody::GrantAccess {
            grant_id: grant_id.to_owned(),
            role,
        },
    )
}

pub fn revoke_holder_access(
    session_dir: &Path,
    session: SessionId,
    grant_id: &str,
) -> io::Result<()> {
    let (stream, _) = connect_and_hello(session_dir, session)?;
    access_call(
        stream,
        HolderRequestBody::RevokeAccess {
            grant_id: grant_id.to_owned(),
        },
    )
}

pub(crate) fn retry_withdrawal(
    dir: &Path,
    session: SessionId,
    grant: &str,
    holder: &Process,
    child: u32,
) -> io::Result<()> {
    let (stream, pid) = hello_with_timeout(dir, session, Duration::from_millis(100))?;
    holder.verify(poimen_local::peer_pid(
        &stream,
        poimen_local::current_uid(),
    )?)?;
    if pid != child {
        return Err(io::Error::other("holder child changed"));
    }
    access_call(
        stream,
        HolderRequestBody::RevokeAccess {
            grant_id: grant.into(),
        },
    )
}

pub(crate) fn call(
    stream: &mut UnixStream,
    body: HolderRequestBody,
) -> io::Result<HolderResponseBody> {
    write_request(stream, &HolderRequest { id: 2, body }).map_err(frame_to_io)?;
    let response: HolderResponse = read_frame(stream).map_err(frame_to_io)?;
    if response.id != 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "wrong holder response id",
        ));
    }
    Ok(response.body)
}

fn access_call(mut stream: UnixStream, body: HolderRequestBody) -> io::Result<()> {
    write_request(&mut stream, &HolderRequest { id: 2, body }).map_err(frame_to_io)?;
    let response: HolderResponse = read_frame(&mut stream).map_err(frame_to_io)?;
    if response.id != 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "wrong holder access response id",
        ));
    }
    match response.body {
        HolderResponseBody::Done => Ok(()),
        HolderResponseBody::Error { code, message } => Err(io::Error::other(format!(
            "holder access error ({code:?}): {message}"
        ))),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected holder access response",
        )),
    }
}

pub fn to_domain_exit(e: ExitInfo) -> ExitStatus {
    match e {
        ExitInfo::Code(c) => ExitStatus::Code(c),
        ExitInfo::Signal(s) => ExitStatus::Signal(s),
    }
}

/// Spawn the holder as a separate detached process (its own session when `setsid` is available,
/// otherwise its own process group) and wait until it answers `hello_ok`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_holder(
    bind: impl FnOnce(&Process) -> io::Result<()>,
    children: &std::sync::Mutex<Vec<std::process::Child>>,
    holder_program: &Path,
    holder_args: &[String],
    session: SessionId,
    session_dir: &Path,
    context: &PaneContext,
    program: &str,
    args: &[String],
    cwd: Option<&str>,
    extra_env: &BTreeMap<String, String>,
    frames: bool,
    frame_budget: Option<u64>,
) -> io::Result<HolderMeta> {
    let mut full_args: Vec<String> = holder_args.to_vec();
    if frames {
        full_args.push("--frames".to_string());
        if let Some(bytes) = frame_budget {
            full_args.extend(["--frame-buffer-bytes".into(), bytes.to_string()]);
        }
    }
    full_args.push("--session".to_string());
    full_args.push(session.to_string());
    full_args.push("--dir".to_string());
    full_args.push(session_dir.display().to_string());
    full_args.push("--machine".to_string());
    full_args.push(context.machine.to_string());
    full_args.push("--workspace".to_string());
    full_args.push(context.workspace.to_string());
    full_args.push("--tab".to_string());
    full_args.push(context.tab.to_string());
    full_args.push("--pane".to_string());
    full_args.push(context.pane.to_string());
    full_args.push("--socket".to_string());
    full_args.push(context.socket.clone());
    if let Some(dir) = cwd {
        full_args.push("--cwd".to_string());
        full_args.push(dir.to_string());
    }
    // The program owns the PTY, so the launcher's stdin can carry one
    // length-delimited frame. Neither argv nor the holder environment carries it.
    // Even an empty frame is a launch gate. EOF before the binding
    // transaction commits prevents the holder from running the program.
    full_args.push("--env-stdin".into());
    let (mut sender, receiver) = UnixStream::pair()?;
    sender.set_write_timeout(Some(Duration::from_secs(5)))?;
    full_args.push("--".to_string());
    full_args.push(program.to_string());
    full_args.extend(args.iter().cloned());

    let mut child = spawn_detached(holder_program, &full_args, &receiver)?;
    drop(receiver);
    let result = (|| {
        let pid = child.id();
        let process = Process {
            pid,
            birth: poimen_local::process_birth(pid)?,
        };
        bind(&process)?;
        poimen_protocol::write_frame(&mut sender, extra_env).map_err(frame_to_io)?;
        drop(sender);
        wait_ready(&mut child, session_dir, session, &process)
    })();
    children
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(child);
    result
}

fn wait_ready(
    child: &mut std::process::Child,
    session_dir: &Path,
    session: SessionId,
    process: &Process,
) -> io::Result<HolderMeta> {
    let meta_path = session_dir.join("meta.json");
    let sock_path = session_dir.join("holder.sock");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait()? {
            return Err(io::Error::other(format!(
                "holder exited before becoming ready ({status})"
            )));
        }
        if meta_path.exists() && sock_path.exists() {
            match probe_with_timeout(session_dir, session, Duration::from_millis(250)) {
                Ok((meta, _)) => {
                    process.verify(meta.holder_pid)?;
                    return Ok(meta);
                }
                Err(_) if Instant::now() < deadline => {}
                Err(e) => return Err(e),
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "holder for {session} did not become ready at {}",
                    session_dir.display()
                ),
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn spawn_detached(
    program: &Path,
    args: &[String],
    receiver: &UnixStream,
) -> io::Result<std::process::Child> {
    let input = || -> io::Result<Stdio> { Ok(Stdio::from(OwnedFd::from(receiver.try_clone()?))) };
    let mut setsid = Command::new("setsid");
    setsid
        .arg(program)
        .args(args)
        .stdin(input()?)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match setsid.spawn() {
        Ok(child) => Ok(child),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut cmd = Command::new(program);
            cmd.args(args)
                .stdin(input()?)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0);
            cmd.spawn()
        }
        Err(e) => Err(e),
    }
}

pub(crate) fn reclaim_history(
    dir: &Path,
    session: SessionId,
    child: u32,
    generation: u64,
    revision: u64,
    action: poimen_protocol::holder::HistoryAction,
) -> io::Result<()> {
    let (mut stream, pid) = connect_and_hello(dir, session)?;
    if pid != child {
        return Err(io::Error::other("stale PTY generation"));
    }
    write_request(
        &mut stream,
        &HolderRequest {
            id: 2,
            body: HolderRequestBody::ReclaimHistory {
                generation,
                revision,
                action,
            },
        },
    )
    .map_err(frame_to_io)?;
    let reply: HolderResponse = read_frame(&mut stream).map_err(frame_to_io)?;
    match reply.body {
        HolderResponseBody::Done if reply.id == 2 => Ok(()),
        HolderResponseBody::Error { message, .. } => Err(io::Error::other(message)),
        _ => Err(io::Error::other("unexpected history reply")),
    }
}

fn screen_looks_blocked(screen: &poimen_protocol::holder::ScreenSnapshot) -> bool {
    let mut text = String::new();
    for row in &screen.lines {
        for run in &row.runs {
            text.push_str(&run.text);
        }
        text.push('\n');
    }
    let lower = text.to_ascii_lowercase();
    [
        "do you want to proceed",
        "approve this",
        "allow this",
        "waiting for approval",
        "[y/n]",
        "(y/n)",
        "press y to approve",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Best-effort terminal notification for a live subscriber session (#551).
/// Skips delivery if the terminal appears to be waiting on an approval/confirmation dialog.
pub(crate) fn nudge_holder_if_safe(
    session_dir: &Path,
    session: SessionId,
    text: &str,
    timeout: Duration,
) -> io::Result<bool> {
    let (mut stream, _) = hello_with_timeout(session_dir, session, timeout)?;
    write_request(
        &mut stream,
        &HolderRequest {
            id: 2,
            body: HolderRequestBody::Screen,
        },
    )
    .map_err(frame_to_io)?;
    let screen = match read_frame::<_, HolderResponse>(&mut stream).map_err(frame_to_io)? {
        HolderResponse {
            id: 2,
            body: HolderResponseBody::Screen { screen },
        } => screen,
        HolderResponse {
            body: HolderResponseBody::Error { message, .. },
            ..
        } => return Err(io::Error::other(message)),
        _ => return Err(io::Error::other("unexpected screen reply")),
    };
    if screen_looks_blocked(&screen) {
        return Ok(false);
    }
    write_request(
        &mut stream,
        &HolderRequest {
            id: 3,
            body: HolderRequestBody::Status,
        },
    )
    .map_err(frame_to_io)?;
    let status = match read_frame::<_, HolderResponse>(&mut stream).map_err(frame_to_io)? {
        HolderResponse {
            id: 3,
            body: HolderResponseBody::Status { status },
        } => status,
        HolderResponse {
            body: HolderResponseBody::Error { message, .. },
            ..
        } => return Err(io::Error::other(message)),
        _ => return Err(io::Error::other("unexpected status reply")),
    };
    write_request(
        &mut stream,
        &HolderRequest {
            id: 4,
            body: HolderRequestBody::Write {
                input_seq: status.last_input_seq + 1,
                data: poimen_local::bracketed_paste(text),
                grant_id: None,
            },
        },
    )
    .map_err(frame_to_io)?;
    match read_frame::<_, HolderResponse>(&mut stream).map_err(frame_to_io)? {
        HolderResponse {
            id: 4,
            body: HolderResponseBody::Done | HolderResponseBody::Duplicate,
        } => Ok(true),
        HolderResponse {
            body: HolderResponseBody::Error { message, .. },
            ..
        } => Err(io::Error::other(message)),
        _ => Err(io::Error::other("unexpected write reply")),
    }
}
