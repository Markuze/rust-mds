"""Offline check: the HEAD wire readers latch on normal client failover transcripts.

Usage: python3 -B check_wire_latches.py [HEAD_SCRIPTS_DIR]
Default HEAD_SCRIPTS_DIR: the clean HEAD copy of 57c30b3. Reads only; no cluster,
socket or process action (test_g3_wire_tcp installs its own guards at import).
"""
import sys
HEAD = sys.argv[1] if len(sys.argv) > 1 else "/mnt/workspace/rust-mds/target-claude-ultra-review/head/scripts"
sys.path[:0] = [HEAD, HEAD + "/tests"]
from test_g3_wire_tcp import Harness
from test_g3_wire_ceph import Peer, u, legacy
from g3_wire_tcp import WireError


def run(name, fn):
    try:
        print(f"{name}: OK {fn()}")
    except WireError as error:
        print(f"{name}: LATCH {error}")


def second_transport(p):
    for s in p.tcp.send(seq=p.seq[0], ack=p.seq[1], flags=20, ports=p.ports):
        p.records += p.reader.feed(s)
    initial = 1000 * len(p.tcp.reader.streams)
    p.seq = [initial + 1, initial + 501]
    for kw in [dict(seq=initial), dict(seq=initial + 500, ack=initial + 1, flags=18, reverse=True),
               dict(seq=initial + 1, ack=initial + 501, flags=16)]:
        for s in p.tcp.send(ports=p.ports, **kw):
            p.records += p.reader.feed(s)
    p.push(0, b'ceph v027' + legacy())
    p.push(1, b'ceph v027' + legacy(p.server_nonce) + legacy())


def retry_session(next_global):
    # Reconnect with the old connect_seq 1; the server answers RETRY_SESSION 2.
    p = Peer(global_seq=100)
    p.negotiate_session()
    second_transport(p)
    p.push(0, u('QIIIIIIB', p.features, 8, 100, 1, 32, 2, 0, 0))
    p.push(1, u('BQIIIIB', 4, p.features, 0, 2, 32, 0, 0))
    p.push(0, u('QIIIIIIB', p.features, 8, next_global, 2, 32, 2, 0, 0))
    p.push(1, u('BQIIIIB', 13, p.features, 9, 3, 32, 0, 0) + u('Q', 0))
    p.push(0, u('Q', 0))
    return p.finish()


def reset_session(next_global):
    # Reconnect with connect_seq 1 to a server without a record: RESETSESSION.
    p = Peer(global_seq=100)
    p.negotiate_session()
    second_transport(p)
    p.push(0, u('QIIIIIIB', p.features, 8, 100, 1, 32, 2, 0, 0))
    p.push(1, u('BQIIIIB', 2, p.features, 0, 0, 32, 0, 0))
    p.push(0, u('QIIIIIIB', p.features, 8, next_global, 0, 32, 2, 0, 0))
    p.push(1, u('BQIIIIB', 1, p.features, 9, 1, 32, 0, 0))
    return p.finish()


def refused():
    h = Harness()
    h.send(seq=100, ports=(3001, 7402))
    h.send(seq=0, ack=101, flags=20, reverse=True, ports=(3001, 7402))
    return h.finish()


def unanswered_syn():
    h = Harness()
    h.send(seq=100, ports=(3001, 7402))
    return h.finish()


def post_rst_data():
    h = Harness()
    ports = (3001, 7402)
    h.establish(ports=ports)
    for kw in (dict(seq=101, ack=501, flags=24, data=b'abc'), dict(seq=501, ack=104, flags=4, reverse=True)):
        for span in h.send(ports=ports, **kw):
            span.release()
    return h.send(seq=104, ack=501, flags=24, data=b'def', ports=ports)


def wrong_peer_abandon():
    a = Peer()
    a.negotiate_session()
    ports, seq = (3001, 7402), [101, 501]
    for kw in [dict(seq=100), dict(seq=500, ack=101, flags=18, reverse=True), dict(seq=101, ack=501, flags=16)]:
        for s in a.tcp.send(ports=ports, **kw):
            a.records += a.reader.feed(s)

    def push(d, data):
        for s in a.tcp.send(seq=seq[d], ack=seq[1 - d], flags=24, data=data, reverse=bool(d), ports=ports):
            a.records += a.reader.feed(s)
        seq[d] += len(data)

    push(0, b'ceph v027' + legacy())           # kernel order: banner and address, 145 bytes
    push(1, b'ceph v027' + legacy(99) + legacy())  # replacement banner with a new nonce, 281 bytes
    for s in a.tcp.send(seq=seq[0], ack=seq[1], flags=17, ports=ports):  # client FIN
        a.records += a.reader.feed(s)
    return "client FIN accepted"


run("UR-120 control: C++ order, RETRY_SESSION keeps global_seq", lambda: retry_session(100))
run("UR-120 kernel order: RETRY_SESSION then larger global_seq", lambda: retry_session(101))
run("UR-120 control: C++ order, RESETSESSION keeps global_seq", lambda: reset_session(100))
run("UR-120 kernel order: RESETSESSION then larger global_seq", lambda: reset_session(101))
run("UR-120 kernel order: one BADAUTHORIZER then retry", lambda: Peer(global_seq=100, retries=((11, 0, 0),)).finish())
run("UR-121 refused connect: SYN then RST|ACK seq 0 ack ISN+1", refused)
run("UR-121 unanswered SYN at finish", unanswered_syn)
run("UR-121 peer data captured after an RST", post_rst_data)
run("UR-122 client abandons negotiation after a new-nonce banner", wrong_peer_abandon)
