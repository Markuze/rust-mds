# implement-abc-program

Task: Execute tracks A→B→C phase 2 (user order) with Rust and Python tests and closeout automation.
Status: **Phase 2 closeout PASS (offline).** `scripts/tracks-abc-closeout.sh`; live G5-S optionally `--with-g5-s`.
Context: Phase 1 in `current/track-a-metadata-txn.md`, `track-b-g3-qualified.md`, `track-c-g6-multi-rank.md`.
Next: A3 journal WAL txn extension (optional field); B3 mounted fault trials; C3 rank-1 daemon actor.
Log:
- [2026-11-17] Phase 2: `creates` on local-cluster, unified `tracks-abc-closeout.sh`, G3 daemon tests, G6 crash matrix.