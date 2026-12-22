//! Simulated link for tests and measurements. No sockets, no network.
use crate::{Frame, Transport};
use std::io;
use std::time::Duration;
use tokio::sync::mpsc;

/// One end of an in-memory link. Dropping an end closes the other one.
pub struct Loopback {
    tx: mpsc::Sender<Frame>,
    rx: tokio::sync::Mutex<mpsc::Receiver<Frame>>,
    delay: Duration,
}

/// Two connected ends. `capacity` bounds each direction; `delay` slows every send,
/// which simulates a slow receiver or a slow path.
pub fn pair(capacity: usize, delay: Duration) -> (Loopback, Loopback) {
    let capacity = capacity.max(1);
    let (a_tx, b_rx) = mpsc::channel(capacity);
    let (b_tx, a_rx) = mpsc::channel(capacity);
    (
        Loopback {
            tx: a_tx,
            rx: tokio::sync::Mutex::new(a_rx),
            delay,
        },
        Loopback {
            tx: b_tx,
            rx: tokio::sync::Mutex::new(b_rx),
            delay,
        },
    )
}

impl Transport for Loopback {
    async fn send(&self, frame: Frame) -> io::Result<()> {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        self.tx
            .send(frame)
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
    }

    async fn recv(&self) -> io::Result<Option<Frame>> {
        Ok(self.rx.lock().await.recv().await)
    }
}
