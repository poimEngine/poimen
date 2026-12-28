//! Dedicated client ALPNs. Only the authenticated QUIC peer supplies the identity.
use crate::net::iroh_transport::{endpoint_builder, load_or_create_key, load_relay_roots};
use iroh::{EndpointAddr, RelayUrl, endpoint::Connection};
use poimen_protocol::{
    clients::{ACCESS, Answer, FromHelper, PAIR, Request, ToHelper},
    read_frame, write_frame,
};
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
const MAX: usize = 4096;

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
                tasks.spawn(async move {
                    let Ok(Ok(conn)) = timeout(WAIT, async { incoming.await }).await else {
                        return;
                    };
                    let session = Session { connection: conn.clone(), pending: None };
                    sessions.lock().unwrap().insert(id, session);
                    let _ = serve(&conn, id, &sessions, tx).await;
                    sessions.lock().unwrap().remove(&id);
                });
            }
        }
    }
    Ok(())
}

async fn serve(
    conn: &Connection,
    id: u64,
    sessions: &Sessions,
    tx: mpsc::Sender<FromHelper>,
) -> Option<()> {
    let (mut send, mut recv) = timeout(WAIT, conn.accept_bi()).await.ok()?.ok()?;
    let bytes = timeout(WAIT, recv.read_to_end(MAX)).await.ok()?.ok()?;
    let mut request: Request = serde_json::from_slice(&bytes).ok()?;
    let watch = match &request {
        Request::Pair { .. } if conn.alpn() == PAIR => None,
        Request::Watch { workspace } if conn.alpn() == ACCESS => Some(workspace.clone()),
        _ => return None,
    };
    let mut lease = None;
    loop {
        let (reply, rx) = oneshot::channel();
        sessions.lock().unwrap().get_mut(&id)?.pending = Some(reply);
        tx.try_send(FromHelper::Ask {
            id,
            endpoint: conn.remote_id().to_string(),
            request,
        })
        .ok()?;
        let answer = timeout(WAIT, rx).await.ok()?.ok()?;
        let granted = if let Answer::Granted { grant } = &answer {
            let version = (grant.id, grant.version);
            if lease.replace(version).is_some_and(|v| v != version) {
                return None;
            }
            true
        } else {
            false
        };
        let body = serde_json::to_vec(&answer).ok()?;
        timeout(WAIT, async {
            send.write_all(&(body.len() as u32).to_be_bytes()).await?;
            send.write_all(&body).await
        })
        .await
        .ok()?
        .ok()?;
        let Some(workspace) = watch.as_ref().filter(|_| granted) else {
            send.finish().ok()?;
            let _ = timeout(WAIT, send.stopped()).await;
            return Some(());
        };
        tokio::select! {
            _ = conn.closed() => return None,
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
        }
        request = Request::Watch {
            workspace: workspace.clone(),
        };
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn connect(args: &[String], workspace: Option<&str>) -> Result<(), String> {
    let (request, alpn) = if let Some(workspace) = workspace {
        (
            Request::Watch {
                workspace: workspace.to_owned(),
            },
            ACCESS,
        )
    } else {
        if io::stdin().is_terminal() {
            return Err("read the code from a private file".into());
        }
        let mut code = String::new();
        io::stdin()
            .take(66)
            .read_to_string(&mut code)
            .map_err(|_| "invalid code")?;
        if code.ends_with('\n') {
            code.pop();
        }
        if code.len() != 64 {
            return Err("invalid code".into());
        }
        (Request::Pair { code }, PAIR)
    };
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
    let (mut send, mut recv) = conn.open_bi().await.map_err(|_| lost)?;
    send.write_all(&serde_json::to_vec(&request).map_err(|_| lost)?)
        .await
        .map_err(|_| lost)?;
    send.finish().map_err(|_| lost)?;
    let mut first = true;
    loop {
        let answer: Answer = timeout(WAIT, async {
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
            Answer::Limited => return Err("pairing rate limited".into()),
            Answer::Denied => return Err("access denied".into()),
            Answer::Granted { .. } if workspace.is_none() => {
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
