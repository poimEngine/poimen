"""Exercise the installed executable, real holders, durable bus leases and daemon restart."""

import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import uuid


def verify(binary, directory):
    root = Path(directory)
    runtime = root / "run"
    config = root / "config"
    project = root / "project"
    patterns = project / ".poimen" / "patterns"
    for path in (runtime, config / "poimen", patterns):
        path.mkdir(parents=True, mode=0o700)
    settings = config / "poimen" / "config.toml"
    settings.write_text("schema_version = 1\n[flow]\ndemand_driven = true\n")
    settings.chmod(0o600)
    (patterns / "leased.toml").write_text('''version = 2
kind = "orchestrator-worker"
coordinator = "lead"
[[topics]]
name = "work"
[[topics]]
name = "results"
[[nodes]]
id = "lead"
role = "brain"
start = true
publishes = ["work"]
consumes = ["results"]
[[nodes]]
id = "worker"
role = "coder"
replicas = 2
publishes = ["results"]
consumes = ["work"]
''')
    env = dict(os.environ, HOME=directory, XDG_CONFIG_HOME=str(config), POIMEN_RUNTIME_DIR=str(runtime))
    args = [str(binary), "--runtime-dir", str(runtime)]

    def call(*command):
        p = subprocess.run(args + list(command), env=env, capture_output=True, timeout=12)
        if p.returncode:
            raise RuntimeError((command, p.stdout.decode(), p.stderr.decode()))
        return json.loads(p.stdout)

    def wait(get, accept):
        end = time.monotonic() + 18
        last = None
        while time.monotonic() < end:
            try:
                last = get()
            except RuntimeError as error:
                last = str(error)
            else:
                if accept(last):
                    return last
            time.sleep(0.1)
        raise AssertionError(last)

    def boot():
        process = subprocess.Popen(args + ["daemon"], env=env)
        wait(lambda: call("list"), lambda _: process.poll() is None)
        return process

    daemon = boot()
    ws = None
    run = None
    try:
        ws = call("workspace", "new")["workspace"]
        initial = call("pattern", "run", "leased", "offline fixture", "--workspace", ws,
                       "--cwd", str(project), "--no-worktree", "--command", "/bin/sh", "--confirm")
        run = initial["run_uid"]
        scope = ["--workspace", ws]
        status = lambda: call("pattern", "status", run, *scope)
        lead = wait(status, lambda s: sum(t["state"] == "started" for t in s["tickets"]) == 1)
        assert lead["schedule"] == "on_demand" and len(lead["agents"]) == 1, lead
        assert sum(t["state"] == "dormant" for t in lead["tickets"]) == 2, lead
        stable = {t["attempt_uid"] for t in lead["tickets"]}
        call("pattern", "pause", run, *scope)
        message = str(uuid.uuid4())
        for _ in range(2):
            call("topic", "publish", "work", *scope, "--run", run, "--message-uid", message, "build")
        assert len(status()["agents"]) == 1
        daemon.send_signal(signal.SIGTERM)
        daemon.wait(timeout=10)
        daemon = boot()
        assert status()["state"] == "paused"
        call("pattern", "resume", run, *scope)
        active = wait(status, lambda s: sum(t["state"] == "started" for t in s["tickets"]) == 2)
        assert len(active["agents"]) == 2 and {t["attempt_uid"] for t in active["tickets"]} == stable, active
        stopped = call("pattern", "stop", run, *scope)
        assert stopped["state"] == "stopped" and len(stopped["agents"]) == 2, stopped
        assert sum(t["state"] == "cancelled" for t in stopped["tickets"]) == 1, stopped
        print(json.dumps({"registered_tickets": len(stable), "initial_holders": 1,
                          "holders_after_duplicate_delivery": len(active["agents"]),
                          "recovered": True, "final_state": stopped["state"]}))
    finally:
        if run and daemon.poll() is None:
            call("pattern", "stop", run, "--workspace", ws)
        if daemon.poll() is None:
            daemon.terminate()
            daemon.wait(timeout=10)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="flow-") as directory:
        verify(Path(sys.argv[1]).resolve(), directory)
