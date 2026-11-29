"""Editor check for UR-215: one unchunked RECONNECT with N caps through decode_front.

Run: python3 -I check_reconnect_caps.py <repo-root>
Offline only. Uses the HEAD copy of scripts/g3_wire_ceph.py.
"""
import struct
import sys
from pathlib import Path

root = Path(sys.argv[1])
sys.path.insert(0, str(root / 'scripts'))
from g3_wire_ceph import decode_front  # noqa: E402
from g3_wire_tcp import WireError  # noqa: E402

SALT = bytes(range(32))


def u(fmt, *values):
    return struct.pack('<' + fmt, *values)


def framed(b, version=1, compat=1):
    return u('BBI', version, compat, len(b)) + b


def cap_record(ino, locks_blob):
    # cap_reconnect_t v2: path blob, cap_id, wanted, issued, realm, pathbase, flock blob, snap_follows
    body = u('I', 0) + u('QIIQQI', ino, 0x15, 0x15, 1, 0, len(locks_blob)) + locks_blob + u('Q', 0)
    return u('Q', ino) + framed(body, 2)


def reconnect(version, ncaps, nrealms, lock_per_cap=False):
    if lock_per_cap:
        lock = u('QQQQQB', 0, 0, 4242, 1, 1, 2)
        locks_blob = u('I', 1) + lock + u('I', 0)
    else:
        locks_blob = u('II', 0, 0)  # kernel/libcephfs always send both counts
    data = u('I', ncaps) + b''.join(cap_record(0x10000000000 + i, locks_blob) for i in range(ncaps))
    realms = [u('QQQ', 1 + i, 2, 0) for i in range(nrealms)]
    if version == 3:
        data += b''.join(realms)
    else:
        data += u('I', nrealms) + b''.join(framed(r) for r in realms)
    if version == 5:
        data += bytes([0])
    return data


def run(version, ncaps, nrealms, lock_per_cap=False):
    data = reconnect(version, ncaps, nrealms, lock_per_cap)
    compat = 0 if version == 3 else 4
    try:
        f = decode_front(23, version, compat, b'', 0, len(data), data, SALT)
        return f'ok caps={len(f["caps"])} realms={len(f["realms"])} bytes={len(data)}'
    except WireError as e:
        return f'WireError {e.code}: {e.reason} bytes={len(data)}'


for version in (3, 5):
    for ncaps in (1024, 1025):
        print(f'v{version} caps={ncaps} realms=1:', run(version, ncaps, 1))
print('v3 caps=1024 realms=3073:', run(3, 1024, 3073))
print('v5 caps=1024 realms=3072:', run(5, 1024, 3072))
print('v5 caps=1024 realms=3073:', run(5, 1024, 3073))
print('v3 caps=1024 realms=1 one fcntl lock per cap:', run(3, 1024, 1, True))
print('v3 caps=2049 realms=1 (bytes only):', run(3, 2049, 1))


def run_locks(version, ncaps, nlocks):
    lock = u('QQQQQB', 0, 0, 4242, 1, 1, 2)
    locks_blob = u('I', nlocks) + lock * nlocks + u('I', 0)
    data = u('I', ncaps) + b''.join(cap_record(0x10000000000 + i, locks_blob) for i in range(ncaps))
    data += u('QQQ', 1, 2, 0) if version == 3 else u('I', 1) + framed(u('QQQ', 1, 2, 0))
    if version == 5:
        data += bytes([0])
    try:
        f = decode_front(23, version, 0 if version == 3 else 4, b'', 0, len(data), data, SALT)
        return f'ok caps={len(f["caps"])} locks={sum(len(c["locks"]) for c in f["caps"])}'
    except WireError as e:
        return f'WireError {e.code}: {e.reason}'


print('v3 caps=1023 fcntl locks per cap=3 (aggregate 1023+3069+1=4093):', run_locks(3, 1023, 3))
print('v3 caps=1024 fcntl locks per cap=3 (aggregate 1024+3072+1=4097):', run_locks(3, 1024, 3))
print('v3 caps=600 fcntl locks per cap=6 (aggregate 600+3600+1=4201):', run_locks(3, 600, 6))
