"""Deterministic synthetic workloads shared by core headless benchmarks (#37)."""

from __future__ import annotations

DEFAULT_ROWS = 28
DEFAULT_COLS = 88
DEFAULT_LINES = 100_000
TAIL_MARKER = "POIMEN_BENCH_100K_TAIL_OK"

# Python emitter executed inside a real `poimen holder --rows 28 --cols 88` PTY.
# Writes exactly `lines` formatted ANSI/UTF-8 lines buffered in 64 KiB chunks and ends
# with TAIL_MARKER so integrity checks can verify zero tail loss.
PTY_100K_EMITTER = r"""
import os, sys

lines = int(sys.argv[1])
marker = sys.argv[2]
samples = (
    "café pingüino acción — streaming PTY output payload 0123456789abcdef",
    "日本語テスト alpha=42 beta=99 gamma=128 status=ok throughput_probe",
    "build[ok] crate=poimen-vt seq=feed chunk=4k frame=sgr_256_color_test",
    "worker#04 -> topic/core/events partition=2 lag=0 ack=ok checksum=9f2a",
)

out = sys.stdout.buffer
buf = bytearray()
total_bytes = 0
for i in range(lines):
    if i + 1 == lines:
        line = f"\x1b[1;32m[{i:06d}]\x1b[0m {marker}\r\n".encode("utf-8")
    else:
        color = 31 + (i % 6)
        line = f"\x1b[{color}m[{i:06d}]\x1b[0m \x1b[1m{samples[i & 3]}\x1b[0m\r\n".encode("utf-8")
    buf.extend(line)
    total_bytes += len(line)
    if len(buf) >= 65536:
        out.write(buf)
        buf.clear()
if buf:
    out.write(buf)
out.flush()
"""


def expected_workload_bytes(lines: int = DEFAULT_LINES, marker: str = TAIL_MARKER) -> int:
    """Compute the exact byte length of the synthetic 100,000-line workload."""
    samples = (
        "café pingüino acción — streaming PTY output payload 0123456789abcdef",
        "日本語テスト alpha=42 beta=99 gamma=128 status=ok throughput_probe",
        "build[ok] crate=poimen-vt seq=feed chunk=4k frame=sgr_256_color_test",
        "worker#04 -> topic/core/events partition=2 lag=0 ack=ok checksum=9f2a",
    )
    total = 0
    for i in range(lines):
        if i + 1 == lines:
            total += len(f"\x1b[1;32m[{i:06d}]\x1b[0m {marker}\r\n".encode("utf-8"))
        else:
            color = 31 + (i % 6)
            total += len(
                f"\x1b[{color}m[{i:06d}]\x1b[0m \x1b[1m{samples[i & 3]}\x1b[0m\r\n".encode("utf-8")
            )
    return total
