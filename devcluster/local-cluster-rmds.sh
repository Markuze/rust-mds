#!/usr/bin/env bash
# Start or stop ceph-rmds against devcluster/local-cluster.sh.
#
#   local-cluster-rmds.sh start [--binary PATH]
#   local-cluster-rmds.sh stop
#   local-cluster-rmds.sh wait
#   local-cluster-rmds.sh pid
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DATA=${LOCAL_CLUSTER_DATA:-/var/tmp/rust-mds-local}
ENV_FILE=$DATA/env.sh
CONF=$DATA/ceph.conf
RUN=$DATA/run
LOG=$DATA/log

log() { echo "[local-cluster-rmds $(date +%T)] $*" >&2; }
die() { log "ERROR: $*"; exit 1; }

rmds_pid() {
    local pid line
    while read -r pid; do
        [ -n "$pid" ] || continue
        line=$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null || true)
        case "$line" in
            *ceph-rmds*)
                if [[ $line == *"$CONF"* ]]; then
                    echo "$pid"
                    return 0
                fi
                ;;
        esac
    done < <(pgrep -x ceph-rmds 2>/dev/null || true)
    return 1
}

wait_active() {
    # shellcheck source=/dev/null
    [ -f "$ENV_FILE" ] && source "$ENV_FILE"
    local i
    for ((i = 0; i < 120; i++)); do
        if timeout 10 ceph -c "$CONF" fs dump 2>/dev/null |
            grep -qE "\[mds\.rust\{0:[0-9]+\} state up:active"; then
            return 0
        fi
        sleep 1
    done
    die "mds.rust did not reach up:active within 120s"
}

CMD=${1:-}
shift || true
BIN=""

while [ $# -gt 0 ]; do
    case $1 in
        --binary) BIN=${2:-}; shift 2 ;;
        -h|--help) sed -n '2,8p' "$0"; exit 0 ;;
        *) die "unknown argument: $1" ;;
    esac
done

case $CMD in
    pid)
        rmds_pid || exit 1
        ;;
    wait)
        [ -f "$ENV_FILE" ] || die "no env file"
        # shellcheck source=/dev/null
        source "$ENV_FILE"
        wait_active
        log "mds.rust up:active"
        ;;
    stop)
        local_pid=$(rmds_pid || true)
        if [ -z "$local_pid" ]; then
            log "no ceph-rmds for $CONF"
            exit 0
        fi
        log "stopping ceph-rmds (pid $local_pid)"
        kill -TERM "$local_pid" 2>/dev/null || true
        for _ in $(seq 1 300); do
            kill -0 "$local_pid" 2>/dev/null || break
            sleep 0.1
        done
        if kill -0 "$local_pid" 2>/dev/null; then
            kill -KILL "$local_pid" 2>/dev/null || true
        fi
        ;;
    start)
        [ -f "$ENV_FILE" ] || die "run local-cluster.sh start first"
        # shellcheck source=/dev/null
        source "$ENV_FILE"
        if cpp=$(timeout 10 ceph -c "$CONF" fs dump 2>/dev/null | grep -E 'mds\.a.*up:' || true); then
            [ -z "$cpp" ] || die "C++ MDS holds a rank; stop it first"
        fi
        if old=$(rmds_pid || true); [ -n "$old" ]; then
            log "restarting ceph-rmds (pid $old)"
            "$REPO/devcluster/local-cluster-rmds.sh" stop
            sleep 1
        fi
        if [ -z "$BIN" ]; then
            TARGET=${CARGO_TARGET_DIR:-$REPO/target-g4}
            [[ $TARGET = /* ]] || TARGET="$REPO/$TARGET"
            BIN="$TARGET/debug/ceph-rmds"
        fi
        [ -x "$BIN" ] || die "binary not executable: $BIN"
        mkdir -p "$RUN" "$LOG"
        RMDS_LOG=${RMDS_LOG:-$LOG/ceph-rmds.stdout}
        log "starting $BIN"
        nohup "$BIN" -i rust -c "$CEPH_CONF" --keyring "$RMDS_KEYRING" >>"$RMDS_LOG" 2>&1 </dev/null &
        sleep 0.5
        wait_active
        rmds_pid
        ;;
    *)
        sed -n '2,8p' "$0"
        exit 2
        ;;
esac