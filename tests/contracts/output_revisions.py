"""Old v1 holder and deliberately slow peers, isolated from the user's daemon."""
import base64
import json
import os
from pathlib import Path
import socket
import struct
import subprocess as sp
import sys
import tempfile
import time
import unittest

BIN = sys.argv.pop()
SCREEN = json.loads((Path(__file__).parents[1] / "fixtures/protocol/holder-res-screen.json").read_text())


def encode(**body):
    data = json.dumps(body).encode()
    return struct.pack(">I", len(data)) + data


class Deadline(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir=os.path.realpath("/tmp"))
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.daemon = self.listener("daemon.sock")
        self.holder = self.listener("sessions/s1/holder.sock")

    def listener(self, name):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.with_suffix(".auth").write_bytes(bytes(range(32)))
        path.with_suffix(".auth").chmod(0o600)
        server = socket.socket(socket.AF_UNIX)
        self.addCleanup(server.close)
        server.settimeout(3)
        server.bind(str(path))
        server.listen(0)
        return server

    def start(self, timeout=250):
        self.start_time = time.monotonic()
        self.process = sp.Popen([BIN, "--runtime-dir", self.root, "pane", "wait-output",
                                 "w1:p1", "--match", "found", "--timeout-ms", str(timeout)],
                                env=dict(HOME=str(self.root), PATH=os.defpath),
                                stderr=sp.PIPE, stdout=sp.PIPE)
        self.addCleanup(self.finish)

    def finish(self):
        if self.process.poll() is None:
            self.process.kill()
            self.process.communicate()

    def request(self, stream, kind):
        size = struct.unpack(">I", stream.recv(4, socket.MSG_WAITALL))[0]
        msg = json.loads(stream.recv(size, socket.MSG_WAITALL))
        self.assertEqual(msg["type"], kind)
        if kind == "hello":
            self.assertEqual(msg["credential"], list(range(32)))
        return msg["id"]

    def accept(self, listener):
        conn, _ = listener.accept()
        self.addCleanup(conn.close)
        conn.setsockopt(socket.SOL_SOCKET, socket.SO_RCVTIMEO, struct.pack("ll", 2, 0))
        self.assertEqual(self.request(conn, "hello"), 1)
        return conn

    def lookup(self, delay=0):
        conn = self.accept(self.daemon)
        time.sleep(delay)
        conn.sendall(encode(id=1, type="hello_ok", version=1, capabilities=["resolve_pane"]))
        seq = self.request(conn, "resolve_pane")
        conn.sendall(encode(id=seq, type="info", info=dict(
            id="s1", state=dict(kind="running"), attached_clients=0, owner=os.getuid(),
            topology=dict(machine="local", workspace="w1", tab="w1:t1", pane="w1:p1"))))
        return self.accept(self.holder)

    def expect_timeout(self):
        _, error = self.process.communicate(timeout=1)
        self.assertEqual(json.loads(error)["error"]["code"], "timeout")
        self.assertLess(time.monotonic() - self.start_time, .75)

    def test_saturated_connect(self):
        with socket.socket(socket.AF_UNIX) as queued:
            queued.connect(str(self.root / "daemon.sock"))
            self.start()
            self.expect_timeout()

    def test_stalled_daemon_hello(self):
        self.start()
        self.accept(self.daemon)
        self.expect_timeout()

    def test_daemon_and_holder_share_one_deadline(self):
        self.start(500)
        self.lookup(delay=.30)
        self.expect_timeout()

    def test_trickling_holder_frame(self):
        self.start()
        conn = self.lookup()
        for byte in encode(id=1, type="hello_ok", version=1, child_pid=123):
            if self.process.poll() is not None:
                break
            try:
                conn.sendall(bytes([byte]))
            except BrokenPipeError:
                break
            time.sleep(.025)
        self.expect_timeout()

    def test_old_holder_polls_only_under_the_original_budget(self):
        self.start(2000)
        conn = self.lookup()
        conn.sendall(encode(id=1, type="hello_ok", version=1, child_pid=123))
        for value in (b"no", b"found"):
            seq = self.request(conn, "snapshot")
            conn.sendall(encode(id=seq, type="snapshot", offset=0,
                                data=base64.b64encode(value).decode()))
            seq = self.request(conn, "screen")
            conn.sendall(encode(**dict(SCREEN, id=seq)))
        result, error = self.process.communicate(timeout=2)
        self.assertEqual(self.process.returncode, 0, error)
        self.assertEqual(json.loads(result)["match"], "found")


if __name__ == "__main__":
    unittest.main()
