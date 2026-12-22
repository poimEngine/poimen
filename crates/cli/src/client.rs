//! Framed client for talking to the per-user daemon over `daemon.sock`.

use poimen_daemon::socket_path;
use poimen_local::write_request;
use poimen_protocol::{
    ErrorCode, FrameError, Request, RequestBody, Response, ResponseBody, read_frame,
};
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub struct DaemonClient {
    stream: UnixStream,
    next_id: u64,
}

impl DaemonClient {
    pub fn connect(runtime_dir: &Path) -> Result<Self, String> {
        let sock = socket_path(runtime_dir);
        let stream = UnixStream::connect(&sock).map_err(|e| {
            format!(
                "cannot connect to daemon at {} ({e})\nhint: start the daemon with: poimen daemon",
                sock.display()
            )
        })?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| e.to_string())?;
        let mut client = Self { stream, next_id: 1 };
        match client.call(RequestBody::Hello { versions: vec![1] })? {
            ResponseBody::HelloOk { version: 1 } => Ok(client),
            ResponseBody::Error { code, message } => {
                Err(format!("daemon handshake failed ({code:?}): {message}"))
            }
            other => Err(format!("unexpected handshake reply: {other:?}")),
        }
    }

    pub fn call(&mut self, body: RequestBody) -> Result<ResponseBody, String> {
        poimen_protocol::collect_pages(body, |request| self.call_page(request))
    }

    fn call_page(&mut self, body: RequestBody) -> Result<ResponseBody, String> {
        let id = self.next_id;
        self.next_id += 1;
        write_request(&mut self.stream, &Request { id, body }).map_err(fmt_frame_err)?;
        let res: Response = read_frame(&mut self.stream).map_err(fmt_frame_err)?;
        if res.id != id {
            return Err(format!(
                "daemon response id mismatch: expected {id}, got {}",
                res.id
            ));
        }
        Ok(res.body)
    }
}

pub fn fmt_daemon_error(code: ErrorCode, message: &str) -> String {
    format!("daemon error ({code:?}): {message}")
}

fn fmt_frame_err(e: FrameError) -> String {
    match e {
        FrameError::Closed => "daemon closed the connection".to_string(),
        FrameError::TooLarge(n) => format!("frame too large ({n} bytes)"),
        FrameError::Io(e) => io::Error::other(e).to_string(),
        FrameError::Json(e) => format!("invalid protocol JSON: {e}"),
    }
}
