#!/usr/bin/env python3
"""Headless core benchmark harness for Poimen (#37).

Measures, without any display server:
  1. vt_parser            — `poimen-vt` release throughput over 100,000 lines at 28x88
  2. pty_drain_100k       — real `poimen holder --rows 28 --cols 88` PTY drain of 100,000 lines
  3. vt_response_and_idle — `CSI 6 n` / `terminal_reply` + `wait_revision` latency, idle CPU & RSS/PSS/cgroup peak
  4. mixed_cli            — multi-session CLI workload + attach echo p95, workflow vs lifecycle-with-teardown
  5. persistent_sdk       — separate persistent framed daemon/holder protocol lane

Outputs a single machine-readable JSON sample containing commit SHA, binary SHA-256 digests,
effective config, environment (host/toolchain/workload/cache_policy), p50/p95 summaries,
retained first-probe failures, integrity gate, and `eligible_for_ranking`.
"""

from __future__ import annotations

import argparse
import base64
import errno
import hashlib
import json
import math
import os
import platform
import re
import select
import shutil
import socket
import struct
import subprocess as sp
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "benches" / "core"))
import workload as wl  # noqa: E402

ALL_LANES = (
    "vt_parser",
    "pty_drain_100k",
    "vt_response_and_idle",
    "mixed_cli",
    "persistent_sdk",
)


def sha256_file(path: Path | None) -> str | None:
    if path is None or not path.is_file():
        return None
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def percentile(values: list[float], p: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    idx = math.ceil(len(ordered) * p / 100.0) - 1
    idx = max(0, min(idx, len(ordered) - 1))
    return ordered[idx]


def summarize(values: list[float]) -> dict[str, Any]:
    return {
        "n": len(values),
        "p50": percentile(values, 50),
        "p95": percentile(values, 95),
        "min": min(values) if values else None,
        "max": max(values) if values else None,
        "samples": values,
    }


def git_commit() -> str:
    try:
        return sp.check_output(
            ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True, stderr=sp.DEVNULL
        ).strip()
    except Exception:
        return "unknown"


def cmd_version(cmd: list[str]) -> str:
    try:
        return sp.check_output(cmd, text=True, stderr=sp.DEVNULL).strip()
    except Exception:
        return "unknown"


def apply_cache_policy(binary: Path, policy: str) -> str:
    if policy == "warm":
        return "warm"
    if not hasattr(os, "posix_fadvise") or not hasattr(os, "POSIX_FADV_DONTNEED"):
        return "reread_unsupported"
    fd = os.open(binary, os.O_RDONLY)
    try:
        os.fsync(fd)
        os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
        if hasattr(os, "preadv") and hasattr(os, "RWF_NOWAIT"):
            try:
                os.preadv(fd, [bytearray(1)], 0, os.RWF_NOWAIT)
                return "reread_resident"
            except BlockingIOError:
                return "reread_dropped"
            except OSError as exc:
                if exc.errno == errno.EOPNOTSUPP:
                    return "reread_resident"
                raise
        return "reread_requested"
    finally:
        os.close(fd)


def build_release_artifacts() -> tuple[Path, Path]:
    def cargo_exec(args: list[str], target_name: str) -> Path:
        out = sp.check_output(
            ["cargo", "build", "--release", "--locked", *args, "--message-format=json-render-diagnostics"],
            cwd=ROOT,
            text=True,
        )
        for line in out.splitlines():
            try:
                art = json.loads(line)
            except json.JSONDecodeError:
                continue
            if art.get("executable") and art.get("target", {}).get("name") == target_name:
                return Path(art["executable"]).resolve()
        raise RuntimeError(f"cargo produced no executable for {target_name}")

    poimen_bin = cargo_exec(["--bin", "poimen"], "poimen")
    vt_bench = cargo_exec(["-p", "poimen-vt", "--bench", "vt_core"], "vt_core")
    return poimen_bin, vt_bench


def proc_state(pid: int) -> str | None:
    if Path("/proc").is_dir():
        try:
            raw = Path(f"/proc/{pid}/stat").read_text()
        except OSError:
            return None
        after = raw.rsplit(")", 1)[1].strip()
        return after.split()[0] if after else None
    res = sp.run(["ps", "-o", "state=", "-p", str(pid)], capture_output=True, text=True, timeout=5)
    st = res.stdout.strip()
    return st[0] if (res.returncode == 0 and st) else None


def proc_cpu_ms(pid: int) -> float | None:
    try:
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        ticks = int(fields[11]) + int(fields[12])
        hz = os.sysconf("SC_CLK_TCK")
        return (ticks / hz) * 1000.0
    except Exception:
        return None


def proc_rss_bytes(pids: list[int]) -> dict[int, int]:
    out: dict[int, int] = {}
    for pid in pids:
        try:
            text = Path(f"/proc/{pid}/status").read_text()
            m = re.search(r"^VmRSS:\s+(\d+)\s+kB", text, re.M)
            if m:
                out[pid] = int(m.group(1)) * 1024
        except OSError:
            continue
    return out


def proc_pss_bytes(pids: list[int]) -> int | None:
    total = 0
    seen = 0
    for pid in pids:
        try:
            text = Path(f"/proc/{pid}/smaps_rollup").read_text()
            m = re.search(r"^Pss:\s+(\d+)\s+kB", text, re.M)
            if m:
                total += int(m.group(1)) * 1024
                seen += 1
        except OSError:
            continue
    return total if seen else None


def read_cgroup_memory_peak(pid: int) -> int | None:
    """Read Linux cgroup v2 `memory.peak` (or v1 `memory.max_usage_in_bytes`) for `pid`."""
    try:
        raw = Path(f"/proc/{pid}/cgroup").read_text()
    except OSError:
        return None
    for line in raw.splitlines():
        parts = line.split(":", 2)
        if len(parts) != 3:
            continue
        hier, controllers, rel = parts
        rel = rel.lstrip("/")
        if hier == "0" and controllers == "":
            peak = Path("/sys/fs/cgroup") / rel / "memory.peak"
            try:
                return int(peak.read_text().strip())
            except OSError:
                pass
        elif "memory" in controllers.split(","):
            peak = Path("/sys/fs/cgroup/memory") / rel / "memory.max_usage_in_bytes"
            try:
                return int(peak.read_text().strip())
            except OSError:
                pass
    return None


def wait_reaped(pids: list[int], timeout: float = 8.0) -> list[int]:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        alive = [p for p in pids if proc_state(p) is not None]
        if not alive:
            return []
        time.sleep(0.02)
    return [p for p in pids if proc_state(p) is not None]


def clean_env(root: Path) -> dict[str, str]:
    env = dict(os.environ)
    for var in ("DISPLAY", "WAYLAND_DISPLAY", "POIMEN_SOCKET", "POIMEN_RUNTIME_DIR"):
        env.pop(var, None)
    env["HOME"] = str(root / "home")
    env["XDG_CONFIG_HOME"] = str(root / "config")
    env["XDG_STATE_HOME"] = str(root / "state")
    env["XDG_RUNTIME_DIR"] = str(root / "run")
    env["LC_ALL"] = "C"
    for sub in ("home", "config", "state", "run"):
        p = root / sub
        p.mkdir(parents=True, exist_ok=True)
        os.chmod(p, 0o700)
    return env


class FramedSocketClient:
    """Minimal length-prefixed JSON Unix socket client for holder/daemon."""

    def __init__(self, sock_path: Path, timeout: float = 10.0):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(timeout)
        self.sock.connect(str(sock_path))
        self.seq = 0

    def send(self, kind: str, **fields: Any) -> int:
        self.seq += 1
        body = {"id": self.seq, "type": kind, **fields}
        payload = json.dumps(body).encode("utf-8")
        self.sock.sendall(struct.pack(">I", len(payload)) + payload)
        return self.seq

    def recv(self) -> dict[str, Any]:
        hdr = self._read_exact(4)
        (length,) = struct.unpack(">I", hdr)
        return json.loads(self._read_exact(length).decode("utf-8"))

    def _read_exact(self, n: int) -> bytes:
        buf = bytearray()
        while len(buf) < n:
            chunk = self.sock.recv(n - len(buf))
            if not chunk:
                raise EOFError("socket closed unexpectedly")
            buf.extend(chunk)
        return bytes(buf)

    def call(self, kind: str, **fields: Any) -> dict[str, Any]:
        self.send(kind, **fields)
        return self.recv()

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass


def connect_holder(session_dir: Path, session_id: str) -> FramedSocketClient:
    client = FramedSocketClient(session_dir / "holder.sock")
    cred = list((session_dir / "holder.auth").read_bytes())
    reply = client.call("hello", session=session_id, versions=[1], credential=cred)
    if reply.get("type") != "hello_ok":
        client.close()
        raise RuntimeError(f"holder hello failed: {reply}")
    return client


def connect_daemon(runtime_dir: Path) -> FramedSocketClient:
    client = FramedSocketClient(runtime_dir / "daemon.sock")
    cred = list((runtime_dir / "daemon.auth").read_bytes())
    reply = client.call("hello", versions=[1], credential=cred)
    if reply.get("type") != "hello_ok":
        client.close()
        raise RuntimeError(f"daemon hello failed: {reply}")
    return client


def wait_file(path: Path, timeout: float = 10.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if path.exists():
            return
        time.sleep(0.02)
    raise TimeoutError(f"timed out waiting for {path}")


def screen_plain_text(client: FramedSocketClient) -> tuple[str, int, int]:
    reply = client.call("screen")
    if reply.get("type") != "screen":
        raise RuntimeError(f"unexpected screen reply: {reply}")
    scr = reply["screen"]
    text = "\n".join("".join(run["text"] for run in row["runs"]) for row in scr["lines"])
    return text, int(scr["rows"]), int(scr["cols"])


def run_lane_vt_parser(
    vt_bench: Path, lines: int, rows: int, cols: int, repeats: int
) -> tuple[dict[str, Any], dict[str, bool]]:
    res = sp.run(
        [
            str(vt_bench),
            "--lines",
            str(lines),
            "--rows",
            str(rows),
            "--cols",
            str(cols),
            "--repeats",
            str(repeats),
        ],
        capture_output=True,
        text=True,
        timeout=120,
    )
    if res.returncode != 0:
        return (
            {"error": res.stderr.strip() or f"exit {res.returncode}"},
            {"vt_parser_ok": False},
        )
    data = json.loads(res.stdout)
    ok = bool(data.get("integrity", {}).get("ok"))
    return data, {"vt_parser_ok": ok}


def short_real_tmp_dir() -> str | None:
    """Return a short, symlink-free temp directory (`/private/tmp` on macOS, `/tmp` on Linux)."""
    for candidate in (Path("/private/tmp"), Path("/tmp")):
        if candidate.is_dir():
            return str(candidate.resolve())
    return None


def run_lane_pty_drain(
    binary: Path, lines: int, rows: int, cols: int, repeats: int
) -> tuple[dict[str, Any], dict[str, bool]]:
    base_tmp = short_real_tmp_dir()
    drain_samples: list[float] = []
    lifecycle_samples: list[float] = []
    all_drain_complete = True
    all_marker_ok = True
    all_geom_ok = True
    total_survivors = 0
    failures: list[str] = []
    expected_bytes = wl.expected_workload_bytes(lines, wl.TAIL_MARKER)

    for r in range(repeats):
        tmp = Path(tempfile.mkdtemp(prefix=f"p-b37d{r}-", dir=base_tmp))
        try:
            env = clean_env(tmp)
            sdir = tmp / "s1"
            t_life0 = time.perf_counter()
            proc = sp.Popen(
                [
                    str(binary),
                    "holder",
                    "--session",
                    "s1",
                    "--dir",
                    str(sdir),
                    "--rows",
                    str(rows),
                    "--cols",
                    str(cols),
                    "--",
                    sys.executable,
                    "-c",
                    wl.PTY_100K_EMITTER,
                    str(lines),
                    wl.TAIL_MARKER,
                ],
                env=env,
                cwd=tmp,
                stdin=sp.DEVNULL,
                stdout=sp.DEVNULL,
                stderr=sp.DEVNULL,
            )
            t_drain0 = time.perf_counter()
            try:
                wait_file(sdir / "holder.sock", timeout=10.0)
                wait_file(sdir / "holder.auth", timeout=10.0)
                ctl = connect_holder(sdir, "s1")
                try:
                    deadline = time.monotonic() + 60.0
                    status_payload = None
                    while time.monotonic() < deadline:
                        st = ctl.call("status")
                        if st.get("type") == "status" and st["status"].get("exit") is not None:
                            status_payload = st["status"]
                            break
                        time.sleep(0.01)
                    drain_ms = (time.perf_counter() - t_drain0) * 1000.0
                    if status_payload is None:
                        all_drain_complete = False
                        failures.append(f"repeat {r}: drain timed out")
                    else:
                        if status_payload.get("exit", {}).get("code") != 0:
                            all_drain_complete = False
                            failures.append(f"repeat {r}: child exit={status_payload.get('exit')}")
                        if status_payload.get("drain", {}).get("outcome") != "complete":
                            all_drain_complete = False
                            failures.append(f"repeat {r}: drain={status_payload.get('drain')}")
                        text, s_rows, s_cols = screen_plain_text(ctl)
                        if wl.TAIL_MARKER not in text:
                            all_marker_ok = False
                            failures.append(f"repeat {r}: missing tail marker")
                        if s_rows != rows or s_cols != cols:
                            all_geom_ok = False
                            failures.append(f"repeat {r}: geometry {s_rows}x{s_cols} != {rows}x{cols}")
                        child_pid = int(status_payload["child_pid"])
                        surv = wait_reaped([child_pid], timeout=5.0)
                        total_survivors += len(surv)
                    drain_samples.append(drain_ms)
                    try:
                        ctl.call("terminate")
                    except Exception:
                        pass
                finally:
                    ctl.close()
            finally:
                if proc.poll() is None:
                    proc.terminate()
                try:
                    proc.wait(timeout=5)
                except sp.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)
            lifecycle_samples.append((time.perf_counter() - t_life0) * 1000.0)
        finally:
            shutil.rmtree(tmp, ignore_errors=True)

    p50_ms = percentile(drain_samples, 50) or 1e-9
    p50_s = max(p50_ms / 1000.0, 1e-9)
    data = {
        "geometry": f"{rows}x{cols}",
        "lines": lines,
        "expected_payload_bytes": expected_bytes,
        "drain_ms": summarize(drain_samples),
        "lifecycle_with_teardown_ms": summarize(lifecycle_samples),
        "throughput": {
            "mib_per_sec_p50": (expected_bytes / (1024.0 * 1024.0)) / p50_s,
            "lines_per_sec_p50": lines / p50_s,
        },
        "survivor_count": total_survivors,
        "failures": failures,
    }
    checks = {
        "pty_drain_complete": all_drain_complete,
        "pty_tail_marker_present": all_marker_ok,
        "pty_geometry_matched": all_geom_ok,
        "pty_zero_survivors": total_survivors == 0,
    }
    return data, checks


def run_lane_vt_response_and_idle(
    binary: Path, rows: int, cols: int, probes: int, idle_secs: float
) -> tuple[dict[str, Any], dict[str, bool]]:
    base_tmp = short_real_tmp_dir()
    tmp = Path(tempfile.mkdtemp(prefix="p-b37v-", dir=base_tmp)).resolve()
    first_probe_failures: list[str] = []
    failures: list[str] = []
    vt_reply_ms: list[float] = []
    echo_ms: list[float] = []
    survivor_count = 0
    idle_cpu_pct: float | None = None
    rss_bytes: int | None = None
    pss_bytes: int | None = None
    cgroup_peak: int | None = None

    try:
        env = clean_env(tmp)
        sdir = tmp / "s1"
        # Raw cat child echoes inputs & VT replies back immediately.
        proc = sp.Popen(
            [
                str(binary),
                "holder",
                "--session",
                "s1",
                "--dir",
                str(sdir),
                "--rows",
                str(rows),
                "--cols",
                str(cols),
                "--",
                "/bin/sh",
                "-c",
                "stty raw -echo; printf READY; exec cat",
            ],
            env=env,
            cwd=tmp,
            stdin=sp.DEVNULL,
            stdout=sp.DEVNULL,
            stderr=sp.DEVNULL,
        )
        try:
            wait_file(sdir / "holder.sock", timeout=10.0)
            wait_file(sdir / "holder.auth", timeout=10.0)
            ctl = connect_holder(sdir, "s1")
            watch = connect_holder(sdir, "s1")
            try:
                st = ctl.call("status")["status"]
                child_pid = int(st["child_pid"])
                rev = watch.call("wait_revision", after=None, timeout_ms=0)["revision"]

                # Measure VT reply latency (`terminal_reply` -> `wait_revision`).
                for idx in range(probes):
                    watch.send("wait_revision", after=rev, timeout_ms=5000)
                    t0 = time.perf_counter()
                    try:
                        cpr = f"\x1b[1;{idx + 1}R".encode("ascii")
                        ack = ctl.call("terminal_reply", data=base64.b64encode(cpr).decode("ascii"))
                        if ack.get("type") != "done":
                            raise RuntimeError(f"terminal_reply returned {ack}")
                        w = watch.recv()
                        if w.get("type") != "revision":
                            raise RuntimeError(f"wait_revision returned {w}")
                        rev = w["revision"]
                        vt_reply_ms.append((time.perf_counter() - t0) * 1000.0)
                    except Exception as exc:
                        msg = f"vt_reply probe {idx}: {exc}"
                        if idx == 0:
                            first_probe_failures.append(msg)
                        failures.append(msg)

                # Measure regular write echo latency.
                for idx in range(probes):
                    watch.send("wait_revision", after=rev, timeout_ms=5000)
                    t0 = time.perf_counter()
                    try:
                        ack = ctl.call(
                            "write",
                            input_seq=idx + 1,
                            data=base64.b64encode(b"x").decode("ascii"),
                        )
                        if ack.get("type") != "done":
                            raise RuntimeError(f"write returned {ack}")
                        w = watch.recv()
                        if w.get("type") != "revision":
                            raise RuntimeError(f"wait_revision returned {w}")
                        rev = w["revision"]
                        echo_ms.append((time.perf_counter() - t0) * 1000.0)
                    except Exception as exc:
                        msg = f"holder_echo probe {idx}: {exc}"
                        if idx == 0:
                            first_probe_failures.append(msg)
                        failures.append(msg)

                # Idle window: sample holder CPU % of one core, RSS, PSS, cgroup memory.peak.
                c0 = proc_cpu_ms(proc.pid)
                t_idle0 = time.perf_counter()
                time.sleep(max(idle_secs, 0.2))
                elapsed_ms = (time.perf_counter() - t_idle0) * 1000.0
                c1 = proc_cpu_ms(proc.pid)
                if c0 is not None and c1 is not None and elapsed_ms > 0:
                    idle_cpu_pct = ((c1 - c0) / elapsed_ms) * 100.0
                rss_map = proc_rss_bytes([proc.pid])
                rss_bytes = rss_map.get(proc.pid)
                pss_bytes = proc_pss_bytes([proc.pid])
                cgroup_peak = read_cgroup_memory_peak(proc.pid)

                try:
                    ctl.call("terminate")
                except Exception:
                    pass
                survivor_count = len(wait_reaped([child_pid], timeout=5.0))
            finally:
                ctl.close()
                watch.close()
        finally:
            if proc.poll() is None:
                proc.terminate()
            try:
                proc.wait(timeout=5)
            except sp.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)

    data = {
        "geometry": f"{rows}x{cols}",
        "vt_reply_ms": summarize(vt_reply_ms),
        "holder_echo_ms": summarize(echo_ms),
        "idle_window_secs": idle_secs,
        "idle_cpu_pct_of_one_core": idle_cpu_pct,
        "holder_rss_bytes": rss_bytes,
        "holder_pss_bytes": pss_bytes,
        "cgroup_peak_bytes": cgroup_peak,
        "first_probe_failures": first_probe_failures,
        "failures": failures,
        "survivor_count": survivor_count,
    }
    checks = {
        "vt_response_zero_failures": len(failures) == 0 and len(vt_reply_ms) == probes,
        "vt_response_zero_survivors": survivor_count == 0,
    }
    return data, checks


def attach_echo(client: sp.Popen[bytes], idx: int) -> float:
    token = f": b37_echo_{idx:04d}_ok".encode("ascii")
    start = time.perf_counter()
    assert client.stdin is not None and client.stdout is not None
    client.stdin.write(token + b"\n")
    client.stdin.flush()
    buf = b""
    while token not in buf:
        rem = 4.0 - (time.perf_counter() - start)
        if rem <= 0 or not select.select([client.stdout], [], [], rem)[0]:
            raise TimeoutError(f"attach echo timeout on probe {idx}")
        chunk = os.read(client.stdout.fileno(), 4096)
        if not chunk:
            raise RuntimeError(f"attach closed before echo on probe {idx}")
        buf += chunk
    return (time.perf_counter() - start) * 1000.0


def run_lane_mixed_cli(
    binary: Path, sessions_count: int, probes: int
) -> tuple[dict[str, Any], dict[str, bool]]:
    base_tmp = short_real_tmp_dir()
    tmp = Path(tempfile.mkdtemp(prefix="p-b37m-", dir=base_tmp)).resolve()
    first_probe_failures: list[str] = []
    failures: list[str] = []
    echo_samples: list[float] = []
    cli_op_samples: list[float] = []
    workflow_ms = 0.0
    lifecycle_ms = 0.0
    cpu_time_ms: float | None = None
    rss_total: int | None = None
    pss_total: int | None = None
    cgroup_peak: int | None = None
    survivor_count = 0

    try:
        env = clean_env(tmp)
        rt = tmp / "run"

        def cli(*args: str) -> str:
            return sp.check_output(
                [str(binary), "--runtime-dir", str(rt), *args],
                env=env,
                cwd=tmp,
                text=True,
                timeout=10,
            ).strip()

        t_life0 = time.perf_counter()
        log = (tmp / "daemon.log").open("w")
        daemon = sp.Popen(
            [str(binary), "--runtime-dir", str(rt), "daemon"],
            env=env,
            cwd=tmp,
            stdin=sp.DEVNULL,
            stdout=log,
            stderr=log,
        )
        tracked_pids: list[int] = []
        holder_pids: list[int] = []
        sids: list[str] = []
        try:
            wait_file(rt / "daemon.sock", timeout=10.0)
            wait_file(rt / "daemon.auth", timeout=10.0)
            t_work0 = time.perf_counter()
            for i in range(1, sessions_count + 1):
                sid = cli("start", "--", "/bin/sh", "-c", f"echo ready_{i}; exec /bin/sh").split()[0]
                sids.append(sid)
                cli("pane", "wait-output", f"w1:p{i}", "--match", f"ready_{i}")
                info = dict(line.split(": ", 1) for line in cli("inspect", sid).splitlines())
                holder_pids.append(int(info["holder_pid"]))
                tracked_pids.extend([int(info["holder_pid"]), int(info["child_pid"])])

            # Mixed CLI ops (list + inspect + pane read).
            for i in range(1, sessions_count + 1):
                t0 = time.perf_counter()
                cli("list")
                cli("pane", "read", f"w1:p{i}")
                cli_op_samples.append((time.perf_counter() - t0) * 1000.0)

            # End-to-end CLI attach echo probes.
            attach = sp.Popen(
                [str(binary), "--runtime-dir", str(rt), "attach", sids[0]],
                env=env,
                cwd=tmp,
                stdin=sp.PIPE,
                stdout=sp.PIPE,
                stderr=sp.DEVNULL,
            )
            try:
                # Warmup is NOT silently discarded if probe 0 fails — record first-probe failures.
                for idx in range(probes):
                    try:
                        echo_samples.append(attach_echo(attach, idx))
                    except Exception as exc:
                        msg = f"cli_echo probe {idx}: {exc}"
                        if idx == 0:
                            first_probe_failures.append(msg)
                        failures.append(msg)
                        break

                poimen_pids = [daemon.pid, attach.pid, *holder_pids]
                rss_map = proc_rss_bytes(poimen_pids)
                rss_total = sum(rss_map.values()) if rss_map else None
                pss_total = proc_pss_bytes(poimen_pids)
                cpu_vals = [c for c in (proc_cpu_ms(p) for p in poimen_pids) if c is not None]
                cpu_time_ms = sum(cpu_vals) if cpu_vals else None
                cgroup_peak = read_cgroup_memory_peak(daemon.pid)

                if attach.stdin is not None:
                    try:
                        attach.stdin.write(b"\x1d")
                        attach.stdin.flush()
                    except OSError:
                        pass
                attach.wait(timeout=5)
            finally:
                if attach.poll() is None:
                    attach.kill()
                    attach.wait(timeout=5)

            workflow_ms = (time.perf_counter() - t_work0) * 1000.0

            # Teardown phase.
            for sid in sids:
                res = sp.run(
                    [str(binary), "--runtime-dir", str(rt), "stop", sid],
                    env=env,
                    cwd=tmp,
                    stdout=sp.DEVNULL,
                    stderr=sp.DEVNULL,
                    timeout=8,
                )
                if res.returncode != 0:
                    failures.append(f"stop {sid} returned {res.returncode}")
            survivors = wait_reaped(tracked_pids, timeout=8.0)
            survivor_count = len(survivors)
        finally:
            if daemon.poll() is None:
                daemon.terminate()
                try:
                    daemon.wait(timeout=5)
                except sp.TimeoutExpired:
                    daemon.kill()
                    daemon.wait(timeout=5)
            log.close()
        lifecycle_ms = (time.perf_counter() - t_life0) * 1000.0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)

    data = {
        "sessions": sessions_count,
        "cli_echo_ms": summarize(echo_samples),
        "cli_mixed_op_ms": summarize(cli_op_samples),
        "workflow_ms": workflow_ms,
        "lifecycle_with_teardown_ms": lifecycle_ms,
        "cpu_time_ms": cpu_time_ms,
        "poimen_rss_bytes": rss_total,
        "poimen_pss_bytes": pss_total,
        "cgroup_peak_bytes": cgroup_peak,
        "first_probe_failures": first_probe_failures,
        "failures": failures,
        "survivor_count": survivor_count,
    }
    checks = {
        "mixed_cli_zero_failures": len(failures) == 0 and len(echo_samples) == probes,
        "mixed_cli_zero_survivors": survivor_count == 0,
    }
    return data, checks


def run_lane_persistent_sdk(
    binary: Path, probes: int
) -> tuple[dict[str, Any], dict[str, bool]]:
    """Separate persistent lane: direct framed Unix sockets to daemon and holder (no CLI fork/exec)."""
    base_tmp = short_real_tmp_dir()
    tmp = Path(tempfile.mkdtemp(prefix="p-b37s-", dir=base_tmp)).resolve()
    first_probe_failures: list[str] = []
    failures: list[str] = []
    rpc_samples: list[float] = []
    echo_samples: list[float] = []
    workflow_ms = 0.0
    lifecycle_ms = 0.0
    cpu_time_ms: float | None = None
    rss_total: int | None = None
    pss_total: int | None = None
    cgroup_peak: int | None = None
    survivor_count = 0

    try:
        env = clean_env(tmp)
        rt = tmp / "run"
        t_life0 = time.perf_counter()
        log = (tmp / "daemon.log").open("w")
        daemon = sp.Popen(
            [str(binary), "--runtime-dir", str(rt), "daemon"],
            env=env,
            cwd=tmp,
            stdin=sp.DEVNULL,
            stdout=log,
            stderr=log,
        )
        tracked_pids: list[int] = []
        try:
            wait_file(rt / "daemon.sock", timeout=10.0)
            wait_file(rt / "daemon.auth", timeout=10.0)
            t_work0 = time.perf_counter()
            d_cli = connect_daemon(rt)
            try:
                started = d_cli.call(
                    "create",
                    program="/bin/sh",
                    args=["-c", "stty raw -echo; printf READY; exec cat"],
                    cwd=None,
                )
                if started.get("type") != "created":
                    raise RuntimeError(f"daemon create failed: {started}")
                sid = started["info"]["id"]
                sdir = rt / "sessions" / sid
                wait_file(sdir / "holder.sock", timeout=10.0)
                wait_file(sdir / "holder.auth", timeout=10.0)
                meta = json.loads((sdir / "meta.json").read_text())
                holder_pid = int(meta["holder_pid"])
                child_pid = int(meta["child_pid"])
                tracked_pids.extend([holder_pid, child_pid])

                # Persistent daemon RPC probes (`list`).
                for idx in range(probes):
                    t0 = time.perf_counter()
                    try:
                        res = d_cli.call("list")
                        if res.get("type") != "sessions":
                            raise RuntimeError(f"list returned {res}")
                        rpc_samples.append((time.perf_counter() - t0) * 1000.0)
                    except Exception as exc:
                        msg = f"sdk_rpc probe {idx}: {exc}"
                        if idx == 0:
                            first_probe_failures.append(msg)
                        failures.append(msg)

                # Persistent holder echo probes.
                ctl = connect_holder(sdir, sid)
                watch = connect_holder(sdir, sid)
                try:
                    rev = watch.call("wait_revision", after=None, timeout_ms=0)["revision"]
                    for idx in range(probes):
                        watch.send("wait_revision", after=rev, timeout_ms=5000)
                        t0 = time.perf_counter()
                        try:
                            ack = ctl.call(
                                "write",
                                input_seq=idx + 1,
                                data=base64.b64encode(b"p").decode("ascii"),
                            )
                            if ack.get("type") != "done":
                                raise RuntimeError(f"write returned {ack}")
                            w = watch.recv()
                            if w.get("type") != "revision":
                                raise RuntimeError(f"wait_revision returned {w}")
                            rev = w["revision"]
                            echo_samples.append((time.perf_counter() - t0) * 1000.0)
                        except Exception as exc:
                            msg = f"sdk_echo probe {idx}: {exc}"
                            if idx == 0:
                                first_probe_failures.append(msg)
                            failures.append(msg)
                finally:
                    ctl.close()
                    watch.close()

                poimen_pids = [daemon.pid, holder_pid]
                rss_map = proc_rss_bytes(poimen_pids)
                rss_total = sum(rss_map.values()) if rss_map else None
                pss_total = proc_pss_bytes(poimen_pids)
                cpu_vals = [c for c in (proc_cpu_ms(p) for p in poimen_pids) if c is not None]
                cpu_time_ms = sum(cpu_vals) if cpu_vals else None
                cgroup_peak = read_cgroup_memory_peak(daemon.pid)

                workflow_ms = (time.perf_counter() - t_work0) * 1000.0

                stop_res = d_cli.call("stop", session=sid)
                if stop_res.get("type") not in ("stopping", "stopped", "done"):
                    failures.append(f"sdk stop returned {stop_res}")
                survivor_count = len(wait_reaped(tracked_pids, timeout=8.0))
            finally:
                d_cli.close()
        finally:
            if daemon.poll() is None:
                daemon.terminate()
                try:
                    daemon.wait(timeout=5)
                except sp.TimeoutExpired:
                    daemon.kill()
                    daemon.wait(timeout=5)
            log.close()
        lifecycle_ms = (time.perf_counter() - t_life0) * 1000.0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)

    data = {
        "daemon_rpc_ms": summarize(rpc_samples),
        "holder_echo_ms": summarize(echo_samples),
        "workflow_ms": workflow_ms,
        "lifecycle_with_teardown_ms": lifecycle_ms,
        "cpu_time_ms": cpu_time_ms,
        "poimen_rss_bytes": rss_total,
        "poimen_pss_bytes": pss_total,
        "cgroup_peak_bytes": cgroup_peak,
        "first_probe_failures": first_probe_failures,
        "failures": failures,
        "survivor_count": survivor_count,
    }
    checks = {
        "persistent_sdk_zero_failures": len(failures) == 0
        and len(rpc_samples) == probes
        and len(echo_samples) == probes,
        "persistent_sdk_zero_survivors": survivor_count == 0,
    }
    return data, checks


def collect_sample(
    *,
    binary: Path,
    vt_bench: Path | None,
    lanes: list[str],
    lines: int = wl.DEFAULT_LINES,
    rows: int = wl.DEFAULT_ROWS,
    cols: int = wl.DEFAULT_COLS,
    repeats: int = 3,
    probes: int = 30,
    idle_secs: float = 2.0,
    sessions: int = 6,
    cache_policy: str = "reread",
    label: str | None = None,
    paired: bool = False,
) -> dict[str, Any]:
    effective_cache = apply_cache_policy(binary, cache_policy)
    lane_results: dict[str, Any] = {}
    integrity_checks: dict[str, bool] = {}
    first_probe_failures: list[str] = []

    if "vt_parser" in lanes:
        if vt_bench is None:
            lane_results["vt_parser"] = {"error": "vt_bench binary not supplied"}
            integrity_checks["vt_parser_ok"] = False
        else:
            d, c = run_lane_vt_parser(vt_bench, lines, rows, cols, repeats)
            lane_results["vt_parser"] = d
            integrity_checks.update(c)

    if "pty_drain_100k" in lanes:
        d, c = run_lane_pty_drain(binary, lines, rows, cols, repeats)
        lane_results["pty_drain_100k"] = d
        integrity_checks.update(c)

    if "vt_response_and_idle" in lanes:
        d, c = run_lane_vt_response_and_idle(binary, rows, cols, probes, idle_secs)
        lane_results["vt_response_and_idle"] = d
        integrity_checks.update(c)
        first_probe_failures.extend(d.get("first_probe_failures", []))

    if "mixed_cli" in lanes:
        d, c = run_lane_mixed_cli(binary, sessions, probes)
        lane_results["mixed_cli"] = d
        integrity_checks.update(c)
        first_probe_failures.extend(d.get("first_probe_failures", []))

    if "persistent_sdk" in lanes:
        d, c = run_lane_persistent_sdk(binary, probes)
        lane_results["persistent_sdk"] = d
        integrity_checks.update(c)
        first_probe_failures.extend(d.get("first_probe_failures", []))

    failed_checks = sorted(k for k, ok in integrity_checks.items() if not ok)
    integrity_ok = len(failed_checks) == 0 and len(integrity_checks) > 0

    return {
        "schema_version": 1,
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "label": label or git_commit()[:12],
        "paired": paired,
        "run_mode": "paired" if paired else "unpaired_standalone",
        "commit": git_commit(),
        "binary_path": str(binary),
        "binary_digest": sha256_file(binary),
        "vt_bench_digest": sha256_file(vt_bench),
        "effective_config": {
            "lanes": lanes,
            "geometry": f"{rows}x{cols}",
            "rows": rows,
            "cols": cols,
            "lines": lines,
            "repeats": repeats,
            "probes": probes,
            "idle_secs": idle_secs,
            "sessions": sessions,
            "cache_policy": cache_policy,
        },
        "environment": {
            "host": platform.node(),
            "system": platform.system(),
            "release": platform.release(),
            "arch": platform.machine(),
            "cpu_count": os.cpu_count(),
            "rustc": cmd_version(["rustc", "--version"]),
            "cargo": cmd_version(["cargo", "--version"]),
            "python": platform.python_version(),
            "display_stripped": True,
            "workload": f"synthetic_{lines}_lines_{rows}x{cols}_sgr_utf8",
            "cache_policy": cache_policy,
            "cache_policy_effective": effective_cache,
        },
        "lanes": lane_results,
        "first_probe_failures": first_probe_failures,
        "integrity": {
            "ok": integrity_ok,
            "checks": integrity_checks,
            "failed_checks": failed_checks,
        },
        "eligible_for_ranking": integrity_ok,
    }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Poimen headless core benchmark (#37)")
    ap.add_argument("--binary", type=Path, help="Path to release `poimen` binary")
    ap.add_argument("--vt-bench", type=Path, help="Path to release `vt_core` bench binary")
    ap.add_argument("--build-release", action="store_true", help="Build release binaries with cargo")
    ap.add_argument(
        "--lanes",
        default=",".join(ALL_LANES),
        help=f"Comma-separated lanes (default: {','.join(ALL_LANES)})",
    )
    ap.add_argument("--lines", type=int, default=wl.DEFAULT_LINES)
    ap.add_argument("--rows", type=int, default=wl.DEFAULT_ROWS)
    ap.add_argument("--cols", type=int, default=wl.DEFAULT_COLS)
    ap.add_argument("--repeats", type=int, default=3)
    ap.add_argument("--probes", type=int, default=30)
    ap.add_argument("--idle-secs", type=float, default=2.0)
    ap.add_argument("--sessions", type=int, default=6)
    ap.add_argument("--cache-policy", choices=("reread", "warm"), default="reread")
    ap.add_argument("--label", default=None)
    ap.add_argument("--unpaired", action="store_true", help="Explicitly tag sample as unpaired follow-up")
    ap.add_argument("--output", type=Path, default=None, help="Write JSON report to file")
    args = ap.parse_args(argv)

    lanes = [x.strip() for x in args.lanes.split(",") if x.strip()]
    unknown = [x for x in lanes if x not in ALL_LANES]
    if unknown:
        ap.error(f"unknown lane(s): {unknown}")

    binary = args.binary
    vt_bench = args.vt_bench
    if args.build_release or binary is None:
        built_bin, built_vt = build_release_artifacts()
        binary = binary or built_bin
        vt_bench = vt_bench or built_vt

    sample = collect_sample(
        binary=binary.resolve(),
        vt_bench=vt_bench.resolve() if vt_bench else None,
        lanes=lanes,
        lines=args.lines,
        rows=args.rows,
        cols=args.cols,
        repeats=args.repeats,
        probes=args.probes,
        idle_secs=args.idle_secs,
        sessions=args.sessions,
        cache_policy=args.cache_policy,
        label=args.label,
        paired=not args.unpaired,
    )
    if args.unpaired:
        sample["run_mode"] = "unpaired_followup"

    rendered = json.dumps(sample, indent=2)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(rendered + "\n", encoding="utf-8")
    print(rendered)
    return 0 if sample["eligible_for_ranking"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
