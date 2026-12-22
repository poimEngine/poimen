//! CLI adapter for the authenticated SDK connection.
use poimen_daemon::socket_path;
use poimen_protocol::{ErrorCode, RequestBody, ResponseBody};
use poimen_sdk::PoimenClient;
use std::path::Path;

pub struct DaemonClient(pub(crate) PoimenClient);

impl DaemonClient {
    pub fn connect(runtime_dir: &Path) -> Result<Self, String> {
        let sock = socket_path(runtime_dir);
        PoimenClient::connect(&sock).map(Self).map_err(|e| match e {
            poimen_sdk::SdkError::Io(e) => format!(
                "cannot connect to daemon at {} ({e})\nhint: start the daemon with: poimen daemon",
                sock.display()
            ),
            other => format!("daemon handshake failed: {other}"),
        })
    }

    pub fn call(&mut self, body: RequestBody) -> Result<ResponseBody, String> {
        self.0.call(body).map_err(|e| e.to_string())
    }
}

pub fn fmt_daemon_error(code: ErrorCode, message: &str) -> String {
    format!("daemon error ({code:?}): {message}")
}
