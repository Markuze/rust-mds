#!/usr/bin/env bash
# Track B closeout: offline reply/flush_ack proofs + optional live fault sock.
#
#   scripts/g3-qualified-closeout.sh [--live-sock PATH]
#
# Live mode sets RMDS_SEND_FAULT_SOCK; you arm faults with:
#   echo 'reply <gid> <client> <inc> <tid>' | socat - UNIX-SENDTO:<sock>
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
SOCK=""
while [ $# -gt 0 ]; do
    case $1 in
        --live-sock) SOCK=${2:-}; shift 2 ;;
        -h|--help) sed -n '2,8p' "$0"; exit 0 ;;
        *) echo "unknown: $1" >&2; exit 2 ;;
    esac
done

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$ROOT/target-g4}
log() { printf '[g3-qualified] %s\n' "$*"; }

log "offline send_fault integration"
cargo test -p rmds send_fault_drops --quiet
python3 "$ROOT/scripts/tests/test_g3_qualified.py"

if [ -n "$SOCK" ]; then
    log "live: restart rmds with RMDS_SEND_FAULT_SOCK=$SOCK (manual arm required)"
    export RMDS_SEND_FAULT_SOCK="$SOCK"
    # Caller owns cluster start; document only.
    log "Mount trial and tid observation: see current/track-b-g3-qualified.md"
fi

log "PASS — G3 qualified offline closeout (full_g3_qualified still needs mounted trials)"