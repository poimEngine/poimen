//! One history belongs to one holder incarnation. Never replay disk bytes as
//! terminal input. The reader stages cells and commits them only after verification.
use crate::process_scope::read_proc_rss_bytes;
use poimen_local::history::{HistoryReceipt, HistoryStore};
use poimen_protocol::holder::{HistoryAction, HistoryInfo};
use poimen_vt::Screen;
use std::io::{self, Read};
use std::time::Instant;

struct Saved {
    receipt: HistoryReceipt,
    lines: usize,
    installed: bool,
}

pub(crate) struct History {
    store: Option<Box<dyn HistoryStore>>,
    generation: u64,
    revision: u64,
    activity: Instant,
    saved: Option<Saved>,
    trimmed_lines: u64,
    reclaimed: Option<u64>,
    last_error: Option<String>,
}

impl History {
    pub fn new(store: Option<Box<dyn HistoryStore>>) -> io::Result<Self> {
        let mut bytes = [0; 8];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        Ok(Self {
            store,
            generation: u64::from_le_bytes(bytes),
            revision: 0,
            activity: Instant::now(),
            saved: None,
            trimmed_lines: 0,
            reclaimed: None,
            last_error: None,
        })
    }

    pub fn touch(&mut self) {
        self.activity = Instant::now();
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn info(&self, screen: &Screen) -> HistoryInfo {
        HistoryInfo {
            generation: self.generation,
            revision: self.revision,
            idle_secs: self.activity.elapsed().as_secs(),
            primary: screen.primary_screen(),
            lines: screen.scrollback_lines(),
            grid_bytes: screen.estimated_scrollback_bytes(),
            saved_lines: self.saved.as_ref().map_or(0, |s| s.lines),
            disk_bytes: self.saved.as_ref().map_or(0, |s| s.receipt.bytes),
            trimmed_lines: self.trimmed_lines,
            installed: self.saved.as_ref().is_some_and(|s| s.installed),
            rss_reclaimed_bytes: self.reclaimed,
            last_error: self.last_error.clone(),
        }
    }

    pub fn reclaim(
        &mut self,
        screen: &mut Screen,
        generation: u64,
        revision: u64,
        action: HistoryAction,
    ) -> io::Result<()> {
        if self.generation != generation
            || self.revision != revision
            || !screen.primary_screen()
            || self.saved.is_some()
            || self.activity.elapsed().as_secs() < 30
            || screen.estimated_scrollback_bytes() < 256 * 1024
        {
            return Err(io::Error::other("stale or ineligible history"));
        }
        let Some(store) = self.store.as_ref() else {
            return Err(io::Error::other("history policy unavailable"));
        };
        self.revision = self.revision.wrapping_add(1);
        let before = read_proc_rss_bytes(std::process::id());
        self.reclaimed = None;
        match action {
            HistoryAction::Compact { target_bytes } => {
                if target_bytes < 64 * 1024 || target_bytes >= screen.estimated_scrollback_bytes() {
                    return Err(io::Error::other("invalid history target"));
                }
                let removed = screen.trim_history(target_bytes)?;
                self.trimmed_lines = self.trimmed_lines.saturating_add(removed as u64);
            }
            HistoryAction::Spill => {
                let lines = screen.scrollback_lines();
                let receipt = match store.save(&mut |out| screen.write_history(out)) {
                    Ok(receipt) => receipt,
                    Err(e) => {
                        self.last_error = Some(format!("spill failed: {e}"));
                        return Err(e);
                    }
                };
                self.saved = Some(Saved {
                    receipt,
                    lines,
                    installed: false,
                });
                screen.trim_history(0)?;
            }
        }
        // The PTY reader allocated the grid in another glibc arena. Dropping
        // the rows alone can leave those pages resident indefinitely.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        // SAFETY: malloc_trim is thread-safe. Zero requests no extra padding.
        unsafe {
            libc::malloc_trim(0);
        }
        self.last_error = None;
        self.reclaimed = before
            .zip(read_proc_rss_bytes(std::process::id()))
            .map(|(a, b)| a.saturating_sub(b));
        Ok(())
    }

    pub fn focus(&mut self, screen: &mut Screen) -> io::Result<()> {
        self.touch();
        let result = self.restore(screen);
        self.last_error = result
            .as_ref()
            .err()
            .map(|e| format!("restore failed: {e}"));
        result
    }

    fn restore(&mut self, screen: &mut Screen) -> io::Result<()> {
        let (Some(saved), Some(store)) = (self.saved.as_mut(), self.store.as_ref()) else {
            return Ok(());
        };
        if !saved.installed {
            let mut ready = None;
            store.load(saved.receipt, &mut |input| {
                ready = Some(screen.prepare_history(input, saved.lines)?);
                Ok(())
            })?;
            screen.install_history(ready.ok_or_else(|| io::Error::other("empty history"))?)?;
            saved.installed = true;
        }
        // If retirement fails, a later focus retries just the acknowledgement.
        store.retire(saved.receipt)?;
        self.saved = None;
        Ok(())
    }

    pub fn discard_on_exit(&mut self) {
        if self.last_error.is_none()
            && let (Some(store), Some(saved)) = (&self.store, &self.saved)
        {
            let _ = store.retire(saved.receipt);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use poimen_local::history::{DecodeHistory, EncodeHistory};
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    #[derive(Default)]
    struct Storage {
        bytes: Vec<u8>,
        full: bool,
        bad_checksum: bool,
        cleanup_failed: bool,
        reads: usize,
    }
    struct Mock(Arc<Mutex<Storage>>);
    impl HistoryStore for Mock {
        fn save(&self, encode: &mut EncodeHistory<'_>) -> io::Result<HistoryReceipt> {
            let mut s = self.0.lock().unwrap();
            let mut data = Vec::new();
            encode(&mut data)?;
            if s.full {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            s.bytes = data;
            Ok(HistoryReceipt {
                bytes: s.bytes.len() as u64,
                checksum: 1,
                device: 1,
                inode: 1,
            })
        }
        fn load(&self, _: HistoryReceipt, decode: &mut DecodeHistory<'_>) -> io::Result<()> {
            let mut s = self.0.lock().unwrap();
            s.reads += 1;
            decode(&mut s.bytes.as_slice())?;
            if s.bad_checksum {
                return Err(io::Error::other("checksum"));
            }
            Ok(())
        }
        fn retire(&self, _: HistoryReceipt) -> io::Result<()> {
            let mut s = self.0.lock().unwrap();
            if s.cleanup_failed {
                return Err(io::Error::other("cannot unlink"));
            }
            s.bytes.clear();
            Ok(())
        }
    }

    fn fixture() -> (History, Screen, Arc<Mutex<Storage>>) {
        let s = Arc::new(Mutex::new(Storage::default()));
        let mut h = History::new(Some(Box::new(Mock(s.clone())))).unwrap();
        h.activity -= Duration::from_secs(31);
        let mut screen = Screen::new(4, 80, 400);
        screen.feed(&b"line\r\n".repeat(300));
        (h, screen, s)
    }
    #[test]
    fn disk_full_keeps_history_and_reports_no_savings() {
        let (mut h, mut screen, store) = fixture();
        store.lock().unwrap().full = true;
        let before = screen.snapshot();
        assert_eq!(
            h.reclaim(&mut screen, h.generation, h.revision, HistoryAction::Spill)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ENOSPC)
        );
        assert_eq!(screen.snapshot(), before);
        let info = h.info(&screen);
        assert!(info.last_error.is_some());
        assert_eq!(info.disk_bytes, 0);
        assert_eq!(info.rss_reclaimed_bytes, None);
    }

    #[test]
    fn failed_restore_never_replaces_live_cells_and_ack_retries_do_not_duplicate() {
        let (mut h, mut screen, store) = fixture();
        let lines = screen.scrollback_lines();
        h.reclaim(&mut screen, h.generation, h.revision, HistoryAction::Spill)
            .unwrap();
        let live = screen.snapshot();
        store.lock().unwrap().bad_checksum = true;
        assert!(h.focus(&mut screen).is_err());
        assert_eq!(live, screen.snapshot());
        assert!(!store.lock().unwrap().bytes.is_empty());
        screen.feed(b"\r\nnew");
        {
            let mut s = store.lock().unwrap();
            s.bad_checksum = false;
            s.cleanup_failed = true;
        }
        assert!(h.focus(&mut screen).is_err());
        assert_eq!(screen.scrollback_lines(), lines + 1);
        assert!(h.info(&screen).installed);
        store.lock().unwrap().cleanup_failed = false;
        h.focus(&mut screen).unwrap();
        assert_eq!(screen.scrollback_lines(), lines + 1);
        assert_eq!(store.lock().unwrap().reads, 2);
        assert!(store.lock().unwrap().bytes.is_empty());
    }
    #[test]
    fn changed_activity_and_stale_generation_cannot_trim_a_terminal() {
        let (mut h, mut screen, _) = fixture();
        let action = HistoryAction::Compact {
            target_bytes: 64 * 1024,
        };
        let before = screen.snapshot();
        assert!(
            h.reclaim(&mut screen, h.generation ^ 1, h.revision, action)
                .is_err()
        );
        assert!(
            h.reclaim(&mut screen, h.generation, h.revision + 1, action)
                .is_err()
        );
        assert_eq!(screen.snapshot(), before);
        h.reclaim(&mut screen, h.generation, h.revision, action)
            .unwrap();
        assert!(screen.estimated_scrollback_bytes() <= 64 * 1024);
        assert!(h.info(&screen).trimmed_lines > 0);
        assert_eq!(screen.snapshot().lines, before.lines);
    }
}
