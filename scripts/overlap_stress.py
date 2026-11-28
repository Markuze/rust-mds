#!/usr/bin/env python3
"""Single-rank mixed metadata stress.

Phase 1 keeps each worker in its own subdirectory (create, stat, unlink).
Phase 2 shares one directory. Each worker only creates, stats, unlinks,
readdirs, and renames names that start with its own prefix.

The default target is the live mount ``G5_LIVE_MNT`` (``/mnt/rmds``).
``OVERLAP_DIR`` selects any directory, including a local temporary tree,
so the accounting oracle can run without an MDS.
"""

from __future__ import annotations

import os
import random
import re
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass, field


@dataclass
class WorkerResult:
    worker: int
    ops: int = 0
    errors: list[str] = field(default_factory=list)
    latencies: list[float] = field(default_factory=list)
    by_kind: dict[str, list[float]] = field(default_factory=dict)
    live: set[str] = field(default_factory=set)


def _op_timeout() -> float:
    return float(os.environ.get("OVERLAP_OP_TIMEOUT", "120"))


def _timed(result: WorkerResult, kind: str, fn) -> None:
    start = time.perf_counter()
    failed = False
    try:
        fn()
    except OSError as exc:
        result.errors.append(f"{kind}: {exc}")
        failed = True
    elapsed = time.perf_counter() - start
    result.latencies.append(elapsed)
    result.by_kind.setdefault(kind, []).append(elapsed)
    if elapsed > _op_timeout():
        result.errors.append(f"{kind} exceeded {_op_timeout():.0f}s ({elapsed:.1f}s)")
    elif not failed:
        result.ops += 1


def run_worker(worker: int, root: str, phase: int, deadline: float, seed: int) -> WorkerResult:
    rng = random.Random(seed + worker)
    result = WorkerResult(worker=worker)
    if phase == 1:
        directory = os.path.join(root, f"w{worker}")
        os.makedirs(directory, exist_ok=True)
        prefix = ""
    else:
        directory = root
        prefix = f"w{worker}-"
    seq = 0
    while time.perf_counter() < deadline and not result.errors:
        roll = rng.random()
        if phase == 1:
            kind = "create" if roll < 0.70 else "stat" if roll < 0.90 else "unlink"
        else:
            if roll < 0.40:
                kind = "create"
            elif roll < 0.60:
                kind = "unlink"
            elif roll < 0.75:
                kind = "stat"
            elif roll < 0.90:
                kind = "readdir"
            else:
                kind = "rename"
        if kind == "create":
            seq += 1
            name = f"{prefix}f{seq}"
            path = os.path.join(directory, name)

            def create(path=path, name=name) -> None:
                fd = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o644)
                os.write(fd, b"x")
                os.close(fd)
                result.live.add(name)

            _timed(result, "create", create)
        elif kind == "unlink":
            if not result.live:
                continue
            name = rng.choice(tuple(result.live))
            path = os.path.join(directory, name)

            def unlink(path=path, name=name) -> None:
                os.unlink(path)
                result.live.discard(name)

            _timed(result, "unlink", unlink)
        elif kind == "stat":
            if not result.live:
                continue
            name = rng.choice(tuple(result.live))
            path = os.path.join(directory, name)
            _timed(result, "stat", lambda path=path: os.stat(path))
        elif kind == "readdir":
            _timed(result, "readdir", lambda: os.listdir(directory))
        else:
            if not result.live:
                continue
            name = rng.choice(tuple(result.live))
            if name.endswith(".r"):
                continue
            new = name + ".r"
            src = os.path.join(directory, name)
            dst = os.path.join(directory, new)

            def rename(src=src, dst=dst, name=name, new=new) -> None:
                os.rename(src, dst)
                result.live.discard(name)
                result.live.add(new)

            _timed(result, "rename", rename)
    return result


def percentile(samples: list[float], pct: float) -> float:
    if not samples:
        return 0.0
    ordered = sorted(samples)
    index = min(len(ordered) - 1, int(round((pct / 100.0) * (len(ordered) - 1))))
    return ordered[index]


def _ms(seconds: float) -> str:
    return f"{seconds * 1000:.2f}"


def print_client_summary(results: list[WorkerResult], elapsed: float) -> None:
    by_kind: dict[str, list[float]] = {}
    errors = 0
    for result in results:
        errors += len(result.errors)
        for kind, samples in result.by_kind.items():
            by_kind.setdefault(kind, []).extend(samples)
    all_samples = [sample for samples in by_kind.values() for sample in samples]
    ops = sum(result.ops for result in results)
    print("CLIENT", flush=True)
    print(
        f"  workers={len(results)} elapsed={elapsed:.1f}s ops={ops} "
        f"iops={ops / elapsed if elapsed else 0:.1f} errors={errors}",
        flush=True,
    )
    header = f"  {'op':<8} {'count':>7} {'iops':>8} {'min':>8} {'p50':>8} {'p90':>8} {'p95':>8} {'p99':>8} {'max':>8}"
    print(header, flush=True)
    print(f"  {'':-<8} {'':->7} {'':->8} {'':->8} {'':->8} {'':->8} {'':->8} {'':->8} {'':->8}", flush=True)
    for kind in ("create", "unlink", "stat", "readdir", "rename"):
        samples = by_kind.get(kind, [])
        if not samples:
            continue
        print(
            f"  {kind:<8} {len(samples):>7} {len(samples) / elapsed if elapsed else 0:>8.1f} "
            f"{_ms(min(samples)):>8} {_ms(percentile(samples, 50)):>8} "
            f"{_ms(percentile(samples, 90)):>8} {_ms(percentile(samples, 95)):>8} "
            f"{_ms(percentile(samples, 99)):>8} {_ms(max(samples)):>8}",
            flush=True,
        )
    if all_samples:
        print(
            f"  {'all':<8} {len(all_samples):>7} {len(all_samples) / elapsed if elapsed else 0:>8.1f} "
            f"{_ms(min(all_samples)):>8} {_ms(percentile(all_samples, 50)):>8} "
            f"{_ms(percentile(all_samples, 90)):>8} {_ms(percentile(all_samples, 95)):>8} "
            f"{_ms(percentile(all_samples, 99)):>8} {_ms(max(all_samples)):>8}",
            flush=True,
        )
    print("  latency units: milliseconds", flush=True)


_ANSI = re.compile(r"\x1b\[[0-9;]*m")


def _field(line: str, name: str) -> int | None:
    match = re.search(rf"\b{name}=(\d+)", line)
    return int(match.group(1)) if match else None


class MdsSampler:
    """Read new `serving pressure` lines from the daemon log during the run."""

    def __init__(self, path: str) -> None:
        self.path = path
        self.stop = threading.Event()
        self.uncommitted: list[int] = []
        self.peaks: list[int] = []
        self.waiting: list[int] = []
        self.inflight: list[int] = []
        self.submitted: list[int] = []
        self.committed: list[int] = []
        self.stalls = 0
        self._thread = threading.Thread(target=self._run, daemon=True)

    def start(self) -> None:
        self._thread.start()

    def finish(self) -> None:
        self.stop.set()
        self._thread.join(timeout=2)

    def _run(self) -> None:
        try:
            log = open(self.path, "r", encoding="utf-8", errors="replace")
        except OSError:
            return
        log.seek(0, os.SEEK_END)
        pending = ""
        while not self.stop.is_set():
            chunk = log.read()
            if not chunk:
                time.sleep(0.2)
                continue
            pending += chunk
            lines = pending.splitlines(keepends=True)
            pending = ""
            for line in lines:
                if not line.endswith("\n"):
                    pending = line
                    break
                self._take(_ANSI.sub("", line))
        rest = pending + log.read()
        for line in rest.splitlines():
            self._take(_ANSI.sub("", line))
        log.close()

    def _take(self, line: str) -> None:
        if "admission stalled" in line:
            self.stalls += 1
        if "serving pressure" not in line:
            return
        for name, dest in (
            ("uncommitted", self.uncommitted),
            ("uncommitted_peak", self.peaks),
            ("waiting", self.waiting),
            ("inflight", self.inflight),
            ("submitted", self.submitted),
            ("committed", self.committed),
        ):
            value = _field(line, name)
            if value is not None:
                dest.append(value)


def print_mds_summary(sampler: MdsSampler, elapsed: float) -> None:
    print("MDS", flush=True)
    if not sampler.uncommitted:
        print(
            f"  no serving-pressure samples in {sampler.path}",
            flush=True,
        )
        print("  start ceph-rmds with RMDS_PRESSURE=1 to sample once per second", flush=True)
        return
    current_max = max(sampler.uncommitted)
    peak_max = max(sampler.peaks) if sampler.peaks else current_max
    submitted_rate = 0.0
    if len(sampler.submitted) >= 2 and elapsed:
        submitted_rate = (sampler.submitted[-1] - sampler.submitted[0]) / elapsed
    print(
        f"  samples={len(sampler.uncommitted)} interval=1s "
        f"journal_records_per_s={submitted_rate:.1f} admission_stalls={sampler.stalls}",
        flush=True,
    )
    print(
        f"  uncommitted current max={current_max} avg={sum(sampler.uncommitted) / len(sampler.uncommitted):.1f} "
        f"peak={peak_max}",
        flush=True,
    )
    if sampler.waiting:
        print(
            f"  waiting max={max(sampler.waiting)} inflight max={max(sampler.inflight) if sampler.inflight else 0}",
            flush=True,
        )
    if peak_max > 1:
        print("  overlap: more than one journal record was in flight", flush=True)
    else:
        print("  overlap: journal queue never held two records at a sample", flush=True)


def check_oracle(root: str, phase: int, results: list[WorkerResult]) -> list[str]:
    problems: list[str] = []
    for result in results:
        if result.errors:
            problems.append(f"w{result.worker}: {result.errors[0]}")
            continue
        if phase == 1:
            directory = os.path.join(root, f"w{result.worker}")
            listed = set(os.listdir(directory))
        else:
            directory = root
            prefix = f"w{result.worker}-"
            listed = {name for name in os.listdir(directory) if name.startswith(prefix)}
        if listed != result.live:
            problems.append(
                f"w{result.worker}: listed {sorted(listed)} != live {sorted(result.live)}"
            )
    return problems


def run_stress(root: str, workers: int, seconds: float, phase: int) -> tuple[list[WorkerResult], list[str]]:
    os.makedirs(root, exist_ok=True)
    deadline = time.perf_counter() + seconds
    results: list[WorkerResult] = []
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futures = [
            pool.submit(run_worker, i, root, phase, deadline, int(time.time()))
            for i in range(workers)
        ]
        for future in as_completed(futures):
            results.append(future.result())
    results.sort(key=lambda item: item.worker)
    return results, check_oracle(root, phase, results)


def main() -> int:
    phase = int(os.environ.get("OVERLAP_PHASE", "2"))
    workers = int(os.environ.get("OVERLAP_WORKERS", "16"))
    seconds = float(os.environ.get("OVERLAP_SECONDS", "30"))
    root = os.environ.get("OVERLAP_DIR")
    if root is None:
        mnt = os.environ.get("G5_LIVE_MNT", "/mnt/rmds")
        root = os.path.join(mnt, f"stress-hot-{os.getpid()}")
    if phase not in (1, 2):
        print("OVERLAP_PHASE must be 1 or 2", file=sys.stderr)
        return 2
    log_path = os.environ.get("OVERLAP_MDS_LOG", "/tmp/ceph-rmds.stdout")
    print(
        f"OVERLAP_START phase={phase} workers={workers} seconds={seconds} root={root} mds_log={log_path}",
        flush=True,
    )
    sampler = MdsSampler(log_path)
    sampler.start()
    started = time.perf_counter()
    results, problems = run_stress(root, workers, seconds, phase)
    elapsed = time.perf_counter() - started
    sampler.finish()
    print_client_summary(results, elapsed)
    print_mds_summary(sampler, elapsed)
    if problems:
        for problem in problems:
            print(f"OVERLAP_FAIL {problem}", file=sys.stderr)
        return 1
    print("OVERLAP_PASS", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
