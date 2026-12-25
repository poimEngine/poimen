"""Black-box checks with the system SQLite holding open the old WAL."""

from contextlib import contextmanager, closing
import json
import os
from pathlib import Path
import shutil
import signal
import sqlite3
import subprocess as sp
import sys
import tempfile
import time
import unittest

BINARY = sys.argv.pop()


class Migration(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir=os.path.realpath("/tmp"), prefix="p02-")
        self.addCleanup(tmp.cleanup)
        home = Path(tmp.name)
        self.env = dict(HOME=str(home), PATH=os.defpath, XDG_STATE_HOME=str(home / "data"),
                        XDG_RUNTIME_DIR=str(home / "run"), XDG_CONFIG_HOME=str(home / "cfg"))
        self.runtime = home / "run/poimen"
        self.runtime.mkdir(parents=True, mode=0o700)
        self.state = home / "data/poimen"
        self.db = self.state / "state.db"
        self.config = home / "cfg/poimen/config.toml"
        self.config.parent.mkdir(parents=True)
        self.config.write_text("schema_version = 1\n")

    def cli(self, *args):
        return sp.check_output([BINARY, *args], env=self.env, text=True, timeout=5)

    @contextmanager
    def daemon(self):
        with sp.Popen([BINARY, "daemon"], env=self.env) as daemon:
            try:
                deadline = time.monotonic() + 5
                while sp.run([BINARY, "list"], env=self.env, capture_output=True, timeout=5).returncode:
                    self.assertIsNone(daemon.poll())
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.02)
                yield daemon
            finally:
                daemon.kill()

    def rejected(self, expected, **options):
        result = sp.run([BINARY, "daemon"], capture_output=True, text=True, timeout=5, **options)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(expected, result.stderr)

    def seed(self):
        db = sqlite3.connect(self.runtime / "state.db")
        self.addCleanup(db.close)
        db.executescript("""
            PRAGMA journal_mode=WAL;
            PRAGMA wal_autocheckpoint=0;
            CREATE TABLE agent_messages(
                id INTEGER PRIMARY KEY AUTOINCREMENT, workspace TEXT NOT NULL, from_pane TEXT NOT NULL,
                to_pane TEXT, kind TEXT NOT NULL, payload TEXT NOT NULL, created_at_ms INTEGER NOT NULL,
                acked_by_json TEXT NOT NULL DEFAULT '[]');
            PRAGMA wal_checkpoint(TRUNCATE);
            INSERT INTO agent_messages VALUES(77,'w1','w1:p1',NULL,'note','in WAL',123,'[]');
        """)
        (self.runtime / "topology.json").write_text(json.dumps(
            dict(machine_id="m0", next_session=42, next_workspace=2, next_tab=8, next_pane=9)))
        self.assertGreater((self.runtime / "state.db-wal").stat().st_size, 0)
        return db

    def start_and_stop(self, expected_id):
        sid = self.cli("start", "--", "/bin/sleep", "20").split()[0]
        try:
            self.assertEqual(sid, expected_id)
        finally:
            self.cli("stop", sid)

    def test_daemon_startup_failure_releases_its_endpoint_and_allows_retry(self):
        self.state.mkdir(parents=True)
        self.db.mkdir()
        result = sp.run([BINARY, "daemon"], env=self.env, capture_output=True, text=True, timeout=5)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("daemon listening", result.stderr)
        self.assertTrue(self.db.is_dir())
        self.assertFalse((self.runtime / "daemon.sock").exists())
        self.assertFalse((self.runtime / "daemon.auth").exists())
        self.db.rmdir()
        with self.daemon():
            self.start_and_stop("s1")

    def test_failed_holder_start_leaves_no_listener_or_temporary_metadata(self):
        for name in ("holder.auth", "meta.json.tmp", "meta.json", None):
            with self.subTest(blocked=name):
                directory = Path(self.env["HOME"]) / (name or "missing")
                directory.mkdir(mode=0o700)
                base = [BINARY, "holder", "--session", "s1", "--dir", directory,
                        "--linger-ms", "0", "--"]
                if name:
                    (directory / name).mkdir()
                program = "/usr/bin/true" if name else "/missing-poimen-program"
                result = sp.run([*base, program], env=self.env, capture_output=True, timeout=6)
                self.assertNotEqual(result.returncode, 0)
                if name:
                    (directory / name).rmdir()
                self.assertEqual(list(directory.iterdir()), [])
                sp.run([*base, "/usr/bin/true"], env=self.env, check=True, timeout=5)
                self.assertEqual(list(directory.iterdir()), [])

    def test_explicit_stop_leaves_one_private_cleanup_receipt(self):
        self.env["POIMEN_DISABLE_CGROUP_SCOPE"] = "1"
        with self.daemon():
            self.cli("start", "--", "/bin/sleep", "20")
            directory = self.runtime / "sessions/s1"
            meta = json.loads((directory / "meta.json").read_text())
            self.cli("stop", "s1")
            path = directory / "cleanup.json"
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            receipt = json.loads(path.read_text())
            self.assertEqual(receipt["session"], "s1")
            self.assertEqual(receipt["holder_pid"], meta["holder_pid"])
            self.assertEqual(receipt["child_pid"], meta["child_pid"])
            self.assertEqual(receipt["capability"]["mode"], "process_group_limited")
            self.assertIn(meta["child_pid"], receipt["reaped_pids"])
            self.assertEqual(receipt["surviving_pids"], [])
            self.assertEqual(receipt["revision"], 1)
            self.assertEqual(receipt["exit"], {"signal": 9})
            self.rejected_cli("InvalidState", "stop", "s1")
            self.assertEqual(receipt, json.loads(path.read_text()))

    def test_unpublished_stop_keeps_holder_and_reservation_for_retry(self):
        with self.daemon():
            self.cli("start", "--", "/bin/sleep", "20")
            directory = self.runtime / "sessions/s1"
            blocked = directory / "cleanup.json.tmp"
            blocked.mkdir()
            try:
                self.rejected_cli("stop unconfirmed", "stop", "s1")
                # The child has been reaped. The natural exit poll must not
                # publish that exit or retire the holder during a pending stop.
                self.assertIn("state: stopping", self.cli("inspect", "s1"))
                self.assertEqual(self.sql("SELECT state FROM session_attempts"), [("running",)])
                self.assertTrue((directory / "holder.sock").is_socket())
                self.assertFalse((directory / "cleanup.json").exists())
            finally:
                blocked.rmdir()
                self.cli("stop", "s1")
            self.assertEqual(json.loads((directory / "cleanup.json").read_text())["revision"], 1)
            self.eventually(lambda: self.sql("SELECT state FROM session_attempts") == [("released",)])

    def test_empty_topology_survives_kill_and_runtime_loss(self):
        def query(*args):
            return json.loads(self.cli(*args))
        with self.daemon():
            self.assertEqual(query("workspace", "new")["workspace"], "w1")
            self.assertEqual(query("workspace", "new")["workspace"], "w2")
            self.assertEqual(query("tab", "new", "--workspace", "w2")["tab"], "w2:t1")
            self.cli("workspace", "rename", "w1", "Docs")
            self.cli("tab", "rename", "w2:t1", "Tests")
            before = query("workspace", "list")["workspaces"]
        shutil.rmtree(self.runtime)
        with self.daemon():
            after = query("workspace", "list")["workspaces"]
            self.assertEqual(after, [
                dict(id="w1", name="Docs", tabs=[], pane_count=0),
                dict(id="w2", name=None, tabs=["w2:t1"], pane_count=0)])
            self.assertEqual(before, after)
            self.assertEqual(query("tab", "list", "--workspace", "w1")["tabs"], [])
            self.assertEqual(query("tab", "list", "--workspace", "w2")["tabs"],
                             [dict(id="w2:t1", name="Tests", workspace="w2", panes=[])])
            self.assertEqual(query("tab", "new", "--workspace", "w1")["tab"], "w1:t2")
            self.assertEqual(query("workspace", "new")["workspace"], "w3")
            sid = self.cli("start", "--tab", "w2:t1", "--", "/bin/sleep", "20").split()[0]
            try:
                self.assertEqual(query("tab", "list", "--workspace", "w2")["tabs"][0]["panes"], ["w2:p1"])
            finally:
                self.cli("stop", sid)

    def test_invalid_directory_is_not_silently_reset(self):
        with self.daemon():
            self.cli("workspace", "new")
            self.cli("workspace", "new")
            self.cli("tab", "new", "--workspace", "w1")
        path = self.state / "topology.json"
        data = json.loads(path.read_text())
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        for directory in ([dict(id=1, tabs=[1]), dict(id=2, tabs=[1])],
                          [dict(id=3, tabs=[])], [dict(id=2, tabs=[2])],
                          [dict(id=0, tabs=[])], [dict(id=1, tabs=[])] * 2):
            data["workspaces"] = directory
            original = json.dumps(data)
            path.write_text(original)
            self.rejected("invalid durable topology", env=self.env)
            self.assertEqual(path.read_text(), original)

    def test_failed_directory_write_never_publishes_phantom_targets(self):
        with self.daemon():
            self.cli("workspace", "new")
            fault = self.state / "topology.json.tmp"
            fault.mkdir()
            try:
                for args in [("workspace", "new"), ("tab", "new", "--workspace", "w1")]:
                    result = sp.run([BINARY, *args], env=self.env, capture_output=True, timeout=5)
                    self.assertNotEqual(result.returncode, 0)
                self.assertEqual(json.loads(self.cli("workspace", "list"))["workspaces"],
                                 [dict(id="w1", name=None, tabs=[], pane_count=0)])
            finally:
                fault.rmdir()
            self.assertEqual(json.loads(self.cli("workspace", "new"))["workspace"], "w3")

    def test_existing_wal_is_copied_once_and_runtime_can_disappear(self):
        original = self.seed()
        with self.daemon():
            self.assertTrue((self.runtime / "daemon.sock").is_socket())
            self.start_and_stop("s42")
            other = dict(self.env, XDG_RUNTIME_DIR=self.env["HOME"] + "/other")
            self.rejected("writer unavailable", env=other)
            self.assertEqual(self.db.stat().st_mode & 0o777, 0o600)
            self.assertEqual(self.state.stat().st_mode & 0o777, 0o700)
            self.assertEqual((self.state / "history").stat().st_mode & 0o777, 0o700)
            with closing(sqlite3.connect(self.db)) as copy:
                self.assertEqual(copy.execute("PRAGMA user_version").fetchone(), (1,))
                self.assertEqual(copy.execute("PRAGMA journal_mode").fetchone(), ("wal",))
                self.assertEqual(copy.execute("SELECT id,payload FROM agent_messages").fetchall(),
                                 [(77, "in WAL")])
        with closing(sqlite3.connect(self.state / "before-v1.db")) as backup:
            self.assertEqual(backup.execute("PRAGMA user_version").fetchone(), (0,))
            self.assertEqual(backup.execute("PRAGMA integrity_check").fetchone(), ("ok",))
            self.assertEqual(backup.execute("SELECT id,payload FROM agent_messages").fetchone(),
                             (77, "in WAL"))
        original.execute("UPDATE agent_messages SET payload='obsolete'")
        original.commit()
        original.close()
        with self.daemon():
            self.start_and_stop("s43")
        (self.state / "history/sentinel").write_text("survives")
        shutil.rmtree(self.runtime)
        with self.daemon():
            self.start_and_stop("s44")
            self.assertFalse((self.runtime / "state.db").exists())
            self.assertEqual((self.state / "history/sentinel").read_text(), "survives")
            self.assertEqual(self.config.read_text(), "schema_version = 1\n")
            with closing(sqlite3.connect(self.db)) as copy:
                self.assertEqual(copy.execute("PRAGMA integrity_check").fetchone(), ("ok",))
                self.assertEqual(copy.execute("SELECT id,payload FROM agent_messages").fetchall(),
                                 [(77, "in WAL")])

    def test_interrupted_migration_and_unsupported_schema_leave_source_intact(self):
        original = self.seed()
        original.execute("PRAGMA user_version=99")
        self.rejected("unsupported state schema", env=self.env)
        self.assertFalse(self.db.exists())
        self.assertEqual(original.execute("SELECT payload FROM agent_messages").fetchone(), ("in WAL",))
        original.execute("PRAGMA user_version=0")
        with self.daemon():
            self.start_and_stop("s42")

    def test_lost_durable_file_cannot_restore_an_obsolete_runtime(self):
        self.seed()
        with self.daemon():
            self.start_and_stop("s42")
        self.db.rename(self.state / "saved.db")
        self.rejected("durable state missing", env=self.env)
        self.assertFalse(self.db.exists())

    def test_link_cannot_redirect_the_copy(self):
        self.state.mkdir(parents=True)
        self.db.symlink_to(self.config)
        self.rejected("unsafe state file", env=self.env)
        self.assertEqual(self.config.read_text(), "schema_version = 1\n")

    def test_fallback_and_isolated_runtime(self):
        self.env.pop("XDG_STATE_HOME")
        with self.daemon():
            self.start_and_stop("s1")
        state = Path(self.env["HOME"]) / ".local/state/poimen"
        self.assertTrue((state / "state.db").is_file())
        self.env["POIMEN_RUNTIME_DIR"] = self.env["HOME"] + "/custom"
        with self.daemon():
            self.start_and_stop("s1")
        self.assertEqual(len(list((state / "instances").glob("*/state.db"))), 1)


    def eventually(self, condition):
        until = time.monotonic() + 6
        while not condition():
            self.assertLess(time.monotonic(), until, "condition did not converge")
            time.sleep(.02)

    def sql(self, query):
        with closing(sqlite3.connect(self.db)) as db:
            return db.execute(query).fetchall()

    def rejected_cli(self, reason, *args):
        reply = sp.run([BINARY, *args], env=self.env, text=True, capture_output=True, timeout=6)
        self.assertNotEqual(reply.returncode, 0)
        self.assertIn(reason, reply.stderr)

    def gate(self):
        # Pause between exec of the detached process and holder startup without
        # introducing a production fault-injection flag or changing its PID.
        gate = Path(self.env["HOME"]) / "proceed"
        wrapper = gate.with_name("setsid")
        wrapper.write_text("""#!/usr/bin/env python3
import os, sys, time
from pathlib import Path
os.setsid()
gate = Path(__file__).with_name("proceed")
until = time.monotonic() + 15
while not gate.exists():
    if time.monotonic() >= until:
        sys.exit(1)
    time.sleep(.01)
os.execv(sys.argv[1], sys.argv[1:])
""")
        wrapper.chmod(0o700)
        self.env["PATH"] = str(gate.parent) + ":" + os.defpath
        self.env["POIMEN_MEMORY_BUDGET_MIB"] = "256"
        return gate

    def request(self):
        return ["start", "--request-id", "build-1", "--", "/bin/sh", "-c",
                'echo $$ >> "$HOME/starts"; exec /bin/sleep 20']

    def bound(self):
        return self.sql("SELECT holder_pid FROM session_attempts WHERE state='spawned'")

    def assert_released_once(self):
        self.eventually(lambda: self.sql("SELECT state FROM session_attempts") == [("released",)])
        self.assertEqual(self.sql("""SELECT count(*) FROM event_log WHERE entity='session_attempts'
                                 AND json_extract(body,'$.state')='released'"""), [(1,)])

    def test_crash_after_pty_before_receipt(self):
        gate = self.gate()
        starts = gate.with_name("starts")
        with self.daemon() as daemon, sp.Popen([BINARY, *self.request()], env=self.env,
                                               stderr=sp.DEVNULL) as client:
            self.eventually(self.bound)
            holder, = self.bound()[0]
            # Hold the writer across the actual shell start. The daemon cannot
            # commit the receipt until after the crash.
            with closing(sqlite3.connect(self.db)) as writer:
                writer.execute("BEGIN IMMEDIATE")
                gate.touch()
                self.eventually(lambda: starts.exists() and starts.read_text().strip())
                self.assertEqual(self.sql("SELECT status FROM create_requests"), [("in_flight",)])
                daemon.kill()
                daemon.wait(timeout=3)
            self.assertNotEqual(client.wait(timeout=3), 0)
        child = int(starts.read_text())
        for _ in range(2):
            with self.daemon():
                # The shell can write the marker before its holder publishes
                # metadata. An early retry may be ambiguous, never a new launch.
                retry = sp.run([BINARY, *self.request()], env=self.env, text=True,
                               capture_output=True, timeout=5)
                if retry.returncode:
                    self.assertIn("AmbiguousRecovery", retry.stderr)
                    self.eventually(lambda: self.sql("SELECT status FROM create_requests") == [("completed",)])
                else:
                    self.assertIn(f"s1 (pid {child}, state running", retry.stdout)
                self.assertIn(f"s1 (pid {child}, state running", self.cli(*self.request()))
                self.assertEqual(self.sql("SELECT holder_pid,child_pid FROM session_attempts"),
                                 [(holder, child)])
                self.rejected_cli("IdempotencyConflict", *self.request()[:-1], "exit 4")
        self.assertEqual(starts.read_text().split(), [str(child)])
        with self.daemon():
            self.cli("stop", "s1")
            self.assert_released_once()
        with self.daemon():
            self.rejected_cli("AmbiguousRecovery", *self.request())
            self.assert_released_once()
            self.assertEqual(self.sql("SELECT count(*) FROM event_log WHERE body LIKE '%/starts%'"), [(0,)])

    def test_timeout_preserves_reservation_until_late_hello(self):
        gate = self.gate()
        with self.daemon():
            self.rejected_cli("AmbiguousRecovery", *self.request())
            self.assertEqual(len(self.bound()), 1)
            self.assertIn("starting", self.cli("list"))
        with self.daemon():
            self.rejected_cli("AmbiguousRecovery", *self.request())
            self.rejected_cli("ResourceCapacity", "start", "--", "/usr/bin/true")
            self.rejected_cli("InvalidState", "stop", "s1")
            gate.touch()
            self.eventually(lambda: self.sql("SELECT status FROM create_requests") == [("completed",)])
            self.assertIn("state running", self.cli(*self.request()))
            self.assertEqual(len(gate.with_name("starts").read_text().split()), 1)
            self.cli("stop", "s1")
            self.assert_released_once()
            self.start_and_stop("s2")

    def test_panel_list_waits_for_child_identity_during_recovery(self):
        home = Path(self.env["HOME"])
        script = """
while [ ! -e "$HOME/query" ]; do sleep .02; done
touch "$HOME/querying"
"$1" list > "$HOME/result" 2>&1
touch "$HOME/replied"
exec /bin/sleep 15
"""
        with self.daemon():
            self.cli("start", "--", "/bin/sh", "-c", script, "panel", str(Path(BINARY).resolve()))
        meta = self.runtime / "sessions/s1/meta.json"
        identity = json.loads(meta.read_text())
        meta.write_text(json.dumps(dict(identity, child_pid=os.getpid())))
        with self.daemon():
            self.assertIn("starting", self.cli("list"))
            (home / "query").touch()
            self.eventually((home / "querying").exists)
            # The ordinary panel's List must wait, while the independent
            # operator can still diagnose the interrupted start.
            time.sleep(.2)
            self.assertIn("starting", self.cli("list"))
            self.assertFalse((home / "replied").exists())
            meta.write_text(json.dumps(identity))
            self.eventually((home / "replied").exists)
            self.assertIn("running", (home / "result").read_text())
            self.cli("stop", "s1")

    def test_pending_receipt_preserves_live_directory_until_child_matches(self):
        gate = self.gate()
        gate.touch()
        with self.daemon():
            self.cli(*self.request())
        meta = self.runtime / "sessions/s1/meta.json"
        identity = json.loads(meta.read_text())
        meta.write_text(json.dumps(dict(identity, child_pid=os.getpid())))
        with self.daemon():
            self.assertIn("starting", self.cli("list"))
            self.assertTrue(meta.is_file())
            self.rejected_cli("AmbiguousRecovery", *self.request())
            self.rejected_cli("InvalidState", "stop", "s1")
            self.assertEqual(self.sql("SELECT state FROM session_attempts"), [("running",)])
            meta.write_text(json.dumps(identity))
            self.eventually(lambda: "running" in self.cli("list"))
            self.assertIn(f"pid {identity['child_pid']},", self.cli(*self.request()))
            self.cli("stop", "s1")
            self.assert_released_once()

    def test_pid_reuse_with_valid_socket_is_never_adopted_or_stopped(self):
        gate = self.gate()
        gate.touch()
        with self.daemon():
            self.cli(*self.request())
        meta = self.runtime / "sessions/s1/meta.json"
        identity = json.loads(meta.read_text())
        # Simulate the same numeric PID pointing to an unrelated generation.
        # Even a complete, otherwise valid HELLO/Status must not resurrect it.
        with closing(sqlite3.connect(self.db)) as writer:
            writer.execute("UPDATE session_attempts SET birth='prior-boot:1'")
            writer.commit()
        try:
            for _ in range(2):
                with self.daemon():
                    self.assertNotIn("s1", self.cli("list"))
                    self.rejected_cli("UnknownSession", "stop", "s1")
                    self.rejected_cli("AmbiguousRecovery", *self.request())
                    self.assertEqual(json.loads(meta.read_text()), identity)
                    self.assert_released_once()
                    os.kill(identity["child_pid"], 0)
        finally:
            # Release our own fixture via the original shell's bounded lifetime.
            if meta.exists() and json.loads(meta.read_text()) == identity:
                os.kill(identity["child_pid"], 15)

    def test_lost_holder_is_not_shown_as_live_or_recreated(self):
        command = ["start", "--request-id", "lost", "--", "/bin/sleep", "8"]
        with self.daemon():
            self.cli(*command)
            info = dict(line.split(": ", 1) for line in self.cli("inspect", "s1").splitlines())
            self.assertEqual(info["state"], "running")
            os.kill(int(info["holder_pid"]), signal.SIGKILL)
            self.eventually(lambda: "state: failed" in self.cli("inspect", "s1"))
            self.assertNotIn("child_pid:", self.cli("inspect", "s1"))
            self.assertNotIn(info["child_pid"], self.cli("list"))
            self.rejected_cli("InvalidState", "attach", "s1")
            self.assert_released_once()
        with self.daemon():
            self.assertNotIn("s1", self.cli("list"))
            self.rejected_cli("AmbiguousRecovery", *command)
            self.assert_released_once()

    def test_disconnected_waiter_and_unobserved_exit(self):
        self.env["POIMEN_MEMORY_BUDGET_MIB"] = "256"
        with self.daemon():
            self.cli("start", "--", "/bin/sleep", "20")
            with sp.Popen([BINARY, *self.request()], env=self.env, stderr=sp.DEVNULL) as client:
                self.eventually(lambda: self.sql("SELECT * FROM capacity_queue"))
                client.kill()
                client.wait(timeout=3)
            self.cli("stop", "s1")
            self.eventually(lambda: not self.sql("SELECT * FROM capacity_queue"))
            self.assertFalse(self.sql("SELECT * FROM create_requests"))
            self.assertEqual(self.sql("SELECT count(*) FROM session_attempts"), [(1,)])
            self.assertIn("s2 ", self.cli("start", "--", "/usr/bin/true"))
            self.eventually(lambda: self.sql("SELECT count(*) FROM session_attempts WHERE state='released'") == [(2,)])

    def test_recover_capacity_ticket_only_with_same_request(self):
        self.env["POIMEN_MEMORY_BUDGET_MIB"] = "256"
        with self.daemon() as daemon:
            self.cli("start", "--", "/bin/sleep", "20")
            with sp.Popen([BINARY, *self.request()], env=self.env, stderr=sp.DEVNULL) as client:
                self.eventually(lambda: self.sql("SELECT * FROM capacity_queue"))
                ticket = self.sql("SELECT attempt_uid FROM capacity_queue")
                daemon.kill()
                daemon.wait(timeout=3)
                self.assertNotEqual(client.wait(timeout=3), 0)
        with self.daemon():
            self.rejected_cli("IdempotencyConflict", *self.request()[:-1], "exit 4")
            self.cli("stop", "s1")
            self.assertIn("s2 ", self.cli(*self.request()))
            self.assertEqual(self.sql("SELECT attempt_uid FROM session_attempts WHERE session_id=2"), ticket)
            self.assertFalse(self.sql("SELECT * FROM capacity_queue"))
            self.cli("stop", "s2")


if __name__ == "__main__":
    unittest.main()
