"""Black-box checks against the public or composed Poimen executable."""

from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import time
import unittest

BINARY = os.path.abspath(sys.argv.pop())
PYTHON = sys.executable
PARALLEL = ("--workers", "2", "--max-concurrent", "2")
PROBE = """
import os, time, sys
def mark(event):
    with open(sys.argv[1], 'a') as f:
        print(event, os.getpid(), os.environ['POIMEN_VALIDATION_WORKERS'],
              os.environ['CARGO_BUILD_JOBS'], os.environ['RUST_TEST_THREADS'], file=f)
mark('start')
time.sleep(.18)
mark('end')
"""


class SharedLimits(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(dir="/tmp", prefix="valid-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.runtime = self.root / "run"
        self.runtime.mkdir(mode=0o700)
        self.env = dict(HOME=str(self.root), PATH=os.defpath,
                        XDG_RUNTIME_DIR=str(self.runtime), XDG_CONFIG_HOME=str(self.root / "cfg"))
        self.jobs = self.runtime / "poimen-validation-v1"
        self.source = self.root / "source"
        self.source.write_text("original")
        self.marker = self.root / "started"

    def start(self, command, options=(), cwd=None, timeout=8000):
        proc = sp.Popen([BINARY, "validate", "--input", str(self.source), "--timeout-ms",
                         str(timeout), *options, "--", *command], cwd=cwd or self.root,
                        stdout=sp.PIPE, stderr=sp.PIPE, text=True, env=self.env)
        self.addCleanup(self.cleanup_proc, proc)
        return proc

    @staticmethod
    def cleanup_proc(proc):
        if proc.poll() is None:
            proc.kill()
        proc.communicate(timeout=5)

    def finish(self, proc, expected="passed"):
        out, err = proc.communicate(timeout=12)
        self.assertNotIn("sensitive-test-string", out + err)
        self.assertEqual(proc.returncode == 0, expected == "passed", (out, err))
        result = json.loads(out)
        self.assertEqual(result["outcome"], expected, (out, err))
        return result

    def until(self, condition):
        end = time.monotonic() + 4
        while not condition():
            self.assertLess(time.monotonic(), end)
            time.sleep(.01)

    def test_seven_jobs_from_four_clients_share_limits_and_workers(self):
        for opts, expected in [(PARALLEL, 2), (("--strict",), 1)]:
            events = self.root / f"events-{expected}"
            def launch(i):
                folder = self.root / f"work-{i}-{expected}"
                folder.mkdir()
                p = self.start([PYTHON, "-c", PROBE, str(events)], opts, cwd=folder)
                return self.finish(p)
            with ThreadPoolExecutor(max_workers=4) as pool:
                results = list(pool.map(launch, range(7)))
            active, peak = set(), 0
            lines = events.read_text().splitlines()
            self.assertEqual(len(lines), 14)
            for record in lines:
                event, pid, *workers = record.split()
                self.assertEqual(workers, [str(expected)] * 3)
                if event == "start":
                    active.add(pid)
                else:
                    active.remove(pid)
                peak = max(peak, len(active))
            self.assertEqual(peak, expected)
            self.assertFalse(active)
            self.assertTrue(any(r["queue_ms"] > 0 and r["wait_reason"] for r in results))
            print("peak", peak, "jobs", len(results), "cleanup", results[0]["cleanup"], flush=True)

    def blocker(self):
        p = self.start([PYTHON, "-c", "import time,os;open('started','w').write(str(os.getpid()));time.sleep(20)"], PARALLEL)
        self.until(lambda: self.marker.exists() and self.marker.stat().st_size)
        return p

    def test_replaced_input_after_wait_and_abrupt_launcher_exit(self):
        blocker = self.blocker()
        pid = int(self.marker.read_text())
        waiting = self.start(["/usr/bin/touch", "unexpected"], ("--exclusive", *PARALLEL))
        self.until(lambda: len(list(self.jobs.glob("*.job"))) == 2)
        replacement = self.root / "other"
        replacement.write_text(self.source.read_text())
        replacement.replace(self.source)
        blocker.kill()
        blocker.wait(timeout=3)
        report = self.finish(waiting, "input_changed")
        self.assertEqual(report["wait_reason"], "Exclusive")
        self.assertFalse((self.root / "unexpected").exists())
        self.until(lambda: not Path(f"/proc/{pid}").exists())
        self.finish(self.start(["/bin/true"], ("--strict",)))

    def test_queue_cancel_and_queue_deadline_never_start_the_command(self):
        blocker = self.blocker()
        proc = self.start(["/usr/bin/touch", "unexpected"], ("--strict",))
        self.until(lambda: len(list(self.jobs.glob("*.job"))) == 2)
        proc.terminate()
        proc.wait(timeout=3)
        self.until(lambda: len(list(self.jobs.glob("*.job"))) == 1)
        self.finish(self.start(["/usr/bin/touch","unexpected"], ("--strict",), timeout=200), "timeout")
        blocker.kill()
        blocker.communicate(timeout=4)
        self.finish(self.start(["/bin/true"]))
        self.assertFalse((self.root / "unexpected").exists())

    def test_timeout_removes_descendants_and_keeps_sibling_alive(self):
        with sp.Popen(["/bin/sleep","10"]) as canary:
            try:
                code = ("import os,subprocess,time; child=subprocess.Popen(['/bin/sleep','15']);"
                        "open('pids','w').write(f'{os.getpid()} {child.pid}');time.sleep(15)")
                report = self.finish(self.start([PYTHON,"-c",code], timeout=600), "timeout")
                self.assertIn(report["cleanup"], ("process_group_limited","cgroup_v2_delegated"))
                for pid in (self.root / "pids").read_text().split():
                    self.until(lambda: self.gone(pid))
                self.assertIsNone(canary.poll())
                self.finish(self.start(["/bin/true"]))
            finally:
                canary.terminate()

    def test_fallback_reaps_group_after_leader_exits(self):
        self.env["POIMEN_DISABLE_CGROUP_SCOPE"] = "1"
        code = ("import subprocess;child=subprocess.Popen(['/bin/sleep','15']);"
                "open('survivor','w').write(str(child.pid))")
        report = self.finish(self.start([PYTHON, "-c", code]))
        self.assertEqual(report["cleanup"], "process_group_limited")
        pid = (self.root / "survivor").read_text()
        self.until(lambda: self.gone(pid))
        self.finish(self.start(["/bin/true"]))

    @staticmethod
    def gone(pid):
        try:
            return Path(f"/proc/{pid}/stat").read_text().split()[2] == "Z"
        except (FileNotFoundError, ProcessLookupError):
            return True

    def test_job_failure_preserves_exit_code_and_does_not_log_command(self):
        p = self.start(["/bin/sh","-c","echo sensitive-test-string >&2; exit 17"])
        result = self.finish(p, "failed")
        self.assertEqual(result["exit_code"], 17)
        self.finish(self.start(["/bin/true"]))

    def test_links_permissions_and_non_regular_locks_are_refused(self):
        other = self.root / "other"
        other.mkdir(mode=0o700)
        self.jobs.symlink_to(other)
        self.finish(self.start(["/bin/true"]), "unsafe_runtime")
        self.jobs.unlink()
        self.jobs.mkdir(mode=0o700)
        lock = self.jobs / "gate"
        lock.symlink_to(self.source)
        self.finish(self.start(["/bin/true"]), "unsafe_runtime")
        lock.unlink()
        os.mkfifo(lock, mode=0o600)
        self.finish(self.start(["/bin/true"]), "unsafe_runtime")
        lock.unlink()
        self.source.chmod(0o600)
        os.link(self.source, lock)
        self.finish(self.start(["/bin/true"]), "unsafe_runtime")
        lock.unlink()
        lock.touch()
        lock.chmod(0o644)
        self.finish(self.start(["/bin/true"]), "unsafe_runtime")
        self.assertEqual(self.source.read_text(), "original")


if __name__ == "__main__":
    unittest.main()
