# track-c-g6-multi-rank

Task: G6 multiple ranks and migration (C after B).
Status: **Phase 2 offline PASS.** Handoff FSM + crash sensitivity matrix in `tracks-abc-closeout.sh`.
Context: `design/workplan.md` G6; no `rmds.wal.1.0` on fs `a` without assignment.
Next: **C3** rank-1 daemon and live handoff crash grid on disposable cluster.
Log:
- [2026-11-17] Track ledger; `multi_rank` module + Rust tests.
- [2026-11-17] Phase 2 crash matrix tests.