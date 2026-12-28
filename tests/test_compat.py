"""Compatibility policy at the pull-request boundary. No GitHub token required."""
from pathlib import Path
import os
import runpy
import subprocess as sp
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/check/compat"
verify = runpy.run_path(SCRIPT)["verify_version"]


class Compatibility(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.addCleanup(os.chdir, Path.cwd())
        os.chdir(tmp.name)
        self.git("init", "-q")
        self.git("config", "user.email", "fixture@example.invalid")
        self.git("config", "user.name", "Fixture")
        self.version = Path("tests/fixtures/compat/version")
        self.version.parent.mkdir(parents=True)
        self.version.write_text("1\n")
        self.fixture = Path("tests/fixtures/config/old.toml")
        self.fixture.parent.mkdir()
        self.fixture.write_text("schema_version = 1\n")
        self.commit()
        self.base = self.git("rev-parse", "HEAD")

    def git(self, *args):
        return sp.check_output(["git", *args], text=True).strip()

    def commit(self):
        self.git("add", ".")
        self.git("commit", "-qm", "fixture")

    def test_additive_example_keeps_baseline(self):
        self.fixture.with_name("another.toml").write_text("schema_version = 1\n")
        self.commit()
        self.assertEqual(verify(self.base), 1)

    def test_break_requires_version_and_migration(self):
        self.fixture.unlink()
        self.commit()
        with self.assertRaisesRegex(SystemExit, "Protected fixtures"):
            verify(self.base)
        self.version.write_text("2\n")
        self.commit()
        with self.assertRaisesRegex(SystemExit, "Missing"):
            verify(self.base)
        note = Path("docs/protocol/migrations/compat-2.md")
        note.parent.mkdir(parents=True)
        note.write_text("## Decision\nRetire v1.\n## Migration\nUpgrade first.\n")
        self.commit()
        with self.assertRaisesRegex(SystemExit, "Rollback"):
            verify(self.base)
        note.write_text(note.read_text() + "## Rollback\nRestore v1.\n")
        self.commit()
        self.assertEqual(verify(self.base), 2)

    def test_wrong_candidate_cannot_produce_a_pass(self):
        result = sp.run([SCRIPT, "--head", "0" * 40], capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Incorrect candidate revision", result.stderr)

    def test_fork_job_is_read_only_and_required(self):
        text = (ROOT / ".github/workflows/ci.yml").read_text()
        # The same unconditional pull_request job covers same-repo and fork PRs.
        self.assertIn("\n  pull_request:\n", text)
        self.assertNotIn("\n  pull_request_target:", text)
        job = text.split("\n  compatibility:\n")[1].split("\n  checks:")[0]
        self.assertIn("permissions:\n      contents: read", job)
        self.assertIn("persist-credentials: false", job)
        self.assertIn("ref: ${{ github.event.pull_request.head.sha || github.sha }}", job)
        self.assertIn('scripts/check/compat --base "$BASE_SHA" --head "$HEAD_SHA"', job)
        for token in ("secrets.", "write", "if:", "GITHUB_TOKEN"):
            self.assertNotIn(token, job)
        self.assertIn("needs: [checks, baseline, compatibility]", text)
        self.assertIn('test "${{ needs.compatibility.result }}" = "success"', text)
