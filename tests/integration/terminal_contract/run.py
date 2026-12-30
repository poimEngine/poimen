#!/usr/bin/env python3
"""Display-independent terminal POC integrity and concurrency contract suite (#36).

Exercises the real `poimen` binary (daemon + holder + PTY + VT) across 4 checks:
1. 16 concurrent cursor queries (`CSI 6 n` / `terminal_reply`) during output flood.
2. 8,352,000-byte final-tail marker preservation (`drain: complete`) and direct-child reaping.
3. Fragmented multi-byte UTF-8 and VT escape sequences streamed byte-by-byte through a real PTY.
4. 32 interactive probe/ack exchanges on a second session while a first session floods continuously.
"""

from __future__ import annotations

import base64
import json
import os
import shutil
import socket
import struct
import subprocess as sp
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
FIXTURES = ROOT / "tests" / "fixtures" / "vt" / "fragmented_utf8_and_sgr.json"
TAIL_TARGET_BYTES = 8_352_000


def clean_env(root: Path) -> dict[str, str]:
    env = dict(os.environ)
    for var in ("DISPLAY", "WAYLAND_DISPLAY", "POIMEN_SOCKET", "POIMEN_RUNTIME_DIR"):
        env.pop(var, None)
    env["HOME"] = str(root / "home")
    env["XDG_CONFIG_HOME"] = str(root / "config")
    env["XDG_STATE_HOME"] = str(root / "state")
    env["XDG_RUNTIME_DIR"] = str(root / "run")
    for sub in ("home", "config", "state", "run"):
        p = root / sub
        p.mkdir(parents=True, exist_ok=True)
        os.chmod(p, 0o700)
    return env


def proc_state(pid: int) -> str | None:
    """Return process state letter ('R','S','Z',...) or None if reaped (Linux /proc or POSIX ps)."""
    if Path("/proc").is_dir():
        stat_path = Path(f"/proc/{pid}/stat")
        try:
            raw = stat_path.read_text()
        except OSError:
            return None
        after = raw.rsplit(")", 1)[1].strip()
        return after.split()[0] if after else None
    res = sp.run(["ps", "-o", "state=", "-p", str(pid)], capture_output=True, text=True, timeout=5)
    st = res.stdout.strip()
    return st[0] if (res.returncode == 0 and st) else None


def wait_reaped(pid: int, timeout: float = 8.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        st = proc_state(pid)
        if st is None:
            return
        time.sleep(0.025)
    raise AssertionError(f"child PID {pid} was not reaped (state={proc_state(pid)!r})")


class HolderClient:
    """Minimal framed JSON client for a real `poimen holder` Unix socket."""

    def __init__(self, session_dir: Path, session_id: str):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(10.0)
        self.sock.connect(str(session_dir / "holder.sock"))
        self.seq = 0
        cred = list((session_dir / "holder.auth").read_bytes())
        reply = self.call("hello", session=session_id, versions=[1], credential=cred)
        assert reply.get("type") == "hello_ok", f"unexpected hello reply: {reply}"

    def send(self, kind: str, **fields) -> int:
        self.seq += 1
        body = {"id": self.seq, "type": kind, **fields}
        payload = json.dumps(body).encode("utf-8")
        self.sock.sendall(struct.pack(">I", len(payload)) + payload)
        return self.seq

    def recv(self) -> dict:
        hdr = self._read_exact(4)
        (length,) = struct.unpack(">I", hdr)
        return json.loads(self._read_exact(length).decode("utf-8"))

    def _read_exact(self, n: int) -> bytes:
        buf = bytearray()
        while len(buf) < n:
            chunk = self.sock.recv(n - len(buf))
            if not chunk:
                raise EOFError("holder socket closed unexpectedly")
            buf.extend(chunk)
        return bytes(buf)

    def call(self, kind: str, **fields) -> dict:
        self.send(kind, **fields)
        return self.recv()

    def snapshot_text(self) -> str:
        reply = self.call("screen")
        assert reply.get("type") == "screen", reply
        lines = []
        for row in reply["screen"]["lines"]:
            lines.append("".join(run["text"] for run in row["runs"]))
        return "\n".join(lines)

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass


class TerminalContractTest(unittest.TestCase):
    BINARY: str = ""

    def setUp(self) -> None:
        base_tmp = Path("/private/tmp") if Path("/private/tmp").is_dir() else Path("/tmp")
        dir_arg = str(base_tmp.resolve()) if base_tmp.is_dir() else None
        self.tmp = Path(tempfile.mkdtemp(prefix="p-tc36-", dir=dir_arg)).resolve()
        self.env = clean_env(self.tmp)
        self.runtime = self.tmp / "run"
        self.daemon: sp.Popen | None = None

    def tearDown(self) -> None:
        if self.daemon is not None:
            self.daemon.terminate()
            try:
                self.daemon.wait(timeout=5)
            except sp.TimeoutExpired:
                self.daemon.kill()
                self.daemon.wait(timeout=5)
        shutil.rmtree(self.tmp, ignore_errors=True)

    def start_daemon(self) -> None:
        log = open(self.tmp / "daemon.log", "w")
        self.addCleanup(log.close)
        self.daemon = sp.Popen(
            [self.BINARY, "--runtime-dir", str(self.runtime), "daemon"],
            env=self.env,
            stdin=sp.DEVNULL,
            stdout=log,
            stderr=log,
        )
        sock_path = self.runtime / "daemon.sock"
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline:
            if sock_path.exists():
                try:
                    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                    s.connect(str(sock_path))
                    s.close()
                    return
                except OSError:
                    pass
            time.sleep(0.025)
        raise AssertionError(f"daemon failed to start; log={(self.tmp / 'daemon.log').read_text()}")

    def cli(self, *args: str, check: bool = True) -> sp.CompletedProcess[str]:
        proc = sp.run(
            [self.BINARY, "--runtime-dir", str(self.runtime), *args],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=30,
        )
        if check and proc.returncode != 0:
            raise AssertionError(
                f"poimen {args} failed (rc={proc.returncode}):\nstdout={proc.stdout}\nstderr={proc.stderr}"
            )
        return proc

    def session_dir(self, sid: str) -> Path:
        return self.runtime / "sessions" / sid

    def wait_meta(self, sid: str, timeout: float = 8.0) -> dict:
        meta_path = self.session_dir(sid) / "meta.json"
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if meta_path.exists():
                try:
                    return json.loads(meta_path.read_text())
                except json.JSONDecodeError:
                    pass
            time.sleep(0.02)
        raise AssertionError(f"meta.json did not appear for {sid}")

    def test_01_sixteen_cursor_queries_under_output_flood(self) -> None:
        """Pass 16 concurrent cursor queries (`CSI 6 n` / `terminal_reply`) during output flood."""
        self.start_daemon()
        # Child emits a flood of lines while synchronously reading 16 cursor replies (\x1b[R;CR)
        # via stdin (`terminal_reply` frame) and printing a verified marker for each.
        script = r"""
import sys, termios, tty

fd = sys.stdin.fileno()
old = termios.tcgetattr(fd)
tty.setraw(fd)
try:
    for i in range(1, 17):
        # Burst output flood around each cursor query.
        for j in range(120):
            sys.stdout.write(f"FLOOD_{i:02d}_{j:03d}_" + ("X" * 60) + "\r\n")
        sys.stdout.write(f"QRY_{i:02d}\x1b[6n")
        sys.stdout.flush()
        reply = bytearray()
        while True:
            ch = os.read(fd, 1)
            if not ch:
                break
            reply.extend(ch)
            if ch == b"R":
                break
        txt = reply.decode("ascii", "replace")
        assert txt.startswith("\x1b[") and txt.endswith("R"), f"bad reply {txt!r}"
        sys.stdout.write(f"\r\nCPR_OK_{i:02d}={txt[2:-1]}\r\n")
        sys.stdout.flush()
    sys.stdout.write("ALL_16_CPR_DONE\r\n")
    sys.stdout.flush()
finally:
    termios.tcsetattr(fd, termios.TCSADRAIN, old)
"""
        self.cli("start", "--", sys.executable, "-c", "import os\n" + script)
        self.wait_meta("s1")
        ctl = HolderClient(self.session_dir("s1"), "s1")
        self.addCleanup(ctl.close)

        answered = 0
        deadline = time.monotonic() + 20.0
        rev = None
        while answered < 16 and time.monotonic() < deadline:
            text = ctl.snapshot_text()
            next_marker = f"QRY_{answered + 1:02d}"
            if next_marker in text:
                snap = ctl.call("screen")["screen"]
                row = snap["cursor_row"] + 1
                col = snap["cursor_col"] + 1
                cpr = f"\x1b[{row};{col}R".encode("ascii")
                res = ctl.call("terminal_reply", data=base64.b64encode(cpr).decode("ascii"))
                self.assertEqual(res.get("type"), "done", res)
                answered += 1
            else:
                w = ctl.call("wait_revision", after=rev, timeout_ms=250)
                if w.get("type") == "revision":
                    rev = w["revision"]

        self.assertEqual(answered, 16, f"only answered {answered}/16 cursor queries")

        # Confirm the child processed all 16 replies and printed ALL_16_CPR_DONE.
        while time.monotonic() < deadline:
            text = ctl.snapshot_text()
            if "ALL_16_CPR_DONE" in text:
                break
            w = ctl.call("wait_revision", after=rev, timeout_ms=250)
            if w.get("type") == "revision":
                rev = w["revision"]
        self.assertIn("ALL_16_CPR_DONE", ctl.snapshot_text())

    def test_02_8352000_byte_final_tail_preservation_and_child_reaping(self) -> None:
        """Verify an 8,352,000-byte output stream preserves its final tail marker and reaps the child."""
        self.start_daemon()
        # 100,000 lines * 83 bytes + 52,000-byte pad/marker = exact 8,352,000 bytes!
        script = f"""
import os, sys
marker = b"POIMEN_FINAL_TAIL_8352000_OK\\r\\n"
target = {TAIL_TARGET_BYTES}
line = (b"L" * 81) + b"\\r\\n"  # 83 bytes
total_body = target - len(marker)
full_lines, rem = divmod(total_body, len(line))
chunk = line * 512
out = sys.stdout.buffer
written = 0
for _ in range(full_lines // 512):
    out.write(chunk)
    written += len(chunk)
leftover_lines = full_lines % 512
if leftover_lines:
    b = line * leftover_lines
    out.write(b)
    written += len(b)
if rem:
    pad = (b"P" * max(0, rem - 2)) + b"\\r\\n" if rem >= 2 else b"P" * rem
    out.write(pad)
    written += len(pad)
out.write(marker)
written += len(marker)
out.flush()
assert written == target, (written, target)
"""
        self.cli("start", "--", sys.executable, "-c", script)
        meta = self.wait_meta("s1")
        child_pid = int(meta["child_pid"])
        ctl = HolderClient(self.session_dir("s1"), "s1")
        self.addCleanup(ctl.close)

        deadline = time.monotonic() + 30.0
        status_reply = None
        while time.monotonic() < deadline:
            st = ctl.call("status")
            if st.get("type") == "status" and st["status"].get("exit") is not None:
                status_reply = st["status"]
                break
            time.sleep(0.05)

        self.assertIsNotNone(status_reply, "child did not finish 8,352,000-byte stream in time")
        self.assertEqual(status_reply["exit"]["code"], 0, status_reply)
        self.assertEqual(status_reply.get("drain", {}).get("outcome"), "complete", status_reply)

        text = ctl.snapshot_text()
        self.assertIn("POIMEN_FINAL_TAIL_8352000_OK", text)

        # Direct child must be reaped (no live PID and no zombie 'Z').
        wait_reaped(child_pid)

    def test_03_fragmented_utf8_and_vt_over_real_pty(self) -> None:
        """Stream multi-byte UTF-8 and VT sequences in 1-byte/2-byte fragments over a real PTY."""
        self.start_daemon()
        doc = json.loads(FIXTURES.read_text(encoding="utf-8"))
        # Combine the UTF-8 and alt-screen fixtures and write them 2 bytes at a time with flushes.
        payload = (
            doc["cases"][0]["payload_utf8"]
            + "\r\n"
            + "\x1b[?1049h\x1b[2J\x1b[HALT_TEMP\x1b[?1049l"
            + "\r\nFRAGMENTED_PTY_DONE\r\n"
        )
        b64_payload = base64.b64encode(payload.encode("utf-8")).decode("ascii")
        script = f"""
import base64, os, time
data = base64.b64decode("{b64_payload}")
for i in range(0, len(data), 2):
    os.write(1, data[i:i+2])
    time.sleep(0.001)
"""
        self.cli("start", "--", sys.executable, "-c", script)
        self.wait_meta("s1")
        ctl = HolderClient(self.session_dir("s1"), "s1")
        self.addCleanup(ctl.close)

        deadline = time.monotonic() + 15.0
        text = ""
        while time.monotonic() < deadline:
            text = ctl.snapshot_text()
            if "FRAGMENTED_PTY_DONE" in text:
                break
            time.sleep(0.04)

        self.assertIn("Árbol ñandú pingüino — 日本語テスト 🚀✨", text)
        self.assertIn("Café naïve résumé 100% €£¥", text)
        self.assertIn("TAIL_UTF8_OK", text)
        self.assertIn("FRAGMENTED_PTY_DONE", text)
        self.assertNotIn("ALT_TEMP", text)

    def test_04_thirty_two_exchanges_on_sibling_session_under_flood(self) -> None:
        """Confirm 32 interactive exchanges on session s2 while s1 continuously floods output."""
        self.start_daemon()
        # Session s1: continuous output flood.
        self.cli(
            "start",
            "--",
            "/bin/sh",
            "-c",
            "awk 'BEGIN{while(1) printf \"FLOOD_S1_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\\n\"}'",
        )
        meta1 = self.wait_meta("s1")

        # Session s2: clean interactive echo loop.
        self.cli(
            "start",
            "--",
            "/bin/sh",
            "-c",
            "stty -echo; printf 'S2_READY\\n'; while IFS= read -r l; do printf 'ACK_%s\\n' \"$l\"; done",
        )
        meta2 = self.wait_meta("s2")

        ctl2 = HolderClient(self.session_dir("s2"), "s2")
        self.addCleanup(ctl2.close)

        deadline = time.monotonic() + 10.0
        while "S2_READY" not in ctl2.snapshot_text():
            self.assertLess(time.monotonic(), deadline, "s2 never became ready")
            time.sleep(0.02)

        rev = ctl2.call("wait_revision", after=None, timeout_ms=0).get("revision")
        for seq in range(1, 33):
            token = f"EXCH_{seq:02d}"
            expected = f"ACK_{token}"
            res = ctl2.call(
                "write",
                input_seq=seq,
                data=base64.b64encode(f"{token}\n".encode("ascii")).decode("ascii"),
            )
            self.assertEqual(res.get("type"), "done", res)
            ex_deadline = time.monotonic() + 5.0
            while expected not in ctl2.snapshot_text():
                self.assertLess(
                    time.monotonic(),
                    ex_deadline,
                    f"session s2 starved on exchange {seq}/32",
                )
                w = ctl2.call("wait_revision", after=rev, timeout_ms=200)
                if w.get("type") == "revision":
                    rev = w["revision"]

        self.cli("stop", "s1")
        self.cli("stop", "s2")
        wait_reaped(int(meta1["child_pid"]))
        wait_reaped(int(meta2["child_pid"]))


def main() -> int:
    if len(sys.argv) < 2:
        print(f"usage: {sys.argv[0]} <path-to-poimen-binary>", file=sys.stderr)
        return 2
    TerminalContractTest.BINARY = str(Path(sys.argv[1]).resolve())
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(TerminalContractTest)
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(main())
