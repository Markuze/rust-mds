# track-a-metadata-txn

Task: Replace ad hoc `Engine::step` mutations with `MetadataTxn` planning on every client op (A in A→B→C).
Status: **A3.1–A3.5 offline PASS** (2026-11-18). Journal stamp, pipelined unlink/mkdir admission, dentry-aware parked blocking, `ServingPressure`, Full-mode read preflight. Tests: `test_a3_*.rs` + `metadata_txn/admission.rs` + `runtime::stamp_record`.
Context: Proof scheduler remains `engine::concurrent`. Production uses `metadata_txn::ClientOpPlanner` + `validate_txn`. Cluster still `rmds_metadata_txn = plan` until soak assigns `creates`.
Next: Live phase-2 overlap soak on fs `a` with `creates` (`current/serious-overlap-stress.md`). Stamp now survives schema-3 encode/decode.
Log:
- [2026-11-17] Track ledger created; planner module and test matrix started.
- [2026-11-17] Phase 2: `tracks-abc-closeout.sh`, cluster `rmds_metadata_txn = creates`.
- [2026-11-18] A3 slices 1–5 implemented; `cargo test -p engine` green on `target-a3`.