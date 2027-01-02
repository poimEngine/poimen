//! Reactive event-loop wakeup primitive and adaptive frame scheduler for the interactive TUI (#641).
//!
//! Replaces fixed `crossterm::event::poll(20ms)` loops with an OS `poll(2)` multiplexer over the
//! controlling terminal fd and a lock-free coalesced wakeup pipe so keyboard input, PTY
//! `HolderSignal::Dirty` bursts, async git updates, and background daemon metadata snapshots wake
//! the UI thread in sub-millisecond time while keeping idle CPU near zero.

use std::io::{self, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Target inter-frame coalescing floor during continuous PTY output bursts (~120 Hz, < 16 ms p95).
pub const BURST_FRAME_INTERVAL: Duration = Duration::from_millis(8);

/// Periodic refresh cadence when the UI is idle in PTY/NAV mode (~0.67 wakeups/sec).
pub const IDLE_TIMER_INTERVAL: Duration = Duration::from_millis(1500);

/// Polling cadence when an overlay/studio without a direct wakeup hook is actively open.
pub const ACTIVE_SURFACE_INTERVAL: Duration = Duration::from_millis(50);

/// What woke the UI loop from `UiWakeup::wait_for_input_or_wake`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeResult {
    /// Terminal input (or `SIGWINCH` resize) is ready for `crossterm::event::poll(0)` / `read()`.
    Terminal,
    /// A background worker (holder subscriber, git loader, metadata poller, etc.) signaled new data.
    Wakeup,
    /// The requested sleep deadline elapsed with no events.
    Timeout,
}

/// Cloneable, lock-free coalesced wakeup handle handed to background threads.
#[derive(Clone)]
pub struct WakeupSender {
    writer: Arc<UnixStream>,
    pending: Arc<AtomicBool>,
}

impl WakeupSender {
    /// Wake the UI thread immediately. Multiple bursts before the UI drains coalesce to a single
    /// 1-byte write syscall.
    pub fn wake(&self) {
        if !self.pending.swap(true, Ordering::SeqCst) {
            let mut writer = &*self.writer;
            let _ = writer.write(&[1u8]);
        }
    }
}

/// UI-thread receiver paired with any number of `WakeupSender`s.
pub struct UiWakeup {
    reader: UnixStream,
    writer: Arc<UnixStream>,
    pending: Arc<AtomicBool>,
}

impl UiWakeup {
    pub fn new() -> io::Result<Self> {
        let (reader, writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        writer.set_nonblocking(true)?;
        Ok(Self {
            reader,
            writer: Arc::new(writer),
            pending: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn sender(&self) -> WakeupSender {
        WakeupSender {
            writer: Arc::clone(&self.writer),
            pending: Arc::clone(&self.pending),
        }
    }

    /// Drain all queued wakeup bytes and clear the coalescing flag so future `wake()` calls
    /// trigger a new pipe write. Always call this right before draining the UI's `mpsc` channels.
    pub fn clear(&self) {
        let mut buf = [0u8; 64];
        let mut reader = &self.reader;
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
        }
        self.pending.store(false, Ordering::SeqCst);
    }

    /// Block until terminal input arrives, a background worker calls `wake()`, or `timeout` elapses.
    pub fn wait_for_input_or_wake(&self, timeout: Duration) -> io::Result<WakeResult> {
        if crossterm::event::poll(Duration::ZERO)? {
            return Ok(WakeResult::Terminal);
        }
        if self.pending.load(Ordering::Acquire) {
            self.clear();
            return Ok(WakeResult::Wakeup);
        }
        if timeout.is_zero() {
            return Ok(WakeResult::Timeout);
        }

        // Only multiplex STDIN directly when it is a real TTY (standard terminals and PTY E2E
        // harnesses). When stdin is redirected, fall back to bounded crossterm polling.
        if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
            return self.fallback_poll(timeout);
        }

        let mut fds = [
            libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.reader.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                // EINTR (e.g. SIGWINCH resize): wake immediately so crossterm reads the resize.
                return Ok(WakeResult::Terminal);
            }
            return Err(err);
        }
        if rc == 0 {
            return Ok(WakeResult::Timeout);
        }
        if (fds[0].revents & libc::POLLNVAL) != 0 {
            return self.fallback_poll(timeout);
        }
        let woke = (fds[1].revents & libc::POLLIN) != 0;
        let tty_ready = (fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0;
        if woke {
            self.clear();
        }
        if tty_ready {
            Ok(WakeResult::Terminal)
        } else if woke {
            Ok(WakeResult::Wakeup)
        } else {
            Ok(WakeResult::Timeout)
        }
    }

    fn fallback_poll(&self, timeout: Duration) -> io::Result<WakeResult> {
        let slice = timeout.min(BURST_FRAME_INTERVAL);
        if crossterm::event::poll(slice)? {
            Ok(WakeResult::Terminal)
        } else if self.pending.load(Ordering::Acquire) {
            self.clear();
            Ok(WakeResult::Wakeup)
        } else {
            Ok(WakeResult::Timeout)
        }
    }

    /// Wait only on the wakeup pipe (used in headless unit tests to measure wakeup latency and
    /// idle timeout precision without requiring a controlling TTY).
    pub fn wait_wakeup_only(&self, timeout: Duration) -> io::Result<bool> {
        if self.pending.load(Ordering::Acquire) {
            self.clear();
            return Ok(true);
        }
        if timeout.is_zero() {
            return Ok(false);
        }
        let mut pfd = libc::pollfd {
            fd: self.reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(err);
        }
        if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
            self.clear();
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

/// Computes adaptive wait durations for the UI loop: instant refresh after idle, ~8 ms burst
/// coalescing during high-throughput PTY output, and deep sleep until the next timer when calm.
#[derive(Debug, Clone)]
pub struct FrameScheduler {
    frame_interval: Duration,
    last_refresh: Instant,
}

impl FrameScheduler {
    pub fn new(now: Instant) -> Self {
        Self {
            frame_interval: BURST_FRAME_INTERVAL,
            last_refresh: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
        }
    }

    /// Whether dirty PTY panes should be fetched and rendered right now.
    pub fn should_refresh_dirty(&self, has_dirty_panes: bool, now: Instant) -> bool {
        has_dirty_panes && now.saturating_duration_since(self.last_refresh) >= self.frame_interval
    }

    pub fn mark_refreshed(&mut self, now: Instant) {
        self.last_refresh = now;
    }

    /// Maximum time the event loop may sleep in `poll(2)` before the next scheduled work.
    pub fn next_timeout(
        &self,
        has_dirty_panes: bool,
        has_active_polled_surface: bool,
        next_timer_deadline: Instant,
        now: Instant,
    ) -> Duration {
        if has_dirty_panes {
            return self
                .frame_interval
                .saturating_sub(now.saturating_duration_since(self.last_refresh));
        }
        let mut wait = next_timer_deadline.saturating_duration_since(now);
        if has_active_polled_surface {
            wait = wait.min(ACTIVE_SURFACE_INTERVAL);
        }
        wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn wakeup_latency_p95_is_well_under_16ms_and_bursts_coalesce() {
        let wakeup = UiWakeup::new().expect("create wakeup");
        let sender = wakeup.sender();

        // Coalescing check: 100 rapid wake() calls before clear() only produce one wake cycle.
        for _ in 0..100 {
            sender.wake();
        }
        assert!(wakeup.wait_wakeup_only(Duration::from_millis(50)).unwrap());
        assert!(!wakeup.wait_wakeup_only(Duration::from_millis(1)).unwrap());

        // Latency benchmark: 25 cross-thread wakeups must have p95 < 16ms.
        let mut samples = Vec::with_capacity(25);
        for _ in 0..25 {
            let tx = wakeup.sender();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let handle = thread::spawn(move || {
                thread::sleep(Duration::from_millis(1));
                let sent_at = Instant::now();
                let _ = ready_tx.send(sent_at);
                tx.wake();
            });
            let woke = wakeup.wait_wakeup_only(Duration::from_millis(200)).unwrap();
            let woke_at = Instant::now();
            handle.join().unwrap();
            assert!(woke);
            let sent_at = ready_rx.recv().unwrap();
            samples.push(woke_at.saturating_duration_since(sent_at));
        }
        samples.sort();
        let p95 = samples[(samples.len() * 95) / 100];
        assert!(
            p95 < Duration::from_millis(16),
            "expected p95 wakeup latency < 16ms, got {p95:?} (all={samples:?})"
        );
    }

    #[test]
    fn frame_scheduler_coalesces_bursts_and_sleeps_deeply_when_idle() {
        let t0 = Instant::now();
        let mut sched = FrameScheduler::new(t0);

        // First dirty pane after idle refreshes immediately.
        assert!(sched.should_refresh_dirty(true, t0));
        sched.mark_refreshed(t0);

        // 2 ms later during a burst: wait remaining ~6 ms instead of spinning.
        let t2 = t0 + Duration::from_millis(2);
        assert!(!sched.should_refresh_dirty(true, t2));
        let wait = sched.next_timeout(true, false, t0 + IDLE_TIMER_INTERVAL, t2);
        assert_eq!(wait, Duration::from_millis(6));

        // 8 ms later: ready to refresh again.
        let t8 = t0 + BURST_FRAME_INTERVAL;
        assert!(sched.should_refresh_dirty(true, t8));

        // When calm with no dirty panes and no active polled overlay: sleep until full idle timer.
        let idle_wait = sched.next_timeout(false, false, t0 + IDLE_TIMER_INTERVAL, t8);
        assert_eq!(idle_wait, IDLE_TIMER_INTERVAL - BURST_FRAME_INTERVAL);

        // With an active polled studio/overlay open: cap at ACTIVE_SURFACE_INTERVAL.
        let overlay_wait = sched.next_timeout(false, true, t0 + IDLE_TIMER_INTERVAL, t8);
        assert_eq!(overlay_wait, ACTIVE_SURFACE_INTERVAL);
    }
}
