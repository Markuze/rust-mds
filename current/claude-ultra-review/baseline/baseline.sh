#!/usr/bin/env bash
# Baseline offline checks on a clean HEAD export. No cluster access.
set -u
T=/mnt/workspace/rust-mds/target-claude-ultra-review
cd $T/head
export CARGO_TARGET_DIR=$T/cargo
export RMDS_LOCAL_ENV=/nonexistent
unset G4_MOUNT CEPH_CONF CEPH_KEYRING RMDS_KEYRING CEPH_LIB
L=$T/logs
run() { local name=$1; shift; local t0=$(date +%s); "$@" > $L/$name.log 2>&1; local rc=$?; echo "$name rc=$rc secs=$(( $(date +%s) - t0 ))" >> $L/summary.txt; }
: > $L/summary.txt
echo "start $(date -u +%FT%TZ) head=57c30b3 rustc=$(rustc --version)" >> $L/summary.txt
run fmt cargo fmt --all -- --check
run build cargo build --locked --offline -p rmds
run clippy_strict cargo clippy --locked --offline --workspace --all-targets -- -D warnings
run clippy_default cargo clippy --locked --offline --workspace --all-targets
run test cargo test --workspace --locked --offline --no-fail-fast -- --nocapture
run doc cargo doc --workspace --no-deps --locked --offline
run python_unittest env PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/tests -v
run python_unittest_O env PYTHONDONTWRITEBYTECODE=1 python3 -O -m unittest discover -s scripts/tests -v
run clippy_panic_census cargo clippy --locked --offline --workspace --lib --bins -- -W clippy::unwrap_used -W clippy::expect_used -W clippy::panic -W clippy::indexing_slicing -W clippy::arithmetic_side_effects -W clippy::cast_possible_truncation -W clippy::todo -W clippy::unimplemented -W clippy::unreachable
echo "end $(date -u +%FT%TZ)" >> $L/summary.txt
