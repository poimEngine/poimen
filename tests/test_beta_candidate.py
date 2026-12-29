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


class TargetTests(unittest.TestCase):
    def test_one_archive_per_linux_target(self):
        files = candidate.expected_files("0.1.0-beta.1")
        self.assertIn("poimen-0.1.0-beta.1-x86_64-unknown-linux-gnu.tar.gz", files)
        self.assertIn("poimen-0.1.0-beta.1-x86_64-unknown-linux-musl.tar.gz", files)
        self.assertEqual(len(files), len(candidate.TARGETS) + 2)

    def test_a_manifest_without_musl_is_refused(self):
        import json, tempfile
        with tempfile.TemporaryDirectory() as tmp:
            manifest = {"version": "0.1.0-beta.1", "revision": "r",
                        "targets": ["x86_64-unknown-linux-gnu"], "files": {}}
            (Path(tmp) / "candidate.json").write_text(json.dumps(manifest))
            with self.assertRaisesRegex(ValueError, "targets"):
                candidate.verify(Path(tmp), "r")


class ArchiveTests(unittest.TestCase):
    def fixture(self, tmp):
        import shutil
        bins = Path(tmp) / "bins"
        bins.mkdir()
        for name in ("poimen", "poimen-net"):
            shutil.copy("/bin/true", bins / name)
        (Path(tmp) / "LICENSE").write_text("license\n")
        return bins

    def test_two_builds_of_the_same_inputs_are_identical(self):
        import tempfile, time
        with tempfile.TemporaryDirectory() as tmp:
            bins = self.fixture(tmp)
            a, b = Path(tmp) / "a.tar.gz", Path(tmp) / "b.tar.gz"
            candidate.package_archive(a, bins, Path(tmp) / "LICENSE", "poimen 0.1.0-beta.1 t r\n", 1700000000)
            time.sleep(1.1)
            (bins / "poimen").touch()
            candidate.package_archive(b, bins, Path(tmp) / "LICENSE", "poimen 0.1.0-beta.1 t r\n", 1700000000)
            self.assertEqual(candidate.digest(a), candidate.digest(b))

    def test_a_missing_binary_fails_packaging(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            bins = self.fixture(tmp)
            (bins / "poimen-net").unlink()
            with self.assertRaises(FileNotFoundError):
                candidate.package_archive(Path(tmp) / "x.tar.gz", bins, Path(tmp) / "LICENSE", "x\n", 0)

    def test_a_dynamically_linked_binary_is_not_static(self):
        # /bin/true on a glibc system asks for the dynamic loader.
        self.assertFalse(candidate.is_static_elf(Path("/bin/true")))
