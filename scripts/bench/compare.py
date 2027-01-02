#!/usr/bin/env python3
"""Paired alternating benchmark comparator and unpaired follow-up reporter (#37).

Enforces the core benchmarking contract:
  - Runs alternating `AB` / `BA` pairs between candidate A (baseline) and B (candidate).
  - Retains all `first_probe_failures` in the published report.
  - Marks any sample with a failed integrity check as `eligible_for_ranking: false` and
    excludes it from rankings while listing it under `ineligible_samples`.
  - Publishes paired intervals (median difference `B - A`, exact binomial sign 95%
    confidence interval when n >= 6, plus `p25`/`p75`/`min`/`max` and win counts).
  - Publishes BOTH `workflow_ms` and `lifecycle_with_teardown_ms` and sets
    `teardown_changed_outcome: true` whenever teardown changes which candidate is faster.
  - Labels any later unpaired runs explicitly as `paired: false` / `unpaired_followup`.
"""

from __future__ import annotations

import argparse
import json
import math
import statistics
import sys
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))
import core as bench_core  # noqa: E402

# Metrics extracted from each sample (all "lower is better").
METRIC_PATHS: dict[str, tuple[str, ...]] = {
    "vt_parser_p50_ms": ("lanes", "vt_parser", "elapsed_ms", "p50"),
    "vt_parser_p95_ms": ("lanes", "vt_parser", "elapsed_ms", "p95"),
    "pty_drain_100k_p50_ms": ("lanes", "pty_drain_100k", "drain_ms", "p50"),
    "pty_drain_100k_p95_ms": ("lanes", "pty_drain_100k", "drain_ms", "p95"),
    "vt_reply_p95_ms": ("lanes", "vt_response_and_idle", "vt_reply_ms", "p95"),
    "idle_cpu_pct": ("lanes", "vt_response_and_idle", "idle_cpu_pct_of_one_core"),
    "mixed_cli_echo_p95_ms": ("lanes", "mixed_cli", "cli_echo_ms", "p95"),
    "mixed_cli_workflow_ms": ("lanes", "mixed_cli", "workflow_ms"),
    "mixed_cli_lifecycle_with_teardown_ms": ("lanes", "mixed_cli", "lifecycle_with_teardown_ms"),
    "mixed_cli_rss_bytes": ("lanes", "mixed_cli", "poimen_rss_bytes"),
    "persistent_sdk_echo_p95_ms": ("lanes", "persistent_sdk", "holder_echo_ms", "p95"),
    "persistent_sdk_rpc_p95_ms": ("lanes", "persistent_sdk", "daemon_rpc_ms", "p95"),
    "persistent_sdk_workflow_ms": ("lanes", "persistent_sdk", "workflow_ms"),
    "persistent_sdk_lifecycle_with_teardown_ms": ("lanes", "persistent_sdk", "lifecycle_with_teardown_ms"),
}


def extract_path(obj: dict[str, Any], path: tuple[str, ...]) -> float | None:
    cur: Any = obj
    for key in path:
        if not isinstance(cur, dict) or key not in cur:
            return None
        cur = cur[key]
    if isinstance(cur, (int, float)) and not isinstance(cur, bool):
        return float(cur)
    return None


def sample_eligible(sample: dict[str, Any]) -> bool:
    integrity_ok = bool(sample.get("integrity", {}).get("ok", False))
    flagged = bool(sample.get("eligible_for_ranking", integrity_ok))
    return integrity_ok and flagged


def sign_confidence_interval(diffs: list[float], alpha: float = 0.05) -> dict[str, Any]:
    """Exact non-parametric paired median interval using order statistics (Binomial(n, 0.5))."""
    n = len(diffs)
    ordered = sorted(diffs)
    if n == 0:
        return {"n": 0, "median_diff": None, "ci_low": None, "ci_high": None, "confidence": 0.0}
    med = statistics.median(ordered)
    p25 = bench_core.percentile(ordered, 25)
    p75 = bench_core.percentile(ordered, 75)

    # Find largest k such that 2 * sum_{i=0..k} C(n, i) / 2^n <= alpha.
    denom = 2**n
    cum = 0
    chosen_k: int | None = None
    actual_tail = 1.0
    for k in range(n // 2):
        cum += math.comb(n, k)
        tail = 2.0 * cum / denom
        if tail <= alpha:
            chosen_k = k
            actual_tail = tail
        else:
            break

    if chosen_k is not None:
        ci_low = ordered[chosen_k]
        ci_high = ordered[n - 1 - chosen_k]
        confidence = round(1.0 - actual_tail, 4)
        method = "exact_binomial_sign"
    else:
        ci_low = ordered[0]
        ci_high = ordered[-1]
        confidence = round(max(0.0, 1.0 - 2.0 / denom), 4) if n >= 2 else 0.0
        method = "min_max_small_n"

    return {
        "n": n,
        "median_diff_b_minus_a": med,
        "ci_low": ci_low,
        "ci_high": ci_high,
        "confidence": confidence,
        "interval_method": method,
        "p25": p25,
        "p75": p75,
        "min": ordered[0],
        "max": ordered[-1],
        "b_faster_pairs": sum(1 for d in ordered if d < 0),
        "a_faster_pairs": sum(1 for d in ordered if d > 0),
        "ties": sum(1 for d in ordered if d == 0),
    }


def winner_from_diff(median_diff: float | None) -> str:
    if median_diff is None or median_diff == 0:
        return "tie"
    return "b" if median_diff < 0 else "a"


def compare_pairs(
    pairs: list[dict[str, Any]],
    *,
    a_label: str,
    b_label: str,
) -> dict[str, Any]:
    """Aggregate paired alternating comparisons, enforcing integrity gating and teardown reporting."""
    eligible_pairs: list[dict[str, Any]] = []
    ineligible_samples: list[dict[str, Any]] = []
    first_probe_failures: list[dict[str, Any]] = []

    for p in pairs:
        idx = p["pair_index"]
        order = p["order"]
        sa = p["a"]
        sb = p["b"]
        for side, sample in (("a", sa), ("b", sb)):
            for f in sample.get("first_probe_failures", []):
                first_probe_failures.append({"pair_index": idx, "side": side, "failure": f})
            if not sample_eligible(sample):
                ineligible_samples.append(
                    {
                        "pair_index": idx,
                        "side": side,
                        "label": a_label if side == "a" else b_label,
                        "failed_checks": sample.get("integrity", {}).get("failed_checks", []),
                        "eligible_for_ranking": False,
                    }
                )
        if sample_eligible(sa) and sample_eligible(sb):
            eligible_pairs.append(p)

    metrics_report: dict[str, Any] = {}
    for metric_name, path in METRIC_PATHS.items():
        a_vals: list[float] = []
        b_vals: list[float] = []
        diffs: list[float] = []
        for p in eligible_pairs:
            va = extract_path(p["a"], path)
            vb = extract_path(p["b"], path)
            if va is not None and vb is not None:
                a_vals.append(va)
                b_vals.append(vb)
                diffs.append(vb - va)
        if diffs:
            interval = sign_confidence_interval(diffs)
            metrics_report[metric_name] = {
                "a_p50": bench_core.percentile(a_vals, 50),
                "a_p95": bench_core.percentile(a_vals, 95),
                "b_p50": bench_core.percentile(b_vals, 50),
                "b_p95": bench_core.percentile(b_vals, 95),
                "paired_interval": interval,
                "winner": winner_from_diff(interval["median_diff_b_minus_a"]),
            }

    # Check whether teardown alters the outcome in either mixed_cli or persistent_sdk.
    teardown_summary: dict[str, Any] = {}
    any_teardown_flip = False
    for lane in ("mixed_cli", "persistent_sdk"):
        wf = metrics_report.get(f"{lane}_workflow_ms")
        lc = metrics_report.get(f"{lane}_lifecycle_with_teardown_ms")
        if wf and lc:
            changed = wf["winner"] != lc["winner"]
            any_teardown_flip = any_teardown_flip or changed
            teardown_summary[lane] = {
                "workflow_ms": wf,
                "lifecycle_with_teardown_ms": lc,
                "teardown_changed_outcome": changed,
            }

    return {
        "schema_version": 1,
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "paired": True,
        "comparison_mode": "paired_alternating",
        "a_label": a_label,
        "b_label": b_label,
        "total_pairs": len(pairs),
        "eligible_pairs": len(eligible_pairs),
        "orders": [p["order"] for p in pairs],
        "ineligible_samples": ineligible_samples,
        "first_probe_failures": first_probe_failures,
        "metrics": metrics_report,
        "teardown_comparison": teardown_summary,
        "teardown_changed_outcome": any_teardown_flip,
    }


def compare_unpaired_followup(
    baseline_sample: dict[str, Any],
    followup_sample: dict[str, Any],
) -> dict[str, Any]:
    """Compare a later unpaired sample against a baseline with explicit unpaired labeling."""
    ineligible: list[dict[str, Any]] = []
    for side, s in (("baseline", baseline_sample), ("followup", followup_sample)):
        if not sample_eligible(s):
            ineligible.append(
                {
                    "side": side,
                    "label": s.get("label"),
                    "failed_checks": s.get("integrity", {}).get("failed_checks", []),
                    "eligible_for_ranking": False,
                }
            )

    eligible = len(ineligible) == 0
    metrics: dict[str, Any] = {}
    if eligible:
        for name, path in METRIC_PATHS.items():
            va = extract_path(baseline_sample, path)
            vb = extract_path(followup_sample, path)
            if va is not None and vb is not None:
                metrics[name] = {
                    "baseline": va,
                    "followup": vb,
                    "unpaired_diff_followup_minus_baseline": vb - va,
                }

    return {
        "schema_version": 1,
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "paired": False,
        "comparison_mode": "unpaired_followup",
        "warning": "Unpaired follow-up run: not collected in an alternating pair; treat differences as directional only.",
        "baseline_label": baseline_sample.get("label"),
        "followup_label": followup_sample.get("label"),
        "eligible_for_ranking": eligible,
        "ineligible_samples": ineligible,
        "first_probe_failures": {
            "baseline": baseline_sample.get("first_probe_failures", []),
            "followup": followup_sample.get("first_probe_failures", []),
        },
        "metrics": metrics,
    }


def run_live_pairs(args: argparse.Namespace) -> dict[str, Any]:
    lanes = [x.strip() for x in args.lanes.split(",") if x.strip()]
    pairs: list[dict[str, Any]] = []
    for idx in range(args.pairs):
        order = "AB" if idx % 2 == 0 else "BA"
        if order == "AB":
            sa = bench_core.collect_sample(
                binary=args.a_binary.resolve(),
                vt_bench=args.a_vt_bench.resolve() if args.a_vt_bench else None,
                lanes=lanes,
                lines=args.lines,
                rows=args.rows,
                cols=args.cols,
                repeats=args.repeats,
                probes=args.probes,
                idle_secs=args.idle_secs,
                sessions=args.sessions,
                cache_policy=args.cache_policy,
                label=args.a_label,
                paired=True,
            )
            sb = bench_core.collect_sample(
                binary=args.b_binary.resolve(),
                vt_bench=args.b_vt_bench.resolve() if args.b_vt_bench else None,
                lanes=lanes,
                lines=args.lines,
                rows=args.rows,
                cols=args.cols,
                repeats=args.repeats,
                probes=args.probes,
                idle_secs=args.idle_secs,
                sessions=args.sessions,
                cache_policy=args.cache_policy,
                label=args.b_label,
                paired=True,
            )
        else:
            sb = bench_core.collect_sample(
                binary=args.b_binary.resolve(),
                vt_bench=args.b_vt_bench.resolve() if args.b_vt_bench else None,
                lanes=lanes,
                lines=args.lines,
                rows=args.rows,
                cols=args.cols,
                repeats=args.repeats,
                probes=args.probes,
                idle_secs=args.idle_secs,
                sessions=args.sessions,
                cache_policy=args.cache_policy,
                label=args.b_label,
                paired=True,
            )
            sa = bench_core.collect_sample(
                binary=args.a_binary.resolve(),
                vt_bench=args.a_vt_bench.resolve() if args.a_vt_bench else None,
                lanes=lanes,
                lines=args.lines,
                rows=args.rows,
                cols=args.cols,
                repeats=args.repeats,
                probes=args.probes,
                idle_secs=args.idle_secs,
                sessions=args.sessions,
                cache_policy=args.cache_policy,
                label=args.a_label,
                paired=True,
            )
        pairs.append({"pair_index": idx, "order": order, "a": sa, "b": sb})
    return compare_pairs(pairs, a_label=args.a_label, b_label=args.b_label)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Paired alternating benchmark comparator (#37)")
    ap.add_argument("--a-binary", type=Path)
    ap.add_argument("--a-vt-bench", type=Path)
    ap.add_argument("--a-label", default="baseline")
    ap.add_argument("--b-binary", type=Path)
    ap.add_argument("--b-vt-bench", type=Path)
    ap.add_argument("--b-label", default="candidate")
    ap.add_argument("--pairs", type=int, default=6)
    ap.add_argument("--lanes", default=",".join(bench_core.ALL_LANES))
    ap.add_argument("--lines", type=int, default=bench_core.wl.DEFAULT_LINES)
    ap.add_argument("--rows", type=int, default=bench_core.wl.DEFAULT_ROWS)
    ap.add_argument("--cols", type=int, default=bench_core.wl.DEFAULT_COLS)
    ap.add_argument("--repeats", type=int, default=1)
    ap.add_argument("--probes", type=int, default=30)
    ap.add_argument("--idle-secs", type=float, default=2.0)
    ap.add_argument("--sessions", type=int, default=6)
    ap.add_argument("--cache-policy", choices=("reread", "warm"), default="reread")
    ap.add_argument("--from-json", nargs=2, type=Path, help="Compare two saved sample JSON files")
    ap.add_argument(
        "--unpaired-followup",
        action="store_true",
        help="Explicitly label --from-json comparison as an unpaired follow-up run",
    )
    ap.add_argument("--output", type=Path, default=None)
    args = ap.parse_args(argv)

    if args.from_json:
        s1 = json.loads(args.from_json[0].read_text(encoding="utf-8"))
        s2 = json.loads(args.from_json[1].read_text(encoding="utf-8"))
        report = compare_unpaired_followup(s1, s2)
    else:
        if not args.a_binary or not args.b_binary:
            ap.error("provide either --from-json A B or both --a-binary and --b-binary")
        report = run_live_pairs(args)

    rendered = json.dumps(report, indent=2)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(rendered + "\n", encoding="utf-8")
    print(rendered)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
