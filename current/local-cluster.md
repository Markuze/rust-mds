# local-cluster

Task: Add a small script that starts a local Ceph cluster from a built tree, for Rust MDS tests. No C++ MDS.
Status: G0–G5 proof closed on fs `a` (G5 gate 2026-11-16). Since 2026-11-28 fs `a` uses directory objects (`rmds_store_format = objects`); serve with a binary built from this tree, older binaries fail closed. G3 APPLICATION_PASS remains `/var/tmp/g3-native-r19`; `full_g3_qualified` false. Do not newfs. Do not delete `rmds.dir.*`, `rmds.meta.0` or the generation-1 checkpoint.
Context: CEPH_LIB must point at the build lib directory or ceph-mon exits looking for /usr/local/lib/ceph plugins. osd stat JSON has no space after the colon, so the OSD wait uses Python. Health stays HEALTH_ERR until an MDS starts, and this Ceph build reports ten missing manager modules. The OSD is memstore. stop sends SIGTERM.
Next: Use `scripts/automated-local-gates.sh` for full offline+G5-S automation. Helpers: `local-cluster-rmds.sh`, `local-cluster-mount.sh`. G3 follow-ups remain in `current/g3-follow-up.md`.
Log:
- [2026-11-10 10:40] Ledger created before the script.
- [2026-11-10 10:45] Cluster is up. mon quorum a, osd.0 up, 16 PGs active+clean, filesystem a, mds.rust key, no MDS.
- [2026-11-10 17:59] Fresh root process exited Legacy2. The next process with --upgrade-retry-targets reached up:active. Kernel client read back hello, then unlink. Daemon stopped.
- [2026-11-10 21:30] Built /mnt/igor/github/salieri11/ceph/build/bin/ceph-fuse. The generated git version had to be the commit hash; the packed branch name is not a C identifier.
- [2026-11-11 11:20] Native G3 trial stopped in preflight. findmnt 2.37.2 has no listmount UNIQ-ID. Rank 0 stayed up:active. No SIGKILL.
- [2026-11-11 15:22] /var/tmp/g3-native-r18 exited 0. Two native rounds, kernel and fuse stayed mounted, both client assertion sets true, cold comparison true, no early lock grant. full_g3_qualified false.
- [2026-11-11 15:40] Lock-wait cap exemption is limited to the inode being locked. A full WAL checkpoints when only those waits remain, instead of latching admission. Offline tests passed. The r18 process was not replaced.
- [2026-11-11 15:41] /var/tmp/g3-native-r19 exited 0 on the rebuilt binary. Two native rounds passed. full_g3_qualified false.
- [2026-11-16 15:10] Documented G0–G4 closeout; default MDS binary target-g4. G2 trial and G4 live scenario recorded in `current/g0-g4-closeout.md`.
- [2026-11-16 17:03] `rmds_journal_pipeline = 16` in generated conf; `scripts/g5-s-closeout.sh` live PASS (8 workers, G2, G4 fuse).
- [2026-11-18 06:00] G2 closeout failed when aborted G4 left fuse mounts in private namespaces. `mount_guard.py sweep` plus pre-G2 hook in `g5-s-closeout.sh`.
- [2026-11-18 12:05] Rebuilt Ceph. `scripts/g5-s-closeout.sh --keep` PASS: live G5 8 workers, G2 artifact `g2-c53ac4fc-d92f-44a2-85ce-91e6d2e2e727`, G4 fuse 8 tests. Workspace `cargo test --workspace` in the same gates run had no failures. Daemon start ignores `CEPH_KEYRING` so mgr/osd use their own keyrings.
- [2026-11-28 11:37] fs `a` converted to directory objects. Rollback copy `/var/tmp/dirstore-convert-20261128/`. See `current/dirstore.md`.
