//! Lines received from an agent without a terminal, numbered and kept on disk
//! until the daemon confirms that it stored them. Their content is opaque.
use poimen_protocol::holder::{FrameKind, FrameStall};
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

pub(crate) struct Limits {
    /// Bytes on disk. The file is reused in a circle.
    pub bytes: u64,
    pub frame: u64,
    /// Bounds the index in memory when lines are tiny.
    pub frames: usize,
}
pub(crate) const LIMITS: Limits = Limits {
    bytes: 32 * 1024 * 1024,
    frame: 8 * 1024 * 1024,
    frames: 64 * 1024,
};

struct Entry {
    /// Position since the start of the session, before wrapping.
    start: u64,
    len: u64,
    /// Bytes the agent sent. Larger than `len` when they were not kept.
    sent: u64,
    kind: FrameKind,
}

pub(crate) struct Journal {
    file: File,
    limits: Limits,
    backlog_limit: Option<u64>,
    entries: VecDeque<Entry>,
    first_seq: u64,
    /// Where the unfinished line starts and ends.
    line: u64,
    end: u64,
    /// Bytes of an unfinished line that is already over the limit.
    oversized: Option<u64>,
    pub(crate) stall: Option<FrameStall>,
}

impl Journal {
    /// The name is removed at once. The file lives and dies with this process,
    /// and no other program can open it by path.
    pub(crate) fn create(dir: &Path, backlog: Option<u64>) -> io::Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = dir.join(format!("{}-{nanos}", std::process::id()));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        fs::remove_file(&path)?;
        let mut limits = LIMITS;
        if let Some(bytes) = backlog {
            if !(1024..=16 * 1024 * 1024).contains(&bytes) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid frame backlog",
                ));
            }
            limits.bytes = bytes + limits.frame;
            limits.frames = limits
                .frames
                .min(bytes as usize / std::mem::size_of::<Entry>());
        }
        let mut journal = Self::new(file, limits);
        journal.backlog_limit = backlog;
        Ok(journal)
    }

    fn new(file: File, limits: Limits) -> Self {
        Self {
            file,
            limits,
            backlog_limit: None,
            entries: VecDeque::new(),
            first_seq: 1,
            line: 0,
            end: 0,
            oversized: None,
            stall: None,
        }
    }

    pub(crate) fn first_seq(&self) -> u64 {
        self.first_seq
    }

    pub(crate) fn next_seq(&self) -> u64 {
        self.first_seq + self.entries.len() as u64
    }

    fn oldest(&self) -> u64 {
        self.entries.front().map_or(self.line, |e| e.start)
    }

    pub(crate) fn pending_bytes(&self) -> u64 {
        self.end - self.oldest()
    }

    /// Take as much as fits. `stall` says why the rest was left out.
    pub(crate) fn append(&mut self, data: &[u8]) -> usize {
        self.stall = None;
        let mut taken = 0;
        while taken < data.len() {
            let rest = &data[taken..];
            let newline = rest.iter().position(|b| *b == b'\n');
            let part = &rest[..newline.unwrap_or(rest.len())];
            // Finish one legal frame even when it alone is larger than the queued-byte budget.
            // The separate input channel can still deliver a cancellation or a decision.
            let backlog_full = self.end == self.line
                && self.oversized.is_none()
                && self
                    .backlog_limit
                    .is_some_and(|cap| self.pending_bytes() >= cap);
            if backlog_full || self.entries.len() >= self.limits.frames {
                self.stall = Some(FrameStall::Full);
                return taken;
            }
            let length = self.end - self.line + part.len() as u64;
            if let Some(sent) = &mut self.oversized {
                *sent += part.len() as u64;
            } else if length > self.limits.frame {
                self.end = self.line;
                self.oversized = Some(length);
            } else {
                let free = self.limits.bytes - self.pending_bytes();
                let fits = part.len().min(usize::try_from(free).unwrap_or(usize::MAX));
                if let Err(e) = self.write(&part[..fits]) {
                    self.stall = Some(match e.kind() {
                        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => {
                            FrameStall::StorageFull
                        }
                        _ => FrameStall::StorageFailed,
                    });
                    return taken;
                }
                if fits < part.len() {
                    self.stall = Some(FrameStall::Full);
                    return taken + fits;
                }
            }
            taken += part.len();
            if newline.is_some() {
                self.close(FrameKind::Complete);
                taken += 1;
            }
        }
        taken
    }

    /// The agent will send nothing else.
    pub(crate) fn finish(&mut self) {
        self.stall = None;
        if self.end > self.line || self.oversized.is_some() {
            self.close(FrameKind::Partial);
        }
    }

    fn close(&mut self, kind: FrameKind) {
        let len = self.end - self.line;
        let (kind, sent) = match self.oversized.take() {
            Some(sent) => (FrameKind::TooLarge, sent),
            None => (kind, len),
        };
        self.entries.push_back(Entry {
            start: self.line,
            len,
            sent,
            kind,
        });
        self.line = self.end;
    }

    /// The two pieces of a range that may wrap around the end of the file.
    fn place(&self, at: u64, len: usize) -> (u64, usize) {
        let from = at % self.limits.bytes;
        let first = (self.limits.bytes - from).min(len as u64) as usize;
        (from, first)
    }

    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        let (from, first) = self.place(self.end, data.len());
        self.file.write_all_at(&data[..first], from)?;
        self.file.write_all_at(&data[first..], 0)?;
        self.end += data.len() as u64;
        Ok(())
    }

    /// `None` when the frame has not arrived yet.
    pub(crate) fn read(
        &self,
        seq: u64,
        offset: u64,
        max: usize,
    ) -> io::Result<Option<(FrameKind, u64, Vec<u8>)>> {
        let index = seq
            .checked_sub(self.first_seq)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "frame already confirmed"))?;
        let Some(entry) = usize::try_from(index)
            .ok()
            .and_then(|i| self.entries.get(i))
        else {
            return Ok(None);
        };
        let left = entry.len.checked_sub(offset).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "offset beyond the frame")
        })?;
        let mut data = vec![0; left.min(max as u64) as usize];
        let (from, first) = self.place(entry.start + offset, data.len());
        let (head, tail) = data.split_at_mut(first);
        self.file.read_exact_at(head, from)?;
        self.file.read_exact_at(tail, 0)?;
        Ok(Some((entry.kind, entry.sent, data)))
    }

    /// Release every frame up to `seq`. Returns false for one never sent.
    pub(crate) fn confirm(&mut self, seq: u64) -> bool {
        if seq >= self.next_seq() {
            return false;
        }
        while self.first_seq <= seq {
            self.entries.pop_front();
            self.first_seq += 1;
        }
        if self.pending_bytes() == 0 {
            // Positions continue. Only the blocks on disk are returned.
            let _ = self.file.set_len(0);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn journal(bytes: u64, frame: u64, frames: usize) -> Journal {
        // Tests share a process, and the clock of macOS can give two of them the same name.
        let mut j = (0..100)
            .find_map(|_| Journal::create(&std::env::temp_dir(), None).ok())
            .unwrap();
        j.limits = Limits {
            bytes,
            frame,
            frames,
        };
        j
    }
    fn all(j: &Journal, seq: u64) -> (FrameKind, u64, Vec<u8>) {
        j.read(seq, 0, 1 << 20).unwrap().unwrap()
    }

    #[test]
    fn a_flow_with_a_slow_reader_keeps_the_large_frame_and_subsequent_control_frame() {
        let mut journal = Journal::create(&std::env::temp_dir(), Some(1024)).unwrap();
        let mut data = vec![b'a'; 4096];
        data.push(b'\n');
        let control = b"{\"method\":\"session/request_permission\"}\n";
        data.extend_from_slice(control);
        let taken = journal.append(&data);
        assert_eq!(taken, 4097);
        assert_eq!(journal.stall, Some(FrameStall::Full));
        let (kind, size, contents) = all(&journal, 1);
        assert_eq!((kind, size), (FrameKind::Complete, 4096));
        assert_eq!(contents, data[..4096]);
        assert!(journal.confirm(1));
        assert_eq!(journal.append(&data[taken..]), control.len());
        assert_eq!(all(&journal, 2).2, control[..control.len() - 1]);
    }

    #[test]
    fn frames_survive_every_split_and_every_wrap() {
        for step in 1..9 {
            let mut j = journal(16, 10, 100);
            let sent: Vec<Vec<u8>> = (0..200u32)
                .map(|n| vec![b'a' + (n % 26) as u8; (n % 11) as usize])
                .collect();
            let stream: Vec<u8> = sent.iter().flat_map(|l| [&l[..], b"\n"].concat()).collect();
            let (mut got, mut at) = (Vec::new(), 0);
            while got.len() < sent.len() {
                let end = stream.len().min(at + step);
                at += j.append(&stream[at..end]);
                assert!(j.pending_bytes() <= 16);
                if j.stall.is_some() || at == stream.len() {
                    let seq = j.first_seq();
                    let (kind, _, data) = all(&j, seq);
                    assert_eq!(kind, FrameKind::Complete);
                    got.push(data);
                    assert!(j.confirm(seq));
                }
            }
            assert_eq!(got, sent, "step {step}");
        }
    }

    #[test]
    fn an_oversized_line_keeps_its_number_and_the_next_one_is_intact() {
        let mut j = journal(64, 8, 100);
        assert_eq!(j.append(b"one\n123456"), 10);
        assert_eq!(j.append(b"789\ntwo\nha"), 10);
        j.finish();
        assert_eq!(all(&j, 1), (FrameKind::Complete, 3, b"one".to_vec()));
        assert_eq!(all(&j, 2), (FrameKind::TooLarge, 9, vec![]));
        assert_eq!(all(&j, 3), (FrameKind::Complete, 3, b"two".to_vec()));
        assert_eq!(all(&j, 4), (FrameKind::Partial, 2, b"ha".to_vec()));
        assert!(j.read(5, 0, 1).unwrap().is_none());
        assert!(!j.confirm(5));
        assert!(j.confirm(4) && j.confirm(1));
        assert!(j.read(4, 0, 1).is_err());
        assert_eq!(j.file.metadata().unwrap().len(), 0);
    }

    #[test]
    fn empty_lines_are_bounded_and_a_failed_write_loses_nothing() {
        let mut j = journal(64, 8, 3);
        assert_eq!(j.append(b"\n\n\n\n\n"), 3);
        assert_eq!(j.stall, Some(FrameStall::Full));
        assert!(j.confirm(1));
        assert_eq!(j.append(b"\n\n"), 1);
        assert!(j.confirm(4));

        let good = std::mem::replace(&mut j.file, File::open("/dev/null").unwrap());
        assert_eq!(j.append(b"kept\n"), 0);
        assert_eq!(j.stall, Some(FrameStall::StorageFailed));
        j.file = good;
        assert_eq!(j.append(b"kept\n"), 5);
        assert_eq!(all(&j, 5).2, b"kept");
        assert_eq!(j.stall, None);
    }
}
