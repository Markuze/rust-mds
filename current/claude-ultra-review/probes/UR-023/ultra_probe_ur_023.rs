//! Probe for UR-023 (finding G03-06).
//!
//! A dirty cap flush stores the client `change_attr` and `xattr_version`
//! when they are larger than the current values (`update_cap_fields`,
//! crates/engine/src/engine/client_caps.rs:272-274 and 310-319). The daemon
//! copies both fields from `MClientCaps` without a bound
//! (crates/mds/src/server.rs:605-640, used by runtime.rs:2032). A later MDS
//! increment uses `+= 1` (ops_ns.rs:117, ops_xattr.rs:90). C++ increments
//! these `uint64_t` fields with `++`, which wraps (CInode.cc:2701,
//! Server.cc:7229-7230).
//!
//! Correct behaviour, asserted here: the flush may store any value, and no
//! later mutation of that inode panics, before or after a restart. All
//! inputs go through the production `Engine::step` path. Every dirty bit
//! that a flush sends is issued to the client. The test profile keeps
//! overflow checks on, like the debug serving binary.
mod common;
use common::*;
use engine::consts::*;
use engine::*;
use std::panic::{AssertUnwindSafe, catch_unwind};

fn permit() -> Option<RecordPermit> {
    Some(RecordPermit {
        max_record_bytes: 1 << 20,
    })
}

fn key(e: &Engine<MemJournal>) -> SessionKey {
    SessionKey {
        client: C1,
        incarnation: e.session(C1).unwrap().epoch,
    }
}

fn engine() -> Engine<MemJournal> {
    let mut e = Engine::new(config(), MemJournal::manual());
    e.journal_mut().commit_all();
    e.journal_event(JournalEvent::Committed(1));
    e.install_session_key(SessionKey {
        client: C1,
        incarnation: 1,
    })
    .unwrap();
    e
}

fn commit(e: &mut Engine<MemJournal>) -> EngineStep {
    e.journal_mut().commit_all();
    e.journal_event(JournalEvent::Committed(e.journal().last_seq()))
}

/// Drive `step` until the engine waits for input. Acknowledge each REVOKE
/// like a well-behaved client. Return all effects.
fn drive(e: &mut Engine<MemJournal>, mut step: EngineStep) -> Vec<Effect> {
    let mut out = Vec::new();
    let mut acks = Vec::new();
    for _ in 0..256 {
        for m in revokes(&step.effects) {
            acks.push(EngineInput::CapUpdate {
                key: key(e),
                update: CapUpdate {
                    op: CEPH_CAP_OP_UPDATE,
                    ino: m.ino,
                    cap_id: m.cap_id,
                    seq: m.seq,
                    issue_seq: m.issue_seq,
                    mseq: m.mseq,
                    caps: m.caps,
                    wanted: m.wanted,
                    ..Default::default()
                },
            });
        }
        out.extend(step.effects);
        step = match step.state {
            StepState::NeedsAdmission => e.step(None, permit()).unwrap(),
            StepState::WaitingCommit(_) => commit(e),
            StepState::Idle | StepState::WaitingInput => match acks.pop() {
                Some(ack) => e.step(Some(ack), permit()).unwrap(),
                None => return out,
            },
            StepState::Failed => panic!("engine failed"),
        };
    }
    panic!("step loop did not finish");
}

fn run(e: &mut Engine<MemJournal>, input: EngineInput) -> Vec<Effect> {
    let step = e.step(Some(input), permit()).unwrap();
    drive(e, step)
}

fn request(e: &Engine<MemJournal>, tid: u64, op: Op) -> EngineInput {
    let mut request = Request::new(tid, op).with_flags(CEPH_MDS_FLAG_WANT_DENTRY);
    request.stamp = Timestamp::new(3000 + tid as u32, 0);
    EngineInput::Request {
        key: key(e),
        request,
    }
}

/// C1 reads `/`, then wants `Ax` and `Xx` on it. As the only client it gets
/// both, so the dirty bits of the flushes below are issued bits.
fn hold_root_excl_caps(e: &mut Engine<MemJournal>) {
    let get = request(
        e,
        1,
        Op::Getattr {
            path: FilePath::ino(ROOT),
            mask: 0,
        },
    );
    let eff = run(e, get);
    assert_eq!(reply_for(&eff, C1, 1).unwrap().result, 0);
    let cap = e.cap(ROOT, C1).expect("C1 holds a cap on /").clone();
    let want = EngineInput::CapUpdate {
        key: key(e),
        update: CapUpdate {
            op: CEPH_CAP_OP_UPDATE,
            ino: ROOT,
            cap_id: cap.cap_id,
            seq: cap.last_sent,
            issue_seq: cap.last_issue,
            mseq: cap.mseq,
            caps: cap.issued(),
            wanted: cap.issued() | AX | XX,
            ..Default::default()
        },
    };
    run(e, want);
    let issued = e.cap(ROOT, C1).unwrap().issued();
    eprintln!("C1 cap on /: issued {issued:#x}");
    assert_eq!(issued & (AX | XX), AX | XX, "setup: C1 holds Ax and Xx on /");
}

/// A dirty cap flush from C1 for `/`. Owner and mode keep their values.
fn flush(
    e: &Engine<MemJournal>,
    dirty: u32,
    change_attr: u64,
    xattrs: Option<(u64, XattrMap)>,
) -> EngineInput {
    let cap = e.cap(ROOT, C1).expect("C1 holds a cap on /").clone();
    assert_eq!(cap.issued() & dirty, dirty, "setup: dirty bits are issued");
    let root = e.inode(ROOT).unwrap();
    EngineInput::CapUpdate {
        key: key(e),
        update: CapUpdate {
            op: CEPH_CAP_OP_FLUSH,
            ino: ROOT,
            cap_id: cap.cap_id,
            seq: cap.last_sent,
            issue_seq: cap.last_issue,
            mseq: cap.mseq,
            caps: cap.issued(),
            wanted: cap.wanted(),
            dirty,
            flush_tid: 1,
            oldest_flush_tid: 1,
            uid: root.uid,
            gid: root.gid,
            mode: root.mode,
            change_attr,
            xattrs,
            ..Default::default()
        },
    }
}

fn mkdir_in_root(e: &Engine<MemJournal>, tid: u64, name: &str) -> EngineInput {
    request(
        e,
        tid,
        Op::Mkdir {
            path: FilePath::child(ROOT, name),
            mode: 0o755,
            xattrs: XattrMap::new(),
            ino: 0,
        },
    )
}

/// Run one request under `catch_unwind`. Return the reply result, or the
/// panic text when `Engine::step` panics.
fn call(e: &mut Engine<MemJournal>, input: EngineInput, tid: u64) -> Result<i32, String> {
    match catch_unwind(AssertUnwindSafe(|| run(e, input))) {
        Ok(eff) => Ok(reply_for(&eff, C1, tid).expect("a reply").result),
        Err(p) => Err(p
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_default()),
    }
}

/// Restart: restore `cp`, replay the WAL records after it, reconnect C1 and
/// release recovery grants.
fn restart(cp: EngineCheckpoint, wal: &[(JournalSeq, JournalRecord)]) -> Engine<MemJournal> {
    let at = cp.covered_seq;
    let mut r = Engine::restore(config(), MemJournal::at_seq(at, false), cp).unwrap();
    for (seq, rec) in wal.iter().filter(|(s, _)| *s > at) {
        r.replay_record(*seq, rec).unwrap();
    }
    *r.journal_mut() = MemJournal::at_seq(r.durable_seq(), false);
    let k = key(&r);
    r.reconnect_chunk(k, &[], &[], false).unwrap();
    let s = r.finish_reconnect(&[k]).unwrap();
    drive(&mut r, s);
    let s = r
        .step(Some(EngineInput::RecoveryControlsDrained), permit())
        .unwrap();
    drive(&mut r, s);
    r
}

#[test]
fn ur023_change_attr_max_flush_then_mkdir_in_root_does_not_panic() {
    let mut e = engine();
    hold_root_excl_caps(&mut e);
    let f = flush(&e, AX, u64::MAX, None);
    run(&mut e, f);
    assert_eq!(
        e.inode(ROOT).unwrap().change_attr,
        u64::MAX,
        "setup: the committed flush stored the client change_attr"
    );
    let m = mkdir_in_root(&e, 2, "d");
    assert_eq!(
        call(&mut e, m, 2),
        Ok(0),
        "UR-023: MKDIR /d after a flush of change_attr = u64::MAX must not panic"
    );
}

#[test]
fn ur023_change_attr_max_survives_restart_then_mkdir_in_root_does_not_panic() {
    let mut e = engine();
    hold_root_excl_caps(&mut e);
    let before = e.checkpoint().unwrap();
    let f = flush(&e, AX, u64::MAX, None);
    run(&mut e, f);
    let after = e.checkpoint().unwrap();
    let wal = e.journal().records().to_vec();
    // Restart 1: the checkpoint from before the flush, then WAL replay.
    // Restart 2: the checkpoint from after the flush.
    let mut results = Vec::new();
    for (how, cp) in [("WAL replay", before), ("checkpoint restore", after)] {
        let mut r = restart(cp, &wal);
        assert_eq!(
            r.inode(ROOT).unwrap().change_attr,
            u64::MAX,
            "setup: {how} restored the stored change_attr"
        );
        let m = mkdir_in_root(&r, 2, "d");
        let result = call(&mut r, m, 2);
        eprintln!(
            "{how}: MKDIR result {result:?}; new journal records {}",
            r.journal().records().len()
        );
        results.push((how, result));
    }
    assert_eq!(
        results,
        vec![("WAL replay", Ok(0)), ("checkpoint restore", Ok(0))],
        "UR-023: MKDIR /d after each restart must not panic"
    );
}

#[test]
fn ur023_xattr_version_max_flush_then_setxattr_on_root_does_not_panic() {
    let mut e = engine();
    hold_root_excl_caps(&mut e);
    let blob = XattrMap::from([(b"user.flushed".to_vec(), b"1".to_vec())]);
    let f = flush(&e, XX, 0, Some((u64::MAX, blob)));
    run(&mut e, f);
    assert_eq!(
        e.inode(ROOT).unwrap().xattr_version,
        u64::MAX,
        "setup: the committed flush stored the client xattr_version"
    );
    let s = request(
        &e,
        2,
        Op::Setxattr {
            path: FilePath::ino(ROOT),
            name: b"user.a".to_vec(),
            value: b"v".to_vec(),
            flags: 0,
        },
    );
    assert_eq!(
        call(&mut e, s, 2),
        Ok(0),
        "UR-023: SETXATTR user.a on / after a flush of xattr_version = u64::MAX must not panic"
    );
}
