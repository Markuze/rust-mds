# ceph-ondisk-compat

Task: "mandatory req is that rust mds must must must be fully bckw comp with existing ceph fs data. there is NO option to convert or whatever existing fs." Then: "i dont care about exisitng a or b dev clusters, you can delete all of them [...] when ALL the job is done, this mds will work seamlessly with ANY existing ceph fs cluster. this rust mds is 1:1 replacement for the exisitng mds. all existing data MUST work"

Status: **Not a replacement yet.** Bit 63 is removed and pushed (178d6ac); 6b45932..375fe0a are committed, not pushed. The daemon serves a C++ file system read-only (opt-in). `crates/cephfs/src/write.rs` (uncommitted) builds journal events for create, mkdir, symlink and setattr that the C++ MDS and the Ceph tools accept. The daemon does not use it. Stage 2 of `current/subtree-shards.md` is stopped.

Requirement, as read from the task: a 1:1 replacement. The Rust MDS reads and writes the Ceph format. A C++ takeover afterwards is not required (decision below). Every existing tool works unchanged. No conversion, no private object and no private compat bit.

Deployment (Igor, 2026-11-29): "we dont supoprt mixed cluister where some ranks are rust and some c++. wjen new rust mds are dep;loyed (using fs fail), i just want the cluster to start back as usual." So: `ceph fs fail`, deploy Rust on every rank, start. D17 therefore does not conflict. Rust must start from the state `fs fail` leaves: unflushed journals on every rank, open client sessions, and possibly unfinished multi-rank operations. Rollback (Igor, 2026-11-29): "No, Rust only". Going back to C++ after Rust has run is not required. This does not allow a private format: conversion of an existing file system stays ruled out, so Rust keeps reading and writing the Ceph format in place. C++ and the Ceph tools stay useful as test oracles on dev clusters. C++ is the reference only. Scope (Igor, 2026-11-29): "all existing tools mus keep workinbg, we build ONLY NEW MDS, not the whole cephfs. again, we just want to replace the MDS. all other tools should work as before. all data must be compatible with no changes with new mds". So no on-disk state, command, report or message that another program uses may be dropped or changed. An earlier version of this paragraph allowed skipping some; that is withdrawn.

## Decisions that conflict

| Decision | Conflict |
|---|---|
| D2 | Private on-disk format. Root conflict. |
| Decision 2 | Private compat bit. Removed from the code. |
| D1 | Only current clients. Existing clusters have older ones. |
| D3, D4 | Shards and multi-stream WAL. The Ceph format has one journal per rank. |
| D5 | One frag per directory. Existing directories are fragmented on disk. |
| D8 | Snapshots are P1. Existing data has them; a wrong write can lose snapshot data. |
| D7 | Safe replies only. Allowed, but slower than C++ for clients. |
| D12 | Inline data OUT; fscrypt, charmap, quarantine P2. All are in existing inodes. |
| D16, section 6 | Cross-rank 2PC and `up:resolve` OUT. A multi-rank file system can have uncommitted peer updates in its journals. |
| D10, D13 | Scrub and parts of the admin surface P1. |
| msgr1 only | A cluster may require msgr2 or secure mode. |

Catalog items outside P0 (432 of 935), each to be reclassified. Some are C++ internals and can stay out.

| Area | OUT | P1 | P2 |
|---|---|---|---|
| ADM | 8 | 20 | 19 |
| BG | 14 | 16 | 3 |
| CACHE | 53 | 3 | 2 |
| CAPS | 31 | 23 | 4 |
| CLU | 17 | 5 | 3 |
| MULTI | 21 | 1 | 2 |
| NS | 10 | 6 | 5 |
| PROTO | 4 | 3 | 5 |
| QOS | 14 | 17 | 37 |
| SNAP | 4 | 24 | 2 |
| STORE | 50 | 5 | 1 |

## Tool interface, measured 2026-11-29

| Interface | C++ MDS | Rust MDS |
|---|---|---|
| `ceph tell mds.*` (`MCommand`) | 98 command names | 0: every command tried times out, with no error reply |
| Admin socket (`ceph daemon`) | yes | no socket |
| Reports to the mgr (`MMgrOpen`, `MMgrReport`) | yes | no code |
| Offline tools (`cephfs-journal-tool`, `cephfs-data-scan`, `cephfs-table-tool`, `cephfs-meta-injection`) | work on the Ceph format | nothing to work on until step 4 writes it |
| File backtraces (`parent`) and `layout` xattrs on data objects | written | not written on fs `a` |

The 98 names come from `get_command_descriptions` of 22.0.0-1051 and differ between releases. Users of these interfaces: cephadm, Rook, the dashboard, the mgr volumes and stats modules, cephfs-top, cephfs-mirror, scrub, monitoring. D2, D10 and D13 and the catalog entries behind them conflict. The tiers of `design/minimum-feature-set.json` (226 OUT, 123 P1, 83 P2) need a new review against this scope: an item stays out only if nothing outside the MDS can observe it.

## Plan

1. Remove bit 63. **Done.**
2. Read the format. Directory objects (**done**, see evidence), dirfrags, journal (`Journaler`, `LogEvent`, `EMetaBlob`), InoTable, SessionMap, SnapServer, OpenFileTable, PurgeQueue, `sr_t`, backtraces.
3. Load an existing file system read-only and serve it. Compare with the C++ MDS on a copy.
4. Write the format: journal first, then directory commit, tables, backtraces. Proof: C++ MDS takes over, `cephfs-journal-tool`, `cephfs-data-scan`, scrub.
5. Deployment test: `fs fail` under load with clients mounted, Rust on every rank, clients continue, with crashes.
6. Tools: `ceph tell`, admin socket, mgr reports, scrub and damage, each compared with the C++ MDS. First: answer every unknown command with an error instead of no reply.
7. Remove the `rmds.*` store. Redesign multi-core around one journal per rank.

## Evidence for directory objects (2026-11-29)

- fs `b`, written by the C++ MDS (22.0.0-1051): all 49,873 dentries decode and re-encode to identical bytes, with 38 `fnode_t` headers and both `.inode` objects.
- The decoded namespace equals the listing through a C++ MDS mount: 49,862 paths; ino, type, mode, uid, gid, size, nlink, mtime, symlink target and user xattrs. One line differed, a device node: the reference decoder reads the same `rdev` as this crate; the listing script packed major and minor differently.
- `ceph-object-corpus` 0.52 to 20.3: 242 of 242 samples of `inode_t`, `InodeStore` and `fnode_t` decode, and `ceph-dencoder` reads the re-encoding exactly as the original. These checks first failed for 16.x and later: `flags` is one byte, not four.
- Run: `CEPH_OBJECT_CORPUS=<dir> CEPH_DENCODER=<path> cargo test -p cephfs`. It skips, and passes, when they are unset.

## Evidence for the journal and the loader (2026-11-29)

- `kill -9` of the C++ MDS on fs `b` right after a workload and a sync. On disk: 4,973 journal events, 4,562 dentries from the journal. Updates: openc, cap update, rename (files and a directory with contents), link_local, mkdir, symlink, scatter_writebehind. One directory was split into 8 fragments (prepare, commit, finish in the journal).
- The loader's tree equals the tree that the restarted C++ MDS lists: 54,323 paths, 0 differences (ino, type, mode, uid, gid, size, nlink, mtime, symlink target, user xattrs).
- 4,967 of 4,967 `EMetaBlob` re-encode to identical bytes.
- Negative controls on the same dump: journal cut at the header's `write_pos`, 4,461 lines differ; last entry torn, one event lost and 2 lines differ; bad sentinel, journal shorter than `write_pos`, truncated dentry and missing directory object are all refused.
- Object corpus, 9 types: 945 samples. 851 read the same before and after our encoding, 94 (0.52 to 0.66) are refused by us and by `ceph-dencoder` alike, 0 differ.
- The first version read `stream_format` as four bytes. The live journal found it.
- The loader refuses: more than one rank, peer updates, exports and imports, journal reset or rewrite, uncommitted or rolled back fragmentation.

## Second crash test: deletes and snapshots (2026-11-29)

- Same method, deletes approved by Igor and limited to a directory the test creates. 673 events: unlink, rmdir, rename over a file and over a directory, hard links losing either name, truncation, two snapshots with deletes, rewrites, a moved directory and setattr below them, five files unlinked while open.
- Loader against the restarted C++ MDS: 54,571 lines (57 of them snapshot contents), 0 differences. The five open files are strays with the expected inode numbers. 667 of 667 `EMetaBlob` byte-identical.
- `sr_t` 70 and `SnapInfo` 60 corpus samples: all equal.

## First writes in the Ceph format (2026-11-29)

- With no MDS running and a backup of the pool, 28 `EUpdate` entries built by Rust were appended to the journal of fs `b`: mkdir, openc, symlink, setattr (mode, owner, mtime, xattr), nested directories, setgid, a non-ASCII name that ends in `_head`.
- `cephfs-journal-tool`: integrity OK, 0 errors, event names and paths shown. The C++ MDS replayed them: 25 new paths with the expected attributes, one changed line (the parent's mtime), nothing else. No inode number collides. After a flush: backtraces on the data objects name the full paths, `ceph.dir.*` statistics are right, a reload by Rust equals the C++ listing.
- Scrub (recursive, force, no repair): no error on these directories. Control: the same writer with a wrong `fragstat` gives a scrub error in the log and the cluster log. `damage ls` stayed empty for it, so `damage ls` alone proves nothing. The control directory was repaired by scrub.
- Offline: the writer's state equals the state a reload gives (tree, fragment headers, inode table).
- Refused: fragmented directories, inodes in a snapshot or a realm with snapshots, pending statistics, the legacy journal format, a torn journal, snapshot table events in the journal. Not written yet: unlink, rmdir, rename, link, client requests and sessions, cap updates, truncate, segments, subtree maps, the journal header, directory commit, tables, backtraces (the C++ MDS wrote them from the journal here), trimming. Quotas and inherited layouts are the caller's task.

## `ceph fs fail` with a client connected: sessions and inode table (2026-11-29)

- `crates/cephfs/src/tables.rs`: `session_info_t`, SessionMap, InoTable, `ESession`, `EPurged` and the table part of `EMetaBlob::replay`, with version gating. A version gap is an error; the C++ MDS forces the version in some of these cases.
- fs `b`, kernel client mounted, 4,970 unflushed events, then `ceph fs fail b`. Loader: 1 session with 427 completed requests and 5 preallocated ranges, all equal to what the C++ MDS held in memory before. Inode table version and free set equal to what the C++ MDS stored after it started back. 59,032 tree and snapshot lines, 0 differences.
- Corpus: 20 `session_info_t` samples equal. Six of seven mutants of the replay rules fail a test; the seventh is equivalent.
- Not exercised live: more than one session, session close in the journal, `EPurged`, `fs fail` during a workload. Not read: SnapServer, purge queue, open file table. The daemon does not use the tables: it still refuses client sessions.

## The daemon serving an existing file system read-only (2026-11-29)

- `crates/mds/src/cephfs_ro.rs`. Layers against writes: an allow-list of read operations, no data-pool handle in the server, a read-only engine, refusal of any journal record with a change, `FORCE_RO` to clients.
- fs `b` served by Rust to a kernel client, against the same mount through C++: 54,514 paths and 54,453 file contents (files up to 1 MiB), 0 differences. The C++ MDS took the rank back with an identical tree and contents.
- Metadata and data pool before and after: same fingerprint of data, xattrs, omap and headers of every object, and the same `write_ops`.
- Metadata changes: create, mkdir, rename, link, chmod, utime, setxattr, truncate, mksnap all EROFS. Data writes with read caps held: write, append, direct, fallocate, ftruncate EROFS at the write; mmap store SIGBUS. `open` for write succeeds when the kernel holds read caps, as it does not ask the MDS.
- Found by the live test: a cap update asking for `max_size` produced a `ClientRanges` record in read-only mode. The last layer stopped the daemon. Fixed in the engine; a test reproduces it.
- Refused: more than one rank, client sessions in the table or the journal, inline data, fscrypt, pending truncate, files open for writing, dangling links. Ignored: snapshots (`.snap` is empty or wrong), strays, quota realms. The whole metadata pool is read into memory.

## The daemon on an existing file system (2026-11-29, observed)

The current `ceph-rmds` (no bit 63) was started with `mds_join_fs = b` while the C++ MDS was stopped. The monitor gave it rank 0 in up:replay. It stopped after 1 s: `persistent startup failed closed: MissingState`. A dump of the metadata pool before and after has the same SHA-256 (88 objects, data and omap entries; omap headers and xattrs are not in the dump). The fs compat and the rank state did not change. The C++ MDS took the rank back and listed the same tree. **Answer: the daemon does not run with an existing file system. It refuses and leaves it usable.**

First crash test, not exercised: unlink, rmdir, rename over a file, strays and purge, snapshots in the journal, truncation, and replay of sessions, InoTable and SnapServer. Damaged input other than the controls above.

The six `ceph-dencoder` test failures recorded before were a missing library path in the shell: with `/var/tmp/rust-mds-local/env.sh` sourced they pass.

Not covered for directory objects: a dentry deleted under a snapshot, fragmented directories, inline data, fscrypt, charmap with content, remote links with an alternate name, old `I` and `L` markers, layouts in the old encoding outside the corpus, multi-rank. Xattrs in C++ `ceph.*` vxattrs (quota, layout) are decoded but were not compared through the mount. ctime, atime and btime were not compared through the mount; byte identity covers them.

Other facts: without bit 63, the monitor no longer promotes a new binary into fs `a`, whose map holds the bit. The daemon running on fs `a` is the old binary. Until step 3, a Rust standby promoted into an existing file system stops with `MissingState`; a C++ standby can still take over.

Next: unlink, rmdir, rename and link events, each proven the same way. Then directory commit, tables, backtraces and trimming, so that no C++ MDS is needed to finish a write. Then connect the engine.

Log:
- [2026-11-29] Audit. Requirement clarified as 1:1 for any cluster. Codec crate for directory objects. Bit 63 removed. `/compat` (19 entries plus 300 files, one snapshot) was added to fs `b` as test data. A step that deletes a file under a snapshot was blocked by a safety check and was not run.
- [2026-11-29] Journal codec, replay overlay and read-only loader. Crash test against the C++ MDS: 54,323 paths equal.
- [2026-11-29] Second crash test (deletes, strays, snapshots): 54,571 lines equal. Daemon run against the C++ fs `b`: refuses with `MissingState`, no change, C++ MDS takes it back.
- [2026-11-29] Read-only serving proven on fs `b`, with real write attempts. One test run was interrupted while fingerprinting; its pools were verified unchanged afterwards and the test was repeated in steps.
- [2026-11-29] Deployment model set by Igor (`fs fail`, all Rust). Sessions and inode table read and replayed; equal to C++ after a real `fs fail`.
- [2026-11-29] Rollback to C++ is not required (Igor). The Ceph format stays.
- [2026-11-29] Scope: replace the MDS only, every other tool works as before. Tool interface measured: 98 commands against 0.
- [2026-11-29] Lockout fix pushed to the feature branch on request (178d6ac). `origin/main` (5e3a03a) still has the bit. First Rust-written journal events accepted by C++, the journal tool and scrub.
