import subprocess
import tempfile
import unittest
from unittest.mock import patch
from pr_policy import check_notes, classify, validate

class PullRequestPolicy(unittest.TestCase):
    def test_titles_and_notes(self):
        self.assertEqual(classify("🐛 Fix: Restore the session"), "fix")
        for title in ("Fix: Restore the session", "🐛 Fix: "):
            with self.assertRaises(ValueError):
                classify(title)
        check_notes("## Features\r\n- None\r\n## Fixes\r\n- Restore sessions (#3)")
        for body in ("## Fixes\n- Correct a bug", "## Features\n- None\n## Fixes\n- None",
                     "## Features\n- TODO\n## Fixes\n- None"):
            with self.assertRaises(ValueError):
                check_notes(body)

    def test_topic_history(self):
        with tempfile.TemporaryDirectory() as folder:
            def git(*args):
                return subprocess.check_output(["git", "-C", folder, *args], text=True).strip()
            git("init", "-q", "-b", "main")
            def commit(msg):
                git("-c", "user.name=Fixture", "-c", "user.email=test@example.invalid",
                    "commit", "-qm", msg, "--allow-empty")
                return git("rev-parse", "HEAD")
            main = commit("production")
            git("update-ref", "refs/remotes/origin/main", main)
            git("switch", "-qc", "staging")
            stage = commit("integration")
            git("switch", "-qc", "wrong")
            wrong = commit("topic from staging")
            git("switch", "-qc", "topic", main)
            topic = commit("topic from main")
            git("-c", "user.name=Fixture", "-c", "user.email=test@example.invalid",
                "merge", "--no-ff", "-qm", "resolve with staging", stage)
            integrated = git("rev-parse", "HEAD")
            real = subprocess.check_output
            with patch("pr_policy.subprocess.check_output", side_effect=lambda args, **kw: real(args, cwd=folder, **kw)):
                def check(head):
                    validate({"title": "🧪 Test: Cover history", "base": {"ref": "staging", "sha": stage},
                              "head": {"sha": head}})
                check(topic)
                check(integrated)
                with self.assertRaises(ValueError):
                    check(wrong)
