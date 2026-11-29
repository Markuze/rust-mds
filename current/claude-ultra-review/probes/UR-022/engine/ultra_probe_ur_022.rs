//! Probe UR-022 (engine half). `Engine::reconnect_chunk` rejects the whole
//! chunk for one element that C++ `Server::handle_client_reconnect`
//! tolerates, and for a lock that this engine's own SETFILELOCK granted.
//! Each test asserts the C++ behaviour: the valid cap of the chunk is
//! installed.
mod common;
use common::*;
use engine::consts::*;
use engine::*;

const KEY: SessionKey = SessionKey {
    client: C1,
    incarnation: 1,
};

fn permit() -> Option<RecordPermit> {
    Some(RecordPermit {
        max_record_bytes: 1 << 20,
    })
}

fn commit(e: &mut Engine<MemJournal>) -> EngineStep {
    e.journal_mut().commit_all();
    e.journal_event(JournalEvent::Committed(e.journal().last_seq()))
}

fn drain(e: &mut Engine<MemJournal>) {
    for _ in 0..100 {
        if e.is_quiescent() {
            return;
        }
        if e.uncommitted_records() != 0 {
            commit(e);
        } else {
            e.step(None, permit()).unwrap();
        }
    }
    panic!("drain did not finish");
}

/// A live engine with one session that holds a cap on the new file `f`.
fn live_file() -> (Engine<MemJournal>, Ino) {
    let mut e = Engine::new(config(), MemJournal::manual());
    e.journal_mut().commit_all();
    e.journal_event(JournalEvent::Committed(1));
    e.install_session_key(KEY).unwrap();
    let create = EngineInput::Request {
        key: KEY,
        request: Request::new(
            1,
            Op::Create {
                path: FilePath::child(ROOT, "f"),
                flags: CEPH_O_CREAT | CEPH_O_RDWR,
                mode: 0o644,
                layout: LayoutOverride::default(),
                xattrs: XattrMap::new(),
                ino: 0,
            },
        ),
    };
    e.step(Some(create), permit()).unwrap();
    let s = commit(&mut e);
    let f = reply_for(&s.effects, C1, 1)
        .unwrap()
        .target
        .as_ref()
        .unwrap()
        .ino;
    drain(&mut e);
    (e, f)
}

/// The successor engine: the checkpoint restored into the reconnect phase.
fn successor(e: &Engine<MemJournal>) -> Engine<MemJournal> {
    let checkpoint = e.checkpoint().unwrap();
    Engine::restore(
        config(),
        MemJournal::at_seq(checkpoint.covered_seq, false),
        checkpoint,
    )
    .unwrap()
}

fn valid_cap(e: &Engine<MemJournal>, f: Ino) -> ReconnectCap {
    let cap = e.cap(f, C1).unwrap();
    ReconnectCap {
        ino: f,
        cap_id: cap.cap_id,
        wanted: cap.wanted(),
        issued: cap.issued(),
        realm: ROOT,
        snap_follows: 0,
        fcntl_locks: vec![],
        flock_locks: vec![],
    }
}

#[test]
fn ur022_engine_cap_on_unknown_inode_rejects_the_whole_chunk() {
    let (live, f) = live_file();
    let cap = valid_cap(&live, f);
    let mut e = successor(&live);
    let mut unknown = cap.clone();
    unknown.ino = f + 100;
    unknown.cap_id = cap.cap_id + 1;
    let result = e.reconnect_chunk(KEY, &[cap.clone(), unknown], &[], false);
    eprintln!(
        "UR-022 engine unknown-inode cap: {result:?}; valid cap installed: {}",
        e.cap(f, C1).is_some()
    );
    assert!(
        result.is_ok(),
        "C++ skips a cap on an unknown inode (Server.cc:1753); got {result:?}"
    );
    assert_eq!(e.cap(f, C1).map(|c| c.cap_id), Some(cap.cap_id));
}

#[test]
fn ur022_engine_unknown_realm_rejects_the_whole_chunk() {
    let (live, f) = live_file();
    let cap = valid_cap(&live, f);
    let mut e = successor(&live);
    let realm = ReconnectRealm {
        ino: f + 200,
        seq: 1,
        parent: ROOT,
    };
    let result = e.reconnect_chunk(KEY, std::slice::from_ref(&cap), &[realm], false);
    eprintln!(
        "UR-022 engine unknown realm: {result:?}; valid cap installed: {}",
        e.cap(f, C1).is_some()
    );
    assert!(
        result.is_ok(),
        "C++ records an unknown realm (Server.cc:1705-1722); got {result:?}"
    );
    assert_eq!(e.cap(f, C1).map(|c| c.cap_id), Some(cap.cap_id));
}

#[test]
fn ur022_engine_reconnect_rejects_a_lock_that_setfilelock_granted() {
    let (mut live, f) = live_file();
    // libcephfs ceph_ll_setlk with l_start 200 and l_len -100 (POSIX: bytes
    // 100..199). Client::_do_filelock (src/client/Client.cc:13783-13784)
    // copies l_len unchanged, so the wire length is 2^64 - 100.
    let set = EngineInput::Request {
        key: KEY,
        request: Request::new(
            2,
            Op::SetFileLock {
                path: FilePath::ino(f),
                lock: FileLockArgs {
                    rule: CEPH_LOCK_FCNTL,
                    ltype: CEPH_LOCK_EXCL,
                    owner: (1 << 63) | 77,
                    pid: 0,
                    start: 200,
                    length: (-100i64) as u64,
                    wait: false,
                },
            },
        ),
    };
    let mut effects = live.step(Some(set), permit()).unwrap().effects;
    for _ in 0..8 {
        if reply_for(&effects, C1, 2).is_some() {
            break;
        }
        if live.uncommitted_records() != 0 {
            effects.extend(commit(&mut live).effects);
        } else {
            effects.extend(live.step(None, permit()).unwrap().effects);
        }
    }
    let granted = reply_for(&effects, C1, 2).expect("SETFILELOCK reply").result;
    drain(&mut live);
    let held = live.file_locks(f, false);
    eprintln!("UR-022 engine SETFILELOCK result {granted}; held {held:?}");
    assert_eq!(granted, 0, "precondition: SETFILELOCK grants the range");
    assert_eq!(held.len(), 1, "precondition: the engine holds the lock");
    let mut cap = valid_cap(&live, f);
    cap.fcntl_locks = held.clone();
    // Lock state is not journaled. The client resends it at reconnect.
    let mut e = successor(&live);
    let result = e.reconnect_chunk(KEY, std::slice::from_ref(&cap), &[], false);
    eprintln!(
        "UR-022 engine reconnect of the granted lock: {result:?}; locks after: {}",
        e.file_locks(f, false).len()
    );
    assert!(
        result.is_ok(),
        "reconnect must accept a lock that SETFILELOCK granted; got {result:?}"
    );
    assert_eq!(e.file_locks(f, false), held);
}

/// Control: the same harness with only the valid cap and a bounded lock.
/// It passes at HEAD, so the failures above come from the one invalid element.
#[test]
fn ur022_engine_control_valid_chunk_installs_cap_and_lock() {
    let (live, f) = live_file();
    let mut cap = valid_cap(&live, f);
    cap.fcntl_locks = vec![engine::filelock::FileLock {
        start: 200,
        length: 100,
        client: C1,
        owner: (1 << 63) | 77,
        pid: 0,
        ltype: CEPH_LOCK_EXCL,
    }];
    let mut e = successor(&live);
    let result = e.reconnect_chunk(KEY, std::slice::from_ref(&cap), &[], false);
    eprintln!("UR-022 engine control: {result:?}");
    assert!(result.is_ok(), "control: {result:?}");
    assert_eq!(e.cap(f, C1).map(|c| c.cap_id), Some(cap.cap_id));
    assert_eq!(e.file_locks(f, false).len(), 1);
}

/// Boundary note: start 1 with length u64::MAX does not overflow
/// (1 + (u64::MAX - 1) == u64::MAX), so HEAD accepts it. The reject needs
/// start >= 2 with that length; for a POSIX l_len of -n it needs l_start > n.
#[test]
fn ur022_engine_boundary_start1_length_max_is_accepted() {
    let (live, f) = live_file();
    let mut cap = valid_cap(&live, f);
    let lock = |start| engine::filelock::FileLock {
        start,
        length: u64::MAX,
        client: C1,
        owner: (1 << 63) | 77,
        pid: 0,
        ltype: CEPH_LOCK_EXCL,
    };
    cap.fcntl_locks = vec![lock(1)];
    let mut e = successor(&live);
    let one = e.reconnect_chunk(KEY, std::slice::from_ref(&cap), &[], true);
    e.reset_reconnect(KEY).unwrap();
    cap.fcntl_locks = vec![lock(2)];
    let two = e.reconnect_chunk(KEY, std::slice::from_ref(&cap), &[], true);
    eprintln!("UR-022 engine boundary: start 1 -> {one:?}; start 2 -> {two:?}");
    assert!(one.is_ok(), "start 1: {one:?}");
    assert!(two.is_err(), "start 2: {two:?}");
}
