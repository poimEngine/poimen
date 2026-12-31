//! Bounded local JSON-lines transport for short-lived provider control requests.
use poimen_local::command::Group;
use serde_json::Value;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{ChildStdin, Command};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::Instant;

pub(crate) struct LocalRpc {
    child: Option<Group>,
    writer: ChildStdin,
    pub frames: Receiver<Value>,
}

impl LocalRpc {
    pub fn start(command: &mut Command) -> io::Result<Self> {
        let (child, writer, stdout) = Group::open_stdio(command)?;
        let mut reader = BufReader::new(stdout);
        let (sender, frames) = sync_channel(8);
        let rpc = Self {
            child: Some(child),
            writer,
            frames,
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

    pub fn stop(&mut self) {
        self.child.take();
    }
}
