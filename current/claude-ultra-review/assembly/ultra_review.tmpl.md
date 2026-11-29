# Ultra review: rust-mds at HEAD 57c30b3

> **Status: final, 2026-11-29.** Review target: `57c30b3d7f5683cbe26915815d35db5dc0b43062` (2026-11-16). Companion document: [`ultra_fix_proposal.md`](ultra_fix_proposal.md), with one fix per issue, the order of work and the procedure for agents that take a fix. Task ledger: [`current/claude-ultra-review.md`](current/claude-ultra-review.md). Evidence: [`current/claude-ultra-review/`](current/claude-ultra-review/README.md).
>
> **Main moved after the review.** `57c30b3..a7a5c23` adds 13 commits (123 files, +17,542/−318 lines): a new `cephfs` crate, directory-object checkpoints, per-shard store streams, and changes in `engine`, `mds` and `monc`. All citations stay 57c30b3 lines. Some issues can have moved, changed or closed. Check each defect at your base commit (`ultra_fix_proposal.md` section 2.3, step 2). The 27 probe patches apply to both 57c30b3 and a7a5c23.

**How to use this document.** The issue ids `UR-001` to `UR-247` are stable. Each issue has one full entry in Appendix A (heading `### UR-NNN`) and one fix entry in `ultra_fix_proposal.md` (anchor `fix-ur-NNN`). Appendix A lists the issues by severity, then by area, then by id. To print one issue with its fix, its tracker row and its probe files, run `python3 current/claude-ultra-review/tools/show.py UR-NNN` from the repository root. Every `path:line` citation of a tracked file is a line of HEAD 57c30b3, unless the text names another commit. The documents also cite untracked files of this working tree as of 2026-11-29: design notes of other tasks (for example `design/feature-triage.md`), the fault-hook draft and untracked QA tooling. A fresh clone does not have the untracked files. Appendix B lists them. Later commits move lines, so check the code before you act on a line number.

**Terms.**

- **Rank:** one active MDS (metadata server) daemon that serves the file system.
- **Fail-stop:** the daemon sets its rank-wide fatal error, stops service and exits. A standby or a restart must take over.
- **Cap:** a capability that the MDS grants to a client for one inode, for example Fx (exclusive buffered file metadata) or Fw (buffered writes).
- **WAL:** the write-ahead log of the metadata store (`rmds.wal.0.0`). **Checkpoint:** an immutable image of the engine state. Startup loads the newest checkpoint and replays the WAL tail.
- **Checked restore:** the load path that runs `validate_state` on a checkpoint or on a replayed state. It refuses a state that breaks an engine invariant, so the file system does not load.
- **Probe:** an offline reproduction test that asserts the correct behaviour. A probe fails at HEAD while the defect exists.
- **P0 constant:** a fixed limit of the first durable milestone, for example 64 retained WAL keys or 4,096 objects per data job. This review treats a P0 constant as an implementation fact, not as a design limit.

## 1. Summary

### 1.1 Verdict

rust-mds at HEAD is a coherent first durable milestone. Its main design choices hold. The engine is wire-free and deterministic. Replies and FLUSH_ACKs leave only after commit. Every production reply passes the reply-invariant check. The store guards the writer identity on every append, publish and trim. The 771 Rust tests pass.

The code is not ready for more live trials or for G5 work. The review found 247 distinct defects: 11 critical, 41 high, 81 medium, 103 low and 11 info. The critical defects form three groups:

1. **Acknowledged metadata is lost.** The MDS sends a safe reply or a FLUSH_ACK, but the committed state does not keep the change. This occurs in size recovery after a lost writer ([UR-001](#ur-001)), in an Fx-only flush back to the size before a truncate ([UR-003](#ur-003)), and in holds that ignore the caps of a client that waits in SETFILELOCK ([UR-021](#ur-021)).
2. **One request or one limit makes the file system unloadable or wedges the rank.** Client-controlled numbers reach unchecked arithmetic, or commit states that checked restore rejects ([UR-002](#ur-002), [UR-004](#ur-004), [UR-005](#ur-005)). Fixed budgets stop the rank at a limit that normal use reaches: the checkpoint preflight above about 15,500 inodes ([UR-006](#ur-006)), a full WAL while the engine is not quiescent ([UR-009](#ur-009)), and data jobs above 4,096 objects after the loss of a writer of a file larger than about 12 GiB ([UR-010](#ur-010)).
3. **Path-restricted grants do not isolate tenants.** The daemon authorizes the request text, but the engine resolves `..` ([UR-007](#ur-007)). LINK checks only the new name, not the target inode ([UR-008](#ur-008)).

Most of the 41 high defects let one client or one transport event fail-stop the whole rank, or let one client block all other clients. Section 1.4 names the main patterns.

The CI offline lane is red at HEAD. Strict Clippy fails ([UR-094](#ur-094)), and the Python discovery run fails ([UR-095](#ur-095)). Section 3 gives the details.

### 1.2 Counts

{{counts}}

The review read 99,502 lines of tracked Rust and the test, QA and deployment tooling (section 2.1). 40 review units reported 395 findings. Adversarial verification confirmed all 395 findings and corrected 239 of them (section 7.1). Clustering merged the findings into the 247 issues above. Probe agents worked on 29 critical and high issues. 27 probes exist, and each one reproduced its issue. No probe disproved its issue (section 7.4).

### 1.3 Critical and high issues

{{top}}

The Probe column tells whether a probe reproduced the issue at HEAD. The Fix wave column gives the wave of the fix in `ultra_fix_proposal.md`. Wave W0 comes first.

### 1.4 Main patterns

Section 4.9 describes 16 systemic themes. These five have the most weight:

1. **Per-client faults become rank fail-stops** (theme 1). One client's malformed message, dead transport, oversize OPEN metadata or invalid reconnect element sets the rank-wide fatal error.
2. **Bounds are terminal, not back-pressure** (themes 2 and 7). Hold queues, reclaim waiters, session rows and P0 budgets latch admission or stop the rank when they reach their limit.
3. **Validation runs at restore, not at mutation** (theme 4). The engine commits states that its own `validate_state` rejects at the next load.
4. **Client-supplied numbers lack the bounds that the C++ MDS applies** (theme 5). The serving binary is a debug build with overflow checks, so an overflow panics the daemon.
5. **Authorization runs on a daemon-side copy of the request** (theme 9), not on the inode that the engine resolves and changes.

### 1.5 What holds

- The engine crate depends only on `bytes` and `thiserror`. It does no I/O, reads no clock and uses no tokio (section 4.8).
- `Engine::step` returns Busy for every input while a commit is pending. Replies and FLUSH_ACKs leave only after commit (section 4.3).
- Every production reply passes `MClientReply::check_invariants_for` before transmission. This includes the daemon's EINVAL and EACCES replies (section 4.1).
- WAL records are self-contained and versioned. Store frames check the size and the CRC32C before any raw read (sections 4.3 and 4.5).
- Decoders check lengths before they read. msgr1 checks the header CRC before it trusts lengths, and it caps each segment at 256 MiB (sections 4.2 and 4.5).
- cephx requires CEPHX_V2 from every peer. Daemons require an authorizer by default. The messenger checks message signatures when the peers negotiate MSG_AUTH (section 4.6).
- No crate contains `unsafe` code, and the dependency set is small (section 7.5).
- Tests use seeded randomness and golden bytes from real C++ replies (section 4.7).

### 1.6 Recommended order

Fix [UR-094](#ur-094) and [UR-095](#ur-095) first, so that every later fix can pass the CI gates. Then fix the 11 critical issues, then the remainder of wave W0 (62 fixes in total). `ultra_fix_proposal.md` section 1 gives the order, the parallel lanes and the dependencies. Its section 2 gives the procedure for an agent that takes a fix.

## 2. Scope and method

### 2.1 Scope

| Scope | Content | Size at HEAD |
|---|---|---|
| Rust workspace (tracked) | 9 crates: `denc`, `auth`, `msgr`, `monc`, `proto`, `engine`, `osdc`, `store`, `mds` (package `rmds`, binary `ceph-rmds`); `src`, inline test modules, `tests/`, `examples/` | 174 files, 99,502 lines |
| Test and QA tooling (tracked) | `scripts/*.py`, `scripts/tests/`, `devcluster/mount_guard.py`, golden-data generators under `testdata/` and `crates/osdc/testdata/` | about 10,000 lines |
| Deployment and CI (tracked) | `devcluster/*.sh`, `devcluster/gctx-shim.c`, `scripts/*.sh`, `.github/workflows/verification.yml`, `tools/gen_features.py` | about 2,000 lines |
| Advisory only (untracked, other owners) | Fault-v1 daemon draft `crates/mds/src/faults.rs`, `crates/mds/src/faults/`, `crates/mds/src/server/runtime/tests/fault_hooks.rs`; untracked G3 fault, provider and NFS wire tooling under `scripts/` | about 26,000 lines |

The tracked working tree equals HEAD, so every `path:line` of a tracked file is a HEAD line, unless the text names another commit. The untracked Rust draft is not compiled at HEAD: no tracked file declares `mod faults` for it (`crates/mds/src/daemon.rs:1909` declares the tracked test module `daemon/tests/faults.rs`). Its owner ledger (`current/sol-g3-fault-hooks.md`) says ACTIVE/INCOMPLETE; its last change is 2026-10-27. Findings on untracked code carry the prefix `[untracked]` and are advisory.

Out of scope: the C++ reference tree, the kernel client tree, `mds-rust-map/` (reference material), design documents except where code contradicts them, and any live-cluster behaviour.

### 2.2 Method

1. **Baseline.** The orchestrator built and tested a clean `git archive` export of HEAD offline in the git-ignored directory `target-claude-ultra-review/` (section 3). `RMDS_LOCAL_ENV` pointed to a missing file, so no test could reach a cluster.
2. **Review round 1.** 37 read-only reviewers, one per scope: 29 subsystem units (U01-U29) and 8 cross-cutting dimensions (X01 client invariants, X02 untrusted input, X03 crash consistency, X04 concurrency, X05 panics, X06 security, X07 tests and CI, X08 architecture and documentation). Each reviewer read its files in full, checked callers and guards, and compared behaviour with the C++ MDS (`/home/ubuntu/ceph`) and, for client behaviour only, the kernel client (`/mnt/workspace/ceph-client`).
3. **Adversarial verification.** Each critical or high finding went to two independent verifiers: a *trace* verifier that re-derived the code path from a real trigger, and a *refute* verifier that tried to disprove it. A judge decided when they disagreed. Medium, low and info findings went to batch refuters (at most 6 findings per batch). A finding survives only if its verifiers confirm it. Verifiers corrected lines, mechanisms and severities (section 7.1).
4. **Fix design.** One fix designer per scope wrote 443 proposals for the surviving findings.
5. **Completeness critic and round 2.** A critic agent checked the round-1 coverage. Every tracked code file except one 29-line citation checker (`current/nfs-server-design/tools/check_cites.py`) had a unit that read it in full. The critic checked 14 candidate blind spots in the code and found them sound (section 7.5). It opened three round-2 tasks, which reported 25 findings:
   - G01: cluster-full and OSD ENOSPC/EDQUOT handling, end to end (5 findings).
   - G02: known items without a round-1 record, led by the design invariant "every MDSMap entry has a v2 address" (10 findings).
   - G03: a sweep of the `validate_state` predicates against the engine mutation paths (10 findings).

   Round 2 found 12 issues that round 1 did not report. Among them are [UR-004](#ur-004) (critical) and [UR-016](#ur-016), [UR-023](#ur-023), [UR-035](#ur-035) and [UR-047](#ur-047) (high).
6. **Clustering.** One agent merged the 395 findings into 247 canonical issues. A second agent checked every doubtful merge against the code and the verifier notes. It kept all 247 clusters, lowered one severity ([UR-082](#ur-082), high to medium) and corrected 9 titles, known fields or rationales that repeated refuted claims (section 7.2). 79 issues merge two or more findings, at most 7.
7. **Reproduction probes.** The orchestrator gave each of the 11 critical issues and 18 high issues to a probe agent. Each probe agent wrote an offline test in a disposable copy of HEAD under `target-claude-ultra-review/`, except for [UR-007](#ur-007) and [UR-015](#ur-015): the model safety filter stopped those two agents (section 7.4). Each test asserts the correct behaviour. All 27 probes reproduced their issue, and none refuted it.
8. **Area editors.** Editor agents re-read the code, used the probe results, wrote the final issue text and merged the fix proposals into one fix per issue, in chunks of at most 8 issues. One summary agent per area (18 areas) wrote the area assessment. The editors changed 8 severities (section 7.3). A cross-cutting writer wrote section 4 from all issues.
9. **Assembly and checks.** The orchestrator assembled both documents from the editor output (`tools/render.py`, `tools/assemble.py`), checked every `path:line` citation against the tree (`tools/check_citations.py`) and had independent agents review the critical and high entries against the code (section 7.6).

Standing rules applied: P0 constants (one journal record in flight, 1,024 sessions per rank, 64 checkpoint generations, 64 MiB retained WAL, 4,096-object data-work cap, whole namespace in memory, one root shard and stream) are implementation facts of the first durable milestone, not design limits. The WAL is per subvolume by design (`design/minimum-feature-set.md` 4.3, `design/store.md`). This review reports a P0 constant only where the code misbehaves at or near the limit.

### 2.3 Limits

- No live-cluster action ran. No agent touched the dev cluster on this host.
- No sanitizer, Miri or fuzz campaign ran: only the stable toolchain is installed.
- The review did not run the Python modules one by one in isolation. The host runs the dev cluster, and unprivileged user namespaces are blocked (`kernel.apparmor_restrict_unprivileged_userns = 1`), so no sandbox was available for tests that spawn the trial controllers.
- The reviewers read the kernel client code only to learn client behaviour. C++ MDS, libcephfs and kernel behaviour come from source reading, not from runs.
- Probe agents worked on 29 of the 52 critical and high issues. 27 probes exist, and each one reproduced its issue. The other 25 critical and high issues, UR-007 and UR-015 among them, rest on code reading and agent verification.
- Agent verification removed no finding. 3 of 117 refute verifiers refuted a claim, and the judges upheld all three with corrections. A refutation rate near zero can hide false positives. The mitigations were the clustering checker, the probes, the editors' second reading of the code, the orchestrator's spot checks and the document review (section 7.6).

## 3. Build, test and CI state at HEAD

Fresh run on a clean HEAD export, 2026-11-28 22:12-22:16 UTC, rustc 1.99.0, offline. Logs: `current/claude-ultra-review/baseline/`. The orchestrator removed the build directory `target-claude-ultra-review/` after the review.

| Check | Command | Result |
|---|---|---|
| Format | `cargo fmt --all -- --check` | Pass |
| Build | `cargo build --locked --offline -p rmds` | Pass, 37 s |
| Strict lint (the CI command) | `cargo clippy --locked --offline --workspace --all-targets -- -D warnings` | **Fail**, rc 101: 5 errors in `engine` |
| Default lint | `cargo clippy --locked --offline --workspace --all-targets` | Pass with 15 warnings (`engine` 5, `rmds` 10) |
| Rust tests | `cargo test --workspace --locked --offline --no-fail-fast -- --nocapture` | Pass: 771 passed, 0 failed, 2 ignored, 50 harnesses, 146 s |
| Rustdoc | `cargo doc --workspace --no-deps --locked --offline` | Pass |
| Python tests (the CI command) | `python3 -m unittest discover -s scripts/tests -v` | **Fail**: 266 tests, 6 failures, 241 errors, 1 skipped |
| Python tests, optimized | same with `python3 -O` | **Fail**: same counts |

**Strict lint errors.** `git blame` attributes all five lines to commit `a3d8655` (2026-11-16, "mds: close G0–G4 tenancy, sharding protocol, and gate evidence"), so that commit turned the lint step red:

| Location | Lint |
|---|---|
| `crates/engine/src/engine/replay.rs:74` | `collapsible_if` |
| `crates/engine/src/shard.rs:93` | `collapsible_if` |
| `crates/engine/src/shard.rs:139` | `result_large_err` |
| `crates/engine/src/shard.rs:362` | `too_many_arguments` (10/7) |
| `crates/engine/src/shard.rs:412` | `too_many_arguments` (8/7) |

The strict run stops at `engine`, so it does not lint the crates that depend on it. The default run shows 10 more warnings in `rmds` that `-D warnings` would also reject: `collapsible_if` at `crates/mds/src/server.rs:1180`, `crates/mds/src/auth_caps.rs:356` and `:384`; `too_many_arguments` at `auth_caps.rs:77` (13/7), `auth_caps.rs:216` (8/7) and `server.rs:1049` (8/7); `useless_conversion` at `auth_caps.rs:170`; `manual_contains` at `auth_caps.rs:208` and `:226`; `while_let_loop` at `crates/mds/src/send_fault.rs:89` (from `ea8e25c`; the others from `a3d8655`). [UR-094](#ur-094) records this defect.

**Python failures.** `scripts/tests/test_g3_wire_tcp.py:11-24` starts process-global `unittest.mock` patches at import time and never stops them. The patches replace `subprocess.Popen`, `os.kill`, `os.system`, `socket.socket`, `socket.create_connection`, the `exec*`, `spawn*`, `fork` and `posix_spawn` families and several signal functions with a function that raises `RuntimeError('native action forbidden in offline wire tests')`. `unittest discover` imports every module before it runs any test. So every later test that starts a process or opens a socket fails: the log holds 485 occurrences of that message. This matches the October record "Combined256 remains FAILED in both Python modes" in `AGENTS.md`; the defect is still present at HEAD. [UR-095](#ur-095) records this defect.

**Skipped bodies.** Two test bodies return early and count as passed: `crates/proto/tests/test_g0_captures.rs` (missing `testdata/captures/kernel-v1-mdsv1.pcap` and `crates/proto/tests/data/kernel-v1-mdsv1.msgs`) and `crates/mds/tests/test_g4_cluster.rs` ("no local cluster env; skipping"). The three cephx golden tests ran because the run had a copy of `.env`; without it (as on public CI) they also return early.

**Consequence.** `scripts/ci-offline.sh`, which the `offline` job of `.github/workflows/verification.yml` runs, fails at HEAD in two of its four steps. The G0-G4 closeout record (`current/g0-g4-closeout.md`) reports a 770-test Rust pass but no strict-lint or Python result.

**Panic census.** `cargo clippy --workspace --lib --bins` with the restriction lints `unwrap_used`, `expect_used`, `indexing_slicing`, `arithmetic_side_effects`, `cast_possible_truncation`, `unreachable` and `panic` reports these counts for production targets (test modules excluded). Section 4.5 classifies them.

| Crate | `unwrap` | `expect` | indexing | slicing | arithmetic | truncating cast | `unreachable!` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `auth` | 10 | 6 | 9 | 15 | 31 | 10 | 1 |
| `denc` | 0 | 0 | 22 | 4 | 2 | 9 | 0 |
| `engine` | 48 | 3 | 143 | 8 | 116 | 4 | 0 |
| `mds` | 1 | 0 | 8 | 1 | 146 | 4 | 0 |
| `monc` | 16 | 0 | 2 | 0 | 15 | 1 | 0 |
| `msgr` | 86 | 0 | 3 | 4 | 15 | 7 | 0 |
| `osdc` | 17 | 6 | 132 | 19 | 139 | 47 | 0 |
| `proto` | 12 | 2 | 30 | 18 | 52 | 34 | 1 |
| `store` | 0 | 0 | 19 | 10 | 38 | 16 | 0 |
| **Total** | **190** | **17** | **368** | **79** | **554** | **132** | **2** |

These are lint hits, not defects. The `dev` profile sets `opt-level = 1` and keeps overflow checks on, and the deployed daemon is a debug build (`target-g4/debug/ceph-rmds`, `current/g0-g4-closeout.md`), so an arithmetic overflow panics in the deployed binary.

## 4. Cross-cutting assessment

A cross-cutting writer wrote this section from all 247 issues and the eight round-1 dimension reviews. Subsections 4.1 to 4.8 give, for each dimension, the assessment, the key issues and what holds. Section 4.9 lists the systemic themes.

{{cross}}

## 5. Review by subsystem

One subsection per area. Each subsection gives the editor's assessment, the strengths, an issue table and the state of the tests. The full issue entries are in Appendix A. `ultra_fix_proposal.md` uses the same section numbers for the fixes of an area (section 5.N in both documents).

{{areas}}

## 6. Known issues re-checked at HEAD

A design document, a ledger or an earlier review already recorded these issues. Each row names the record and states what holds at HEAD. The critic also recorded two severe known items that still hold at HEAD: `design/feature-triage.md` 3.3 #1 (no msgr2, so the MDSMap entry has no v2 address; [UR-016](#ur-016)) and 3.4 #2 (every store failure stops the rank, and no read-only mode exists; theme 12 in section 4.9).

{{known}}

## 7. Verification record and refuted claims

### 7.1 Verdicts

| Verifier | Findings checked | Confirmed | Confirmed with correction | Refuted |
|---|---:|---:|---:|---:|
| Trace (critical and high) | 117 | 11 | 106 | 0 |
| Refute (critical and high) | 117 | 28 | 86 | 3 |
| Judge (on disagreement) | 3 | 0 | 3 | 0 |
| Batch refuter (medium, low and info) | 278 | 150 | 128 | 0 |

Verification removed no finding. 239 of the 395 findings got at least one correction: a location, a mechanism, a trigger or a severity. The issue entries carry the corrected text and a Verification paragraph. Verifiers raised 10 severities and lowered 15.

### 7.2 Claims removed or narrowed

The issue text keeps only the verified part of these claims:

| Issue | What verification removed or narrowed |
|---|---|
| [UR-015](#ur-015) | The refute verifier rated the reconnect takeover low because C++ msgr1 has the same lookup gap and msgr2 is a documented deferral. The judge rejected that verdict: no fact was refuted, and the fail-stop that follows is Rust-only. The judge kept high with corrections: RETRY_SESSION is optional, and owned output recorded before the switch is discarded, not delivered. No probe exists (section 7.4). |
| [UR-028](#ur-028) | The refute verifier refuted the claim that one session fills the rank-wide retry budget. The trace verifier and the judge confirmed it at high with corrections. |
| [UR-068](#ur-068) | The refute verifier rated the 64-generation lifetime budget info. The judge split it: the documented latch is info, the retry loop at the limit is medium. The retry loop is [UR-084](#ur-084). |
| [UR-197](#ur-197) | Removed: the `Instant` underflow panic, because `std::time::Instant` on Linux has a signed `tv_sec`. Kept: the tight real-time windows and the real 30 s wait. |
| [UR-238](#ur-238) | Removed: the concrete failure, and the claim that the ALL feature advertisement is a defect. Kept: each regeneration adds release bits with no decoder check. |
| [UR-092](#ur-092) | Removed: the startup-restore impact, because restore runs before RECONNECT. Kept: the checkpoint-export stall. |
| [UR-164](#ur-164) | Removed: the claim that 0.0.0.0 stays the writer identity. The store rejects it, and startup fails late with a misleading Fenced error. |
| [UR-174](#ur-174) | Narrowed: a client without REPLY_ENCODING hangs, because the daemon drops its old-version requests. Only a client without DELEG_INO misparses replies. |
| [UR-019](#ur-019) | Narrowed: in the daemon, other inputs starve instead of getting Busy, and the trigger needs SETFILELOCK without a cap. |
| [UR-064](#ur-064) | Removed: the `discard_incoming` session-reference leak. Kept: the `drop_old` leak. |
| [UR-018](#ur-018) | Known, not new: `design/feature-triage.md` 3.4 #3 and `design/wal-sharding-reconciliation.md` row j record the rank-wide RecoverSize gate. |
| [UR-010](#ur-010) | Partly known: `design/scale-bottleneck-review.md` B18 records that a required size recovery holds the recovery marker. New: the permanent stall in healthy service, the 12 GiB threshold and the job starvation. |

The probe agents also corrected claims. Each Appendix A entry with a probe has a "Probe corrections" paragraph.

### 7.3 Severity changes by the area editors

| Issue | Change | Reason |
|---|---|---|
| [UR-021](#ur-021) | high to critical | Probe UR-021 showed loss of acknowledged metadata in a sequence that unmodified clients produce: a SETATTR to size 10 is acknowledged, and the committed size ends at 4096. |
| [UR-071](#ur-071) | medium to low | The takeover of a C++ file system needs a cluster that mixes C++ and Rust MDS daemons. Decision D17 puts that out of scope, and no data is at risk inside D17. |
| [UR-133](#ur-133) | low to medium | The trigger needs no key. An unauthenticated peer controls a 64 KiB authorizer allocation that stays for up to 30 s, and no handshake cap or idle timeout exists. |
| [UR-169](#ur-169) | low to medium | Callers wait with no deadline: `ceph tell mds.*` blocks, and the mgr/volumes evict thread blocks. |
| [UR-172](#ur-172) | low to medium | One authenticated client can grow the map with a re-authentication loop. The shared scale rates resource exhaustion by an authenticated client as medium. |
| [UR-179](#ur-179) | low to medium | Two rank-wide effects add to the cost of the closing client: its RecoverSize intents become required jobs that hold the recovery marker, and the fence also blocks the next session of a 7.3 kernel after a manual reset. |
| [UR-187](#ur-187) | low to info | The literals are exact on x86_64, the only target that the workspace builds. |
| [UR-224](#ur-224) | low to medium | The default 30-day `/var/tmp` cleanup removes the `osds-created` marker of a running cluster. The next start then fails with a message that leads an operator to delete file system `a` and `rmds.wal.0.0`. |

The clustering checker made one more change: [UR-082](#ur-082), high to medium. At the HEAD defaults the 64-generation budget caps the lifetime coverage near 1,000 records, so the startup trim costs about 128 operations.

### 7.4 Reproduction probes

Each probe ran offline in a disposable copy of HEAD. The tests are in `current/claude-ultra-review/probes/UR-NNN/`. `probe.patch` in that folder adds the test to a HEAD tree with `git apply`; the orchestrator checked that all 27 patches apply to HEAD 57c30b3 and to a7a5c23. The run log shows the failure at HEAD. Some folders also hold a fix sketch that a probe agent or an editor wrote to check the probe. A fix sketch is not a reviewed fix.

{{probes}}

[UR-007](#ur-007) and [UR-015](#ur-015) have no probe. The model safety filter stopped both probe agents, and the orchestrator did not retry them with reworded prompts. Their evidence is code reading. For UR-007, two-lens verification and the orchestrator's own reading confirm the mechanism: the gate authorizes the joined request text (`crates/mds/src/server.rs:1112-1136`), and the engine resolves `..` to the parent (`crates/engine/src/engine/paths.rs:31-32`). For UR-015, the trace verifier and the judge confirm it. The orchestrator also read the mechanism. `decide()` finds the existing session only by the claimed address (`crates/msgr/src/v1.rs:107-109`). It never compares the stored `peer_auth` with the new authorizer. The replace path installs the signer and the `peer_auth` of the newcomer (`crates/msgr/src/v1.rs:414-422`). Each fix entry describes the test to write.

UR-020 and UR-059 have editor probes, which an area editor wrote. The UR-020 probe is a measurement: it passes and prints the drain cost. The UR-059 probe fails at HEAD.

### 7.5 Checked and sound

The completeness critic checked these candidate blind spots in the HEAD code. The design handles each one, so none is a gap:

- Dentry leases are null only.
- Directory coherence comes from DirWrlock holds, which revoke Fs and Fx from other clients.
- InodeStat is built from `committed_inodes`, so readers never see uncommitted state.
- Every imaged inode gets one version bump.
- All layout setters validate the geometry.
- Dentry names are validated, the rename subtree loop is refused, and fcntl locks have EDEADLK detection.
- Cap sequence increments wrap.
- `push_seq` counts the same messages as the kernel's `inc_session_sequence` sites.
- `owner_uid` falls back to `caller_uid`.
- The readdir look-ahead cannot set FRAG_END early.
- The `cap_auths` path normalization matches the kernel's `ceph_mds_auth_match`.
- The striped probe and truncate math follow Striper.
- `decode_start` is forward compatible, and the CompatSet decode filters ids at 64 and above.
- No crate has `unsafe` code, and the dependency set is small and current.

### 7.6 Document review

{{docreview}}

## Appendix A. Verified issues in full

One entry per issue, in order of severity, then area (section 5 order), then id. Each entry gives the category, the member findings (unit ids such as `U06-01`; `ultra_fix_proposal.md` Appendix A maps them), what was known before, the locations, the probe result, the severity note, the defect, the failure scenario, the evidence and the verification record.

{{appendix-a}}

## Appendix B. Evidence and commands

**Evidence layout.** All paths are under `current/claude-ultra-review/`. The rows marked "(run `render.py`)" or "(local only)" are not in git. All other files are in git. [`README.md`](current/claude-ultra-review/README.md) there describes each file.

| Path | Content |
|---|---|
| `README.md` | index of the evidence and the tools |
| `baseline/` | baseline script and logs (section 3) |
| `findings-slim.jsonl` | the 395 verified findings with all verifier notes |
| `critic.json`, `stats.json` | completeness critic result and review statistics |
| `synthesis/clusters-final.json` | the 247 clusters, their members, the `k_to_ur` map and the checker changes |
| `synthesis/areas.json` | area keys and titles |
| `synthesis/synthesis-result.json` | editor output: issues, fixes, area summaries, probes and the cross-cutting assessment |
| `probes/UR-NNN/` | probe tests, `probe.patch`, run logs and fix sketches |
| `editor-evidence/`, `editor-checks/` | check programs and logs of the area editors |
| `assembly/` | document templates with the hand-written text |
| `tools/` | the scripts below |
| `synthesis/render/` | generated fragments (run `render.py`) |
| `raw/`, `findings.jsonl`, `proposals.jsonl`, `compact.txt`, `synthesis/cluster-input.json`, `synthesis/cluster-workflow-result.json`, `synthesis/synthesis-args.json` | raw workflow output and intermediate files (local only) |

**Commands.** Run them from the repository root.

```sh
# One issue with its fix, tracker row and probe files.
python3 current/claude-ultra-review/tools/show.py UR-001
# Add the probe test of an issue to the working tree.
git apply current/claude-ultra-review/probes/UR-001/probe.patch
# Check every path:line citation of both documents. At 57c30b3 it exits 0, with the known exceptions of assembly/citation-exceptions.txt.
# The citations are 57c30b3 lines, so on a later main it reports the lines that moved.
python3 current/claude-ultra-review/tools/check_citations.py . ultra_review.md ultra_fix_proposal.md
# Regenerate the fragments and rebuild both documents. This overwrites later edits of the documents.
python3 current/claude-ultra-review/tools/render.py current/claude-ultra-review
python3 current/claude-ultra-review/tools/assemble.py current/claude-ultra-review
```

`baseline/baseline.sh` is the baseline script of section 3. It uses absolute paths under `/mnt/workspace/rust-mds/target-claude-ultra-review/`. It expects a clean export of HEAD in `head/` and an existing `logs/` directory there.

**Untracked files that the documents cite.** These files exist in this working tree (2026-11-29) but not in git, so a fresh clone does not have them. Most belong to other tasks; this review does not commit them.

{{untracked-cites}}

**Workflow runs.** Review: `wf_2a20aaf3-1a7` (380 agents, 2026-11-28 22:21 to 2026-11-29 03:22 UTC). Clustering: `wf_977f987c-cea` (2 agents). Synthesis, probes and editors: `wf_595dbdd9-5e8` (86 agents). Document review: {{docreview-run}}. The journals of these runs are in the session directory of the orchestrator, not in the repository. The JSON files above hold their results.
