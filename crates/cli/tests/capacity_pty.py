"""Isolated 80x24 operator fixture. Run with the path of the candidate binary."""

import fcntl
import json
import os
import pty
import select
import struct
import subprocess
import sys
import tempfile
import termios
import time
import uuid
from pathlib import Path

with tempfile.TemporaryDirectory(prefix="cp-") as td:
    root = Path(td)
    env = dict(
        HOME=td,
        XDG_CONFIG_HOME=str(root / "config"),
        XDG_STATE_HOME=str(root / "state"),
        PATH=os.environ["PATH"],
        POIMEN_MEMORY_BUDGET_MIB="48",
        TERM="xterm-256color",
    )
    cfg = root / "config" / "poimen" / "config.toml"
    cfg.parent.mkdir(parents=True, mode=0o700)
    cfg.write_text("""schema_version=1
[autonomy.workers]
enabled=true
allowed_hosts=["local"]
allowed_providers=["simulator"]
max_transfer_bytes=1024
[autonomy.workers.pressure]
high_percent=80
recovery_percent=70
""")
    cfg.chmod(0o600)
    prefix = [sys.argv[1], "--runtime-dir", str(root / "run")]

    def run(*args):
        return subprocess.check_output(
            prefix + ["mesh", *args], env=env, stderr=subprocess.PIPE
        )

    daemon = subprocess.Popen(
        prefix + ["daemon"],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    watch = None
    try:
        for _ in range(150):
            if (root / "run/daemon.sock").exists():
                break
            time.sleep(0.1)
        assert (
            json.loads(run("propose", "--memory-mib", "128", "--json"))["estimate"]
            is True
        )
        rid = str(uuid.uuid4())
        args = [
            "w1",
            "--provider",
            "simulator",
            "--name",
            "check",
            "--role",
            "tester",
            "--task",
            "test",
            "--policy",
            "workers",
            "--memory-mib",
            "2048",
        ]
        data = json.loads(run("capacity", "preview", *args, "--json"))
        assert (
            data["decision"]["candidates"][0]["exclusion"] == "insufficient_margin"
        ), data
        run("capacity", "submit", *args, "--request-id", rid, "--json")
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
        watch = subprocess.Popen(
            prefix + ["mesh", "capacity", "watch", "w1", rid],
            env=env,
            stdin=slave,
            stdout=slave,
            stderr=slave,
        )

        def expect(word):
            buf = b""
            start = time.monotonic()
            while word not in buf:
                assert time.monotonic() - start < 12, word
                if select.select([master], [], [], 0.1)[0]:
                    buf += os.read(master, 16384)
            return buf

        expect(b"insufficient_margin")
        os.write(master, b"c")
        expect(b"Cancel")
        os.write(master, b"y")
        time.sleep(1)
        assert (
            json.loads(run("capacity", "show", "w1", rid, "--json"))["state"]
            == "cancelled"
        )
        os.write(master, b"q")
        assert watch.wait(timeout=4) == 0
        print(
            "PASS 80x24 preview, estimate, live waiting reason and confirmed owner cancellation"
        )
    finally:
        if watch and watch.poll() is None:
            watch.kill()
            watch.wait()
        daemon.kill()
        daemon.wait()
