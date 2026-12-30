import subprocess
import unittest
from unittest.mock import patch

from scripts import baseline as b


@unittest.skipUnless(b.sys.platform == "linux" and b.platform.machine() == "x86_64" and
                     b.platform.libc_ver()[0] == "glibc", "requires native Linux x86-64 glibc")
class BaselineTests(unittest.TestCase):
    def test_denied_preflight_is_not_a_pass(self):
        report = {}
        with patch.object(b, "preflight", side_effect=PermissionError("blocked")):
            self.assertEqual(b.run(report, None), 2)
        self.assertEqual(report["status"], "blocked_permissions")

    def test_permission_error_after_preflight_is_a_failure(self):
        with patch.object(b, "preflight"), patch.object(b, "test_workspace", side_effect=PermissionError):
            with self.assertRaises(PermissionError):
                b.run({}, None)

    def test_ignored_is_incomplete(self):
        output = "test result: ok. 8 passed; 0 failed; 1 ignored; 0 measured;"
        report = {}
        with patch.object(b.sp, "run", return_value=subprocess.CompletedProcess([], 0, output)):
            with self.assertRaises(RuntimeError):
                b.test_workspace(report)
        self.assertEqual(report["workspace"], {"passed": 8, "ignored": 1, "exit": 0})

    def test_nextest_skipped_is_incomplete(self):
        output = "\x1b[1m     Summary\x1b[0m [  9.1s] \x1b[1m512\x1b[0m tests run: \x1b[1m512\x1b[0m passed, \x1b[1m2\x1b[0m skipped\n"
        self.assertEqual(b.nextest_totals(output), (512, 2))
        self.assertEqual(b.nextest_totals("     Summary [  9.1s] 3 tests run: 3 passed\n"), (3, 0))
        report = {}
        doc = subprocess.CompletedProcess([], 0, "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured;")
        with patch.object(b.sp, "run", side_effect=[subprocess.CompletedProcess([], 0, output), doc]):
            with self.assertRaises(RuntimeError):
                b.test_workspace(report, nextest=True)
        self.assertEqual(report["workspace"], {"passed": 512, "ignored": 2, "exit": 0})

    def test_tests_only_skips_the_release_build(self):
        report = {}
        with patch.object(b, "preflight"), patch.object(b, "test_workspace"), \
                patch.object(b, "build", side_effect=AssertionError("built")):
            self.assertEqual(b.run(report, None, only="tests"), 0)
        self.assertEqual(report["status"], "passed")

    def test_broken_ps_cannot_prove_cleanup(self):
        with patch.object(b.sp, "run", return_value=subprocess.CompletedProcess([], 1, "", "error")):
            with self.assertRaises(RuntimeError):
                b.process_rss([42])

    def test_zombies_are_not_live_orphans(self):
        with patch.object(b.sp, "run", return_value=subprocess.CompletedProcess([], 0, "4 Z 0\n5 S 10\n")):
            self.assertEqual(b.process_rss([4, 5]), {5: 10240})

    def test_pss_covers_this_process(self):
        self.assertGreater(b.process_pss([b.os.getpid()]), 1024**2)

    def test_a_file_that_stays_in_the_cache_is_not_reread(self):
        with b.tempfile.NamedTemporaryFile(dir="/dev/shm") as file:
            file.write(b"x" * 4096)
            file.flush()
            self.assertFalse(b.reread(file.name))

    def test_a_file_on_disk_is_reread(self):
        with b.tempfile.NamedTemporaryFile(dir=b.Path(__file__).parent) as file:
            file.write(b"x" * 4096)
            file.flush()
            self.assertTrue(b.reread(file.name))

    def test_p95_nearest_rank(self):
        self.assertEqual(b.percentile(list(range(30, 0, -1)), 95), 29)
