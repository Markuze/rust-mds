# g5-concurrency

Task: Close workplan G5 — concurrency proof, WAL path, and per-stream receipts on stream 0.
Status: **Gate closed 2026-11-16.** Proof, codec, in-memory RADOS append, daemon receipts, and checkpoint coverage passed. Runner: `python3 scripts/tests/test_g5_scenario.py`. Live WAL stays `rmds.wal.0.0`. Client requests still use one `Engine::step` record on stream 0.
Context: `MetadataTxn` carries a read set, a write set, locks, mutations and dependency tokens. Distinct names in one directory execute together. The same name restarts. `rfiles` is a one-shot commutative delta. Revocation blocks execute and publish. Unlink deletes once. Streams 0 and 1 have separate commit tokens. Stalling stream 0 leaves an independent flush free to publish. A reroute preserves order through a dependency token. Checkpoint coverage is per stream. Recovery matches a full oracle. The worker proof records ops/sec, p99, cores and scaling efficiency.
Next: Milestone **G5-S** — single-rank serving concurrency (`current/single-rank-concurrency.md`). G6 only after G5-S or an explicit skip. Do not open `rmds.wal.1.0` on filesystem `a` without assignment.

Log:
- [2026-11-16 15:45] Added the first scheduler. Three tests passed.
- [2026-11-16 16:00] Finished the mock proof: deletion, exact rfiles, two streams, stall, reroute, checkpoint oracle, and 1 to 16 workers. Nine tests passed.
- [2026-11-16 16:10] Two `MemJournal` streams commit apart. `test_g5_namespace_bodies_round_trip` encodes and decodes the namespace bodies. No live append.
- [2026-11-16 16:20] Mutations overlap on per-name locks. Revocation is one generation. `rstat` round-trips. `g5_bodies_append_through_the_wal_and_streams_commit_apart` appends through `StableStore` on two in-memory backends. The live object is unchanged.
- [2026-11-16 16:30] `DaemonJournal::complete_stream` records a flush receipt without moving stream 0. The scheduler publishes from `coverage()`. A checkpoint round-trips stream 1 and leaves a stream-0-only image byte-identical.
- [2026-11-16 16:45] Gate closed. `python3 scripts/tests/test_g5_scenario.py` — five offline tests OK. Docs and ledger updated.
