//! The two connections of the chat: one waits for what is new and the other
//! sends orders, so neither has to wait for the other.
use super::{KEPT, Order, Update};
use poimen_sdk::{
    ControlClient, ControlError,
    control::{Operation, Reply, Uuid},
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// What a watcher that nobody needs any more takes to notice it, at most.
const WAIT: Duration = Duration::from_secs(2);
/// How long an order looks for a daemon that restarts. Each has an ID that
/// makes it safe to send again.
const RETRY: Duration = Duration::from_secs(15);
/// How long a provider switch waits for the agent that it closed.
const CLOSING: Duration = Duration::from_secs(5);
/// More conversations than these are only in `poimen thread list`.
const MOST_THREADS: usize = 500;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Watch {
    Threads(String),
    Thread(Uuid),
}

pub(super) struct Link {
    pub orders: mpsc::Sender<Order>,
    /// The watcher that sent it, or 0 for the answer to an order.
    updates: mpsc::Receiver<(u64, Update)>,
    tx: mpsc::SyncSender<(u64, Update)>,
    socket: PathBuf,
    watcher: u64,
    stop: Arc<AtomicBool>,
}

impl Link {
    pub fn new(socket: PathBuf) -> Self {
        let (orders, pending) = mpsc::channel::<Order>();
        let (tx, updates) = mpsc::sync_channel(8);
        let (to, path) = (tx.clone(), socket.clone());
        thread::spawn(move || {
            for order in pending {
                let mut reply = send(&path, &order);
                // A closed agent takes a moment to go, and this only reads.
                let until = Instant::now() + CLOSING;
                while matches!(order, Order::Handoff { submit: None, .. })
                    && matches!(&reply, Err(code) if code == "agent_open")
                    && Instant::now() < until
                {
                    thread::sleep(Duration::from_millis(200));
                    reply = send(&path, &order);
                }
                let (read, result) = match reply {
                    Ok(Reply::ThreadAccess { access }) => (Some(Update::Access(access)), Ok(())),
                    Ok(Reply::ThreadUsage { usage }) => {
                        (Some(Update::Usage(Box::new(usage))), Ok(()))
                    }
                    Ok(Reply::ThreadCheckpoints { checkpoints }) => {
                        (Some(Update::Checkpoints(Box::new(checkpoints))), Ok(()))
                    }
                    Ok(Reply::ThreadDiff { diff }) => (Some(Update::Diff(Box::new(diff))), Ok(())),
                    Ok(Reply::ThreadHandoff { handoff }) => {
                        (Some(Update::Handoff(Box::new(handoff))), Ok(()))
                    }
                    Ok(Reply::ThreadRestore { restore }) => {
                        (Some(Update::Restore(Box::new(restore))), Ok(()))
                    }
                    result => (None, result.map(|_| ())),
                };
                if let Some(read) = read
                    && to.send((0, read)).is_err()
                {
                    return;
                }
                if to.send((0, Update::Answer(order, result))).is_err() {
                    return;
                }
            }
        });
        Self {
            orders,
            updates,
            tx,
            socket,
            watcher: 0,
            stop: Arc::default(),
        }
    }

    pub fn source(&self, thread: Uuid) -> Option<Uuid> {
        super::backlink::source(&self.socket, thread)
    }

    pub fn watch(&mut self, what: Watch, mut after: Option<u64>) {
        self.rest();
        self.stop = Arc::default();
        let (id, tx) = (self.watcher, self.tx.clone());
        let (stop, socket) = (self.stop.clone(), self.socket.clone());
        thread::spawn(move || {
            let mut tell = |update| !stop.load(Relaxed) && tx.send((id, update)).is_ok();
            let mut offline = false;
            while !stop.load(Relaxed) {
                let result =
                    ControlClient::connect_until(&socket, soon()).and_then(|mut client| {
                        if offline && !tell(Update::Online) {
                            return Ok(());
                        }
                        offline = false;
                        match &what {
                            Watch::Threads(workspace) => threads(&mut client, workspace, &mut tell),
                            Watch::Thread(id) => events(&mut client, *id, &mut after, &mut tell),
                        }
                    });
                match result {
                    Ok(()) => return,
                    Err(ControlError::Rejected { code, .. }) => {
                        tell(Update::Refused(code));
                        return;
                    }
                    Err(e) => {
                        if !offline && !tell(Update::Offline(e.to_string())) {
                            return;
                        }
                        offline = true;
                        thread::sleep(Duration::from_millis(300));
                    }
                }
            }
        });
    }

    /// Watch nothing.
    pub fn rest(&mut self) {
        self.stop.store(true, Relaxed);
        self.watcher += 1;
    }

    pub fn next(&self) -> Option<Update> {
        loop {
            match self.updates.try_recv().ok()? {
                (id, update) if id == 0 || id == self.watcher => return Some(update),
                _ => {}
            }
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.rest();
    }
}

fn soon() -> Instant {
    Instant::now() + WAIT + Duration::from_secs(8)
}

fn send(socket: &Path, order: &Order) -> Result<Reply, String> {
    let end = Instant::now() + RETRY;
    loop {
        let result = ControlClient::connect_until(socket, soon()).and_then(|mut client| {
            super::native::verify(&mut client, order, soon())?;
            if let Order::Create {
                id,
                source: Some(parent),
                ..
            } = order
            {
                super::backlink::record(socket, *id, *parent).map_err(|e| {
                    ControlError::Rejected {
                        code: format!("Cannot save source thread reference: {e}"),
                        message: e.to_string(),
                    }
                })?;
            }
            let operation = order.clone().operation(|id, files| {
                if !client.supports("thread_send_attached") {
                    return Err(ControlError::MissingCapability("thread_send_attached"));
                }
                let deadline = soon();
                files
                    .iter()
                    .enumerate()
                    .map(|(index, file)| {
                        client.upload_attachment_until(id, index as u32, &file.bytes, deadline)
                    })
                    .collect()
            })?;
            client.call_until(operation, soon())
        });
        match result {
            Err(ControlError::Transport(_)) if Instant::now() < end => {
                thread::sleep(Duration::from_millis(300));
            }
            Err(ControlError::Rejected { code, .. }) => return Err(code),
            Err(ControlError::Answered(_)) => return Err("somebody answered it before".into()),
            result => return result.map_err(|e| e.to_string()),
        }
    }
}

fn threads(
    client: &mut ControlClient,
    workspace: &str,
    tell: &mut impl FnMut(Update) -> bool,
) -> Result<(), ControlError> {
    loop {
        let (mut all, mut before) = (vec![], None);
        loop {
            let list = Operation::ThreadList {
                workspace: Some(workspace.into()),
                before,
            };
            let Reply::Threads { page } = client.call_until(list, soon())? else {
                return Err(ControlError::InvalidReply);
            };
            all.extend(page.threads);
            before = page.next;
            if before.is_none() || all.len() >= MOST_THREADS {
                break;
            }
        }
        if !tell(Update::Threads(all)) {
            return Ok(());
        }
        // ponytail: asks again every second; wait for a change if that ever costs something.
        thread::sleep(Duration::from_secs(1));
    }
}

/// `place` stays through a reconnection.
fn events(
    client: &mut ControlClient,
    thread: Uuid,
    place: &mut Option<u64>,
    tell: &mut impl FnMut(Update) -> bool,
) -> Result<(), ControlError> {
    let info = |client: &mut ControlClient| match client
        .call_until(Operation::ThreadGet { thread }, soon())?
    {
        Reply::Thread { thread } => Ok(thread),
        _ => Err(ControlError::InvalidReply),
    };
    let mut after = match *place {
        Some(after) => after,
        None => {
            // Of a long one, only about as much of the end as is kept.
            let info = info(client)?;
            let skipped = info.bytes.saturating_sub(KEPT as u64);
            let share = skipped as f64 / info.bytes.max(1) as f64;
            (info.last as f64 * share) as u64
        }
    };
    let mut wait_ms = 0;
    let mut usage_fetched = false;
    let mut owner = None;
    loop {
        let read = Operation::ThreadRead {
            thread,
            after,
            wait_ms,
        };
        let Reply::ThreadEvents { page } = client.call_until(read, soon())? else {
            return Err(ControlError::InvalidReply);
        };
        let info = info(client)?;
        if let Some(account) = &info.account
            && owner.as_ref() != Some(account)
        {
            let native = super::native::account(client, account, soon()).map_err(|e| e.to_string());
            if !tell(Update::Native(thread, native)) {
                return Ok(());
            }
            owner = Some(account.clone());
        }
        let mut requests = vec![];
        if info.requests > 0 {
            let pending = Operation::ThreadRequests {
                thread: Some(thread),
                resolved: false,
                after: 0,
                wait_ms: 0,
            };
            let Reply::ThreadRequests { page } = client.call_until(pending, soon())? else {
                return Err(ControlError::InvalidReply);
            };
            requests = page.requests;
        }
        let mut queue = None;
        if info.queued > 0 {
            let waiting = Operation::ThreadQueue {
                thread,
                after: 0,
                seen: None,
                wait_ms: 0,
            };
            // ponytail: the first page. The commands list the rest of a longer queue.
            queue = match client.call_until(waiting, soon())? {
                Reply::ThreadQueue { queue } => Some(queue),
                _ => return Err(ControlError::InvalidReply),
            };
        }
        // Refresh thread usage only on initial open or when a turn finishes,
        // never re-reading full history on every plain event page (#481).
        let turn_ended = page.events.iter().any(|e| {
            matches!(
                e.change,
                poimen_domain::thread::ThreadChange::TurnEnded { .. }
            )
        });
        let usage = if !usage_fetched || turn_ended {
            usage_fetched = true;
            match client.call_until(Operation::ThreadUsage { thread }, soon()) {
                Ok(Reply::ThreadUsage { usage }) => Some(Box::new(usage)),
                // An older daemon does not know it: the chat goes on without it.
                _ => None,
            }
        } else {
            None
        };
        let cut = place.is_none() && after > 0;
        after = page.events.last().map_or(after, |e| e.seq);
        *place = Some(after);
        wait_ms = if after < info.last {
            0
        } else {
            WAIT.as_millis() as u32
        };
        let news = Update::Events {
            cut,
            events: page.events,
            info: Box::new(info),
            requests,
            queue,
            usage,
        };
        if !tell(news) {
            return Ok(());
        }
    }
}
