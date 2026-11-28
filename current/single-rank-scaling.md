# single-rank-scaling

Task: "my first phase goal is to have single rank but highly concurrent and scalable with the cores. i want to see that all cores are busy but the clients throughput is very high"

Status: Measurement and stability work only. No concurrency design is chosen. The user must select the design before implementation (see Next).

Verified on 2026-11-25 (filesystem `a`, 16 cores, one OSD, kernel client, `scripts/overlap-stress.py` phase 1, 16 workers, one directory for each worker, 3 s):

| Item | Before | After the retry-charge fix |
|---|---|---|
| Client operations per second | 386 | 1,331 |
| Create p50 latency | 44.7 ms | 13.1 ms |
| Metadata thread CPU | 70.5 % of one core | 23.3 % of one core |
| `ceph-rmds` process CPU | 79 % of one core | 48 % of one core |
| `ceph-osd` CPU | 40 % of one core | 77 % of one core |
| Host CPU, 16 cores | 9.6 % | 9.4 % |
| Journal queue depth, peak | 1 | 1 |

Fixes in the working tree (not committed):
- `crates/engine/src/engine/retry_charge.rs`, `retry.rs`: `Projection::charge` visited every inode on every `Engine::step`. It now visits only the retained retry targets. Engine and daemon tests pass (daemon 197 passed).
- `crates/mds/src/server/runtime.rs`: `input_capacity` now uses the same count as `Runtime::enqueue` (queue length plus owned inputs). The mismatch caused the fail-stop "input queue capacity before engine mutation".
- `crates/mds/src/daemon.rs`: the main loop stops the read of messenger events while the held queue is above half of its budget (serving state only). Observed: `held_inputs=512`, no fail-stop.
- `crates/mds/src/daemon.rs`, `runtime.rs`: `job_slots()` limits data jobs to the free control slots. This removed the fail-stop "lifecycle completion capacity" during clientreplay.
- `crates/mds/src/config.rs`: new settings `rmds_max_wal_keys` and `rmds_max_checkpoint_bytes`.
- `crates/mds/src/persistence.rs`: warnings name the checkpoint stage that failed.
- `crates/mds/src/daemon.rs`: a job result waits in `JobAttempt.completion` when the control queue is full. `drive_jobs` delivers it later. Cause: a second "lifecycle completion capacity" fail-stop at 11:27:28, after the 20 s run. Tests pass. Not yet verified live.
- `crates/engine/src/engine/durable.rs`, `step.rs`, `retry_charge.rs`: `first_uncovered_writer_range` reads the job table one time for each step. The old scan read every job for every inode on every `CloseSession` step. The rank stayed in `up:reconnect` at 99 % CPU for 10 minutes while it closed a session with about 10,000 writer ranges. Engine and daemon tests pass (525 passed). Not yet verified live.
- Earlier in the session: `wal_checkpoint_ready`, the pressure reset after a checkpoint, `RMDS_PRESSURE=1` log line, `sample_uncommitted`.

Open defects found, not fixed:
1. Requests do not overlap. Peak journal queue depth is 1 with 16 workers in 16 different directories. Cap-flush bursts reach depth 16. `current/single-rank-concurrency.md` states that pipelined creates overlap; the live measurement does not show it.
2. The daemon sends one record for each RADOS write, one write at a time (`persistence.rs`, `records = [body]`). Depth 16 gave 1,287 records/s; depth 1 gave 710 to 1,150 records/s. Group commit is not implemented. `Limits.max_batch_records = 64` exists.
3. `Engine::replay_record` builds a full state image, restores a candidate engine, and validates a second full image for each record. Measured: 7,907 records in 536 s (68 ms for each record).
4. The checkpoint is a full image. `encode_checkpoint_bounded` charges 4,096 bytes for each inode against `max_checkpoint_bytes` (default 64 MiB). The checkpoint fails with `Capacity` above about 15,000 inodes, then admission stays paused. The real image is about 5 MiB. The pressure latch does not clear without a restart.
5. Checkpoint generations have no garbage collection (1,402 objects now).
6. Reconnect of a kernel client with about 1,600 caps exceeds the recovery input budget (`MAX_RECOVERY_INPUTS = 1024`). Workaround: unmount the client before a daemon restart.
7. `store` test `unknown_tail_fields_of_the_same_version_are_ignored` fails. Cause: the schema-3 stamp trailer decode in `crates/store/src/record.rs` (changed earlier in this session). The format decision belongs to the user.

Context:
- Local settings in `/var/tmp/rust-mds-local/ceph.conf` `[mds.rust]`: `rmds_max_wal_bytes = 17179869184`, `rmds_max_wal_keys = 16384`, `rmds_checkpoint_records = 4096`, `rmds_max_checkpoint_bytes = 1073741824`, `rmds_max_checkpoint_generations = 2048`. Original: only `rmds_metadata_txn = plan`, `rmds_journal_pipeline = 16`, `mds_join_fs = a`, `rmds_max_checkpoint_generations = 512`.
- Build and start: `CARGO_TARGET_DIR=<repo>/target-g4`, `RMDS_LOG=/tmp/ceph-rmds-stress.stdout RMDS_PRESSURE=1 devcluster/local-cluster-rmds.sh start`.
- The stress needs `sudo -E env ...` because `/mnt/rmds` is root-owned.
- `perf` is not installed for kernel 5.15.0-1114. Stack samples came from `gdb -p <pid> -batch -ex "bt 60"`.
- Rejected: a larger queue as the cure for the fail-stops. The constants `CONTROL_INPUTS` and the recovery limits are unchanged.

Next: The user selects the concurrency design. Options: (A) subtree-shard actors in one daemon, one engine and one journal stream for each shard; (B) fix request overlap and add group commit in the single engine first; (C) both, B then A. Then write the tests for the selected step before the code.

Log:
- [2026-11-25 10:34] Rank active after the job backpressure fix. First clean run: 386 operations per second, metadata thread 70.5 %.
- [2026-11-25 10:41] Stack samples: 9 of 10 busy samples in `retry_charge::Projection::charge`.
- [2026-11-25 10:42] After the fix: start in 5 s with an empty journal; journal rate 1,140 records/s.
- [2026-11-25 11:05] Clean 3 s run: 1,331 operations per second. Then `checkpoint write failed error=Capacity generation=701`.
- [2026-11-25 11:13] Restart with `rmds_max_checkpoint_bytes = 1073741824`. Replay of 9,264 records took 12.6 minutes (82 ms for each record). The checkpoint then passed.
- [2026-11-25 11:27] 20 s run: 17,065 operations, 849 operations per second, 0 errors, p50 12.5 ms, p99 48.7 ms, maximum 5.4 s (checkpoint pause), metadata thread 31 % of one core, OSD 90 % of one core. The daemon then fail-stopped ("lifecycle completion capacity").
- [2026-11-25 11:33] INVALID RUN, do not cite: the mount failed and the stress ran on the local directory `/mnt/rmds` (13,600 operations per second is the local disk). Leftover local directory `/mnt/rmds/stress-hot-443028` (about 163,000 empty files) is still on the root disk. Removal needs the user: `sudo rm -rf --one-file-system /mnt/rmds/stress-hot-443028` while `/mnt/rmds` is not mounted.
- [2026-11-25 11:41] Restart with the session-close fix. Journal tail 86,914, trimmed 79,244: 7,670 records to replay. `/mnt/rmds` is not mounted. Replay was still in progress at 11:48.
