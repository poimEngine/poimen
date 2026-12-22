"""Measure live SQLite pages and file size with a private daemon and 10,000 v1 messages."""
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import time


def request(stream, seq, operation, **fields):
    data = json.dumps(dict(id=seq, type=operation, **fields)).encode()
    stream.write(struct.pack(">I", len(data)) + data)
    stream.flush()
    size, = struct.unpack(">I", stream.read(4))
    reply = json.loads(stream.read(size))
    if reply["id"] != seq or reply["type"] == "error":
        raise RuntimeError(reply.get("code", "unexpected response"))
    return reply


def measure(binary, root):
    runtime = root / "run/poimen"
    env = dict(HOME=str(root), PATH=os.defpath, XDG_RUNTIME_DIR=str(runtime.parent),
               XDG_CONFIG_HOME=str(root / "config"), XDG_STATE_HOME=str(root / "data"))
    db = root / "data/poimen/state.db"
    sock = runtime / "daemon.sock"
    deadline = time.monotonic() + 8
    with subprocess.Popen([binary, "daemon"], env=env, cwd=root) as daemon:
        try:
            while not (sock.exists() and sock.with_suffix(".auth").exists()):
                if daemon.poll() is not None or time.monotonic() > deadline:
                    raise RuntimeError("daemon unavailable")
                time.sleep(.02)
            with socket.socket(socket.AF_UNIX) as peer:
                peer.settimeout(10)
                peer.connect(str(sock))
                with peer.makefile("rwb") as stream:
                    hello = request(stream, 0, "hello", versions=[1],
                                    credential=list(sock.with_suffix(".auth").read_bytes()))
                    if hello["type"] != "hello_ok":
                        raise RuntimeError("bad handshake")
                    for n in range(1, 10_001):
                        reply = request(stream, n, "send_message", workspace="w1",
                                        kind="update", payload=f"message {n:05}", **{"from": "w1:p1"})
                        if reply["message"]["id"] != f"m{n}":
                            raise RuntimeError("unexpected message id")
                        if n in (1, 2000, 5000, 10000):
                            yield sample(db, n)
        finally:
            if daemon.poll() is None:
                daemon.terminate()
                try:
                    daemon.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    daemon.kill()


def sample(path, sent):
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        def scalar(sql):
            return db.execute(sql).fetchone()[0]
        live, first, last = db.execute(
            "SELECT count(*), min(id), max(id) FROM agent_messages").fetchone()
        if (live, first, last) != (min(sent, 2000), max(1, sent - 1999), sent):
            raise RuntimeError("retention mismatch")
        pages = scalar("PRAGMA page_count")
        free = scalar("PRAGMA freelist_count")
        wal = Path(str(path) + "-wal")
        return dict(sent=sent, live=live, first=first, last=last,
                    events=scalar("SELECT count(*) FROM event_log WHERE entity='agent_messages'"),
                    used_bytes=(pages-free)*scalar("PRAGMA page_size"),
                    db_bytes=path.stat().st_size, wal_bytes=wal.stat().st_size if wal.exists() else 0)


if __name__ == "__main__":
    executable = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="pj-", dir="/tmp") as work:
        print(json.dumps(dict(sha256=hashlib.sha256(executable.read_bytes()).hexdigest(),
                              samples=list(measure(executable, Path(work)))), indent=2))
