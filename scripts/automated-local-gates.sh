#!/usr/bin/env bash
# Run offline workspace gates and G5-S live closeout on local-cluster.
#
#   scripts/automated-local-gates.sh [--build DIR] [--data DIR] [--offline-only]
#
# Uses the Ceph build under --build or LOCAL_CEPH_BUILD or ../ceph/build.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/lib/tool_path.sh
. "$ROOT/scripts/lib/tool_path.sh"
ensure_cargo_path
DATA=/var/tmp/rust-mds-local
BUILD=""
OFFLINE_ONLY=0

while [ $# -gt 0 ]; do
    case $1 in
        --data) DATA=${2:-}; shift 2 ;;
        --build) BUILD=${2:-}; shift 2 ;;
        --offline-only) OFFLINE_ONLY=1; shift ;;
        -h|--help) sed -n '2,7p' "$0"; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done

if [ -z "$BUILD" ]; then
    if [ -n "${LOCAL_CEPH_BUILD:-}" ]; then
        BUILD=$LOCAL_CEPH_BUILD
    elif [ -x "$ROOT/../ceph/build/bin/ceph" ]; then
        BUILD=$(cd "$ROOT/../ceph/build" && pwd)
    else
        echo "ERROR: pass --build DIR (directory with bin/ceph)" >&2
        exit 1
    fi
fi

LIB=$BUILD/lib
export LD_LIBRARY_PATH="$LIB${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export CEPH_LIB="$LIB"
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$ROOT/target-g4}

log() { printf '[automated-gates] %s\n' "$*"; }

log "G0: cargo test --workspace"
(cd "$ROOT" && cargo test --workspace)

log "G5-S offline (included again in closeout)"
python3 "$ROOT/scripts/tests/test_g5_scenario.py"

log "tracks A/B/C phase-2 closeout (offline)"
"$ROOT/scripts/tracks-abc-closeout.sh"

if [ "$OFFLINE_ONLY" -eq 1 ]; then
    log "PASS — offline gates only"
    exit 0
fi

CLOSEOUT=(--data "$DATA" --build "$BUILD" --keep)
"$ROOT/scripts/g5-s-closeout.sh" "${CLOSEOUT[@]}"
log "PASS — automated local gates (offline + G5-S live)"