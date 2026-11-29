"""Editor check for UR-221: do the committed msgr1 pcaps reassemble without holes?

Run: python3 -I check_committed_pcaps.py <repo-root> <pcap>...
Offline only. Reuses read_pcap/Stream/parse_handshake/parse_frames of the HEAD
testdata/msgr1_split.py, then reports per stream the pending segments left after the
whole pcap, and per connection and direction the unparsed tail after the last frame.
"""
import importlib.util
import sys
from pathlib import Path

root = Path(sys.argv[1])
spec = importlib.util.spec_from_file_location('msgr1_split', root / 'testdata' / 'msgr1_split.py')
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)

for pcap in sys.argv[2:]:
    streams, order = {}, []
    for t, src, sp, dst, dp, flags, seq, payload in m.read_pcap(pcap):
        key = (src, sp, dst, dp)
        st = streams.setdefault(key, m.Stream())
        if flags & 0x02:
            st.isn = seq
            st.next = (seq + 1) & 0xFFFFFFFF
            if not flags & 0x10 and key not in [k for k, _ in order]:
                order.append((key, t))
            continue
        if payload:
            st.add(seq, payload, t)
    holes = [(k, len(s.pending), sum(len(d) for d, _ in s.pending.values()))
             for k, s in streams.items() if s.pending]
    tails = []
    msgs = 0
    for cid, (ck, _) in enumerate(order):
        src, sp, dst, dp = ck
        c2s, s2c = streams.get(ck), streams.get((dst, dp, src, sp))
        if not c2s or not s2c or not c2s.buf.startswith(m.BANNER):
            continue
        try:
            rc, rs, info = m.parse_handshake(c2s, s2c)
        except (m.Short, ValueError) as ex:
            tails.append((cid, 'handshake', str(ex)))
            continue
        footer_len = 21 if info['features'] & m.FEATURE_MSG_AUTH else 13
        for d, r in (('c2s', rc), ('s2c', rs)):
            for _, tag, fr in m.parse_frames(r, footer_len):
                msgs += tag == 7
            if r.p != len(r.b):
                tails.append((cid, d, len(r.b) - r.p))
    print(f'{Path(pcap).name}: streams={len(streams)} conns={len(order)} msgs={msgs} '
          f'streams_with_pending={len(holes)} unparsed_tails={tails}')
    for k, n, b in holes:
        print('   pending', k, n, 'segments', b, 'bytes')
