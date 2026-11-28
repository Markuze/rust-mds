# Backward-compat program

Task: Map gates, tracks, and tiers to the 100% Ceph MDS compatibility north star.

Status: **Tier 1–2 largely exercised** on fs `a`, 20.2 clients, msgr1. **Tier 3–4 open.**

## Tiers vs evidence

| Tier | Definition | Gates / artifacts | Status |
|---|---|---|---|
| **1** | Unmodified kernel + ceph-fuse on paths in G0–G4 closeout | `current/g0-g4-closeout.md`, wire/proto goldens | **Closed** at published baseline; re-verify on tree change |
| **2** | Durability + single-rank concurrency on local cluster | G2 `recovery_trial`, G5/G5-S scripts | Offline **PASS**; live closeout re-run after each material change |
| **3** | Fault-qualified G3, E1 promotion, multi-rank | Track B B3, E1/D5, Track C C3 | **Open** |
| **4** | `minimum-feature-set` catalog P0, G7 | `design/minimum-feature-set-catalog.md` | **Open** |

## Implementation tracks (order A → B → C)

| Track | Delivers toward compat | Phase 2 | Phase 3 |
|---|---|---|---|
| **A** `MetadataTxn` | Safe multi-step metadata without breaking client invariants | `tracks-abc-closeout.sh` | WAL stamp, `Engine::submit`, store v4 |
| **B** G3 qualified | Same-wire-tid, reply-loss, cold standby | Offline send_fault tests | Mounted `g3_trial.py` |
| **C** G6 multi-rank | Rank handoff without dual authority | `multi_rank.rs` unit tests | Live rank-1 grid |

Ledgers: `current/track-a-metadata-txn.md`, `current/track-b-g3-qualified.md`, `current/track-c-g6-multi-rank.md`.

## Explicit non-goals (today)

- **M0b**: msgr2 MDS server
- Full catalog coverage beyond exercised paths
- C++ MDS feature parity without catalog row

## Verification rhythm

1. `cargo test --workspace` (`CARGO_TARGET_DIR=target-g4`)
2. `scripts/tracks-abc-closeout.sh`
3. `scripts/automated-local-gates.sh --build $LOCAL_CEPH_BUILD` (includes live G5-S when authorized)

Log:

- [2026-11-17] Initial program doc; tied to `current/where-we-stand.md`.