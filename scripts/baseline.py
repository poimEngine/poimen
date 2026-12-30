#!/usr/bin/env python3
"""P01: exercise only an isolated release build and report measurements as JSON."""

import argparse
import errno
import hashlib
import json
import math
import os
import platform
import re
import select
import socket
import subprocess as sp
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

SESSIONS = 6
REPEATS = 5
PROBES = 30


def preflight(root):
    with socket.socket(socket.AF_UNIX) as listener, socket.socket(socket.AF_UNIX) as client:
        path = str(root / "probe.sock")
        listener.bind(path)
        listener.listen()
        client.connect(path)
        listener.accept()[0].close()
    master, slave = os.openpty()
    os.close(master)
    os.close(slave)


def checked(*args):
    return sp.check_output(args, text=True).strip()


def build():
    output = checked("cargo", "build", "--release", "--locked", "--bin", "poimen",
                     "--message-format=json-render-diagnostics")
    for line in output.splitlines():
        artifact = json.loads(line)
        if artifact.get("executable") and artifact["target"]["name"] == "poimen":
            return Path(artifact["executable"])
    raise RuntimeError("cargo returned no poimen executable")


def libtest_totals(output):
    totals = re.findall(r"test result: ok\. (\d+) passed; (\d+) failed; (\d+) ignored;", output)
    return sum(int(t[0]) for t in totals), sum(int(t[2]) for t in totals)


def nextest_totals(output):
    # Without filters, every test that nextest skips is an ignored one.
    summary = re.search(r"\d+ tests? run: (\d+) passed(?:.*?(\d+) skipped)?",
                        re.sub(r"\x1b\[[0-9;]*m", "", output))
    return (int(summary[1]), int(summary[2] or 0)) if summary else (0, 0)


def test_workspace(report, nextest=False):
    if nextest:
        # Runs the test binaries in parallel. nextest does not run doctests, so cargo test does.
        result = sp.run(["cargo", "nextest", "run", "--workspace", "--locked", "--no-fail-fast"],
                        stdout=sp.PIPE, stderr=sp.STDOUT, text=True)
        print(result.stdout, file=sys.stderr)
        passed, ignored = nextest_totals(result.stdout)
        if not result.returncode:
            doc = sp.run(["cargo", "test", "--workspace", "--locked", "--doc"], stdout=sp.PIPE, text=True)
            print(doc.stdout, file=sys.stderr)
            doc_passed, doc_ignored = libtest_totals(doc.stdout)
            passed, ignored = passed + doc_passed, ignored + doc_ignored
            result = doc
    else:
        result = sp.run(["cargo", "test", "--workspace", "--locked"], stdout=sp.PIPE, text=True)
        print(result.stdout, file=sys.stderr)
        passed, ignored = libtest_totals(result.stdout)
    report["workspace"] = {"passed": passed, "ignored": ignored, "exit": result.returncode}
    result.check_returncode()
    if not passed or ignored:
        raise RuntimeError("empty or incomplete test suite")


def process_rss(pids):
    # ps reports KiB. Distinguish an empty selection (exit 1) from a broken ps.
    result = sp.run(["ps", "-o", "pid=,state=,rss=", "-p", ",".join(map(str, pids))],
                    capture_output=True, text=True, timeout=5)
    if result.returncode and (result.returncode != 1 or result.stderr or result.stdout.strip()):
        raise RuntimeError(f"ps failed: {result.stderr}")
    rows = (line.split() for line in result.stdout.splitlines())
    return {int(pid): int(kib) * 1024 for pid, state, kib in rows if not state.startswith("Z")}


def process_pss(pids):
    """Resident bytes with every shared page divided among the processes that map it."""
    lines = "".join(Path(f"/proc/{pid}/smaps_rollup").read_text() for pid in pids)
    return sum(int(kib) for kib in re.findall(r"^Pss:\s+(\d+) kB$", lines, re.M)) * 1024


def reread(binary):
    """Drop the file from the page cache, so that the round loads it from the disk.

    How many of its pages each process maps, and so its RSS, depends on how they got into the
    cache: the same executable gave from 114 to 154 MiB. False if the file is still there, as
    with tmpfs or an executable in use.
    """
    fd = os.open(binary, os.O_RDONLY)
    try:
        os.fsync(fd)
        os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
        os.preadv(fd, [bytearray(1)], 0, os.RWF_NOWAIT)
    except BlockingIOError:
        return True
    except OSError as error:
        if error.errno != errno.EOPNOTSUPP:  # tmpfs cannot tell, and never drops it
            raise
    finally:
        os.close(fd)
    return False


def until(predicate, description):
    deadline = time.monotonic() + 5
    while not predicate():
        if time.monotonic() >= deadline:
            raise TimeoutError(description)
        time.sleep(0.025)


@contextmanager
def process(command, **options):
    with sp.Popen(command, **options) as proc:
        try:
            yield proc
        finally:
            if proc.poll() is None:
                proc.kill()


def echo(client, number):
    token = f": echo_{number:04d}_end".encode()
    start = time.monotonic_ns()
    client.stdin.write(token + b"\n")
    client.stdin.flush()
    data = b""
    while token not in data:
        remaining = 3 - (time.monotonic_ns() - start) / 1e9
        if remaining <= 0 or not select.select([client.stdout], [], [], remaining)[0]:
            raise TimeoutError("no PTY echo")
        chunk = os.read(client.stdout.fileno(), 4096)
        if not chunk:
            raise RuntimeError("attach exited before echo")
        data += chunk
    return (time.monotonic_ns() - start) / 1e6


def percentile(values, p):
    return sorted(values)[math.ceil(len(values) * p / 100) - 1]


def sample(binary, root, row):
    env = {"HOME": str(root), "PATH": os.defpath, "SHELL": "/bin/sh", "LC_ALL": "C",
           "POIMEN_RUNTIME_DIR": str(root / "run"), "XDG_STATE_HOME": str(root / "state"),
           "XDG_CONFIG_HOME": str(root / "config")}
    options = dict(cwd=root, env=env)

    def cli(*args):
        return sp.check_output([binary, *args], timeout=6, text=True, **options).strip()

    def ready():
        return sp.run([binary, "list"], stdout=sp.DEVNULL, stderr=sp.DEVNULL,
                      timeout=5, **options).returncode == 0

    def snapshot(index):
        info = dict(line.split(": ", 1) for line in cli("inspect", f"s{index}").splitlines())
        view = json.loads(cli("pane", "read", info["pane"]))
        if view["session"] != f"s{index}" or f"ready_{index}" not in view["lines"]:
            raise RuntimeError(f"missing screen marker for s{index}")
        return int(info["holder_pid"]), int(info["child_pid"]), view["text"]

    sessions = []
    original = []
    # Each shell waits at most 90 s even if both daemons fail during the probe.
    with process([binary, "daemon"], **options) as first:
        until(ready, "first daemon unavailable")
        try:
            for index in range(1, SESSIONS + 1):
                command = f"sleep 90 & echo $! > bg{index}; echo ready_{index}; wait"
                sid = cli("start", "--", "/bin/sh", "-c", command).split()[0]
                sessions.append(sid)
                if sid != f"s{index}":
                    raise RuntimeError("unexpected session in isolated runtime")
                cli("pane", "wait-output", f"w1:p{index}", "--match", f"ready_{index}")
                original.append(snapshot(index))
        except BaseException:
            for sid in sessions:
                sp.run([binary, "stop", sid], timeout=5, **options)
            raise
        # The holder must survive a hard daemon crash.
        first.kill()
        first.wait()

    groups = {"holders": [s[0] for s in original], "shells": [s[1] for s in original],
              "descendants": [int((root / f"bg{i}").read_text()) for i in range(1, SESSIONS + 1)]}
    tracked = sum(groups.values(), [])
    with process([binary, "daemon"], **options) as daemon:
        try:
            until(ready, "replacement daemon unavailable")
            if original != [snapshot(i) for i in range(1, SESSIONS + 1)]:
                raise RuntimeError("changed holder, child PID or visible screen")
            row["recovered"] = len(original)
            with process([binary, "attach", sessions[0]], stdin=sp.PIPE, stdout=sp.PIPE,
                         **options) as client:
                for i in range(5):
                    echo(client, i)
                groups.update(daemon=[daemon.pid], client=[client.pid])
                rss = process_rss(tracked + [daemon.pid, client.pid])
                row["rss_bytes"] = {name: sum(rss[pid] for pid in pids)
                                    for name, pids in groups.items()}
                row["poimen_pss_bytes"] = process_pss(groups["holders"] + [daemon.pid, client.pid])
                times = [echo(client, i + 5) for i in range(PROBES)]
                row["echo_ms"] = {"p50": percentile(times, 50), "p95": percentile(times, 95),
                                  "samples": times}
                client.stdin.write(b"\x1d")
                client.stdin.flush()
                if client.wait(timeout=5):
                    raise RuntimeError("attach failed to detach")
        finally:
            failed = []
            for sid in sessions:
                if sp.run([binary, "stop", sid], stdout=sp.DEVNULL, timeout=5, **options).returncode:
                    failed.append(sid)
            if failed:
                raise RuntimeError(f"stop failed for {failed}")

        def stopped():
            row["orphan_pids"] = sorted(process_rss(tracked))
            return not row["orphan_pids"]

        until(stopped, "live processes after stop")


def run(report, root, only=None, nextest=False):
    report["stage"] = "socket_pty"
    if sys.platform != "linux" or platform.machine() != "x86_64" or platform.libc_ver()[0] != "glibc":
        report.update(status="unsupported_target")
        return 2
    try:
        preflight(root)
    except PermissionError as error:
        report.update(status="blocked_permissions", error=str(error))
        return 2

    cpu = Path("/proc/cpuinfo").read_text().splitlines()
    report["cpu"] = next((s.split(":", 1)[1].strip() for s in cpu if s.startswith("model name")), None)
    if only != "runtime":
        report["stage"] = "workspace"
        test_workspace(report, nextest)
        if only == "tests":
            report.update(stage="complete", status="passed")
            return 0
    report["stage"] = "release"
    binary = build()
    report["sha256"] = hashlib.sha256(binary.read_bytes()).hexdigest()
    report["stage"] = "runtime"
    for index in range(REPEATS):
        directory = root / str(index)
        directory.mkdir(mode=0o700)
        row = {"reread": reread(binary)}
        report["runs"].append(row)
        sample(binary, directory, row)
    report["goals"] = {
        "rss_with_client_at_most_118_66_mib": all(
            row["reread"] and sum(row["rss_bytes"].values()) <= 118.66 * 1024**2
            for row in report["runs"]),
        "all_echo_p95_below_0_5_ms": all(row["echo_ms"]["p95"] < 0.5 for row in report["runs"])
    }
    report.update(stage="complete", status="passed")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--only", choices=["tests", "runtime"],
                        help="run only the workspace tests, or only the release build and runtime samples")
    parser.add_argument("--nextest", action="store_true", help="run the workspace tests with cargo-nextest")
    args = parser.parse_args()
    report = {"only": args.only, "schema": 1, "status": "failed", "stage": "metadata", "runs": [],
              "platform": platform.platform(), "arch": platform.machine(), "cpus": os.cpu_count(),
              "python": platform.python_version(), "sessions": SESSIONS,
              "not_run": ["macOS arm64", "Linux musl", "v2 compatibility", "mesh", "host reboot", "holder loss"]}
    try:
        report.update(revision=checked("git", "rev-parse", "HEAD"),
                      dirty=bool(checked("git", "status", "--porcelain")),
                      rustc=checked("rustc", "-vV"), cargo=checked("cargo", "-V"))
        with tempfile.TemporaryDirectory(dir="/tmp", prefix="p01-") as directory:
            return run(report, Path(directory), args.only, args.nextest)
    except Exception as error:
        report["error"] = str(error)
        return 1
    finally:
        print(json.dumps(report, indent=2))


if __name__ == "__main__":
    sys.exit(main())
