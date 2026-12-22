"""Black-box checks with the system SQLite holding open the old WAL."""

from contextlib import contextmanager, closing
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess as sp
import sys
import tempfile
import time
import unittest

BINARY = sys.argv.pop()


class Migration(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir="/tmp", prefix="p02-")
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
                yield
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


if __name__ == "__main__":
    unittest.main()
