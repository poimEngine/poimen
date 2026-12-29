import importlib.util
from pathlib import Path
import unittest

source = Path(__file__).resolve().parents[1] / "scripts/release/candidate.py"
spec = importlib.util.spec_from_file_location("candidate", source)
candidate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(candidate)


class BetaVersionTests(unittest.TestCase):
    def test_numeric_order(self):
        self.assertLess(candidate.beta_key("0.1.0-beta.9"), candidate.beta_key("0.1.0-beta.10"))

    def test_invalid_versions(self):
        for version in ("0.1.0", "v0.1.0-beta.1", "0.1.0-beta.01", "0.1.0-rc.1"):
            with self.subTest(version=version), self.assertRaises(ValueError):
                candidate.beta_key(version)
