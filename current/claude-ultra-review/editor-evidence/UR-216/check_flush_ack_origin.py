"""Editor check for UR-216: covers_flush_ack inputs at HEAD.

Run: python3 -I check_flush_ack_origin.py <repo-root>
Offline only. Uses the HEAD copy of scripts/ and scripts/tests/ builders.
"""
import sys
from pathlib import Path

root = Path(sys.argv[1])
sys.path.insert(0, str(root / 'scripts'))
sys.path.insert(0, str(root / 'scripts' / 'tests'))
import test_g3_wire_ceph as t  # noqa: E402  (installs the test module's own guards)
from g3_wire_ceph import covers_flush_ack, decode_front  # noqa: E402
from g3_wire_tcp import WireError  # noqa: E402

p = t.Peer()
p.negotiate_session()
mds = p.push(1, t.message(t.caps(op=8), ty=0x310, version=14, tid=100, source_type=2))
cli = p.push(0, t.message(t.caps(op=8), ty=0x310, version=14, tid=100))
mds_rec = [r for r in mds if r.get('kind') == 'Message'][0]
cli_rec = [r for r in cli if r.get('kind') == 'Message'][0]
print('MDS-origin record: direction', mds_rec['direction'], 'source_type', mds_rec['header']['source_type'],
      'fields.tid', mds_rec['fields'].get('tid'))
print('client-origin record: direction', cli_rec['direction'], 'source_type', cli_rec['header']['source_type'],
      'fields.tid', cli_rec['fields'].get('tid'))
print('covers_flush_ack(MDS record, 1234, 99) =', covers_flush_ack(mds_rec, 1234, 99))
print("covers_flush_ack(MDS record['fields'], 1234, 99) =", covers_flush_ack(mds_rec['fields'], 1234, 99))
print("covers_flush_ack(client record['fields'], 1234, 99) =", covers_flush_ack(cli_rec['fields'], 1234, 99))
raw = decode_front(0x310, 14, 1, t.caps(op=8), 0, 0, b'', t.SALT)
try:
    print('covers_flush_ack(decode_front dict) =', covers_flush_ack(raw, 1234, 99))
except WireError as e:
    print('decode_front dict -> WireError', e.code, e.reason)
except Exception as e:  # the defect: not a WireError
    print('decode_front dict ->', type(e).__name__, repr(e), '| WireError subclass:', isinstance(e, WireError))
