UR-097 editor experiment (claude-ultra-review, HEAD 57c30b3, 2026-11-29).

Same scratch setup as ../UR-096/README.txt: an unmodified copy of crates/engine
and a copy of crates/engine/tests/test_g0_stress.rs with extra comparisons
(checked_oracle_experiment.diff). No tracked file was changed.

census_unchecked_replay_images.log: compares checkpoint() of the live engine
with checkpoint() of the engine that the existing oracle builds
(Engine::replay(config(), MemJournal::new(), records), test_g0_stress.rs:567).
namespace_eq passes in all 36 runs, as at HEAD. The full images differ in all
36 runs:
  covered_seq N vs 0 ............ 36 runs (Engine::replay keeps durable_seq 0)
  last_cap_id ................... 36 runs (not journaled; seeded from the checkpoint)
  cleanup_receipts .............. 29 runs (apply_record does not rebuild them)
  sessions 3 vs 2 ............... 1 run (a session with no WAL history)
census_checked_replay_images.log: restore of the base checkpoint plus
replay_record (the production loader shape) reproduces every field except
last_cap_id in all 21 runs that load; the other 15 runs fail on states that only
the legacy driver produces (see ../UR-096/README.txt).
Conclusion: namespace_eq hides lost non-namespace state. A full-image oracle on
the checked path needs one documented normalization (last_cap_id) and the
session keys of the rank session repository.
