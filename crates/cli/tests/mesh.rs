//! The network link: `poimen mesh id` and the daemon's `[mesh]` start-up. Isolated XDG directories.
use std::fs;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_poimen");

fn sandbox(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("poimen-mesh-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    dir
}

fn cmd(root: &Path) -> Command {
    let mut c = Command::new(BIN);
    c.env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("HOME", root)
        .env_remove("POIMEN_RUNTIME_DIR");
    c
}

fn enable_mesh(root: &Path) {
    let dir = root.join("config").join("poimen");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let file = dir.join("config.toml");
    fs::write(&file, "schema_version = 1\n[mesh]\nenabled = true\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
}

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start the daemon and collect its stderr until `needle` shows up.
fn daemon_says(root: &Path, needle: &str) -> bool {
    let runtime = root.join("run");
    let mut child = cmd(root)
        .args(["--runtime-dir", &runtime.display().to_string(), "daemon"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = child.stderr.take().unwrap();
    let guard = Daemon(child);
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut seen = String::new();
        let mut buf = [0u8; 512];
        while let Ok(n) = err.read(&mut buf) {
            if n == 0 {
                break;
            }
            seen.push_str(&String::from_utf8_lossy(&buf[..n]));
            let _ = tx.send(seen.clone());
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut all = String::new();
    while Instant::now() < deadline {
        if let Ok(s) = rx.recv_timeout(Duration::from_millis(100)) {
            all = s;
            if all.contains(needle) {
                drop(guard);
                return true;
            }
        }
    }
    drop(guard);
    eprintln!("daemon stderr: {all}");
    false
}

#[cfg(feature = "iroh")]
mod with_network {
    use super::*;

    #[test]
    fn mesh_id_is_stable_and_the_key_is_private() {
        let root = sandbox("id");
        let first = cmd(&root).args(["mesh", "id"]).output().unwrap();
        assert!(first.status.success(), "{first:?}");
        let id = String::from_utf8(first.stdout).unwrap().trim().to_string();
        assert_eq!(id.len(), 64);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        let again = cmd(&root).args(["mesh", "id"]).output().unwrap();
        assert_eq!(String::from_utf8(again.stdout).unwrap().trim(), id);
        let key = root.join("state/poimen/mesh.key");
        assert_eq!(
            fs::metadata(&key).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(key.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_daemon_starts_the_link_only_when_the_user_enables_it() {
        let off = sandbox("off");
        assert!(!daemon_says(&off, "network link on"));
        assert!(
            !off.join("state/poimen/mesh.key").exists(),
            "a key was created with the link off"
        );
        let on = sandbox("on");
        enable_mesh(&on);
        assert!(daemon_says(&on, "network link on, peer id "));
        assert!(on.join("state/poimen/mesh.key").exists());
        let _ = fs::remove_dir_all(&off);
        let _ = fs::remove_dir_all(&on);
    }
}

#[cfg(not(feature = "iroh"))]
mod without_network {
    use super::*;

    #[test]
    fn a_build_without_the_network_says_so_and_still_runs() {
        let root = sandbox("none");
        let out = cmd(&root).args(["mesh", "id"]).output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("no network support"));
        enable_mesh(&root);
        assert!(daemon_says(&root, "no network support"));
        let _ = fs::remove_dir_all(&root);
    }
}
