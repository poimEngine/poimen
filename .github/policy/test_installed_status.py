import json
from pathlib import Path
import subprocess
import unittest


POLICY = Path(__file__).with_name("installed_status.jq")
BOT = "poimengine-installed-product[bot]"
TUPLE = "Installed product " + "a" * 40
VALID = {
    "context": "Poimen / installed beta",
    "state": "success",
    "creator": {"type": "Bot", "login": BOT},
    "description": TUPLE,
    "target_url": "https://github.com/poimEngine/poimen-dist/actions/runs/123",
}


def accepted(pages):
    result = subprocess.run(
        ["jq", "-e", "--arg", "bot", BOT, "--arg", "tuple", TUPLE, "-f", str(POLICY)],
        input=json.dumps(pages), text=True, capture_output=True, check=False,
    )
    return result.returncode == 0


class InstalledStatusTests(unittest.TestCase):
    def test_finds_status_after_unrelated_contexts(self):
        self.assertTrue(accepted([[dict(VALID, context="Other")], [VALID]]))

    def test_missing_context(self):
        self.assertFalse(accepted([[]]))

    def test_rejects_invalid_latest_status_even_after_a_previous_success(self):
        for change in (
            {"state": "failure"},
            {"state": "pending"},
            {"creator": None},
            {"creator": {"login": BOT, "type": "User"}},
            {"creator": {"login": "other[bot]", "type": "Bot"}},
            {"description": "Installed product " + "b" * 40},
            {"target_url": "https://github.com/other/repo/actions/runs/123"},
        ):
            with self.subTest(change=change):
                self.assertFalse(accepted([[dict(VALID, **change)], [VALID]]))
