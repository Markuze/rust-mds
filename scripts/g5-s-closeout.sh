#!/usr/bin/env bash
# G5-S live closeout on filesystem ``a`` (local-cluster). Does not newfs.
#
#   scripts/g5-s-closeout.sh [--data DIR] [--build DIR] [--skip-g2] [--skip-g4] [--keep]
#
# Offline G5 is run first. Live steps need root (mount, recovery_trial, G4).
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=scripts/lib/tool_path.sh
. "$ROOT/scripts/lib/tool_path.sh"
ensure_cargo_path
DATA=/var/tmp/rust-mds-local
BUILD=""
SKIP_G2=0
SKIP_G4=0
KEEP=0
KMNT=/mnt/rmds
FMNT=/mnt/rmds-fuse
ART_BASE=/var/tmp/g5-s-closeout

while [ $# -gt 0 ]; do
    case $1 in
        --data) DATA=${2:-}; shift 2 ;;
        --build) BUILD=${2:-}; shift 2 ;;
        --skip-g2) SKIP_G2=1; shift ;;
        --skip-g4) SKIP_G4=1; shift ;;
        --keep) KEEP=1; shift ;;
        -h|--help) sed -n '2,8p' "$0"; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done

log() { printf '[g5-s-closeout] %s\n' "$*"; }
fail() { log "FAIL: $*"; exit 1; }

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$ROOT/target-g4}

if [ "${G5_CLOSEOUT_LIVE_ONLY:-}" != 1 ]; then
    log "offline G5 suite"
    python3 "$ROOT/scripts/tests/test_g5_scenario.py" || fail "test_g5_scenario.py"

    log "tracks A/B/C offline (phase 2)"
    python3 "$ROOT/scripts/tests/test_tracks_abc.py" || fail "test_tracks_abc.py"

    log "build ceph-rmds (debug, target-g4)"
    (cd "$ROOT" && cargo build -p rmds)
fi

LC_ARGS=(start)
[ -n "$BUILD" ] && LC_ARGS+=(--build "$BUILD")
LC_ARGS+=(--data "$DATA")
"$ROOT/devcluster/local-cluster.sh" "${LC_ARGS[@]}"

ENV_FILE=$DATA/env.sh
# shellcheck source=/dev/null
source "$ENV_FILE"

BIN="$CARGO_TARGET_DIR/debug/ceph-rmds"
[[ $CARGO_TARGET_DIR = /* ]] || BIN="$ROOT/$CARGO_TARGET_DIR/debug/ceph-rmds"

if [ "$(id -u)" -ne 0 ]; then
    log "live steps require root; re-exec with sudo"
    exec sudo -E env \
        G5_CLOSEOUT_LIVE_ONLY=1 \
        CARGO_TARGET_DIR="$CARGO_TARGET_DIR" \
        CARGO="${CARGO:-$(command -v cargo)}" \
        CARGO_HOME="${CARGO_HOME:-}" \
        RUSTUP_HOME="${RUSTUP_HOME:-}" \
        PATH="$PATH" \
        LD_LIBRARY_PATH="${LD_LIBRARY_PATH:-}" \
        CEPH_LIB="${CEPH_LIB:-}" \
        PYTHONPATH="${PYTHONPATH:-}" \
        "$0" --data "$DATA" ${BUILD:+--build "$BUILD"} \
        $( [ "$SKIP_G2" -eq 1 ] && echo --skip-g2 ) \
        $( [ "$SKIP_G4" -eq 1 ] && echo --skip-g4 ) \
        $( [ "$KEEP" -eq 1 ] && echo --keep )
fi

RMDS_PID=$("$ROOT/devcluster/local-cluster-rmds.sh" start --binary "$BIN")
"$ROOT/devcluster/local-cluster-rmds.sh" wait
log "ceph-rmds pid $RMDS_PID"

cleanup() {
    local rc=$?
    if [ "$KEEP" -eq 0 ]; then
        for m in "$KMNT" "$FMNT"; do
            if mountpoint -q "$m" 2>/dev/null; then
                umount "$m" 2>/dev/null || umount -l "$m" 2>/dev/null || true
            fi
        done
    fi
    exit "$rc"
}
trap cleanup EXIT

export LOCAL_CLUSTER_DATA=$DATA
if ! mountpoint -q "$KMNT" 2>/dev/null; then
    LOCAL_CLUSTER_DATA=$DATA "$ROOT/devcluster/local-cluster-mount.sh" kernel "$KMNT" v1
fi

export G5_LIVE_MNT=$KMNT
export G5_LIVE_WORKERS=${G5_LIVE_WORKERS:-8}
log "sweep stale fuse mounts before live G5"
python3 "$ROOT/devcluster/mount_guard.py" sweep "$FMNT" \
    --fstype fuse.ceph-fuse --conf-hint "$DATA/ceph.conf" \
    || fail "fuse mount sweep before live G5"
log "live G5-S concurrency (workers=$G5_LIVE_WORKERS)"
G5_LIVE_OUT=$(mktemp)
if ! python3 "$ROOT/scripts/tests/test_g5_live_concurrency.py" 2>&1 | tee "$G5_LIVE_OUT"; then
    rm -f "$G5_LIVE_OUT"
    fail "test_g5_live_concurrency.py"
fi
if grep -q 'skipped=1' "$G5_LIVE_OUT"; then
    rm -f "$G5_LIVE_OUT"
    fail "test_g5_live_concurrency.py skipped (mount or mds preflight)"
fi
rm -f "$G5_LIVE_OUT"

if [ "$SKIP_G2" -eq 0 ]; then
    log "sweep stale fuse mounts for G2"
    python3 "$ROOT/devcluster/mount_guard.py" sweep "$FMNT" \
        --fstype fuse.ceph-fuse --conf-hint "$DATA/ceph.conf" \
        || fail "fuse mount sweep (stale namespace copies)"
    if mountpoint -q "$FMNT" 2>/dev/null; then
        log "unmount fuse for G2 hygiene"
        umount "$FMNT" || umount -l "$FMNT"
    fi
    FSCID=$(ceph -c "$CEPH_CONF" fs dump --format json |
        python3 -c '
import json, sys
d = json.load(sys.stdin)
for fs in d.get("filesystems", []):
    if fs.get("mdsmap", {}).get("fs_name") == "a":
        print(fs["id"])
        break
else:
    sys.exit("filesystem a not found")
')
    mkdir -p "$ART_BASE"
    ART="$ART_BASE/g2-$(uuidgen)"
    export RMDS_RECOVERY_READY=yes
    log "G2 recovery trial (fscid=$FSCID, artifacts=$ART)"
    python3 "$ROOT/scripts/recovery_trial.py" g2 "$RMDS_PID" "$KMNT" "$ART" \
        --owned-mount --rust-filesystem --expected-fscid "$FSCID" \
        --binary "$BIN" || fail "recovery_trial g2"
    RMDS_PID=$("$ROOT/devcluster/local-cluster-rmds.sh" start --binary "$BIN")
    log "post-G2 ceph-rmds pid $RMDS_PID (cluster logging)"
fi

if [ "$SKIP_G4" -eq 0 ]; then
    if ! mountpoint -q "$FMNT" 2>/dev/null; then
        if command -v ceph-fuse >/dev/null; then
            LOCAL_CLUSTER_DATA=$DATA "$ROOT/devcluster/local-cluster-mount.sh" fuse "$FMNT" || fail "fuse mount"
        else
            fail "ceph-fuse missing; cannot run G4 live"
        fi
    fi
    export G4_MOUNT=$FMNT
    log "G4 live scenario on $FMNT"
    python3 "$ROOT/scripts/tests/test_g4_scenario.py" || fail "test_g4_scenario.py"
fi

log "PASS — G5-S live closeout complete"