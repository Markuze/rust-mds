# subtree-shards

Task: "my first phase goal is to have single rank but highly concurrent and scalable with the cores. i want to see that all cores are busy but the clients throughput is very high." Then: "i must stress test single rank with big fs and highly parallel execution first, to show significant improvement vs existing mds. we must eliminate global mds lock and do non overlapping ops in parallel so it will scale out with num of cores." Then: tokio async execution with more threads, subtree as the shard unit, fully automatic (no user pinning). Order selected 2026-11-25: static automatic placement first, then migration and a dynamic balancer.

Status: **STOPPED 2026-11-29**: existing CephFS data compatibility is mandatory and is not met (`current/ceph-ondisk-compat.md`). Stage 0 done. Directory-object store live on fs `a` (ba6c926). Stage 1 committed and pushed (store ae31020, daemon 2abac40); fs `a` runs `rmds_shards = 4`. Stage 2 started, uncommitted: an engine restores a shard above 0. Not done in stage 2: engines on tasks, router, session fan-out, per-shard inode ranges. Open: `test_g4_cluster` fails while fs `a` has shard 1-3 objects (see log).

## 1. Target

One MDS rank. Clients see one rank and one frag, as today. Inside the daemon, N shard actors run on the tokio multi-thread runtime. N defaults to the number of cores.

- A shard owns a set of subtrees. It has one `Engine`, one journal stream and its own checkpoints.
- One tokio task owns each shard engine. The engine stays `&mut self` and never blocks. No lock protects shard data.
- Shards exchange messages only. Two operations in different shards run on different threads at the same time.
- Each shard replays its own stream at startup. Replay of N shards runs in parallel.

This follows `design/store.md` sections 6 and 7 and decision D3 (2026-10-28). A shard is not a subvolume. Inode numbers are not ownership.

## 2. Ownership model

- A subtree root is a directory. Its shard owns the root directory inode, its dentries, and every inode linked below it, down to the next subtree root.
- The parent shard keeps the dentry that names the subtree root, and a boundary copy of the root inode for lookup, getattr and readdir.
- Caps on an inode live in the shard that owns the inode. A cap revoke for a directory's contents is local to that shard.
- Recursive statistics (`rstat`) and directory statistics cross a boundary as asynchronous deltas from the child shard to the parent shard. Bounded staleness is accepted, as in the C++ MDS lazy propagation.
- Each shard allocates inode numbers from its own delegated range. The allocator already delegates ranges (day-one hook 5.1).

## 3. Placement, first version (static, automatic)

The MDS chooses the shard of a new directory when the directory is created. The choice never changes until migration exists (stage 6). The user does not pin anything.

Decided 2026-11-25 (Igor): option (b). Every new directory starts a subtree on `hash(ino) mod N`. This spreads any layout. Every mkdir, rmdir and cross-directory rename is a cross-shard transaction when the parent and child hash to different shards, and statistics cross a boundary at every level. The later balancer may merge small subtrees back into their parent's shard.

## 4. Routing in the daemon

- The front door decodes a client message and routes it to the shard that owns the target: the parent directory for a dentry operation, the inode for a cap message, getattr or setattr.
- An ino-to-shard index maps each inode to its owner. It is volatile and is rebuilt from the shard checkpoints and streams at replay.
- A retried tid goes to the shard that ran the first attempt. The router keeps that mapping for the life of the completed-request record.
- Session open and close fan out to every shard. Close finishes only after every shard has cleaned the session.
- Replies go out through the existing per-session funnel, in the order each shard commits.

## 5. Cross-shard operations

mkdir and rmdir of a subtree root, rename and link across shards use prepare, commit and drop (`design/store.md` section 7). The coordinator is the shard that owns the surviving name. The reply waits for every participant's commit to be durable. The `engine::shard::Actors` prototype is the starting point. It is test-only today and runs on one thread.

## 6. Stages

Each stage has offline tests before code, and a live check where it applies.

0. Prerequisites for a big filesystem: checkpoint generation collection with guarded retirement (decision 2026-10-22 "Checkpoint collection" requires it before deletion), and a C++ MDS baseline on this cluster.
1. Multi-stream store: shard N uses `rmds.wal.N.0` and its own checkpoints, with its own owner guard. One persistence worker for each shard.
2. Shard runtime: N engines on tokio tasks, router, session fan-out, per-shard inode ranges. All placement still in shard 0. Must keep G2 recovery.
3. Cross-shard mkdir, rmdir, rename and link; boundary copies; statistic deltas.
4. Static automatic placement (section 3). First multi-core measurement.
5. Stress on a big filesystem: millions of inodes, many clients, compared with the C++ MDS.
6. Subtree migration between shards. Inside one rank no client cap export or session migration is needed.
7. Dynamic balancer as a policy on top of migration.

## 7. Risks

- Stages 1 to 3 are large. About 4,000 lines of daemon runtime and recovery code assume one engine.
- The per-record full-image replay cost falls with shard size and with parallel replay, but stays per record. Revisit if restart time blocks stage 5.
- Group commit inside one shard is not in this plan. Add it if one shard's journal limits a stage 5 result.

Context:
- Reused: `engine::shard` (`Actors`, `Home`, `BoundaryCopy`, `prepare_move`, `rename_across`, `link_across`, `propagate_rstat`), `crates/mds/src/shard_table.rs`, `rmds.shardmap` (32-byte object written by bootstrap).
- Cluster: OSD memstore raised to 8 GiB on 2026-11-25 (`/var/tmp/rust-mds-local/ceph.conf`), restarted with `devcluster/local-cluster.sh stop` and `start`. Data kept.

Next: (1) Igor decides about `test_g4_cluster`. (2) Igor decides the per-shard inode ranges: a persistent choice; `(N+1) << 40` collides with the C++ `InoTable` ranges of later ranks, and shard 0 of fs `a` already owns all of `[1 << 40, 2 << 40)`. (3) Restore one engine per shard in the daemon from `ShardLoaded.state`, each on its own task. (4) Router and session fan-out.

Authorized 2026-11-25 (Igor): placement (b); C++ baseline on a separate filesystem; checkpoint collection as stage 0.

Log:
- [2026-11-25 13:35] OSD memstore 1 GiB to 8 GiB, cluster restarted, 1,420 metadata objects kept. Rank replay of 47 records, then clientreplay.
- [2026-11-25 13:40] Design note written. Order: static automatic placement, then migration, then balancer.
- [2026-11-25 14:30] C++ baseline: stock `ceph-mds` on fs `b` (`devcluster/local-cluster-cpp.sh`, cache limit 8 GiB), same overlap workload: 3,996 ops/s, 152% of one core, `ms_dispatch` thread 75% busy. Rust rank peak was 1,331 ops/s.
- [2026-11-25 15:10] Stage 0 part 2 done offline. `StableStore::collect_checkpoints(owner, max_deletes)` in `crates/store/src/stable.rs` removes checkpoint objects that recovery cannot read: generation below `published - keep + 1`, and older-epoch orphans at or above the published generation. It never removes a newer unpublished object of the published epoch. A fenced owner gets `Fenced`. Missing objects count as removed. Manifests go before state objects. `Limits::checkpoint_keep` (store default 0 = off; daemon `rmds_checkpoint_keep`, default 2). With keep above 0 the generation-number cap is off; the listed-object backlog check still bounds space. The worker calls collection before each checkpoint write (batch 4,096). A non-fence failure only logs a warning. Test backends in `stable.rs` and `crates/mds/src/test_backend.rs` support DELETE. New tests: 7 store tests, 1 daemon test (128 checkpoints, at most 6 objects left). Workspace tests: all pass except the known `unknown_tail_fields_of_the_same_version_are_ignored`.
- [2026-11-25 15:30] Live GC verified (1,418 to 6 objects). Incident: GC removed bootstrap seed generation 1, which `validate_ready` needs; restart failed with `MissingState`. Repaired by re-putting the two seed objects from the `rmds.format` plan. Code now never collects generation 1; regression test added. Also done: `Engine::replay_batch` (replay of 3,080 tail records from over 8 min to 5 s), precomputed truncating-inode set in `pending_jobs` (job completions were quadratic), group commit (`DaemonJournal::take_writes`, `CommandKind::AppendBatch`), pipelined admission in `WaitingCommit` (`pipeline_admits`), `trim_keys`, `MAX_DATA_JOBS` 64.
- [2026-11-25 15:30] Measured (debug build, `target-g4`, kernel client): 32 workers 1,936 ops/s, 64 workers 2,492 ops/s (C++ MDS 3,996). Metadata thread at 89–97% of one core, host 13–15% busy. gdb samples show the hot path in `retry_charge::Projection::target_bytes` (BTreeMap lookups), `recovery_key_known`, `raw_recovery_cut_pending` (per-message scans). The binary was a debug profile build (`opt-level = 1`, debug assertions on); the comparison with the C++ MDS needs a release build (`target-rel/release/ceph-rmds`, builds in 26 s).
- [2026-11-25 15:45] **Open defect (livelock).** First 32-worker run after a restart on fs `a`: 30 `lookup` requests of bench root dir `r<ts>` (ino 0x1000002491b) stayed parked for 20+ min. Log: `admission stalled waiting=30 inflight=30 uncommitted=0 ... pending=0 mask=0x45 blocks=<client>:0x355`. The requesting client itself holds `Fx` (FILE_EXCL, from its own `mkdir`) on that dir. `Hold::excluded_for(FileRead)` excludes `Fx` for every client, so the lookup waits for a revoke that the client never acks, and the engine does not send another. Daemon spun at 99% CPU (retry/park loop). Not yet reproduced; earlier runs of the same flow passed. Cause not yet known; it might come from pipelined admission (uncommitted stays 0, so retry is not the blocker). Next: reproduce on a fresh mount, then write an engine test (mkdir by client A, then N concurrent lookups of the new dir by A) before any fix.
- [2026-11-25 21:50] Hang not reproduced: after the restart, 32, 64 and 128 worker runs all passed with 0 errors. Still open; cause unknown. Release build alone gave no gain (32 workers 1,749, 64 workers 2,651 ops/s). Release gdb samples (60): about 43% of active engine time was in `retry_charge::Projection::charge`, which scanned every retained completed request of every session on each admission. Fix in `retry_charge.rs`: sessions that are not the closed or the completing one are counted by length; only affected sessions are scanned. Same result values; 28 engine test harnesses pass. After the fix (release): 32 workers 2,164 ops/s, 64 workers **4,924 ops/s** (C++ MDS 3,996), metadata thread 77% and 97%. 128 workers: 1,623 ops/s, p99 142 ms, 7 admission stalls: run-to-run noise is large and the single metadata thread is the ceiling. Python load generator limits 32 workers.
- [2026-11-25 15:50] Tooling blocked: the shell tool hangs on any command that touches `/mnt/rmds` while the mount is stuck, and auto-review rejected the restart script (classifier error; approval retry failed). The old debug daemon (pid 547337) is still running and wedged. Needs a manual `sudo umount -l /mnt/rmds` and restart with `/tmp/restart.sh` (now uses `target-rel` release binary via `--binary`).
- [2026-11-28 12:40] Stage 1 store part, offline. Every store object name derives from the shard; shard 0 bytes unchanged (descriptor v2, `rmds.wal.0.0`, `rmds.checkpoint.0.*`). Shards >= 1: `rmds.wal.N.0` control object with its own owner guard, `rmds.meta.N`, descriptor v3 `[3, shard, gen, covered]`, `rmds.checkpoint.N.*` prefix. `create_stream` writes the empty tables, then the control object with an exclusive create; a retry with the same values succeeds. Subtree root: new `InodeLocation::SubtreeRoot { dir, name }` (record kind 3) when the parent directory is not in this engine; its image is in `rmds.root.N` keyed by inode number, its naming dentry stays in the parent shard's `rmds.dir.<parent>`. Closure loading starts at the fs root (shard 0) and the shard's subtree roots. Tests: `a_second_shard_stream_is_independent_of_shard_zero`, `objects_descriptors_name_their_shard`; engine+store+daemon 639 passed, 0 failed.
- [2026-11-28 14:10] Stage 1 daemon part, offline. `persistence::serve` is the command loop shared by shard 0 (`worker`) and shards above 0 (`shard_worker`). `open_shard`: a missing control object gives `create_stream` at shard epoch 1; another writer is fenced (`prove_writers`) and the stream opened at epoch + 1; then `load_objects`. Session table commands on a shard above 0 fail with `WrongFormat`. `Event.shard` routes events; `EventKind::ShardLoaded`. Daemon: `ShardStream` per shard, `drive_phase` waits for all shards. Test `shard_workers_create_take_over_and_reload_their_own_stream` (create, append, batch, flush to `shard_objects(1, 2, 3)`, takeover at epoch 2 with tail 3, stale writer `Fenced`, shard 0 objects unchanged) and `shard_count_needs_directory_objects`. Engine+store+daemon 641 passed, 0 failed.
- [2026-11-28 13:30] Stage 1 live check on fs `a`, release binary sha256 `0bfb0a9a…e6f7` (copy and conf before in `/var/tmp/shards-stage1-20261128/`). `rmds_shards = 4` added under `[mds.rust]`. First start: shard 0 loaded in 16 s; shards 1–3 created and loaded 11 ms later at shard epoch 1, tail 0; up:active 3 s later. New objects only `rmds.wal.{1,2,3}.0` (7 xattrs each) and `rmds.meta.{1,2,3}`; shard 0 object list unchanged. Kernel mount: 50 files written. Restart with the mount up: shards 1–3 taken over at shard epoch 2 with fencing, reconnect, up:active; `ls -lR` identical, contents read back, new write works. Unmounted after.
- [2026-11-29] Corrections to the 2026-11-28 14:10 and 13:30 entries. (a) No test covered a shard failure in the daemon, the activation gate or the owner check; "fails closed" came from reading the code. Three daemon tests now cover them, and each fails when its check is removed. (b) Live shards 1-3 were empty (tail 0): the live check proved creation and takeover, not recovery of shard data. The 50 files were in shard 0. (c) Live, shard 0 was compared by object name, not content. (d) `/shards-stage1` (51 files) is still on fs `a`. (e) "641 passed" ran before the live check. `test_g4_cluster` asserts that no second shard object exists; the live check created them, so 2abac40 was pushed with that test failing on this machine. (f) `shard_table` still said startup opens no later shard; fixed. (g) Two "MDS is laggy" warnings, one at each stop, were not reported.
- [2026-11-29] Stage 2, first slice, offline. `EngineConfig::shard` (0 keeps the old rules). `validate_state` for shard N: no root; a chain may end at a subtree root (a directory named in a parent outside the shard); no two roots under one name; inode numbers may be above the local floor. LOOKUPPARENT and LOOKUPNAME on a subtree root replied success without a target, which is a kernel BUG_ON for LOOKUPNAME. They return ESTALE until stage 3. Tests: `crates/engine/tests/test_shard_restore.rs` (6); five validator mutants each fail a test. Workspace before the sixth test was added: 858 passed, 7 failed (6 dencoder, 1 `test_g4_cluster`), 2 ignored. The daemon does not build shard engines yet, so none of this runs live.
