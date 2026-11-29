"""Editor check for UR-221: msgr1_split.Stream behaviour on a hole and on an overlapping retransmit.

Run: python3 -I check_stream_holes.py <repo-root>
Offline only. Loads the HEAD copy of testdata/msgr1_split.py by path.
"""
import importlib.util
import sys
from pathlib import Path

root = Path(sys.argv[1])
spec = importlib.util.spec_from_file_location('msgr1_split', root / 'testdata' / 'msgr1_split.py')
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)

# (a) Overlapping retransmit: pending holds S+100 (200 bytes), then S (150 bytes) arrives.
st = m.Stream(); st.isn = 0; st.next = 1
st.add(101, b'B' * 200, 0.0)
st.add(1, b'A' * 150, 0.0)
print('overlap: buf bytes', len(st.buf), 'next', st.next, 'pending keys', sorted(st.pending),
      '| expected 300 bytes A*150+B*150')

# (b) Hole: segments 1..100 and 201..300 arrive, 101..200 never arrives (lost from the pcap).
st = m.Stream(); st.isn = 0; st.next = 1
st.add(1, b'x' * 100, 0.0)
st.add(201, b'z' * 100, 0.0)
st.add(301, b'w' * 100, 0.0)
print('hole: buf bytes', len(st.buf), 'next', st.next, 'pending keys', sorted(st.pending),
      '| later data never reaches buf; no error is raised')
