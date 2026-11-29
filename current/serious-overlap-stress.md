# serious-overlap-stress

Task: Define and run **1 rank, many clients, mixed metadata ops, hot directories, long soak** — beyond G5-S create-only live gate.
Status: **Coding for the mixed soak is in.** Lookup, getattr, and disjoint rename run while unrelated creates are uncommitted. Readdir waits for that directory's in-flight dentries and blocks new creates there so the pipeline can drain. Local oracle PASS. The 30-minute live soak on fs `a` has not been run.
Context: Overlap today = pipelined create-like ops + planner preflight. Renames/caps can park the rank. WAL 64 MiB, checkpoint cap 64, no GC. Local cluster memstore — soak is lab-only.
Next: Rebuild `ceph-rmds`, set `rmds_metadata_txn = creates` for the soak only, then run phase 2 on `/mnt/rmds`. Raise `rmds_max_wal_bytes` (for example 256 MiB) before a 30-minute run so the 64 MiB WAL does not pause admission. Restore `plan` afterward.

## Definition of done (stress campaign)

1. **Workload:** N≥16 clients (processes or threads), one shared hot dir (or few hot dirs), mix: create, unlink, lookup, getattr, readdir, mkdir, rename within worker prefix (no cross-worker rename first).
2. **Duration:** ≥30 min wall clock without MDS fatal, without unbounded client hang (per-op timeout e.g. 120s).
3. **Oracle:** inode/file count in hot dir matches expected accounting; optional post-run G2 on same fs (assignment).
4. **Artifacts:** rmds log excerpts, `ceph daemon mds.rust` status if available, mount_guard sweep clean for G2.

**Out of scope for v1 stress:** MDS SIGKILL mid-run (Track B), second rank (Track C), BlueStore OSD failure.

## Engineering prerequisites (order)

| Step | Deliverable | Unlocks |
|------|-------------|---------|
| **A3.1** | Journal stamp `metadata_txn_id` / plan digest on pipelined creates (`metadata_txn/runtime.rs` → daemon journal encode) | Correlating stalls with plans |
| **A3.2** | Widen pipeline admission: distinct-name **mkdir** + **unlink** in same parent when write sets dentry-disjoint (planner + `execute()` wait rules) | Mixed create/unlink hot dir |
| **A3.3** | Narrow `parked_blocks` (or cap stall): unrelated ops not blocked by parked rename on different parent | Rename + create soak |
| **A3.4** | Soak ops: checkpoint/WAL pressure metrics in log; optional `rmds_max_wal_bytes` bump doc for long runs | Long run without manual restart |
| **A3.5** | Mode `Full` for read-only + commutative stats path (incremental); mutating ops still legacy until proven | Future full txn path |

Until **A3.2+**, live stress must stay **create-heavy** or use **per-worker subdirs** with almost no cross-dir rename.

## Stress phases (runbook)

### Phase 0 — now (no code)

```sh
# After closeout PASS binary on fs a:
export G5_LIVE_MNT=/mnt/rmds G5_LIVE_WORKERS=16
python3 scripts/tests/test_g5_live_concurrency.py
# Repeat; watch /var/tmp/rust-mds-local/log/ceph-rmds.stdout for admission stalled
```

### Phase 1 — `creates` mode soak (after A3.1 + offline re-run)

- Set `rmds_metadata_txn = creates` in local-cluster conf (not `plan`).
- `OVERLAP_PHASE=1 OVERLAP_WORKERS=16 OVERLAP_SECONDS=600 python3 scripts/overlap-stress.py`

### Phase 2 — shared hot dir mixed (after A3.2–A3.3)

- `OVERLAP_PHASE=2 OVERLAP_WORKERS=16 OVERLAP_SECONDS=1800 python3 scripts/overlap-stress.py`
- The script prints p50/p99 and checks each worker prefix against the directory listing.

### Phase 3 — gate candidate (optional)

- Fold phase 2 into `scripts/g5-s-closeout.sh` as non-blocking soak or `scripts/overlap-stress-closeout.sh`.
- Record in `progress_ledger.md`.

## Config (local-cluster)

```ini
[mds.rust]
rmds_journal_pipeline = 16
rmds_metadata_txn = plan   # → creates for the soak only
# rmds_max_wal_bytes = 268435456   # optional, for a 30-minute run
```

## Log:

- [2026-11-18 12:30] Ledger created. Consumer: Track A3; blocked by parked-rename + commit-queue rules for non-create ops.
- [2026-11-18 16:45] A3.1–A3.5 code + `test_a3_*` offline green (`target-a3`).
- [2026-11-24 16:10] Schema-3 stamp trailer round-trips. `scripts/overlap_stress.py` local phase 1 and phase 2 oracle PASS.
- [2026-11-24 16:20] Read and rename overlap. `test_a3_read_overlap` covers lookup, rename, and readdir drain.