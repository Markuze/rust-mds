UR-096 / UR-097 editor experiment (claude-ultra-review, HEAD 57c30b3, 2026-11-29).

Setup: a scratch workspace with an unmodified copy of crates/engine from HEAD.
A copy of crates/engine/tests/test_g0_stress.rs (unchanged workload, unchanged
seeds: 12 seeds x 600 steps per variant) gets a checked oracle:
  - per step: when checkpoint() is Ok, Engine::restore of that image;
  - at the end: Engine::restore of the base checkpoint taken after Fs::with,
    then replay_record of every later record, then a field-by-field comparison
    of the two checkpoint() images.
No tracked file was changed. checked_oracle_experiment.diff is the final
variant (with key installation). Command:
  cargo test --offline -p engine --test ed_checked_stress -- --nocapture --test-threads=1

Results (36 seed runs = 3 variants x 12 seeds):
  census_without_key_install.log (no session key installation):
    20 runs replay OK.
    15 runs fail Invalid("recovery guard/range").
    1 run fails Invalid("writer range without live owner or recovery intent")
      on a range-only ClientRanges record.
  census_with_loader_key_install.log (before each record, install the CURRENT live
  incarnation of every client named in client_ranges that has no session; an
  approximation of crates/mds/src/server/runtime.rs:325-348):
    21 runs replay OK.
    14 runs fail Invalid("recovery guard/range"): ClientRanges 5, Setattr 4,
      Setxattr 2, Link 2, Unlink 1.
    1 run fails Invalid("live incarnation mismatch"): the approximation installed a
      later incarnation. The loader selects the row by cleanup_seq
      (runtime.rs:333-341), so a correct oracle must model the rank session
      repository per sequence.
  In both logs, 15 of 36 runs hit Invalid("recovery guard/range") in a checked
  restore or replay; in 11 of them Engine::restore of a live quiescent checkpoint
  already fails during the run.
  In every run that replays OK, the only differing checkpoint field is last_cap_id
  (live 42..122, replayed 0). inodes, ino_alloc, sessions, jobs, next_job_id,
  cleanup_receipts and recovery_semantics are equal.
  Every per-step restore error has a RecoverSize job in the state. The legacy
  entry points (handle_request, handle_cap_update) skip the stepping-only
  RecoverSize gates: crates/engine/src/engine/mod.rs:823-830 (request wait),
  step.rs:206-224 (dirty cap update Busy), client_caps.rs:174-182 (no range
  change) and the guard supersession at mod.rs:1459-1482.
Conclusion: the checked oracle needs a production Engine::step driver. On the
legacy driver it fails on states that the production gates prevent. The full
checkpoint comparison needs exactly one normalization (last_cap_id).
