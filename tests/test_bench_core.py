"""Unit tests for the core headless benchmark harness and paired comparator (#37)."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "benches" / "core"))
sys.path.insert(0, str(ROOT / "scripts" / "bench"))

import compare as bench_compare  # noqa: E402
import core as bench_core  # noqa: E402
import workload as wl  # noqa: E402


def make_sample(
    label: str,
    *,
    workflow_ms: float,
    lifecycle_ms: float,
    echo_p95_ms: float,
    integrity_ok: bool = True,
    failed_checks: list[str] | None = None,
    first_probe_failures: list[str] | None = None,
) -> dict:
    return {
        "schema_version": 1,
        "label": label,
        "paired": True,
        "commit": "abc1234",
        "binary_digest": "0" * 64,
        "effective_config": {"geometry": "28x88", "lines": 100_000, "cache_policy": "reread"},
        "environment": {"cache_policy": "reread", "display_stripped": True},
        "lanes": {
            "mixed_cli": {
                "cli_echo_ms": {"p50": echo_p95_ms * 0.8, "p95": echo_p95_ms},
                "workflow_ms": workflow_ms,
                "lifecycle_with_teardown_ms": lifecycle_ms,
                "poimen_rss_bytes": 100_000_000,
            }
        },
        "first_probe_failures": first_probe_failures or [],
        "integrity": {
            "ok": integrity_ok,
            "checks": {"mixed_cli_zero_failures": integrity_ok},
            "failed_checks": failed_checks or ([] if integrity_ok else ["mixed_cli_zero_failures"]),
        },
        "eligible_for_ranking": integrity_ok,
    }


class CoreBenchmarkTests(unittest.TestCase):
    def test_workload_geometry_and_size(self) -> None:
        self.assertEqual((wl.DEFAULT_ROWS, wl.DEFAULT_COLS), (28, 88))
        self.assertEqual(wl.DEFAULT_LINES, 100_000)
        size_small = wl.expected_workload_bytes(100, wl.TAIL_MARKER)
        self.assertGreater(size_small, 6_000)

    def test_failed_integrity_sample_is_ineligible_for_ranking(self) -> None:
        pairs = [
            {
                "pair_index": 0,
                "order": "AB",
                "a": make_sample("A", workflow_ms=100.0, lifecycle_ms=140.0, echo_p95_ms=1.0),
                "b": make_sample(
                    "B",
                    workflow_ms=50.0,
                    lifecycle_ms=70.0,
                    echo_p95_ms=0.5,
                    integrity_ok=False,
                    failed_checks=["pty_tail_marker_present"],
                ),
            },
            {
                "pair_index": 1,
                "order": "BA",
                "a": make_sample("A", workflow_ms=100.0, lifecycle_ms=140.0, echo_p95_ms=1.0),
                "b": make_sample("B", workflow_ms=120.0, lifecycle_ms=160.0, echo_p95_ms=1.2),
            },
        ]
        report = bench_compare.compare_pairs(pairs, a_label="A", b_label="B")
        self.assertEqual(report["total_pairs"], 2)
        self.assertEqual(report["eligible_pairs"], 1)
        self.assertEqual(len(report["ineligible_samples"]), 1)
        self.assertFalse(report["ineligible_samples"][0]["eligible_for_ranking"])
        self.assertEqual(
            report["ineligible_samples"][0]["failed_checks"], ["pty_tail_marker_present"]
        )
        # Only eligible pair 1 (+20ms) is ranked, so A wins despite the broken faster B in pair 0.
        self.assertEqual(report["metrics"]["mixed_cli_workflow_ms"]["winner"], "a")

    def test_first_probe_failures_are_retained(self) -> None:
        pairs = [
            {
                "pair_index": 0,
                "order": "AB",
                "a": make_sample(
                    "A",
                    workflow_ms=100.0,
                    lifecycle_ms=120.0,
                    echo_p95_ms=0.9,
                    first_probe_failures=["cli_echo probe 0: timeout"],
                ),
                "b": make_sample("B", workflow_ms=95.0, lifecycle_ms=115.0, echo_p95_ms=0.8),
            }
        ]
        report = bench_compare.compare_pairs(pairs, a_label="A", b_label="B")
        self.assertEqual(len(report["first_probe_failures"]), 1)
        self.assertIn("probe 0", report["first_probe_failures"][0]["failure"])

    def test_teardown_outcome_flip_publishes_both_timings(self) -> None:
        # B is faster on workflow_ms (90 vs 100), but slower once teardown is included (220 vs 150).
        pairs = [
            {
                "pair_index": i,
                "order": "AB" if i % 2 == 0 else "BA",
                "a": make_sample("A", workflow_ms=100.0, lifecycle_ms=150.0, echo_p95_ms=1.0),
                "b": make_sample("B", workflow_ms=90.0, lifecycle_ms=220.0, echo_p95_ms=1.0),
            }
            for i in range(6)
        ]
        report = bench_compare.compare_pairs(pairs, a_label="A", b_label="B")
        self.assertTrue(report["teardown_changed_outcome"])
        tc = report["teardown_comparison"]["mixed_cli"]
        self.assertTrue(tc["teardown_changed_outcome"])
        self.assertEqual(tc["workflow_ms"]["winner"], "b")
        self.assertEqual(tc["lifecycle_with_teardown_ms"]["winner"], "a")
        self.assertEqual(tc["workflow_ms"]["paired_interval"]["interval_method"], "exact_binomial_sign")

    def test_unpaired_followup_is_explicitly_labeled(self) -> None:
        s1 = make_sample("base", workflow_ms=100.0, lifecycle_ms=130.0, echo_p95_ms=1.0)
        s2 = make_sample("later", workflow_ms=95.0, lifecycle_ms=125.0, echo_p95_ms=0.9)
        rep = bench_compare.compare_unpaired_followup(s1, s2)
        self.assertFalse(rep["paired"])
        self.assertEqual(rep["comparison_mode"], "unpaired_followup")
        self.assertTrue(rep["eligible_for_ranking"])
        self.assertIn("mixed_cli_workflow_ms", rep["metrics"])

    def test_percentile_helper(self) -> None:
        self.assertEqual(bench_core.percentile([10.0, 20.0, 30.0, 40.0, 50.0], 50), 30.0)
        self.assertEqual(bench_core.percentile([10.0, 20.0, 30.0, 40.0, 50.0], 95), 50.0)


if __name__ == "__main__":
    unittest.main()
