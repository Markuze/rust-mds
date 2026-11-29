#!/usr/bin/env bash
# Kernel or ceph-fuse mount for devcluster/local-cluster.sh (uses sudo).
#
#   local-cluster-mount.sh kernel <mountpoint> [v1|v2]
#   local-cluster-mount.sh fuse   <mountpoint> [extra ceph-fuse args...]
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DATA=${LOCAL_CLUSTER_DATA:-/var/tmp/rust-mds-local}
ENV_FILE=$DATA/env.sh
[ -f "$ENV_FILE" ] || { echo "ERROR: no cluster env at $ENV_FILE (run local-cluster.sh start)" >&2; exit 1; }
# shellcheck source=/dev/null
source "$ENV_FILE"

log() { echo "[local-cluster-mount $(date +%T)] $*" >&2; }
die() { log "ERROR: $*"; exit 1; }

CMD=${1:-}
shift || die "usage: $0 kernel|fuse <mountpoint> ..."
MNT=$1
shift || true

MNT=$(timeout 10 python3 "$REPO/devcluster/mount_guard.py" unmounted "$MNT")
FSID=${CEPH_FSID:-$(cat "$LOCAL_CLUSTER_DATA/fsid")}
FS=${MOUNT_FS:-${CEPH_FS_NAME:-a}}

case $CMD in
    kernel)
        MODE=${1:-v1}
        EXTRA=${2:-}
        sudo modprobe ceph 2>/dev/null || true
        sudo mkdir -p "$MNT"
        case $MODE in
            v1)
                DEV="$MON_V1:/"
                OPTS="name=admin,secretfile=$CEPH_ADMIN_SECRET,mds_namespace=$FS,conf=$CEPH_CONF"
                ;;
            v2)
                DEV="admin@$FSID.$FS=/"
                OPTS="mon_addr=$MON_V2,ms_mode=prefer-crc,secretfile=$CEPH_ADMIN_SECRET,conf=$CEPH_CONF"
                ;;
            *) die "mode must be v1 or v2" ;;
        esac
        [ -z "$EXTRA" ] || OPTS="$OPTS,$EXTRA"
        log "mount -t ceph $DEV $MNT"
        sudo mount -t ceph "$DEV" "$MNT" -o "$OPTS"
        sudo python3 "$REPO/devcluster/mount_guard.py" isolate "$MNT" >/dev/null
        ;;
    fuse)
        FUSE_BIN=
        if [ -n "${PATH:-}" ]; then
            FUSE_BIN=$(command -v ceph-fuse 2>/dev/null || true)
        fi
        if [ -z "$FUSE_BIN" ] && [ -x "${LOCAL_CEPH_BUILD:-}/bin/ceph-fuse" ]; then
            FUSE_BIN="${LOCAL_CEPH_BUILD}/bin/ceph-fuse"
        fi
        [ -n "$FUSE_BIN" ] || die "ceph-fuse not found (set PATH or LOCAL_CEPH_BUILD)"
        tag=$(echo "$MNT" | tr '/' '_' | sed 's/^_//')
        LOG_DIR="$LOCAL_CLUSTER_DATA/log"
        RUN_DIR="$LOCAL_CLUSTER_DATA/run"
        sudo mkdir -p "$MNT" "$LOG_DIR" "$RUN_DIR"
        log "ceph-fuse $MNT"
        sudo env LD_LIBRARY_PATH="${LD_LIBRARY_PATH:-}" CEPH_LIB="${CEPH_LIB:-}" \
            "$FUSE_BIN" -c "$CEPH_CONF" -n client.admin --client_fs="$FS" \
            --log_file="$LOG_DIR/ceph-fuse.$tag.log" \
            --admin_socket="$RUN_DIR/ceph-fuse.$tag.asok" \
            "$@" "$MNT"
        ;;
    umount)
        MNT=$(python3 -c 'import sys; print(sys.argv[1])' "$MNT")
        if mountpoint -q "$MNT" 2>/dev/null; then
            log "umount $MNT"
            sudo umount "$MNT" || sudo umount -l "$MNT"
        fi
        ;;
    *)
        sed -n '2,6p' "$0"
        exit 2
        ;;
esac
findmnt --mountpoint "$MNT" >&2