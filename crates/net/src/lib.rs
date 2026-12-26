//! Optional asynchronous transport island for the synchronous daemon.
//!
//! The daemon keeps its threads, locks and single SQLite writer. When a network is
//! switched on, [`Net::start`] runs one `current_thread` runtime on its own thread and
//! connects it to the daemon through two bounded queues. Nothing here starts on its own:
//! with the network off there is no runtime, no thread and no memory cost.
//!
//! Callers never touch `tokio`: [`Net::send`], [`Net::send_timeout`] and [`Inbox::recv_timeout`]
//! are plain blocking-free or timed calls.

pub mod accept_limit;
pub mod sim;

#[cfg(feature = "iroh")]
pub mod iroh_transport;
#[cfg(feature = "iroh")]
pub mod membership;

use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc as queue, watch};

/// Largest payload accepted from the daemon or from a peer (the local frame budget).
pub const MAX_FRAME_BYTES: usize = 64 * 1024;
const RETRY: Duration = Duration::from_millis(1);
/// Pending peer-list changes. They are rare; a full queue is reported, not waited for.
const CONTROL_QUEUE: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub peer: String,
    pub payload: Vec<u8>,
}

/// A bidirectional link to other machines. `ponytail:` replaced by the common `PeerTransport`
/// of P11 (#153); this trait only fixes what the bridge needs from it.
///
/// `recv` must be cancel safe: the bridge drops it when it shuts down or while it applies
/// backpressure, and a frame must not be lost by that.
pub trait Transport: Send + 'static {
    /// Both methods take `&self` because the bridge sends and receives at the same time.
    /// A send that waits for the peer must never stop the bridge from reading.
    fn send(&self, frame: Frame) -> impl Future<Output = io::Result<()>> + Send;
    /// `Ok(None)` means the peer closed the link.
    fn recv(&self) -> impl Future<Output = io::Result<Option<Frame>>> + Send;
    /// Admit `peer` for new connections. Transports with a fixed peer list may ignore it.
    fn allow(&self, _peer: &str) -> impl Future<Output = ()> + Send {
        async {}
    }
    /// Stop admitting `peer` and close its connection now.
    fn revoke(&self, _peer: &str) -> impl Future<Output = ()> + Send {
        async {}
    }
    /// While a pairing is open, let machines that are not listed connect, only so they can ask to
    /// join. Closing it disconnects the guests that were not admitted meanwhile.
    fn guests(&self, _on: bool) -> impl Future<Output = ()> + Send {
        async {}
    }
    /// The path to `peer` in use, or `None` when there is no connection or the transport cannot say.
    fn path(&self, _peer: &str) -> impl Future<Output = Option<PathInfo>> + Send {
        async { None }
    }
    /// Remember where `peer` can be reached (`host:port` addresses). Only a hint for dialing.
    fn hint(&self, _peer: &str, _addresses: &[String]) -> impl Future<Output = ()> + Send {
        async {}
    }
    /// Open a terminal stream to `peer` and join it, byte for byte, to `local`. An error (the peer
    /// cannot be reached, is not listed, or the transport has no terminals) drops `local`, which
    /// its owner sees as the stream ending before it began.
    fn terminal(
        &self,
        _peer: &str,
        _local: std::os::unix::net::UnixStream,
    ) -> impl Future<Output = io::Result<()>> + Send {
        async { Err(io::Error::new(io::ErrorKind::Unsupported, "no terminals")) }
    }
    /// Like `terminal`, for an SSH tunnel: `local` carries the `open` and the SSH bytes as the peer
    /// expects them, and the transport adds nothing.
    fn ssh(
        &self,
        _peer: &str,
        _local: std::os::unix::net::UnixStream,
    ) -> impl Future<Output = io::Result<()>> + Send {
        async { Err(io::Error::new(io::ErrorKind::Unsupported, "no ssh")) }
    }
    /// Like `terminal`, for a remote delegation RPC stream (`poimen/delegation/v1`).
    fn delegation(
        &self,
        _peer: &str,
        _local: std::os::unix::net::UnixStream,
    ) -> impl Future<Output = io::Result<()>> + Send {
        async { Err(io::Error::new(io::ErrorKind::Unsupported, "no delegation")) }
    }
}

/// How a peer is reached right now, as the transport sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathKind {
    /// Straight between the two machines.
    Direct,
    /// Through a relay.
    Relay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PathInfo {
    pub kind: PathKind,
    pub rtt: Duration,
}

/// Changes to the peer list, applied by the bridge in the order they were queued.
enum Control {
    Guests(bool),
    /// Ask how `peer` is reached; the answer goes back on the channel.
    Path(String, mpsc::SyncSender<Option<PathInfo>>),
    Allow(String),
    Revoke(String),
    Hint(String, Vec<String>),
    /// A terminal stream to join to `peer`.
    Terminal(String, std::os::unix::net::UnixStream),
    /// An SSH stream to join to `peer`.
    Ssh(String, std::os::unix::net::UnixStream),
    /// A remote delegation stream to join to `peer`.
    Delegation(String, std::os::unix::net::UnixStream),
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Frames waiting to leave. A full queue refuses new frames instead of growing.
    pub outbound: usize,
    /// Frames waiting for the daemon. While it is full the bridge stops reading the link.
    pub inbound: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            outbound: 64,
            inbound: 64,
        }
    }
}

/// The bridge has ended and nothing more will arrive.
#[derive(Debug, PartialEq, Eq)]
pub struct Closed;

#[derive(Debug, PartialEq, Eq)]
pub enum SendError {
    /// The outbound queue is full. The frame comes back so the caller decides what to do.
    Full(Frame),
    /// The bridge has stopped, or the link closed.
    Closed,
    TooLarge,
}

#[derive(Debug, Default)]
struct Counters {
    enqueued: AtomicU64,
    finished: AtomicU64,
    control_queued: AtomicU64,
    control_applied: AtomicU64,
    sent: AtomicU64,
    received: AtomicU64,
    link_errors: AtomicU64,
    inbound_stalls: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub sent: u64,
    pub received: u64,
    pub link_errors: u64,
    /// Times the bridge held a frame because the daemon was not reading.
    pub inbound_stalls: u64,
}

/// Handle used by the daemon to send frames and to stop the bridge.
pub struct Net {
    outbound: queue::Sender<Frame>,
    control: queue::Sender<Control>,
    stop: watch::Sender<bool>,
    counters: Arc<Counters>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

/// Frames arriving from the link, in order.
pub struct Inbox {
    inbound: mpsc::Receiver<Frame>,
}

impl Net {
    /// Start the runtime thread and run the bridge over `transport`.
    pub fn start<T: Transport>(transport: T, limits: Limits) -> io::Result<(Net, Inbox)> {
        Self::start_with(move || async move { Ok(transport) }, limits)
    }

    /// Like [`Net::start`], but builds the transport inside the bridge runtime. A transport that
    /// spawns tasks (iroh) must be created there. Returns the error of `init` if it fails.
    pub fn start_with<T, F, Fut>(init: F, limits: Limits) -> io::Result<(Net, Inbox)>
    where
        T: Transport,
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = io::Result<T>>,
    {
        let limits = Limits {
            outbound: limits.outbound.max(1),
            inbound: limits.inbound.max(1),
        };
        let (out_tx, out_rx) = queue::channel(limits.outbound);
        let (control_tx, control_rx) = queue::channel(CONTROL_QUEUE);
        let (in_tx, in_rx) = mpsc::sync_channel(limits.inbound);
        let (stop_tx, stop_rx) = watch::channel(false);
        let counters = Arc::new(Counters::default());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (ready_tx, ready_rx) = mpsc::sync_channel::<io::Result<()>>(1);
        let worker = thread::Builder::new().name("poimen-net".into()).spawn({
            let counters = counters.clone();
            move || {
                runtime.block_on(async move {
                    match init().await {
                        Ok(transport) => {
                            let _ = ready_tx.send(Ok(()));
                            bridge(transport, out_rx, control_rx, in_tx, stop_rx, counters).await;
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                        }
                    }
                })
            }
        })?;
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = worker.join();
                return Err(e);
            }
            Err(_) => {
                let _ = worker.join();
                return Err(io::Error::other(
                    "the network thread ended before it was ready",
                ));
            }
        }
        Ok((
            Net {
                outbound: out_tx,
                control: control_tx,
                stop: stop_tx,
                counters,
                worker: Mutex::new(Some(worker)),
            },
            Inbox { inbound: in_rx },
        ))
    }

    /// Queue a frame without waiting.
    pub fn send(&self, frame: Frame) -> Result<(), SendError> {
        if frame.payload.len() > MAX_FRAME_BYTES {
            return Err(SendError::TooLarge);
        }
        self.counters.enqueued.fetch_add(1, Ordering::SeqCst);
        self.outbound.try_send(frame).map_err(|e| {
            self.counters.enqueued.fetch_sub(1, Ordering::SeqCst);
            match e {
                queue::error::TrySendError::Full(frame) => SendError::Full(frame),
                queue::error::TrySendError::Closed(_) => SendError::Closed,
            }
        })
    }

    /// Wait until every frame queued so far has left (sent or failed), or `timeout` passes.
    /// A caller that closes a link right after a last message uses this to let it go first.
    pub fn drain(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let done = self.counters.finished.load(Ordering::SeqCst);
            if done >= self.counters.enqueued.load(Ordering::SeqCst) {
                return true;
            }
            if *self.stop.borrow() || Instant::now() >= deadline {
                return false;
            }
            thread::sleep(RETRY);
        }
    }

    /// Queue a frame, waiting up to `timeout` for room. Returns the frame on timeout.
    pub fn send_timeout(&self, mut frame: Frame, timeout: Duration) -> Result<(), SendError> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.send(frame) {
                Err(SendError::Full(back)) if Instant::now() < deadline => {
                    frame = back;
                    thread::sleep(RETRY);
                }
                other => return other,
            }
        }
    }

    /// Admit `peer` for new connections. `Err` means the bridge is busy or stopped.
    pub fn allow(&self, peer: &str) -> Result<(), Closed> {
        self.queue_control(Control::Allow(peer.to_owned()))
    }

    /// Tell the link where `peer` can be reached. `Err` means the bridge is busy or stopped.
    pub fn hint(&self, peer: &str, addresses: Vec<String>) -> Result<(), Closed> {
        self.queue_control(Control::Hint(peer.to_owned(), addresses))
    }

    /// Open or close the pairing door for machines that are not listed. `Err` means the bridge is
    /// busy or stopped.
    pub fn guests(&self, on: bool) -> Result<(), Closed> {
        self.queue_control(Control::Guests(on))
    }

    /// Join `local` to a terminal stream on `peer`. `Err` means the bridge is busy or stopped; the
    /// stream is dropped then, and its owner sees it end.
    pub fn terminal(
        &self,
        peer: &str,
        local: std::os::unix::net::UnixStream,
    ) -> Result<(), Closed> {
        self.queue_control(Control::Terminal(peer.to_owned(), local))
    }

    /// Join `local` to an SSH stream on `peer`; as for `terminal`, an error drops it.
    pub fn ssh(&self, peer: &str, local: std::os::unix::net::UnixStream) -> Result<(), Closed> {
        self.queue_control(Control::Ssh(peer.to_owned(), local))
    }

    /// Join `local` to a remote delegation RPC stream on `peer`; an error drops it.
    pub fn delegation(
        &self,
        peer: &str,
        local: std::os::unix::net::UnixStream,
    ) -> Result<(), Closed> {
        self.queue_control(Control::Delegation(peer.to_owned(), local))
    }

    /// Stop admitting `peer` and close its connection. `Err` means the bridge is busy or stopped.
    pub fn revoke(&self, peer: &str) -> Result<(), Closed> {
        self.queue_control(Control::Revoke(peer.to_owned()))
    }

    fn queue_control(&self, change: Control) -> Result<(), Closed> {
        self.counters.control_queued.fetch_add(1, Ordering::SeqCst);
        self.control.try_send(change).map_err(|_| {
            self.counters.control_queued.fetch_sub(1, Ordering::SeqCst);
            Closed
        })
    }

    /// How `peer` is reached right now (direct or through a relay) and its round-trip time.
    /// `None` when there is no connection, the transport cannot say, or `timeout` passes.
    pub fn path(&self, peer: &str, timeout: Duration) -> Option<PathInfo> {
        let (answer, reply) = mpsc::sync_channel(1);
        self.queue_control(Control::Path(peer.to_owned(), answer))
            .ok()?;
        reply.recv_timeout(timeout).ok().flatten()
    }

    /// Wait until every peer-list change queued so far has been applied, or `timeout` passes.
    /// Frames and changes travel on different queues, so a caller that needs an `allow` or a
    /// `hint` in force before it sends must settle first.
    pub fn settle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let applied = self.counters.control_applied.load(Ordering::SeqCst);
            if applied >= self.counters.control_queued.load(Ordering::SeqCst) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(RETRY);
        }
    }

    pub fn stats(&self) -> Stats {
        Stats {
            sent: self.counters.sent.load(Ordering::Relaxed),
            received: self.counters.received.load(Ordering::Relaxed),
            link_errors: self.counters.link_errors.load(Ordering::Relaxed),
            inbound_stalls: self.counters.inbound_stalls.load(Ordering::Relaxed),
        }
    }

    /// Cancel everything in flight and wait for the thread to end. Safe to call twice.
    pub fn shutdown(&self) {
        let _ = self.stop.send(true);
        let worker = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }
}

impl Drop for Net {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Inbox {
    /// `Ok(None)` on timeout, `Err(Closed)` once the bridge has ended and the queue is empty.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Option<Frame>, Closed> {
        match self.inbound.recv_timeout(timeout) {
            Ok(frame) => Ok(Some(frame)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(Closed),
        }
    }
}

/// Run `work` unless a stop arrives first. `None` means stop.
async fn unless_stopped<F: Future>(stop: &mut watch::Receiver<bool>, work: F) -> Option<F::Output> {
    tokio::select! {
        biased;
        _ = stop.changed() => None,
        out = work => Some(out),
    }
}

/// Sending and receiving run as two futures on the same thread. Either ending stops both,
/// which closes the queues so the daemon sees `Closed`.
async fn bridge<T: Transport>(
    link: T,
    outbound: queue::Receiver<Frame>,
    control: queue::Receiver<Control>,
    inbound: mpsc::SyncSender<Frame>,
    stop: watch::Receiver<bool>,
    counters: Arc<Counters>,
) {
    tokio::select! {
        _ = send_loop(&link, outbound, stop.clone(), &counters) => {}
        _ = receive_loop(&link, inbound, stop.clone(), &counters) => {}
        _ = control_loop(&link, control, stop, &counters) => {}
    }
}

/// Peer-list changes run on their own future, so a slow send never delays a revocation.
async fn control_loop<T: Transport>(
    link: &T,
    mut control: queue::Receiver<Control>,
    mut stop: watch::Receiver<bool>,
    counters: &Counters,
) {
    while let Some(change) = tokio::select! {
        biased;
        _ = stop.changed() => None,
        change = control.recv() => change,
    } {
        match change {
            Control::Allow(peer) => link.allow(&peer).await,
            Control::Revoke(peer) => link.revoke(&peer).await,
            Control::Hint(peer, addresses) => link.hint(&peer, &addresses).await,
            Control::Guests(on) => link.guests(on).await,
            Control::Terminal(peer, local) => {
                let _ = link.terminal(&peer, local).await;
            }
            Control::Ssh(peer, local) => {
                let _ = link.ssh(&peer, local).await;
            }
            Control::Delegation(peer, local) => {
                let _ = link.delegation(&peer, local).await;
            }
            Control::Path(peer, answer) => {
                let _ = answer.try_send(link.path(&peer).await);
            }
        }
        counters.control_applied.fetch_add(1, Ordering::SeqCst);
    }
}

async fn send_loop<T: Transport>(
    link: &T,
    mut outbound: queue::Receiver<Frame>,
    mut stop: watch::Receiver<bool>,
    counters: &Counters,
) {
    while let Some(frame) = tokio::select! {
        biased;
        _ = stop.changed() => None,
        frame = outbound.recv() => frame,
    } {
        let Some(sent) = unless_stopped(&mut stop, link.send(frame)).await else {
            return;
        };
        count_send(sent, counters);
    }
}

async fn receive_loop<T: Transport>(
    link: &T,
    inbound: mpsc::SyncSender<Frame>,
    mut stop: watch::Receiver<bool>,
    counters: &Counters,
) {
    loop {
        let Some(received) = unless_stopped(&mut stop, link.recv()).await else {
            return;
        };
        let mut frame = match received {
            Ok(Some(frame)) if frame.payload.len() <= MAX_FRAME_BYTES => frame,
            Ok(Some(_)) => {
                counters.link_errors.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            Ok(None) | Err(_) => return,
        };
        counters.received.fetch_add(1, Ordering::Relaxed);
        // While the daemon is not reading, the link is not read either.
        loop {
            match inbound.try_send(frame) {
                Ok(()) => break,
                Err(TrySendError::Disconnected(_)) => return,
                Err(TrySendError::Full(back)) => {
                    frame = back;
                    counters.inbound_stalls.fetch_add(1, Ordering::Relaxed);
                    if unless_stopped(&mut stop, tokio::time::sleep(RETRY))
                        .await
                        .is_none()
                    {
                        return;
                    }
                }
            }
        }
    }
}

fn count_send(sent: io::Result<()>, counters: &Counters) {
    match sent {
        Ok(()) => counters.sent.fetch_add(1, Ordering::Relaxed),
        Err(_) => counters.link_errors.fetch_add(1, Ordering::Relaxed),
    };
    counters.finished.fetch_add(1, Ordering::SeqCst);
}
