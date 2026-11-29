The cross-shard check for UR-064 and UR-065 is one program: ../UR-065/check_main.rs.
Its output ../UR-065/check_output.log ends with the UNLINK of the link_across name on shard 1, which panics at crates/engine/src/engine/retry_charge.rs:329.
