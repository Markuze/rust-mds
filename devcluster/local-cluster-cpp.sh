#!/usr/bin/env bash
# Baseline: the stock C++ MDS on a second filesystem "b" of the local cluster.
# Filesystem "a" and its pools are not touched. The Rust rank keeps serving "a".
#
#   devcluster/local-cluster-cpp.sh start    # create fs b once, start mds.cpp, wait for up:active
#   devcluster/local-cluster-cpp.sh stop
#   devcluster/local-cluster-cpp.sh status
#
# Needs devcluster/local-cluster.sh start first. Mount with
#   MOUNT_FS=b devcluster/local-cluster-mount.sh kernel /mnt/cppfs v1
# C++ MDS settings: CPP_CACHE_BYTES (default 8 GiB) sets mds_cache_memory_limit.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DATA=${LOCAL_CLUSTER_DATA:-/var/tmp/rust-mds-local}
CONF=$DATA/ceph.conf
ENV_FILE=$DATA/env.sh
KEYS=$DATA/keyring
LOG=$DATA/log
RUN=$DATA/run
FS=b
META=cephfs.b.meta
DATAP=cephfs.b.data
ID=cpp
CACHE=${CPP_CACHE_BYTES:-8589934592}

log() { echo "[local-cluster-cpp $(date +%T)] $*" >&2; }
die() { log "ERROR: $*"; exit 1; }

[ -f "$ENV_FILE" ] || die "run devcluster/local-cluster.sh start first"
# shellcheck source=/dev/null
source "$ENV_FILE"
BIN=$LOCAL_CEPH_BUILD/bin
c() { "$BIN/ceph" -c "$CONF" "$@"; }

mds_pid() {
    local pid line
    while read -r pid; do
        line=$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null || true)
        [[ $line == *"$CONF"* && $line == *" -i $ID "* ]] && { echo "$pid"; return 0; }
    done < <(pgrep -x ceph-mds 2>/dev/null || true)
    return 1
}

setup() {
    if ! c fs ls 2>/dev/null | grep -q "name: $FS,"; then
        log "creating filesystem $FS with pools $META and $DATAP"
        c fs flag set enable_multiple true --yes-i-really-mean-it >/dev/null
        c osd pool create "$META" 8 8 replicated >/dev/null
        c osd pool create "$DATAP" 8 8 replicated >/dev/null
        c fs new "$FS" "$META" "$DATAP" --force >/dev/null
    fi
    if [ ! -f "$KEYS/ceph.mds.$ID.keyring" ]; then
        c auth get-or-create "mds.$ID" mon 'allow profile mds' osd 'allow rw tag cephfs *=*' \
            mds 'allow' mgr 'allow profile mds' -o "$KEYS/ceph.mds.$ID.keyring" >/dev/null
        chmod 600 "$KEYS/ceph.mds.$ID.keyring"
    fi
    if ! grep -q "^\[mds\.$ID\]" "$CONF"; then
        cat >> "$CONF" <<EOF

[mds.$ID]
mds_join_fs = $FS
keyring = $KEYS/ceph.mds.$ID.keyring
log_file = $LOG/ceph-mds.$ID.log
mds_cache_memory_limit = $CACHE
EOF
    fi
}

wait_active() {
    local i
    for ((i = 0; i < 120; i++)); do
        c fs dump 2>/dev/null | grep -qE "\[mds\.$ID\{0:[0-9]+\} state up:active" && return 0
        sleep 1
    done
    die "mds.$ID did not reach up:active within 120s"
}

case ${1:-} in
    start)
        setup
        if pid=$(mds_pid); then
            log "mds.$ID already running (pid $pid)"
        else
            mkdir -p "$RUN" "$LOG"
            setsid nohup env -u CEPH_KEYRING "$BIN/ceph-mds" -f -c "$CONF" -i "$ID" \
                >>"$LOG/ceph-mds.$ID.stdout" 2>&1 </dev/null &
            echo $! > "$RUN/mds.$ID.pid"
        fi
        wait_active
        log "mds.$ID is up:active on filesystem $FS (pid $(mds_pid))"
        ;;
    stop)
        if pid=$(mds_pid); then
            kill -TERM "$pid"
            for _ in $(seq 1 300); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
            kill -0 "$pid" 2>/dev/null && kill -KILL "$pid" || true
            log "stopped mds.$ID"
        else
            log "mds.$ID is not running"
        fi
        ;;
    status)
        mds_pid || echo "mds.$ID not running"
        c fs dump 2>/dev/null | grep -E "^(Filesystem|\[mds)" || true
        ;;
    *) sed -n '2,10p' "$0"; exit 2 ;;
esac
