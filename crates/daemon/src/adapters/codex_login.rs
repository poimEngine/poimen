//! Interactive device sign-in using Codex app-server's v2 stdio protocol.
use super::local_rpc::LocalRpc;
use serde_json::{Value, json};
use std::io;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

/// The one-time code is for the interactive account dialog only.
#[derive(PartialEq, Eq)]
pub enum LoginState {
    Connecting,
    Waiting {
        verification_url: String,
        code: String,
    },
    Complete,
    Failed(&'static str),
}

pub struct CodexLogin {
    state: LoginState,
    rpc: LocalRpc,
    initialized: bool,
    login_id: Option<String>,
    deadline: Instant,
}

impl CodexLogin {
    pub fn start(program: &str, profile: Option<&Path>) -> io::Result<Self> {
        let mut command = Command::new(program);
        command
            .arg("app-server")
            .env_remove("CODEX_HOME")
            .env_remove("OPENAI_API_KEY")
            .env_remove("CODEX_API_KEY")
            .current_dir(std::env::temp_dir());
        if let Some(profile) = profile {
            command.env("CODEX_HOME", profile);
        }
        let mut login = Self {
            state: LoginState::Connecting,
            rpc: LocalRpc::start(&mut command)?,
            initialized: false,
            login_id: None,
            deadline: Instant::now() + Duration::from_secs(30),
        };
        login.rpc.send(json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"poimen","version":env!("CARGO_PKG_VERSION")},"capabilities":{}}}))?;
        Ok(login)
    }

    pub fn state(&self) -> &LoginState {
        &self.state
    }

    pub fn poll(&mut self) -> bool {
        let previous = std::mem::discriminant(&self.state);
        self.receive();
        previous != std::mem::discriminant(&self.state)
    }

    fn receive(&mut self) {
        if matches!(self.state, LoginState::Complete | LoginState::Failed(_)) {
            return;
        }
        if Instant::now() >= self.deadline {
            self.fail("El inicio de sesion ha caducado.");
            return;
        }
        for _ in 0..16 {
            match self.rpc.frames.try_recv() {
                Ok(msg) => {
                    if let Err(reason) = self.observe(&msg) {
                        self.fail(reason);
                        return;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.fail("Se perdio la conexion con Codex. Vuelve a conectar.");
                    break;
                }
            }
            if matches!(self.state, LoginState::Complete) {
                self.stop();
                break;
            }
        }
    }

    fn observe(&mut self, msg: &Value) -> Result<(), &'static str> {
        const INCOMPATIBLE: &str =
            "El servidor Codex no admite el inicio de sesion por dispositivo.";
        if msg["id"] == 1 && !self.initialized {
            if !msg["result"].is_object() {
                return Err(INCOMPATIBLE);
            }
            self.initialized = true;
            self.rpc
                .send(json!({"method":"initialized"}))
                .map_err(|_| INCOMPATIBLE)?;
            self.rpc.send(json!({"id":2,"method":"account/login/start","params":{"type":"chatgptDeviceCode"}})).map_err(|_| INCOMPATIBLE)?;
        } else if msg["id"] == 2 && self.initialized && self.login_id.is_none() {
            let res = &msg["result"];
            let id = res["loginId"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 128)
                .ok_or(INCOMPATIBLE)?;
            let url = res["verificationUrl"]
                .as_str()
                .filter(|s| verified_device_url(s))
                .ok_or(INCOMPATIBLE)?;
            let code = res["userCode"]
                .as_str()
                .filter(|s| {
                    (3..=32).contains(&s.len())
                        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                })
                .ok_or(INCOMPATIBLE)?;
            if res["type"] != "chatgptDeviceCode" {
                return Err(INCOMPATIBLE);
            }
            self.state = LoginState::Waiting {
                verification_url: url.into(),
                code: code.into(),
            };
            self.login_id = Some(id.into());
            self.deadline = Instant::now() + Duration::from_secs(15 * 60);
        } else if msg["method"] == "account/login/completed"
            && self.login_id.is_some()
            && self.login_id.as_deref() == msg["params"]["loginId"].as_str()
        {
            if msg["params"]["success"] != true {
                return Err("Codex no completo la autorizacion.");
            }
            self.state = LoginState::Complete;
            self.login_id = None;
        }
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(id) = self.login_id.take() {
            if self
                .rpc
                .send(json!({"id":3,"method":"account/login/cancel","params":{"loginId":id}}))
                .is_ok()
            {
                let _ = self
                    .rpc
                    .response(3, Instant::now() + Duration::from_millis(100), |_| {});
            }
        }
        self.rpc.stop();
    }

    fn fail(&mut self, reason: &'static str) {
        self.stop();
        self.state = LoginState::Failed(reason);
    }
}

impl Drop for CodexLogin {
    fn drop(&mut self) {
        self.stop();
    }
}

fn verified_device_url(value: &str) -> bool {
    let Some((host, path)) = value
        .strip_prefix("https://")
        .and_then(|s| s.split_once('/'))
    else {
        return false;
    };
    matches!(host, "auth.openai.com" | "chatgpt.com")
        && !path.is_empty()
        && path.len() <= 160
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_-".contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn device_urls_reject_callback_tokens_and_foreign_hosts() {
        for url in [
            "https://auth.openai.com/codex/device",
            "https://chatgpt.com/activate",
        ] {
            assert!(verified_device_url(url));
        }
        for url in [
            "https://auth.openai.com.evil.test/x",
            "https://chatgpt.com/x?token=secret",
            "http://auth.openai.com/x",
            "https://auth.openai.com/@user",
            "https://chatgpt.com/x\n",
        ] {
            assert!(!verified_device_url(url));
        }
    }

    #[test]
    fn device_flow_isolates_profiles_completes_and_disconnects() {
        let root = std::env::temp_dir().join(format!(
            "poimen-codex-login-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let executable = root.join("codex");
        fs::write(&executable,r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
root = Path(os.environ["CODEX_HOME"])
(root / "pid").write_text(str(os.getpid()))
assert os.sys.argv[1:] == ["app-server"]
assert not("OPENAI_API_KEY" in os.environ or "CODEX_API_KEY" in os.environ)
def recv(): return json.loads(input())
def send(m): print(json.dumps(m),flush=True)
assert recv()["method"] == "initialize"
send({"id":1,"result":{"userAgent":"fixture"}})
assert recv()["method"] == "initialized"
assert recv()["params"] == {"type":"chatgptDeviceCode"}
send({"id":2,"result":{"type":"chatgptDeviceCode","loginId":root.name,"verificationUrl":"https://auth.openai.com/codex/device","userCode":root.name}})
send({"method":"account/login/completed","params":{"loginId":"another","success":True}})
if root.name == "SUCCESS":
    send({"method":"account/login/completed","params":{"loginId":"SUCCESS","success":True}})
elif root.name == "DROPPED":
    exit(0)
input()
"#).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let work = |name: &str| {
            let profile = root.join(name);
            fs::create_dir(&profile).unwrap();
            CodexLogin::start(executable.to_str().unwrap(), Some(&profile)).unwrap()
        };
        let mut idle = work("PENDING");
        let mut done = work("SUCCESS");
        let mut dropped = work("DROPPED");
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            idle.poll();
            done.poll();
            dropped.poll();
            if matches!(&idle.state, LoginState::Waiting {code,..} if code=="PENDING")
                && matches!(done.state, LoginState::Complete)
                && matches!(dropped.state, LoginState::Failed(_))
            {
                break;
            }
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(10));
        }
        #[cfg(target_os = "linux")]
        let pid = fs::read_to_string(root.join("PENDING/pid")).unwrap();
        drop(idle);
        #[cfg(target_os = "linux")]
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        drop((done, dropped));
        fs::remove_dir_all(root).unwrap();
    }
}
