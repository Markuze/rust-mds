# dirstore
Task: "i dont want all these checkpoints, i want the same semantics as c++ mds has, but highly concurrent mds." Decisions (Igor, 2026-11-25): safe replies only for now (unsafe later); on-demand directory load and cache limit from the start; directory-object store first on one shard, then multi-shard; one-time conversion of fs `a` (no newfs).
Status: S1 codecs are in `crates/store/src/dirobj.rs`. Three unit tests pass (round trip, unknown tail, byte bound, key order, rejected remote inode). S2 is next: primary location trailer on each WAL inode image.
Context:
- Design: `design/dirstore.md`. Replaces full-image checkpoints (`design/store.md` sections 4, 6). WAL, control object, fencing, allocator and session ordering stay.
- Writeback folds committed `JournalRecord`s per object; it never reads engine memory. Per-object `seq` xattr gives an idempotent replay rule.
- Related ledgers: `current/subtree-shards.md` (shard plan, measurements, open livelock), `current/single-rank-scaling.md`.
- Live state: fs `a` paused at checkpoint Capacity (4 KiB/inode estimate over 1 GiB, about 262k inodes). Config workaround given to Igor (raise `rmds_max_checkpoint_bytes`, `osd_max_write_size`, `osd_max_object_size`).
- Uncommitted perf fix: `retry_charge.rs` scans only affected sessions (64 workers 2,651 to 4,924 ops/s).
Next: S2 record trailer. Each inode image in a `JournalRecord` names its primary `(dir, name)`, or root, or stray. Old records still decode. The engine fills the location for every record kind.
Log:
- [2026-11-25 22:20] Design note and ledger written after Igor's four decisions.
- [2026-11-26 10:35] Pipelined admission now stops when a checkpoint is wanted (`pipeline_admits`). Offline test `pipelined_admission_drains_for_a_wanted_checkpoint` passes. Live restart of the hung mdtest was not run from this session.
- [2026-11-27 13:35] S1 landed. `dirobj` encodes directory values, session retry state, jobs, the shard allocator, primary links, the root image, `seq`, and object names. A longer frame of the same version decodes as the known fields. An encoded value longer than `max_bytes` returns `Capacity`. A remote dentry cannot carry an inode.
