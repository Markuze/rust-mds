#!/usr/bin/env bash
# Editor check for UR-200. No cluster access: the probe is a local stub.
# It copies log/die/wait_until from HEAD devcluster/common.sh (sed, not source)
# and times `wait_until 3` with a probe that blocks 4 s, like a ceph call to a
# monitor that accepts connections but does not answer.
set -u
SRC=$1
eval "$(sed -n '41,42p;107,114p' "$SRC")"
slow_probe() { sleep 4; return 1; }
t0=$SECONDS
( wait_until 3 "stub" slow_probe ) 2>/dev/null
echo "HEAD wait_until 3 with a 4 s probe: rc=$? elapsed=$((SECONDS - t0))s (iterations x (probe + 1 s))"
# Deadline-based variant from the merged UR-200 fix.
wait_until_deadline() {
    local t=$1 what=$2 end; shift 2
    end=$((SECONDS + t))
    while ((SECONDS < end)); do
        if "$@" >/dev/null 2>&1; then return 0; fi
        sleep 1
    done
    die "timed out after ${t}s waiting for: $what"
}
t0=$SECONDS
( wait_until_deadline 3 "stub" slow_probe ) 2>/dev/null
echo "deadline wait_until 3 with a 4 s probe: rc=$? elapsed=$((SECONDS - t0))s (t + at most one probe + 1 s)"
