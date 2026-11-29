UR-196 editor evidence: lock_masking.log records the commands and results
that show ci-offline.sh:10 (clippy without --locked) rewrites a stale
Cargo.lock even when clippy fails, so the --locked test step at :12 passes.
With --locked on clippy, the stale lock fails at resolution time.
