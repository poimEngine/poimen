//! Bounded local JSON-lines transport for short-lived provider control requests.
use serde_json::Value;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::Instant;

pub(crate) struct LocalRpc {
    child: Child,
    writer: ChildStdin,
    pub frames: Receiver<Value>,
    stopped: bool,
}

impl LocalRpc {
    pub fn start(command: &mut Command) -> io::Result<Self> {
        let mut child = command
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let writer = child.stdin.take().expect("piped stdin");
        let mut reader = BufReader::new(child.stdout.take().expect("piped stdout"));
        let (sender, frames) = sync_channel(8);
        let rpc = Self {
            child,
            writer,
            frames,
            stopped: false,
        };
        std::thread::Builder::new()
            .name("provider-control".into())
            .spawn(move || {
                const LIMIT: u64 = 256 * 1024;
                let mut line = Vec::new();
                loop {
                    line.clear();
                    if reader
                        .by_ref()
                        .take(LIMIT + 1)
                        .read_until(b'\n', &mut line)
                        .is_err()
                        || line.len() as u64 > LIMIT
                        || line.last() != Some(&b'\n')
                    {
                        break;
                    }
                    let Ok(msg) = serde_json::from_slice(&line) else {
                        break;
                    };
                    if sender.send(msg).is_err() {
                        break;
                    }
                }
            })?;
        Ok(rpc)
    }

    pub fn send(&mut self, msg: Value) -> io::Result<()> {
        serde_json::to_writer(&mut self.writer, &msg)?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()
    }

    /// Wait for the response, including harmless notifications emitted before it.
    pub fn response(
        &self,
        id: u64,
        deadline: Instant,
        mut notify: impl FnMut(&Value),
    ) -> Result<Value, &'static str> {
        for _ in 0..128 {
            let t = deadline
                .checked_duration_since(Instant::now())
                .ok_or("catalog_timeout")?;
            let m = self
                .frames
                .recv_timeout(t)
                .map_err(|_| "catalog_unavailable")?;
            if m["id"].as_u64() == Some(id) && m.get("method").is_none() {
                if m["result"].is_object() {
                    return Ok(m);
                }
                return Err("catalog_unavailable");
            }
            if m.get("id").is_some() {
                return Err("catalog_unavailable");
            }
            notify(&m);
        }
        Err("catalog_unavailable")
    }

    #[cfg(test)]
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        // The child leads a new process group and has not been reaped. Stop its adapter helpers too.
        if let Ok(pid) = i32::try_from(self.child.id()) {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        let _ = self.child.wait();
    }
}
impl Drop for LocalRpc {
    fn drop(&mut self) {
        self.stop();
    }
}
