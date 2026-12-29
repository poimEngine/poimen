//! Dedicated client ALPNs. Only the authenticated QUIC peer supplies the identity.
use crate::net::iroh_transport::{endpoint_builder, load_or_create_key, load_relay_roots};
use iroh::{EndpointAddr, RelayUrl, endpoint::Connection};
use poimen_protocol::{
    MAX_FRAME_LEN,
    clients::{ACCESS, Answer, FromHelper, PAIR, Request, ToHelper, VERSIONS},
    read_frame, write_frame,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    io::{self, IsTerminal, Read, Write},
    net::SocketAddr,
    os::unix::net::UnixStream,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(8);
const MAX: usize = MAX_FRAME_LEN;
/// A client asks for at most this long; the daemon caps it again.
const CALL_MS: u64 = 60_000;
/// How long an access connection may wait between calls.
const IDLE: Duration = Duration::from_secs(30);

fn builder(key: &str, ca: &str, urls: &[String]) -> io::Result<iroh::endpoint::Builder> {
    let roots = if ca.is_empty() {
        vec![]
    } else {
        load_relay_roots(Path::new(ca))?
    };
    let relays = urls
        .iter()
        .map(|r| r.parse::<RelayUrl>().map_err(io::Error::other))
        .collect::<io::Result<_>>()?;
    Ok(endpoint_builder(relays, &roots).secret_key(load_or_create_key(Path::new(key))?))
}

struct Session {
    connection: Connection,
    pending: Option<oneshot::Sender<Answer>>,
}
type Sessions = Arc<Mutex<HashMap<u64, Session>>>;
/// Where the daemon takes granted terminal streams, once it has said.
type Door = Arc<Mutex<Option<(String, String)>>>;

#[tokio::main(flavor = "current_thread")]
pub async fn host(mut socket: UnixStream, args: &[String]) -> io::Result<()> {
    let addr = args[1].parse::<SocketAddr>().map_err(io::Error::other)?;
    let host = builder(&args[0], &args[2], &args[3..])?
        .clear_ip_transports()
        .bind_addr(addr)
        .map_err(io::Error::other)?
        .alpns(vec![PAIR.to_vec(), ACCESS.to_vec()])
        .bind()
        .await
        .map_err(io::Error::other)?;
    write_frame(&mut socket, &FromHelper::Ready(host.id().to_string()))
        .map_err(|_| io::Error::other("daemon unavailable"))?;
    let sessions = Sessions::default();
    let live = sessions.clone();
    let door = Door::default();
    let known = door.clone();
    let (end, mut closed) = oneshot::channel::<()>();
    let (tx, mut asks) = mpsc::channel::<FromHelper>(64);
    let mut writer = socket.try_clone()?;
    writer.set_write_timeout(Some(WAIT))?;
    std::thread::spawn(move || {
        while let Some(ask) = asks.blocking_recv() {
            if write_frame(&mut writer, &ask).is_err() {
                let _ = writer.shutdown(std::net::Shutdown::Both);
                break;
            }
        }
    });
    std::thread::spawn(move || {
        while let Ok(command) = read_frame(&mut socket) {
            let mut live = live.lock().unwrap();
            match command {
                ToHelper::Reply { id, answer } => {
                    if let Some(reply) = live.get_mut(&id).and_then(|s| s.pending.take()) {
                        let _ = reply.send(answer);
                    }
                }
                ToHelper::Door { path, token } => {
                    *known.lock().unwrap() = Some((path, token));
                }
                ToHelper::Disconnect(endpoint) => {
                    for s in live
                        .values_mut()
                        .filter(|s| s.connection.remote_id().to_string() == endpoint)
                    {
                        s.pending.take();
                        s.connection.close(7u32.into(), b"revoked");
                    }
                }
            }
        }
        let _ = end.send(());
    });
    let mut tasks = JoinSet::new();
    let mut id = 0;
    loop {
        tokio::select! {
            _ = &mut closed => break,
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                result.map_err(io::Error::other)?;
            }
            incoming = host.accept() => {
                let Some(incoming) = incoming else { break };
                if tasks.len() >= 64 {
                    incoming.refuse();
                    continue;
                }
                id += 1;
                let sessions = sessions.clone();
                let tx = tx.clone();
                let door = door.clone();
                tasks.spawn(async move {
                    let Ok(Ok(conn)) = timeout(WAIT, async { incoming.await }).await else {
                        return;
                    };
                    let session = Session { connection: conn.clone(), pending: None };
                    sessions.lock().unwrap().insert(id, session);
                    let _ = serve(&conn, id, &sessions, tx.clone(), &door).await;
                    sessions.lock().unwrap().remove(&id);
                    let _ = tx.send(FromHelper::Gone(id)).await;
                });
            }
        }
    }
    Ok(())
}

async fn ask(
    conn: &Connection,
    id: u64,
    sessions: &Sessions,
    tx: &mpsc::Sender<FromHelper>,
    request: Request,
    wait: Duration,
) -> Option<Answer> {
    let (reply, rx) = oneshot::channel();
    sessions.lock().unwrap().get_mut(&id)?.pending = Some(reply);
    tx.try_send(FromHelper::Ask {
        id,
        endpoint: conn.remote_id().to_string(),
        request,
    })
    .ok()?;
    timeout(wait, rx).await.ok()?.ok()
}

async fn write(send: &mut iroh::endpoint::SendStream, answer: &Answer) -> Option<()> {
    let body = serde_json::to_vec(answer).ok()?;
    timeout(WAIT, async {
        send.write_all(&(body.len() as u32).to_be_bytes()).await?;
        send.write_all(&body).await
    })
    .await
    .ok()?
    .ok()
}

async fn finish(mut send: iroh::endpoint::SendStream) {
    if send.finish().is_ok() {
        let _ = timeout(WAIT, send.stopped()).await;
    }
}

/// A pairing connection carries one stream. An access connection carries one
/// watch, or calls one stream at a time, each answered before the next.
async fn serve(
    conn: &Connection,
    id: u64,
    sessions: &Sessions,
    tx: mpsc::Sender<FromHelper>,
    door: &Door,
) -> Option<()> {
    let pair = conn.alpn() == PAIR;
    let mut first = true;
    loop {
        // A quiet connection gives its slot back.
        let idle = if first { WAIT } else { IDLE };
        let (mut send, mut recv) = timeout(idle, conn.accept_bi()).await.ok()?.ok()?;
        let bytes = timeout(WAIT, recv.read_to_end(MAX)).await.ok()?.ok()?;
        let Ok(request) = serde_json::from_slice::<Request>(&bytes) else {
            let versions = VERSIONS.to_vec();
            write(&mut send, &Answer::Unsupported { versions }).await?;
            finish(send).await;
            return None;
        };
        match &request {
            Request::Pair { .. } if pair && first => {
                let answer = ask(conn, id, sessions, &tx, request, WAIT).await?;
                write(&mut send, &answer).await?;
                finish(send).await;
                return Some(());
            }
            Request::Watch { workspace } if !pair && first => {
                return watch(conn, id, sessions, &tx, send, workspace.clone()).await;
            }
            Request::Terminal { .. } if !pair && first => {
                let answer = ask(conn, id, sessions, &tx, request, WAIT).await?;
                let granted = matches!(answer, Answer::Granted { .. });
                write(&mut send, &answer).await?;
                finish(send).await;
                if !granted {
                    return Some(());
                }
                let door = door.lock().unwrap().clone()?;
                return terminal(conn, &door).await;
            }
            Request::Call { timeout_ms, .. } if !pair => {
                let wait = Duration::from_millis((*timeout_ms).min(CALL_MS)) + WAIT;
                let answer = ask(conn, id, sessions, &tx, request, wait).await?;
                write(&mut send, &answer).await?;
                finish(send).await;
            }
            _ => return None,
        }
        first = false;
    }
}

/// Carry the client's next stream to the daemon's door, which checks the terminal itself.
async fn terminal(conn: &Connection, (path, token): &(String, String)) -> Option<()> {
    let (mut send, mut recv) = timeout(WAIT, conn.accept_bi()).await.ok()?.ok()?;
    let mut daemon = UnixStream::connect(path).ok()?;
    let hello = poimen_protocol::netd::DoorHello {
        token: token.clone(),
        peer: conn.remote_id().to_string(),
        kind: poimen_protocol::netd::DoorKind::Terminal,
    };
    write_frame(&mut daemon, &hello).ok()?;
    daemon.set_nonblocking(true).ok()?;
    let daemon = tokio::net::UnixStream::from_std(daemon).ok()?;
    let (mut from, mut to) = daemon.into_split();
    tokio::select! {
        _ = tokio::io::copy(&mut recv, &mut to) => {}
        _ = tokio::io::copy(&mut from, &mut send) => {}
        _ = conn.closed() => return None,
    }
    // The last words of the daemon must reach the client before the connection goes.
    finish(send).await;
    Some(())
}

async fn watch(
    conn: &Connection,
    id: u64,
    sessions: &Sessions,
    tx: &mpsc::Sender<FromHelper>,
    mut send: iroh::endpoint::SendStream,
    workspace: String,
) -> Option<()> {
    let mut lease = None;
    loop {
        let request = Request::Watch {
            workspace: workspace.clone(),
        };
        let answer = ask(conn, id, sessions, tx, request, WAIT).await?;
        let Answer::Granted { grant } = &answer else {
            write(&mut send, &answer).await?;
            finish(send).await;
            return Some(());
        };
        let version = (grant.id, grant.version);
        if lease.replace(version).is_some_and(|v| v != version) {
            return None;
        }
        write(&mut send, &answer).await?;
        tokio::select! {
            _ = conn.closed() => return None,
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
        }
    }
}

/// What a client connection does.
pub enum Mode<'a> {
    Pair,
    Watch(&'a str),
    /// One operation, read as JSON from stdin.
    Call(&'a str),
    /// One terminal of the workspace, carried to and from the socket on stdin.
    Terminal(&'a str),
}

fn stdin_text(limit: u64) -> Result<String, String> {
    if io::stdin().is_terminal() {
        return Err("read the input from a file".into());
    }
    let mut text = String::new();
    io::stdin()
        .take(limit)
        .read_to_string(&mut text)
        .map_err(|_| "invalid input")?;
    Ok(text)
}

#[tokio::main(flavor = "current_thread")]
pub async fn connect(args: &[String], mode: Mode<'_>) -> Result<(), String> {
    let (request, alpn) = match mode {
        Mode::Watch(workspace) => (
            Request::Watch {
                workspace: workspace.to_owned(),
            },
            ACCESS,
        ),
        Mode::Terminal(workspace) => (
            Request::Terminal {
                workspace: workspace.to_owned(),
            },
            ACCESS,
        ),
        Mode::Call(workspace) => {
            let operation: Value = serde_json::from_str(&stdin_text(MAX as u64 + 1)?)
                .map_err(|_| "the operation is not JSON")?;
            let request = Request::Call {
                workspace: workspace.to_owned(),
                operation,
                timeout_ms: CALL_MS,
            };
            (request, ACCESS)
        }
        Mode::Pair => {
            let mut code = stdin_text(66).map_err(|_| "read the code from a private file")?;
            if code.ends_with('\n') {
                code.pop();
            }
            if code.len() != 64 {
                return Err("invalid code".into());
            }
            (Request::Pair { code }, PAIR)
        }
    };
    let call = matches!(request, Request::Call { .. });
    let pairing = matches!(request, Request::Pair { .. });
    let terminal = matches!(request, Request::Terminal { .. });
    let mut target = EndpointAddr::new(args[1].parse().map_err(|_| "invalid host fingerprint")?);
    let mut relays = vec![];
    if args[2].starts_with("https://") {
        target = target.with_relay_url(args[2].parse().map_err(|_| "invalid relay")?);
        relays.push(args[2].clone());
    } else {
        target = target.with_ip_addr(
            args[2]
                .parse()
                .map_err(|_| "expected IP:PORT or HTTPS relay")?,
        );
    }
    let endpoint = builder(&args[0], &args[3], &relays)
        .map_err(|_| "client identity or relay unavailable")?
        .bind()
        .await
        .map_err(|_| "cannot bind client")?;
    let lost = "client connection closed";
    let conn = timeout(Duration::from_secs(20), endpoint.connect(target, alpn))
        .await
        .map_err(|_| "connection timeout")?
        .map_err(|_| lost)?;
    let result = match terminal {
        true => carry(&conn, request).await,
        false => exchange(&conn, request, call, pairing).await,
    };
    // Say goodbye: otherwise the host keeps the connection until it times out.
    conn.close(0u32.into(), b"done");
    endpoint.close().await;
    result
}

/// Ask for a terminal, then carry the socket on stdin over a stream of its own until either
/// side ends. What flows is `poimen_protocol::terminal`, which the caller speaks.
async fn carry(conn: &Connection, request: Request) -> Result<(), String> {
    use std::os::fd::AsFd;
    let lost = "client connection closed";
    let (mut send, mut recv) = conn.open_bi().await.map_err(|_| lost)?;
    send.write_all(&serde_json::to_vec(&request).map_err(|_| lost)?)
        .await
        .map_err(|_| lost)?;
    send.finish().map_err(|_| lost)?;
    let answer = timeout(WAIT, recv.read_to_end(MAX))
        .await
        .map_err(|_| lost)?
        .map_err(|_| lost)?;
    let answer: Answer =
        serde_json::from_slice(answer.get(4..).unwrap_or_default()).map_err(|_| lost)?;
    match answer {
        Answer::Granted { .. } => {}
        Answer::Unsupported { versions } => {
            return Err(format!(
                "the host speaks client protocol versions {versions:?}; update this installation"
            ));
        }
        _ => return Err("access denied".into()),
    }
    // The caller hands over a socket on stdin.
    let local = io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map(UnixStream::from)
        .map_err(|_| "stdin is not a socket")?;
    local.set_nonblocking(true).map_err(|_| lost)?;
    let local = tokio::net::UnixStream::from_std(local).map_err(|_| lost)?;
    let (mut from, mut to) = local.into_split();
    let (mut send, mut recv) = conn.open_bi().await.map_err(|_| lost)?;
    // A closed connection ends the reading side too, after what had already arrived.
    tokio::select! {
        _ = tokio::io::copy(&mut from, &mut send) => {}
        _ = tokio::io::copy(&mut recv, &mut to) => {}
    }
    let _ = send.finish();
    Ok(())
}

async fn exchange(
    conn: &Connection,
    request: Request,
    call: bool,
    pairing: bool,
) -> Result<(), String> {
    let lost = "client connection closed";
    let (mut send, mut recv) = conn.open_bi().await.map_err(|_| lost)?;
    send.write_all(&serde_json::to_vec(&request).map_err(|_| lost)?)
        .await
        .map_err(|_| lost)?;
    send.finish().map_err(|_| lost)?;
    let mut first = true;
    loop {
        let wait = if call {
            Duration::from_millis(CALL_MS) + WAIT * 2
        } else {
            WAIT
        };
        let answer: Answer = timeout(wait, async {
            let mut head = [0; 4];
            recv.read_exact(&mut head).await.ok()?;
            let len = u32::from_be_bytes(head) as usize;
            if len > MAX {
                return None;
            }
            let mut body = vec![0; len];
            recv.read_exact(&mut body).await.ok()?;
            serde_json::from_slice(&body).ok()
        })
        .await
        .map_err(|_| lost)?
        .ok_or(lost)?;
        match answer {
            Answer::Result { result } => {
                println!("{}", serde_json::to_string(&result).map_err(|_| lost)?);
                return Ok(());
            }
            Answer::Unsupported { versions } => {
                return Err(format!(
                    "the host speaks client protocol versions {versions:?}; update this installation"
                ));
            }
            Answer::Limited => return Err("pairing rate limited".into()),
            Answer::Denied => return Err("access denied".into()),
            Answer::Granted { .. } if pairing => {
                println!("paired");
                return Ok(());
            }
            Answer::Granted { .. } if first => {
                println!("observing");
                io::stdout().flush().map_err(|_| lost)?;
                first = false;
            }
            Answer::Granted { .. } => {}
        }
    }
}
