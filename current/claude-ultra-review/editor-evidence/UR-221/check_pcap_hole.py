"""Editor check for UR-221: msgr1_split.py on a synthetic pcap with a lost segment.

Run: python3 -I check_pcap_hole.py <repo-root> <scratch-dir>
Builds classic pcaps (Ethernet/IPv4/TCP, no checksums) with one msgr1 connection,
then runs the HEAD testdata/msgr1_split.py with --no-dencoder and prints its
stdout and exit status. Offline only.
"""
import struct
import subprocess
import sys
from pathlib import Path

root, scratch = Path(sys.argv[1]), Path(sys.argv[2])
scratch.mkdir(parents=True, exist_ok=True)
CLI, SRV = (b'\x7f\0\0\x01', 40000), (b'\x7f\0\0\x01', 6800)


def tcp_packet(src, dst, seq, ack, flags, payload=b''):
    tcp = struct.pack('>HHIIBBHHH', src[1], dst[1], seq, ack, 5 << 4, flags, 65535, 0, 0) + payload
    ip = struct.pack('>BBHHHBBH4s4s', 0x45, 0, 20 + len(tcp), 0, 0, 64, 6, 0, src[0], dst[0]) + tcp
    return b'\0' * 12 + b'\x08\x00' + ip


def addr(port, nonce):
    # ceph_entity_addr: type, nonce, sockaddr_storage(128): family, port(be), ip
    return struct.pack('<II', 0, nonce) + struct.pack('<H', 2) + struct.pack('>H', port) + b'\x7f\0\0\x01' + bytes(120)


def frame(seq, tid, front):
    h = struct.pack('<QQHHHIIIHBQHH', seq, tid, 42, 127, 1, len(front), 0, 0, 0, 8, 4242, 1, 0)
    h += struct.pack('<I', 0)
    return b'\x07' + h + front + struct.pack('<IIIB', 0, 0, 0, 1)  # 13-byte footer (no MSG_AUTH)


def write_pcap(path, packets):
    out = struct.pack('<IHHiIII', 0xa1b2c3d4, 2, 4, 0, 0, 65535, 1)
    for i, p in enumerate(packets):
        out += struct.pack('<IIII', 1000 + i, 0, len(p), len(p)) + p
    path.write_bytes(out)


def build(name, client_segments, drop):
    cisn, sisn = 1000, 5000
    pk = [tcp_packet(CLI, SRV, cisn, 0, 0x02), tcp_packet(SRV, CLI, sisn, cisn + 1, 0x12)]
    cnext, snext = cisn + 1, sisn + 1
    chello = b'ceph v027' + addr(40000, 1) + struct.pack('<QIIIIIIB', 0, 8, 1, 0, 32, 0, 0, 0)
    shello = b'ceph v027' + addr(6800, 2) + addr(40000, 1) + struct.pack('<BQIIIIB', 1, 0, 1, 1, 32, 0, 0)
    pk.append(tcp_packet(CLI, SRV, cnext, snext, 0x18, chello)); cnext += len(chello)
    pk.append(tcp_packet(SRV, CLI, snext, cnext, 0x18, shello)); snext += len(shello)
    for i, seg in enumerate(client_segments):
        if i not in drop:
            pk.append(tcp_packet(CLI, SRV, cnext, snext, 0x18, seg))
        cnext += len(seg)
    path = scratch / f'{name}.pcap'
    write_pcap(path, pk)
    out = scratch / f'{name}.msgs'
    r = subprocess.run([sys.executable, '-I', str(root / 'testdata' / 'msgr1_split.py'), '--no-dencoder', str(path), str(out)],
                       capture_output=True, text=True)
    print(f'{name}: exit={r.returncode} stdout={r.stdout.strip()!r} stderr={r.stderr.strip()!r}')


m1, m2, m3 = frame(1, 1, b'A' * 40), frame(2, 2, b'B' * 40), frame(3, 3, b'C' * 40)
build('control-no-loss', [m1, m2, m3], drop=set())
build('hole-inside-frame', [m1[:30], m1[30:60], m1[60:]], drop={1})
build('hole-at-frame-boundary', [m1, m2, m3], drop={1})
