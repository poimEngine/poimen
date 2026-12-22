#[cfg(target_os = "linux")]
#[test]
fn legacy_and_slow_peers() {
    let status = std::process::Command::new("python3")
        .args([
            "-B",
            "../../tests/contracts/output_revisions.py",
            env!("CARGO_BIN_EXE_poimen"),
        ])
        .status()
        .unwrap();
    assert!(status.success());
}

#[cfg(target_os = "linux")]
mod live {
    use poimen_sdk::{OutputMatch, OutputReader, SessionId};
    use std::fs;
    use std::io::Write;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::process::{Child, Command, Output, Stdio};
    use std::time::{Duration, Instant};

    const BIN: &str = env!("CARGO_BIN_EXE_poimen");
    const PANE: [&str; 3] = ["pane", "wait-output", "w1:p1"];
    const ECHO: &str = r#"
import socket, sys, time
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
print("already visible", flush=True)
for line in s.makefile():
    if line == "split\n":
        print("part", end="", flush=True)
        time.sleep(.075)
        print("42", flush=True)
    else:
        print(line, end="", flush=True)
"#;

    struct Instance {
        root: PathBuf,
        daemon: Child,
    }

    impl Drop for Instance {
        fn drop(&mut self) {
            let _ = self.run(&["stop", "s1"]);
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    impl Instance {
        fn command(root: &std::path::Path) -> Command {
            let mut command = Command::new(BIN);
            command
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", root)
                .env("XDG_STATE_HOME", root.join("state"))
                .current_dir(root)
                .arg("--runtime-dir")
                .arg(root.join("run"));
            command
        }

        fn run(&self, args: &[&str]) -> Output {
            Self::command(&self.root).args(args).output().unwrap()
        }

        fn start() -> (Self, UnixStream) {
            let root = std::env::temp_dir().join(format!("rev-{}", std::process::id()));
            fs::create_dir(&root).unwrap();
            let sock = root.join("echo");
            let listener = UnixListener::bind(&sock).unwrap();
            listener.set_nonblocking(true).unwrap();
            let daemon = Self::command(&root)
                .arg("daemon")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let instance = Self { root, daemon };
            let deadline = Instant::now() + Duration::from_secs(8);
            while UnixStream::connect(instance.root.join("run/daemon.sock")).is_err() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            let out = instance.run(&[
                "start",
                "--",
                "/usr/bin/python3",
                "-u",
                "-c",
                ECHO,
                sock.to_str().unwrap(),
            ]);
            assert!(out.status.success(), "{out:?}");
            loop {
                if let Ok((driver, _)) = listener.accept() {
                    return (instance, driver);
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    fn matched(out: Output, expected: &str) -> bool {
        out.status.success()
            && serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["match"]
                == expected
    }

    #[test]
    fn visible_split_and_echo_latency() {
        let (instance, mut driver) = Instance::start();
        let wait = |needle: &str, ms: &str| {
            instance.run(&[&PANE[..], &["--match", needle, "--timeout-ms", ms]].concat())
        };
        assert!(matched(wait("already visible", "2000"), "already visible"));
        assert!(matched(wait("already visible", "0"), "already visible"));
        let missing = wait("absent", "0");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&missing.stderr).unwrap()["error"]["code"],
            "timeout"
        );
        let split = Instance::command(&instance.root)
            .args(PANE)
            .args(["--regex", "part[0-9]+", "--timeout-ms", "2000"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(60));
        writeln!(driver, "split").unwrap();
        assert!(matched(split.wait_with_output().unwrap(), "part42"));

        let deadline = || Instant::now() + Duration::from_secs(2);
        let mut reader = OutputReader::connect_until(
            &instance.root.join("run/sessions/s1/holder.sock"),
            SessionId::new(1),
            deadline(),
        )
        .unwrap();
        // Measure from triggering the echo to the observed result. Include the
        // CLI process launch. Reuse one authenticated holder stream in the SDK.
        let mut samples = [Vec::new(), Vec::new()];
        let mut missed = [0usize; 2];
        for i in 0..35 {
            for mode in 0..2 {
                let key = format!("echo-{i:02}-{mode}-ok");
                let started = Instant::now();
                writeln!(driver, "{key}").unwrap();
                let ok = if mode == 0 {
                    matched(wait(&key, "2000"), &key)
                } else {
                    matches!(
                        reader.wait_until(deadline(), false, |text| text
                            .contains(&key)
                            .then_some(())),
                        Ok(OutputMatch::Matched { .. })
                    )
                };
                if !ok {
                    missed[mode] += 1;
                } else if i >= 5 {
                    samples[mode].push(started.elapsed().as_micros());
                }
            }
        }
        for (i, s) in samples.iter_mut().enumerate() {
            s.sort_unstable();
            let p95 = s
                .get((s.len() * 95).div_ceil(100).saturating_sub(1))
                .copied();
            eprintln!(
                "{} n={} p95_us={p95:?} missed={} samples_us={s:?}",
                ["fresh_cli", "persistent_sdk"][i],
                s.len(),
                missed[i]
            );
        }
        assert_eq!(missed, [0, 0]);
    }
}
