"""Editor check for UR-217: decode result, per-op rvals and user_version of golden MOSDOpReply fronts.

Run: python3 -I decode_guard_replies.py <repo-root>
Layout: MOSDOpReply::decode_payload v8 (src/messages/MOSDOpReply.h): oid, pg_t(17),
flags(i64), result(i32), bad_replay_version(12), osdmap_epoch(u32), num_ops(u32),
ceph_osd_op[38]*n, retry_attempt(i32), rval(i32)*n, replay_version(12), user_version(u64).
"""
import struct
import sys
from pathlib import Path

ops_dir = Path(sys.argv[1]) / 'crates/osdc/testdata/ops'
for n, tid, step in (('0010', 5, 'step 5 cmpxattr eq abc + write'), ('0012', 6, "step 6 cmpxattr gt 'zzz' (labelled fails)"),
                     ('0016', 8, 'step 8 assert_version stale')):
    b = (ops_dir / f'{n}-c0-s2c-MOSDOpReply.front.bin').read_bytes()
    ln = struct.unpack_from('<I', b, 0)[0]
    p = 4 + ln + 17
    flags, result = struct.unpack_from('<qi', b, p); p += 12 + 12
    epoch, nops = struct.unpack_from('<II', b, p); p += 8
    ops = [struct.unpack_from('<H', b, p + 38 * i)[0] for i in range(nops)]; p += 38 * nops + 4
    rvals = list(struct.unpack_from('<' + 'i' * nops, b, p)); p += 4 * nops
    rv_ver, rv_epoch = struct.unpack_from('<QI', b, p); p += 12
    uv = struct.unpack_from('<Q', b, p)[0]
    print(f'tid {tid} ({step}): result={result} ops={[hex(o) for o in ops]} rvals={rvals} '
          f"version={rv_epoch}'{rv_ver} user_version={uv}")
