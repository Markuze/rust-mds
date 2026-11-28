# Where we stand — 2026-11-17

Task: Snapshot gates, tests, and program order after fresh local QA (Igor).

Status: **Offline gates green** (`cargo test --workspace` **804/0/2**, tracks-abc **PASS**, G5 offline **PASS** via `automated-local-gates.sh` log). **Live G5-S closeout still open** — G4 fuse rename hang + MDS `admission stalled` on parked RENAME; re-run after latest runtime/closeout script fixes.

## Evidence just run

| Layer | What | Result |
|---|---|---|
| Rust | `cargo test --workspace` (`target-g4`) | 804 / 0 / 2 |
| G5 | `scripts/tests/test_g5_scenario.py` | PASS |
| A/B/C phase 2 | `scripts/tracks-abc-closeout.sh` | PASS |
| G5-S live G2 | `recovery_trial.py g2` in closeout | PASS (2026-11-17 artifact under `/var/tmp/g5-s-closeout/`) |
| G5-S live G4 | `test_g4_scenario.py` on ceph-fuse | **FAIL (hang)** — not a fresh PASS |

Canonical historical closeout: 2026-11-16 (`current/g5-concurrency.md`, `progress_ledger.md` G5-S row). Today’s run does **not** supersede that until G4 passes again on the **current** binary and cluster state.

## Gate map (what “done” means)

```mermaid
flowchart LR
  subgraph closed [Closed on published or recorded evidence]
    G0G4[G0–G4 fs a]
    G5off[G5 offline]
    G5S16[G5-S 2026-11-16]
  end
  subgraph today [Today uncommitted tree]
    off[804 workspace PASS]
    g2[G2 live PASS]
    g4[G4 live OPEN]
  end
  subgraph program [Program tracks — not gates]
    A[Track A MetadataTxn]
    B[Track B G3 qualified]
    C[Track C G6 multi-rank]
  end
  subgraph north [North star]
    G7[G7 / catalog P0]
    M0b[M0b msgr2 MDS]
  end
  closed --> today
  today --> program
  program --> north
```

- **G0–G4 (filesystem `a`)**: Closed at `a3d8655`; local-cluster repro scripts live under `devcluster/` and `scripts/g5-s-closeout.sh`.
- **G5 / G5-S**: Offline and 2026-11-16 live evidence stand; **re-verify live closeout** after each material daemon/engine change.
- **Full G3** (`full_g3_qualified`, reply-loss mounts): Open (`current/g3-follow-up.md`, Track B).
- **G6 multi-rank**: Open (Track C sketch only).
- **100% Ceph MDS backward compat**: Design goal via catalog + G7 — **not** achieved.

## Immediate blocker (finish current gate)

G4 hang pattern:

1. `test_g4_scenario.py` blocks in **rename** (subvolume / EXDEV steps).
2. MDS: `admission stalled`, `parked=[4612]`, `checkpoint_wanted=true`.
3. Stall returns after **rmds restart** → treat as **persisted in-flight / session state**, not only a dead fuse client.

Fixes landed 2026-11-17 (`runtime.rs`, `step.rs`, `g5-s-closeout.sh`, `local-cluster.sh`):

- Checkpoint gating only when `replay_quiescent()`; defer `checkpoint_wanted` when not quiescent.
- On `engine.needs_admission()`: clear `r.blocked` and promote `NeedsAdmission`.
- Larger `pump` budget (64) when engine has waiting requests (cap/park progress).
- Closeout: `local-cluster-rmds.sh wait`, post-G2 `start --binary`, preserve `PATH` under sudo.
- Live cluster: `rmds_metadata_txn = plan` (not `creates`) until track A3 — `creates` stays offline-tested.

Re-verify live:

```bash
export CARGO_TARGET_DIR=target-g4 LOCAL_CEPH_BUILD=/mnt/igor/github/salieri11/ceph/build
cargo build -p rmds
sudo -E env ./scripts/g5-s-closeout.sh --build "$LOCAL_CEPH_BUILD" --keep
```

## Program order (your A → B → C)

| Track | Phase 2 (closeout scripts) | Phase 3 (still open) |
|---|---|---|
| **A** MetadataTxn | Preflight `creates` on daemon; planner tests | A3: stamp WAL / wire `submit()` / store v4 |
| **B** G3 qualified | Offline send_fault Python | B3: mounted reply-loss + `full_g3_qualified` |
| **C** G6 | `multi_rank.rs` FSM tests | C3: live rank-1 handoff grid |

Ledgers: `current/track-a-metadata-txn.md`, `current/track-b-g3-qualified.md`, `current/track-c-g6-multi-rank.md`, `current/implement-abc-program.md`.

## Backward-compat tiers (preview — full doc next)

| Tier | Scope | Status |
|---|---|---|
| 1 | Exercised paths, 20.2 clients, msgr1, fs `a` single rank | **Largely met** by closed gates + tests |
| 2 | G5 concurrency + durability on local cluster | Offline yes; **live closeout needs G4 fix** |
| 3 | G3 fault matrix, E1 promotion, multi-rank | Open |
| 4 | G7 / minimum-feature-set catalog P0 | Open |

`current/backward-compat-program.md` — tiers tied to tracks and gates.

Next: Confirm live closeout PASS on fixed binary → continue A3 → B3 → C3.

Log:

- [2026-11-17 12:00] Fresh workspace 804/0/2; tracks-abc PASS; G2 live PASS; G4 live hang documented.
- [2026-11-17 15:00] Checkpoint/parked deadlock fix; backward-compat-program.md; workspace+tracks re-run PASS.