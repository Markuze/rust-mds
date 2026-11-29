"""Offline check for UR-205: metadata-bench p99_us at --count 100 equals the maximum sample.

Usage: python3 -B check_p99.py [HEAD_SCRIPTS_DIR] [WORK_DIR]
Runs the real main() on a local directory with injected sample durations of i*1000 ns.
"""
import contextlib
import importlib.util
import io
import itertools
import json
import os
import sys
import tempfile
from unittest.mock import patch

head = sys.argv[1] if len(sys.argv) > 1 else "/mnt/workspace/rust-mds/target-claude-ultra-review/head/scripts"
work = sys.argv[2] if len(sys.argv) > 2 else tempfile.mkdtemp()
spec = importlib.util.spec_from_file_location("metadata_bench", os.path.join(head, "metadata-bench.py"))
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)


def clock():
    t = 0
    for i in itertools.cycle(range(1, 101)):
        yield t
        t += i * 1000
        yield t


ticks = clock()
out = io.StringIO()
with patch.object(sys, "argv", ["metadata-bench.py", work, "--label", "rust", "--count", "100"]), \
        patch.object(bench.os.path, "ismount", return_value=True), \
        patch.object(bench.os, "fsync"), \
        patch.object(bench.time, "monotonic_ns", side_effect=lambda: next(ticks)), \
        contextlib.redirect_stdout(out):
    bench.main()
result = json.loads(out.getvalue())
for mode, row in result["results"].items():
    ordered = sorted(row["samples_us"])
    nearest = ordered[-(-99 * len(ordered) // 100) - 1]
    print(f"{mode}: count={row['count']} p99_us={row['p99_us']} max={ordered[-1]} nearest_rank_p99={nearest}")
print("note:", result["note"])
