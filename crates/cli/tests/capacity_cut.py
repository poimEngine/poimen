"""Run with paths to a candidate and optionally an older peer (each beside poimen-net).
With one binary, stop the isolated origin after its durable commit, before its ack.
With two, verify an old peer with a live grant is excluded from placement.
"""

import json
import os
import shlex
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
import uuid
from contextlib import ExitStack
from pathlib import Path


def poll(fn, timeout=30):
    start = time.monotonic()
    while time.monotonic() - start < timeout:
        if fn():
            return
        time.sleep(0.1)
    raise Exception("condition timed out")


class Host:
    def __init__(self, path, stack):
        self.dir = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="cut-")))
        self.env = dict(
            PATH=str(self.dir) + ":" + os.environ["PATH"],
            HOME=str(self.dir),
            XDG_CONFIG_HOME=str(self.dir / "cfg"),
            XDG_STATE_HOME=str(self.dir / "state"),
        )
        self.prefix = [path, "--runtime-dir", str(self.dir / "run")]
        self.cfg = self.dir / "cfg/poimen/config.toml"
        self.cfg.parent.mkdir(mode=0o700, parents=True)
        self.stack = stack
        self.config("")
        self.id = self.run("id")

    def config(self, peer):
        self.cfg.write_text(f"""schema_version=1
[mesh]
enabled=true
bind="127.0.0.1"
[roles.tester]
vendor="claude"
[autonomy.workers]
enabled=true
allowed_hosts={json.dumps([peer] if peer else [])}
allowed_providers=["claude"]
max_transfer_bytes=1024
[autonomy.workers.pressure]
high_percent=80
recovery_percent=70
""")
        self.cfg.chmod(0o600)
        script = self.dir / "claude"
        script.write_text(
            f"#!/bin/sh\necho start >> {shlex.quote(str(self.dir / 'starts'))}\nsleep 6\necho done\n"
        )
        script.chmod(0o700)

    def run(self, *args):
        result = subprocess.run(
            self.prefix + ["mesh", *args], env=self.env, capture_output=True, text=True
        )
        if result.returncode:
            raise RuntimeError(f"mesh {args[0]} failed")
        return result.stdout.strip()

    def start(self):
        self.p = subprocess.Popen(
            self.prefix + ["daemon"],
            env=self.env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        self.stack.callback(self.p.wait)
        self.stack.callback(self.p.kill)
        poll(lambda: (self.dir / "run/daemon.sock").exists())
        time.sleep(0.5)
        self.db = sqlite3.connect(
            "file:"
            + str(next(self.dir.glob("state/poimen/instances/*/state.db")))
            + "?mode=ro",
            uri=True,
        )
        self.stack.callback(self.db.close)

    def sql(self, sql):
        return self.db.execute(sql).fetchone()


with ExitStack() as stack:
    a = Host(sys.argv[1], stack)
    b = Host(sys.argv[-1], stack)
    a.config(b.id)
    if len(sys.argv) > 2:
        b.cfg.write_text(b.cfg.read_text().split("[autonomy.workers]")[0])
    a.start()
    b.start()
    b.run("create", "cut")
    a.run("join", b.run("invite", a.id))
    b.run("quota", a.id, "512", "1")
    poll(
        lambda: any(
            json.loads(line)["state"] == "online"
            for line in a.run("fleet", "--json").splitlines()
        )
    )
    rid = str(uuid.uuid4())
    args = [
        "w1",
        "--name",
        "worker",
        "--policy",
        "workers",
        "--provider",
        "claude",
        "--role",
        "tester",
        "--memory-mib",
        "256",
        "--task",
        "test",
        "--json",
    ]
    if len(sys.argv) > 2:
        task = json.loads(a.run("capacity", "preview", *args))
        assert task["decision"]["selected"] is None
        assert (
            task["decision"]["candidates"][1]["exclusion"] == "unsupported_or_unknown"
        ), task["decision"]["candidates"][1]["exclusion"]
        print("PASS older peer excluded even with live grant")
    else:
        a.run("capacity", "submit", *args, "--request-id", rid)
        start = time.monotonic()
        while time.monotonic() - start < 25:
            if a.sql("SELECT uid FROM assignment_claims WHERE phase='committed'"):
                a.p.send_signal(signal.SIGSTOP)
                break
            time.sleep(0.001)
        try:
            state = json.loads(a.sql("SELECT body FROM capacity_tasks")[0])["task"][
                "state"
            ]
            assert state == "reconciling", state
            poll(lambda: (b.dir / "starts").exists(), 4)
            assert (
                b.sql(
                    "SELECT count(*) FROM remote_reservations WHERE phase='consumed'"
                )[0]
                == 1
            )
        finally:
            a.p.kill()
            a.p.wait()
        a.start()
        a.run("capacity", "submit", *args, "--request-id", rid)

        def finished():
            last = json.loads(a.run("capacity", "show", "w1", rid, "--json"))
            return last["state"] == "finished"

        poll(finished, 65)
        assert len((b.dir / "starts").read_text().splitlines()) == 1
        assert (
            b.sql("SELECT count(*) FROM remote_reservations WHERE phase!='released'")[0]
            == 0
        )
        assert a.sql("SELECT count(*) FROM assignment_claims")[0] == 1
        print(
            "PASS cut after permit before acknowledgement, origin restart, replay, one assignment, one holder start, verified result and zero live reservations"
        )
