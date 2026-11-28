# single-rank-concurrency (milestone G5-S)

Task: One active MDS rank serves highly concurrent metadata. Many clients create distinct names in one hot directory at once. Replies stay safe-only. Recovery on filesystem `a` must still pass G2.
Status: **G5-S closed (offline + live 2026-11-16).** Automated: `scripts/g5-s-closeout.sh` / `scripts/automated-local-gates.sh` with `devcluster/local-cluster.sh`. G5 proof closed (`current/g5-concurrency.md`).
Context: Normative model is `design/transactions.md`. Proof scheduler is `engine::concurrent`. Production overlap uses pipelined `Engine::step` (not full `MetadataTxn` per request yet). G6 multi-rank, multi-shard live WAL, and early unsafe replies are out of scope. Stream 0 remains the namespace tail on `rmds.wal.0.0`.
Next: Optional phase 5 hardening (delta WAL, stream-1 object on disposable QA RADOS). `MetadataTxn` on every client op remains G6-prep.

## Offline evidence (2026-11-17)

- `python3 scripts/tests/test_g5_scenario.py` — 9/9 OK (`target-g4`)
- `cargo test -p engine --test test_g5_s_hot_dir` — three distinct mkdirs, one directory, depth 3
- `cargo test -p engine --test test_g5_s_pipeline` — depth-2 bound
- `cargo test -p rmds --bin ceph-rmds journal::tests` — pipeline queue
- `engine::tests::g5s_pipelined_mkdir_pair` — overlap guard in `execute()`

## Enable on cluster

```ini
[mds.rust]
rmds_journal_pipeline = 16
rmds_metadata_txn = plan
```

Rebuild `target-g4/debug/ceph-rmds`, restart on fs `a` (no `newfs`).

## Milestone gate (G5-S fully closed)

1. Offline suite above (done)
2. `test_g5_live_concurrency.py` PASS, N ≥ 8 (automated in closeout)
3. `scripts/recovery_trial.py g2` after concurrency soak with pipelining (PASS 2026-11-16, pipelining on)
4. `scripts/tests/test_g4_scenario.py` PASS on fuse (automated)
5. Workplan + decision log (done)

```sh
# One command (offline G5 + local-cluster + live G5-S + G2 + G4):
scripts/automated-local-gates.sh --build /path/to/ceph/build

# Live closeout only (after cargo build):
scripts/g5-s-closeout.sh --build /path/to/ceph/build --keep
```

Log:
- [2026-11-16] Milestone defined; phase 1 journal pipelining.
- [2026-11-17] Root cause fixed: `execute()` blocked on any uncommitted commit; pipelined create ops bypass when `commits.len() < journal_pipeline_depth`. Hold pins detached on submit. Hot-dir + pipeline tests added.