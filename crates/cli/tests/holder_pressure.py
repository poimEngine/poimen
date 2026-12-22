"""Black-box backpressure checks against a real, isolated holder and PTY."""
import base64
import json
import os
from pathlib import Path
import signal
import socket
import struct
import subprocess as sp
import sys
import tempfile
import time
import unittest

BINARY = sys.argv.pop()


def encoded(data):
    return base64.b64encode(data).decode()


class Client:
    def __init__(self, path):
        self.socket = socket.socket(socket.AF_UNIX)
        self.socket.settimeout(3)
        self.socket.connect(str(path / "holder.sock"))
        self.seq = 0
        self.call("hello", session="s1", versions=[1],
                  credential=list((path / "holder.auth").read_bytes()))

    def send(self, kind, **args):
        self.seq += 1
        data = json.dumps(dict(id=self.seq, type=kind, **args)).encode()
        self.socket.sendall(struct.pack(">I", len(data)) + data)

    def recv(self):
        def read(n):
            buf = bytearray()
            while len(buf) < n:
                part = self.socket.recv(n - len(buf))
                if not part:
                    raise EOFError
                buf.extend(part)
            return bytes(buf)
        return json.loads(read(struct.unpack(">I", read(4))[0]))

    def call(self, kind, **args):
        self.send(kind, **args)
        result = self.recv()
        assert result["id"] == self.seq, result["id"]
        return result


@unittest.skipUnless(sys.platform == "linux", "uses Linux procfs counters")
class Pressure(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir="/tmp", prefix="pressure-")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.path = self.root / "s1"
        self.process = sp.Popen([BINARY, "holder", "--session", "s1", "--dir", self.path,
                                 "--", "/bin/sh", "-c", "stty raw -echo; printf READY; exec cat"],
                                env=dict(HOME=tmp.name, XDG_STATE_HOME=tmp.name + "/state",
                                         PATH=os.defpath), cwd=tmp.name, stdin=sp.DEVNULL)
        self.addCleanup(self.cleanup)
        self.proc = Path("/proc") / str(self.process.pid)
        self.until(lambda: (self.path / "meta.json").exists())
        self.control = self.client()
        self.until(lambda: b"READY" in self.snapshot())
        self.child = self.status()["child_pid"]

    def cleanup(self):
        if self.process.poll() is None:
            try:
                control = Client(self.path)
                try:
                    control.call("terminate")
                finally:
                    control.socket.close()
                self.process.wait(timeout=4)
            finally:
                if self.process.poll() is None:
                    self.process.kill()
                    self.process.wait()

    def until(self, probe, timeout=5):
        end = time.monotonic() + timeout
        while not probe():
            self.assertLess(time.monotonic(), end, "holder did not converge")
            time.sleep(.01)

    def client(self):
        c = Client(self.path)
        self.addCleanup(c.socket.close)
        return c

    def snapshot(self):
        return base64.b64decode(self.control.call("snapshot")["data"])

    def status(self):
        return self.control.call("status")["status"]

    def counts(self):
        return tuple(len(list((self.proc / item).iterdir())) for item in ("task", "fd"))

    def test_revision_before_subscribing_resize_and_exit(self):
        watcher = self.client()
        initial = watcher.call("wait_revision", after=None, timeout_ms=0)
        self.assertFalse(initial["exited"])
        self.assertEqual(self.control.call("resize", rows=31, cols=80)["type"], "done")
        # A change in the gap between reading and subscribing must return immediately.
        changed = watcher.call("wait_revision", after=initial["revision"], timeout_ms=10000)
        self.assertGreater(changed["revision"], initial["revision"])
        watcher.send("wait_revision", after=changed["revision"], timeout_ms=10000)
        self.control.call("write", input_seq=1, data=encoded(b"x"))
        echoed = watcher.recv()
        self.assertGreater(echoed["revision"], changed["revision"])
        watcher.send("wait_revision", after=echoed["revision"], timeout_ms=10000)
        self.control.call("terminate")
        self.assertTrue(watcher.recv()["exited"])
        self.process.wait(timeout=4)

    def test_disconnected_waiters_release_their_connections(self):
        baseline = self.counts()
        watcher = self.client()
        initial = watcher.call("wait_revision", after=None, timeout_ms=0)
        reply = watcher.call("wait_revision", after=initial["revision"], timeout_ms=30001)
        self.assertEqual(reply["code"], "invalid_request")
        watcher.send("wait_revision", after=initial["revision"], timeout_ms=30000)
        watcher.socket.close()
        self.until(lambda: self.counts() == baseline, timeout=2)

    def test_geometry_and_oversized_screen_keep_the_control_socket_usable(self):
        before = self.status()
        for rows, cols in [(0, 80), (24, 0), (257, 1), (1, 513), (129, 256), (65535, 65535)]:
            reply = self.control.call("resize", rows=rows, cols=cols)
            self.assertEqual(reply["code"], "invalid_request")
            status = self.status()
            self.assertEqual((status["rows"], status["cols"]), (before["rows"], before["cols"]))
        self.assertEqual(self.control.call("resize", rows=128, cols=256)["type"], "done")
        # A single-width, three-byte character exceeds the frame even with
        # all style runs removed. The control socket must remain reusable.
        payload = ("─" * 8192).encode()
        offset = self.status()["output_offset"]
        for seq in range(1, 4):
            self.assertEqual(self.control.call("write", input_seq=seq, data=encoded(payload))["type"], "done")
        self.until(lambda: self.status()["output_offset"] >= offset + 3 * len(payload))
        self.assertEqual(self.control.call("screen")["code"], "frame_too_large")
        self.assertEqual(self.control.call("resize", rows=24, cols=80)["type"], "done")
        self.assertEqual(self.control.call("screen")["type"], "screen")

    def test_invalid_initial_size_fails_before_creating_a_pty(self):
        path = self.root / "s2"
        result = sp.run([BINARY, "holder", "--session", "s2", "--dir", path,
                         "--rows", "65535", "--cols", "65535", "--", "/bin/true"],
                        cwd=self.root, capture_output=True, timeout=3)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"geometry", result.stderr)
        self.assertFalse((path / "holder.sock").exists())

    def test_idle_resubscribe_and_disconnect_retire_workers(self):
        idle = self.counts()
        sub = self.client()
        for _ in range(24):
            self.assertEqual(sub.call("subscribe", **{"from": None})["type"], "snapshot")
        busy = self.counts()
        self.assertLessEqual(busy[0], idle[0] + 2, (idle, busy))
        sub.socket.close()
        self.until(lambda: self.counts() == idle, 2)

    def test_stalled_subscriber_cannot_block_drain_or_resync(self):
        idle = self.counts()
        slow = self.client()
        slow.socket.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
        start = slow.call("subscribe", **{"from": None})["offset"]
        # Never read from this connection again. Send carriage returns to
        # exercise the stream without growing scrollback or the visible grid.
        payload = encoded(b"\r" * 32768)
        for seq in range(1, 65):
            result = self.control.call("write", input_seq=seq, data=payload)
            self.assertEqual(result["type"], "done")
            if seq % 8 == 0:
                target = start + seq * 32768
                self.until(lambda: self.status()["output_offset"] >= target)
        self.until(lambda: self.counts() == idle, 3)
        fresh = self.client()
        replay = fresh.call("subscribe", **{"from": start})
        self.assertEqual(replay["type"], "snapshot")
        self.assertGreater(replay["offset"], start)
        offset = replay["offset"] + len(base64.b64decode(replay["data"]))
        while offset < target:
            more = fresh.recv()
            self.assertEqual(more["offset"], offset)
            offset += len(base64.b64decode(more["data"]))
        self.assertEqual(offset, target)
        self.control.call("write", input_seq=65, data=encoded(b"STREAM_OK"))
        live = bytearray()
        while len(live) < 9:
            part = fresh.recv()
            self.assertEqual(part["offset"], target + len(live))
            live.extend(base64.b64decode(part["data"]))
        self.assertEqual(live, b"STREAM_OK")

    def test_stopped_pty_keeps_reply_and_revoke_live(self):
        writer = self.client()
        self.control.call("grant_access", grant_id="g1", role="writer")
        os.kill(self.child, signal.SIGSTOP)
        self.until(lambda: "\nState:\tT" in Path(f"/proc/{self.child}/status").read_text())
        try:
            writer.send("write", input_seq=1, data=encoded(b"x" * 32768), grant_id="g1")
            writer.send("write", input_seq=2, data=encoded(b"NEVER_DELIVER"), grant_id="g1")
            time.sleep(.10)
            writer.socket.settimeout(.75)
            self.assertEqual(writer.recv()["type"], "done")
            self.assertEqual(writer.recv()["type"], "done")
            self.control.socket.settimeout(.75)
            self.assertEqual(self.control.call("terminal_reply", data=encoded(b"VT_REPLY"))["type"], "done")
            self.assertEqual(self.control.call("revoke_access", grant_id="g1")["type"], "done")
        finally:
            os.kill(self.child, signal.SIGCONT)
        self.until(lambda: b"VT_REPLY" in self.snapshot())
        self.assertEqual(self.control.call("write", input_seq=3, data=encoded(b"AFTER"))["type"], "done")
        self.until(lambda: b"AFTER" in self.snapshot())
        self.assertNotIn(b"NEVER_DELIVER", self.snapshot())
        self.assertEqual(self.control.call("write", input_seq=4, grant_id="g1",
                                           data=encoded(b"NO"))["code"], "permission_denied")

    def test_full_user_lane_preserves_reply_budget_and_sequence(self):
        os.kill(self.child, signal.SIGSTOP)
        self.until(lambda: "\nState:\tT" in Path(f"/proc/{self.child}/status").read_text())
        try:
            self.control.socket.settimeout(.75)
            for seq in range(1, 41):
                result = self.control.call("write", input_seq=seq, data=encoded(b"x" * 32768))
                if result["type"] == "error":
                    self.assertEqual(result["code"], "resource_capacity")
                    break
            else:
                self.fail("user lane did not enforce 1 MiB")
            self.assertEqual(self.status()["last_input_seq"], seq - 1)
            for _ in range(2):
                result = self.control.call("terminal_reply", data=encoded(b"r" * 32768))
                self.assertEqual(result["type"], "done")
            self.assertEqual(self.control.call("terminal_reply", data=encoded(b"!"))["code"],
                             "resource_capacity")
        finally:
            os.kill(self.child, signal.SIGCONT)


if __name__ == "__main__":
    unittest.main()
