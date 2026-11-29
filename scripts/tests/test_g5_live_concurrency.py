#!/usr/bin/env python3
"""Live G5-S hot-directory gate (filesystem ``a``, optional).

Requires: ``ceph-rmds`` active, mount at ``/mnt/rmds`` or ``G5_LIVE_MNT``,
``rmds_journal_pipeline > 1`` in ``ceph.conf``.
"""

from __future__ import annotations

import concurrent.futures
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest


def ceph_cmd(*args: str) -> list[str]:
    conf = os.environ.get("CEPH_CONF")
    if conf:
        return ["ceph", "-c", conf, *args]
    return ["ceph", *args]


def skip_unless_live() -> None:
    mnt = os.environ.get("G5_LIVE_MNT", "/mnt/rmds")
    if not os.path.ismount(mnt):
        raise unittest.SkipTest(f"no mount at {mnt}")
    try:
        out = subprocess.run(
            ceph_cmd("fs", "dump", "-f", "json"),
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        if out.returncode != 0:
            raise unittest.SkipTest(f"ceph fs dump failed: {out.stderr}")
        try:
            fsmap = json.loads(out.stdout)
        except json.JSONDecodeError:
            raise unittest.SkipTest("ceph fs dump returned invalid JSON")
        serving = False
        for fs in fsmap.get("filesystems", []):
            info = fs.get("mdsmap", {}).get("info", {})
            for mds in info.values():
                if mds.get("name") == "rust" and mds.get("state") == "up:active":
                    serving = True
                    break
        if not serving:
            raise unittest.SkipTest("fs a / mds.rust not serving")
    except FileNotFoundError:
        raise unittest.SkipTest("ceph CLI missing")


class G5LiveConcurrency(unittest.TestCase):
    def test_distinct_creates_under_one_directory(self) -> None:
        skip_unless_live()
        mnt = os.environ.get("G5_LIVE_MNT", "/mnt/rmds")
        workers = int(os.environ.get("G5_LIVE_WORKERS", "8"))
        hot = os.path.join(mnt, f"g5-hot-{os.getpid()}")
        os.makedirs(hot, exist_ok=True)
        t0 = time.perf_counter()

        def worker(i: int) -> str:
            path = os.path.join(hot, f"file-{i}")
            with open(path, "w", encoding="utf-8") as f:
                f.write("x")
            return path

        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            paths = list(pool.map(worker, range(workers)))

        elapsed = time.perf_counter() - t0
        listed = set(os.listdir(hot))
        for i in range(workers):
            self.assertIn(f"file-{i}", listed)
        print(
            f"G5_LIVE_PASS workers={workers} ops={workers} elapsed={elapsed:.3f}s "
            f"paths={len(paths)}",
            flush=True,
        )


if __name__ == "__main__":
    unittest.main()