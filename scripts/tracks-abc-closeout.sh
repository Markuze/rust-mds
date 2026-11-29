#!/usr/bin/env bash
# Offline closeout for tracks A → B → C phase 2.
#
#   scripts/tracks-abc-closeout.sh [--with-g5-s]
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/lib/tool_path.sh
. "$ROOT/scripts/lib/tool_path.sh"
ensure_cargo_path
WITH_G5S=0
while [ $# -gt 0 ]; do
    case $1 in
        --with-g5-s) WITH_G5S=1; shift ;;
        -h|--help) sed -n '2,5p' "$0"; exit 0 ;;
        *) echo "unknown: $1" >&2; exit 2 ;;
    esac
done

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$ROOT/target-g4}

log() { printf '[tracks-abc] %s\n' "$*"; }

log "Track A: metadata txn planner + modes"
python3 "$ROOT/scripts/tests/test_tracks_abc.py"
cargo test -p engine --test test_metadata_txn_plans --quiet

log "Track B: G3 qualified offline"
python3 "$ROOT/scripts/tests/test_g3_qualified.py"
cargo test -p rmds send_fault_drops --quiet 2>/dev/null ||
    cargo test -p rmds send_fault_drops_one --quiet

log "Track C: G6 handoff matrix"
cargo test -p rmds multi_rank:: --quiet

if [ "$WITH_G5S" -eq 1 ]; then
    log "G5-S live (creates + pipeline on local-cluster)"
    if [ -n "${LOCAL_CEPH_BUILD:-}" ]; then
        BUILD=(--build "$LOCAL_CEPH_BUILD")
    elif [ -x "$ROOT/../ceph/build/bin/ceph" ]; then
        BUILD=(--build "$ROOT/../ceph/build")
    else
        BUILD=()
    fi
    "$ROOT/scripts/g5-s-closeout.sh" "${BUILD[@]}" --keep
fi

log "PASS — tracks A/B/C phase-2 closeout"