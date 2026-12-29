"""Run against either release binary, optionally inside a delegated memory unit."""

from contextlib import closing
import json
import os
from pathlib import Path
import signal
import sqlite3
import subprocess as sp
import sys
import tempfile
import time
import unittest

BINARY = os.path.abspath(sys.argv.pop())
SLEEP = ("--", "/bin/sleep", "20")


class Admission(unittest.TestCase):
    def launch(self, budget=2048):
        tmp = tempfile.TemporaryDirectory(dir=os.path.realpath("/tmp"), prefix="pa-")
        self.addCleanup(tmp.cleanup)
        home = Path(tmp.name)
        self.env = dict(HOME=str(home), PATH=str(home) + ":" + os.defpath, XDG_STATE_HOME=str(home / "data"),
                        XDG_RUNTIME_DIR=str(home / "run"), XDG_CONFIG_HOME=str(home / "cfg"),
                        POIMEN_MEMORY_BUDGET_MIB=str(budget), POIMEN_ADMISSION_LOG="1")
        self.db = home / "data/poimen/state.db"
        self.log = home / "trace"
        with self.log.open("wb") as stream:
            daemon = sp.Popen([BINARY, "daemon"], env=self.env, stderr=stream)
        self.addCleanup(self.cleanup_daemon, daemon)
        self.until(lambda: self.run_cli("list").returncode == 0)

    def cleanup_daemon(self, daemon):
        try:
            if daemon.poll() is None and self.db.exists():
                for (n,) in self.rows("SELECT session_id FROM session_attempts WHERE state='running'"):
                    self.run_cli("stop", f"s{n}")
        finally:
            daemon.kill()
            daemon.wait(timeout=5)

    def run_cli(self, *args):
        return sp.run([BINARY, *args], env=self.env, capture_output=True, timeout=5, text=True)

    def cli(self, *args):
        result = self.run_cli(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def rows(self, sql):
        with closing(sqlite3.connect(self.db, timeout=1)) as db:
            return db.execute(sql).fetchall()

    def until(self, condition):
        end = time.monotonic() + 4
        while not condition():
            self.assertLess(time.monotonic(), end)
            time.sleep(.005)

    def events(self):
        return [json.loads(line) for line in self.log.read_text().splitlines()
                if line.startswith('{') and '"admission"' in line]

    def start(self, key):
        p = sp.Popen([BINARY, "start", "--request-id", key, *SLEEP], env=self.env,
                     stdout=sp.PIPE, stderr=sp.PIPE, text=True)
        self.addCleanup(p.communicate, timeout=4)
        return p

    def test_zero_and_malformed_budgets_never_grant_a_first_start(self):
        for budget in (0, "invalid"):
            with self.subTest(budget=budget):
                self.launch(budget)
                result = self.run_cli("start", *SLEEP)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("resource_capacity", result.stderr)
                self.assertFalse(self.rows("SELECT 1 FROM session_attempts"))
                self.assertFalse(self.rows("SELECT 1 FROM capacity_queue"))

    def test_role_reservation_depends_on_the_calling_panel(self):
        self.launch()
        home = Path(self.env["HOME"])
        vendor = home / "claude"
        vendor.write_text('#!/bin/sh\nprintf "%s" "$POIMEN_ROLE" > "$HOME/role"\nexec /bin/sleep 20\n')
        vendor.chmod(0o700)
        # Both invocations send the built-in brain role. Only the authenticated
        # operator is entitled to ask for its configured lead reservation.
        self.cli("start", "--", "/bin/sh", "-c",
                 'cd "$HOME" && "$1" spawn brain --no-prompt-paste >result 2>&1',
                 "panel", BINARY)
        role = home / "role"
        self.until(lambda: role.exists() and role.read_text() == "brain")
        reservation = "SELECT role, bytes FROM session_attempts ORDER BY session_id DESC LIMIT 1"
        self.assertEqual(self.rows(reservation), [("active", 128 << 20)])
        self.cli("stop", "s2")
        sp.run([BINARY, "spawn", "brain", "--no-prompt-paste"], env=self.env, cwd=home,
               check=True, capture_output=True, timeout=5)
        self.assertEqual(self.rows(reservation), [("lead", 256 << 20)])

    def test_slow_holder_does_not_block_waiter_registration_or_cancellation(self):
        self.launch()
        self.cli("start", *SLEEP)
        holder, = self.rows("SELECT holder_pid FROM session_attempts")[0]
        os.kill(holder, signal.SIGSTOP)
        try:
            started = time.monotonic()
            first = self.start("first")
            tickets = lambda: self.rows("SELECT request_id FROM capacity_queue ORDER BY position")
            self.until(lambda: tickets() == [("first",)])
            elapsed = (time.monotonic() - started) * 1000
            second = self.start("second")
            self.until(lambda: tickets() == [("first",), ("second",)])
            second.kill()
            second.wait(timeout=3)
            self.until(lambda: tickets() == [("first",)])
            self.assertIn("s1", self.cli("list"))
            _, error = first.communicate(timeout=3)
            self.assertIn("resource_capacity", error)
            self.assertEqual(self.rows("SELECT count(*) FROM session_attempts"), [(1,)])
            print(f"first ticket visible after {elapsed:.2f} ms", flush=True)
        finally:
            os.kill(holder, signal.SIGCONT)
        self.assertIn("s2 ", self.cli("start", *SLEEP))
        self.assertFalse(tickets())
        self.assertTrue(any(event["reason"] == "holder unavailable" for event in self.events()))

    def test_one_slot_failure_exit_and_retry(self):
        self.launch(256)
        self.assertNotEqual(self.run_cli("start", "--", "/no/such/program").returncode, 0)
        self.until(lambda: self.rows("SELECT state FROM session_attempts") == [("released",)])
        children = [self.start(key) for key in ("first", "second")]
        results = [child.communicate(timeout=4) for child in children]
        self.assertEqual(sorted(child.returncode == 0 for child in children), [False, True])
        self.assertEqual(sum("resource_capacity" in err for _, err in results), 1)
        winner = next(out.split()[0] for out, _ in results if out)
        self.cli("stop", winner)
        # A slow disk can use up the time to admit it, and that refusal says to try again.
        end = time.monotonic() + 20
        while "resource_capacity" in (last := self.run_cli("start", *SLEEP)).stderr:
            self.assertLess(time.monotonic(), end, last.stderr)
        self.assertIn("s3 ", last.stdout, last.stderr)
        self.assertFalse(self.rows("SELECT 1 FROM capacity_queue"))

    def test_a_slow_store_is_not_blamed_on_another_request(self):
        self.launch()
        # Holding the write lock stands for a disk that stalls past the time to admit.
        with closing(sqlite3.connect(self.db, isolation_level=None)) as db:
            db.execute("BEGIN IMMEDIATE")
            waiting = self.start("only")
            time.sleep(1.5)
            db.execute("ROLLBACK")
            _, error = waiting.communicate(timeout=4)
        self.assertIn("resource_capacity (too slow to measure)", error)
        self.assertFalse(self.rows("SELECT 1 FROM capacity_queue"))
        self.assertIn("s1 ", self.cli("start", *SLEEP))

    def test_reuse_expiry_and_near_limit(self):
        # Three sessions reserve 512 MiB and the daemon and holders charge their
        # own RSS to the budget. 576 leaves them 64 MiB, and a fourth (640) never fits.
        self.launch(576)
        for _ in range(3):
            self.cli("start", *SLEEP)
        self.assertNotEqual(self.run_cli("start", "--", "/bin/echo", "private-arg").returncode, 0)
        self.assertNotIn("private-arg", self.log.read_text())
        events = self.events()
        self.assertTrue(any(e["reason"] == "budget" for e in events), events)
        for e in events:
            self.assertIn("wait_ms", e)
            self.assertIn("sample_age_ms", e)
            if e["outcome"] == "reserved":
                self.assertLess(e["sample_age_ms"], 100)
        self.assertTrue(any(e["wait_ms"] >= 100 for e in events))
        print("observations", json.dumps(events), flush=True)


if __name__ == "__main__":
    unittest.main()
