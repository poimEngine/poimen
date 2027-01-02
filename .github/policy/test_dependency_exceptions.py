"""Exception owners and expiry, plus the real deny.toml against an offline GPL fixture."""
from datetime import date
import os
from pathlib import Path
import shutil
import subprocess
import unittest

import dependency_exceptions as policy

DENY = {"licenses": {"exceptions": [{"crate": "a@1.0.0", "allow": ["Unlicense"]}]},
        "advisories": {"ignore": [{"id": "RUSTSEC-2000-0001", "reason": "x"}]}}
TODAY = date(2027, 1, 1)


def record(**extra):
    base = dict(crate="a@1.0.0", license="Unlicense", reason="why", owner="me", expires=TODAY)
    return base | extra


class Exceptions(unittest.TestCase):
    def registry(self, *records):
        advisory = dict(advisory="RUSTSEC-2000-0001", reason="why", owner="me", expires=TODAY)
        return {"exception": [advisory, *records]}

    def test_owned_and_current_exceptions_pass(self):
        self.assertEqual(policy.check(DENY, self.registry(record()), TODAY), [])

    def test_an_expired_exception_fails_and_names_its_owner(self):
        errors = policy.check(DENY, self.registry(record(expires=date(2026, 12, 31))), TODAY)
        self.assertEqual(errors, ["a@1.0.0 Unlicense: expired on 2026-12-31, owner me"])

    def test_an_exception_without_owner_or_expiry_fails(self):
        errors = policy.check(DENY, self.registry(record(owner="", expires=None)), TODAY)
        self.assertEqual(errors, ["a@1.0.0 Unlicense: missing owner, expires"])

    def test_a_text_date_is_refused(self):
        errors = policy.check(DENY, self.registry(record(expires="2027-06-30")), TODAY)
        self.assertEqual(errors, ["a@1.0.0 Unlicense: expires must be a TOML date"])

    def test_an_exception_missing_from_the_registry_fails(self):
        errors = policy.check(DENY, self.registry(), TODAY)
        self.assertEqual(errors, ["a@1.0.0 Unlicense: license exception in deny.toml has no owner or expiry"])

    def test_a_leftover_entry_fails(self):
        errors = policy.check(DENY, self.registry(record(), record(crate="b@2.0.0")), TODAY)
        self.assertEqual(errors, ["b@2.0.0 Unlicense: entry has no matching exception in deny.toml"])

    def test_the_repository_registry_is_complete_and_current(self):
        self.assertEqual(policy.main(), 0)


class Fixture(unittest.TestCase):
    def test_the_policy_rejects_a_gpl_dependency_offline(self):
        deny = shutil.which("cargo-deny")
        if not deny:
            if os.environ.get("REQUIRE_CARGO_DENY"):
                self.fail("cargo-deny is required for this check")
            self.skipTest("cargo-deny is not installed")
        root = policy.ROOT
        run = subprocess.run(
            [deny, "deny", "--manifest-path", root / ".github/policy/fixtures/deny/Cargo.toml",
             "--config", root / "deny.toml", "--offline", "--locked", "check", "licenses"],
            capture_output=True, text=True, timeout=120)
        self.assertNotEqual(run.returncode, 0, run.stderr)
        self.assertIn("error[rejected]", run.stderr)
        self.assertIn("GPL-3.0-only", run.stderr)


if __name__ == "__main__":
    unittest.main()
