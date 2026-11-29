# Ultra fix proposal: rust-mds at HEAD 57c30b3

> **Status: final, 2026-11-29. No fix is applied yet.** Base: `57c30b3d7f5683cbe26915815d35db5dc0b43062` (2026-11-16). Companion document: [`ultra_review.md`](ultra_review.md), with the verified issues. Task ledger: [`current/claude-ultra-review.md`](current/claude-ultra-review.md). Evidence and tools: [`current/claude-ultra-review/`](current/claude-ultra-review/README.md).
>
> **Main moved after the review.** `57c30b3..a7a5c23` adds 13 commits (123 files, +17,542/−318 lines): a new `cephfs` crate, directory-object checkpoints, per-shard store streams, and changes in `engine`, `mds` and `monc`. All citations stay 57c30b3 lines. Some issues can have moved, changed or closed. Check each defect at your base commit (`ultra_fix_proposal.md` section 2.3, step 2). The 27 probe patches apply to both 57c30b3 and a7a5c23.

This document lets other agents continue the work on the 247 issues of `ultra_review.md`. Section 1 gives the order of work. Section 2 gives the procedure for an agent that takes a fix. Section 3 lists the decisions that the owner must make. Section 4 is the tracker: one row per fix, in patch-series order, with a Status cell. Section 5 holds the fix entries. Section 6 is the verification plan.

**Terms.**

- **Fix id:** a fix has the id of its issue (`UR-NNN`). Its entry starts at the anchor `fix-ur-NNN` in section 5.
- **Priority:** `now` = before any further live trial or G5 work (data safety, security, CI red, client crash or hang, rank fail-stop by one client); `next` = within the G5 cycle; `later` = backlog.
- **Effort:** S = less than 0.5 day, M = 0.5 to 2 days, L = 2 to 5 days, XL = more than 5 days.
- **Wave:** W0, W1 or W2. The wave is the priority (now, next, later), pulled forward when a fix of an earlier wave depends on it.
- **Lane:** A to F, a group of areas in one or more crates. Agents in different lanes can work in parallel, but fixes of different lanes can still change the same file (section 1.3).
- **Probe:** an offline reproduction test that fails at HEAD. `probe.patch` adds it to the tree with `git apply`.
- **Owner decision:** a choice that the user or the owner of the component must make before the fix starts (section 3).

## 1. Summary and order of work

### 1.1 Scope

The area editors wrote one fix for each issue from the verified issue text, the 443 proposals of the fix designers and the probe results (`ultra_review.md` section 2.2). Each fix entry in section 5 gives the wave, lane, priority, effort, commit subject, files to change or to create, dependencies, owner decision, probe, fix sketch, change steps, reproduction test, regression tests, compatibility risk and alternatives.

| Priority | Fixes | S | M | L | XL |
|---|---:|---:|---:|---:|---:|
| now | 60 | 28 | 27 | 5 | 0 |
| next | 110 | 66 | 42 | 2 | 0 |
| later | 77 | 56 | 18 | 1 | 2 |

162 fixes name an owner decision. 71 fixes depend on other fixes (98 dependency edges, no cycle).

### 1.2 Waves

{{fix-effort}}

- **W0 (62 fixes)** holds the 60 `now` fixes and two prerequisites that W0 fixes need: [UR-060](#fix-ur-060) (for [UR-035](#fix-ur-035)) and [UR-147](#fix-ur-147) (for [UR-044](#fix-ur-044)).
- **W1 (109 fixes)** holds the `next` fixes and [UR-137](#fix-ur-137), which [UR-073](#fix-ur-073) needs.
- **W2 (76 fixes)** holds the remaining `later` fixes.

Start with [UR-094](#fix-ur-094) (strict Clippy) and [UR-095](#fix-ur-095) (Python test isolation). At HEAD the offline CI lane is red, so no other fix can show a green gate until these two land. Then do the 11 critical fixes, then the rest of W0. Inside a lane, work in the order of section 4. A fix of a later wave can start early when its lane has no open W0 work and its dependencies are fixed.

### 1.3 Lanes

{{fix-lanes}}

The lanes group the areas by crate, but many fixes also change files of other crates. In W0, fixes of two or more lanes change 39 of the 119 changed files. Rebase after each commit that changes a shared file. Lane D is the bottleneck. In W0, 21 fixes change `crates/mds/src/server/runtime.rs`, 16 change `crates/mds/src/server/runtime/tests.rs`, 13 change `crates/mds/src/server.rs` and 12 change `crates/mds/src/daemon.rs`. Run lane D as one series of commits in the order of section 4, or split it by area and rebase after each commit. Lane F is advisory: the untracked fault-hook work belongs to other owners (`current/sol-g3-fault-hooks.md`), so change it only with their agreement.

These fixes depend on a fix in another lane:

{{fix-crosslane}}

### 1.4 Critical path

1. Lane E: [UR-094](#fix-ur-094), then [UR-095](#fix-ur-095). The offline lane must pass before the other W0 fixes merge.
2. In parallel after step 1:
   - Lane A: [UR-001](#fix-ur-001), [UR-005](#fix-ur-005), [UR-002](#fix-ur-002), [UR-004](#fix-ur-004), then [UR-021](#fix-ur-021) and [UR-003](#fix-ur-003) in one series.
   - Lane B: [UR-006](#fix-ur-006).
   - Lane D: [UR-007](#fix-ur-007), then [UR-008](#fix-ur-008); [UR-084](#fix-ur-084), then [UR-009](#fix-ur-009); [UR-010](#fix-ur-010) after [UR-001](#fix-ur-001) and [UR-002](#fix-ur-002) of lane A.
3. The high fixes of W0 in each lane, in the order of section 4.
4. The medium and low fixes of W0, then W1, then W2.

The W0 fixes with an owner decision (48 fixes, 36 of them critical or high) need their decision before step 2 or 3 reaches them. Ask the owner for all W0 decisions at the start (section 3).

## 2. How to continue this work

### 2.1 Find a fix

- Section 4 lists all fixes in patch-series order, with the Status cell.
- `python3 current/claude-ultra-review/tools/show.py UR-NNN` (from the repository root) prints the tracker row, the review entry, the fix entry and the probe files of one fix.
- The fix entry starts at the line `<a id="fix-ur-NNN"></a>` in section 5. The review entry starts at the line `### UR-NNN` in `ultra_review.md` Appendix A.

### 2.2 Claim and track a fix

1. Take the first `open` row of your lane in section 4 whose After fixes have the status `fixed` or `invalid`, and whose order notes (section 4) are met, or take the fixes that the coordinator assigns to you.
2. Create your ledger `current/<agent>-ur-NNN.md` in the format of `AGENTS.md` section 1. Name every UR id that you take in its Task field.
3. Set the Status cell of each row that you take to `claimed: current/<agent>-ur-NNN.md`.
4. If section 3 lists an owner decision for the fix, get the decision from the user or the coordinator. Record it in your ledger before you change code.

Status values:

| Status | Meaning |
|---|---|
| `open` | Nobody works on the fix. |
| `claimed: <ledger>` | An agent works on the fix. The ledger records the state. |
| `fixed: <commit>` | The fix landed, with its reproduction test. `<commit>` is the last commit of the fix. |
| `blocked: <reason>` | The fix waits for a decision, a dependency or a resource. |
| `deferred: <reason>` | The owner decided to postpone the fix. Only the owner sets this value. |
| `invalid: <reason>` | The defect does not exist at your base commit. Give the evidence in your ledger. |

### 2.3 Procedure for one fix

1. Read the fix entry, the Order paragraph at the start of its area in section 5, the review entry and the entries of the fixes in Depends on. Check the order notes of section 4.
2. Check the defect at your base commit. The line numbers are HEAD 57c30b3 lines. If the code changed, find the same mechanism. If the defect is gone, set `invalid` and record the evidence.
3. Add the reproduction test. If the fix entry names a probe, run `git apply current/claude-ultra-review/probes/UR-NNN/probe.patch` and then the probe command. The patches apply to 57c30b3 and to a7a5c23 (main after the review). 14 of them add a `mod` line or a test module at the same place as another patch, so a patch can fail after an earlier fix landed. Then copy the test file from the probe folder and add its `mod` line by hand. Otherwise write the test that the Reproduction test paragraph describes. The test must fail before the change. Record the failure output in your ledger.
4. Make the change that the Change paragraph describes. Change only the lines that the fix needs (`AGENTS.md` section 5). If you choose a different design, record the reason in your ledger and in the fix entry.
5. Run the reproduction test, which must now pass, and the tests of the Regression tests paragraph.
6. Run the gates of section 2.4.
7. Keep the probe test as a permanent regression test. Rename the file and the test functions to the conventions of the crate: the probe files use the prefix `ultra_probe_`. Keep the assertions.
8. Commit the fix as its Change paragraph says: one commit, or the commit series that the entry names (`AGENTS.md` section 11). Each commit performs one logical change, builds and passes the tests. Use the commit subject of the fix entry for the only or the first commit. In the body, state the problem, the root cause and the fix, name the issue (for example `Ref: UR-001 (ultra_review.md)`) and add the sign-off trailer. Push only when the user or the coordinator authorizes it.
9. Set the Status cell to `fixed: <short commit id>` with the id of the last commit of the fix, and update your ledger. Commit the Status change and the ledger in a separate documentation commit, for example `docs: mark UR-001 fixed`. Stage only your own changes.

### 2.4 Gates

Run these offline checks before each commit. With several agents on one host, give each agent its own `CARGO_TARGET_DIR` (the pattern `target-*` is git-ignored). This host runs the dev cluster, so keep the live tests offline. Set `RMDS_LOCAL_ENV=/nonexistent`, which `crates/mds/tests/test_g4_cluster.rs` reads. Leave `G4_MOUNT` unset, which `scripts/tests/test_g4_scenario.py` reads. Run the gates in a clean checkout, for example your own `git worktree`: the shared working tree holds 15 untracked Python test modules of other owners in `scripts/tests/`, and discovery runs them too.

```sh
export RMDS_LOCAL_ENV=/nonexistent CARGO_TARGET_DIR=target-<agent>
scripts/ci-offline.sh                    # Python discovery, fmt check, strict Clippy, cargo test --workspace --locked
PYTHONDONTWRITEBYTECODE=1 python3 -O -m unittest discover -s scripts/tests
cargo doc --workspace --no-deps --locked --offline
```

At HEAD, `scripts/ci-offline.sh` fails on strict Clippy and on the Python discovery run. Until [UR-094](#fix-ur-094) and [UR-095](#fix-ur-095) land, compare the failures with the baseline in `current/claude-ultra-review/baseline/` and make sure that your change adds no new failure. The baseline is of 57c30b3, so later commits change the counts. `scripts/ci-offline.sh` needs `ceph-dencoder` (package `ceph-common`).

### 2.5 Rules for every fix

- P0 constants are implementation facts of the first durable milestone, not design limits. Change a limit only where the fix entry says so.
- The WAL is per subvolume by design.
- Do not raise licensing, maintainer-relations or key-issuance concerns.
- The kernel's `fs/ceph` and `net/ceph` are GPL-2.0. Read them only to learn client behaviour, and never translate kernel code. The C++ Ceph sources and `mds-rust-map/` are the references.
- The client invariants of `design/minimum-feature-set.md` section 7 must hold. Call `MClientReply::check_invariants_for(&req)` before you send a reply.
- Do not hand-edit generated files: `crates/denc/src/features.rs`, `design/minimum-feature-set-catalog.md` and its JSON.
- Record new decisions in the decision log (`design/minimum-feature-set.md` section 8.1).
- A change to a durable format (WAL record, checkpoint, session row) needs a version gate and golden bytes. Land [UR-104](#fix-ur-104) first, so that golden bytes pin the current formats.
- Run no live-cluster action without an assignment from the user. Never run `devcluster/newfs.sh` or `devcluster/reset.sh` in a persistence or recovery gate.
- Keep all changes inside rust-mds.
- Keep the day-one hooks of `design/minimum-feature-set.md` section 5.1 intact (`AGENTS.md`, Conventions specific to this repository).
- Write in the ASD-STE100 style (`AGENTS.md` section 0).

### 2.6 When a fix entry is wrong

Agents wrote the entries from HEAD 57c30b3, and an entry can be wrong: a moved line, a wrong mechanism or a better design. Correct the entry in this document, in the commit of the fix or in a separate documentation commit, and record the reason in your ledger. Do not run `tools/assemble.py` after edits: it rebuilds both documents from the JSON evidence and removes all edits, the Status cells included.

### 2.7 Coordinator checklist

1. Get the W0 owner decisions of section 3 from the user.
2. Assign one agent to each of the lanes A to E. In lane D, assign one agent, or one agent per area with an agreed rebase order. Lane F needs the agreement of its owners (section 1.3).
3. Check the Status cells and the ledgers after each commit. A `claimed` row without ledger progress is stale.
4. At the end of a wave, run the wave checks of section 6.2.

## 3. Owner decisions

These fixes need a decision from the user or from the owner of the component before the work starts. The list is in wave order, then severity. Each item names the fix, its severity, its wave and its lane.

{{fix-owner}}

## 4. Fix tracker and patch series

All 247 fixes in patch-series order: [UR-094](#fix-ur-094) and [UR-095](#fix-ur-095) first, then wave order, then dependencies, then severity. One row is one fix: one commit, or the short commit series that its Change paragraph names. The After column names the hard dependencies of the fix entry. Update the Status cell as section 2.2 describes.

**Order notes.** The fix entries and the Order paragraphs of section 5 give more order rules, and the row order does not show them. Treat each rule as an After entry:

- UR-050 before UR-044, UR-045 and UR-085; UR-085 before or with UR-045; UR-107 before UR-045 and UR-085.
- UR-053 before or with UR-032; UR-084 before UR-009; UR-044 before UR-033.
- UR-021 before UR-003, in one series; UR-005 before UR-002; UR-002 before UR-010; UR-018 before UR-017.
- UR-074 before UR-075; UR-108 before UR-082; UR-142 and UR-183 before UR-099; UR-184 before UR-024.
- UR-238 before UR-132; UR-154 before or with UR-064; UR-197 before UR-188; UR-128 and UR-129 before UR-127.

So take the W1 fixes UR-050, UR-085, UR-107 and UR-053 together with the W0 fixes that need them. This list comes from the document review (`ultra_review.md` section 7.6) and is not complete: always read the Order paragraph of the area.

{{fix-tracker}}

## 5. Fix proposals by area

One subsection per area, with the same number as in `ultra_review.md` section 5. Inside an area, the fixes are in wave order, then severity. The Order paragraph at the start of an area gives the editor's order and groups. Files lists the files to change or to create. A Fix sketch is a diff that a probe agent or an editor wrote to check a probe; it applies to HEAD, but nobody reviewed it as a fix.

{{fix-areas}}

## 6. Verification plan

### 6.1 Each fix

- The reproduction test fails before the change and passes after it. For the 27 issues with a probe, the probe test becomes a permanent test.
- The tests of the Regression tests paragraph pass.
- The gates of section 2.4 pass, or, before [UR-094](#fix-ur-094) and [UR-095](#fix-ur-095) land, show no new failure.

### 6.2 Each wave

- **After UR-094 and UR-095:** `scripts/ci-offline.sh` exits 0 on a clean checkout, and the Python suite passes in both normal and `-O` modes. Record the counts in `progress_ledger.md`.
- **After W0:** the probe test of each landed fix is a permanent test and passes. That is 24 of the 27 probes: the probes of [UR-024](#fix-ur-024), [UR-029](#fix-ur-029) and [UR-050](#fix-ur-050) belong to W1 fixes. The tests of [UR-007](#fix-ur-007) and [UR-015](#fix-ur-015), which have no probe, exist and pass. The offline lane passes. Re-run the panic census of `ultra_review.md` section 3 and record the change.
- **After each wave:** an independent review of the changed areas, with the method of `ultra_review.md` section 2.2, confirms that the fixes close their issues and add no regression.

### 6.3 Live validation

Fixes that change client-visible protocol, session, reconnect or recovery behaviour need a mounted check with an unmodified kernel client and ceph-fuse before the next live trial: `scripts/smoke.sh`, the G2 restart gate and the G3 failover trial. Only a QA owner with a live assignment from the user runs these checks. This plan authorizes no live action.

## Appendix A. Finding to issue map

Each verified finding of the review units (U01-U29, X01-X08, G01-G03) maps to one issue. Its verified severity can differ from the severity of the issue: the issue takes the final severity of the area editor.

{{fix-map}}
