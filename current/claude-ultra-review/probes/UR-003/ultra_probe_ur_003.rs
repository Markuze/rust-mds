//! UR-003 probe: a cap FLUSH with dirty Fx only that extends a file back to
//! exactly its last pre-truncate size gets a FLUSH_ACK, but the MDS does not
//! apply the size.
//!
//! Every assertion states the CORRECT behaviour, so the tests fail at HEAD.
//! Reference: `Locker::_update_cap_fields` (src/mds/Locker.cc:4017-4022)
//! applies any `size > pi->size` under dirty Fx|Fw and has no
//! `truncate_from` rule. `MDCache::truncate_inode_finish`
//! (src/mds/MDCache.cc:6795) resets `truncate_from` to 0.
//!
//! Client model: the kernel (`__ceph_setattr`, branch
//! `(issued & CEPH_CAP_FILE_EXCL) && attr->ia_size >= isize`) and libcephfs
//! extend a file locally under Fx, mark only Fx dirty, and later flush with
//! the current cap seq. A shrink always goes to the MDS as SETATTR (or as an
//! O_TRUNC open).

mod common;

use common::*;
use engine::caps::cap_string;
use engine::consts::*;
use engine::journal::RecordKind;
use engine::*;
use std::collections::VecDeque;

/// The pre-truncate size.
const N: u64 = 8192;

/// A cap FLUSH with the current cap seq, issue_seq and mseq (the same
/// construction as `test_g0_caps.rs::flush`).
fn flush_msg(e: &Engine<MemJournal>, ino: Ino, tid: u64, dirty: u32, size: u64) -> CapUpdate {
    let cap = e.cap(ino, C1).expect("C1 has a cap").clone();
    CapUpdate {
        op: CEPH_CAP_OP_FLUSH,
        ino,
        cap_id: cap.cap_id,
        seq: cap.last_sent,
        issue_seq: cap.last_issue,
        mseq: cap.mseq,
        caps: cap.issued(),
        wanted: cap.wanted(),
        dirty,
        flush_tid: tid,
        oldest_flush_tid: tid,
        size,
        mtime: ts(9000 + tid as u32),
        ctime: ts(9000 + tid as u32),
        ..Default::default()
    }
}

fn flush_acks(eff: &[Effect], client: ClientId, tid: u64) -> Vec<CapMessage> {
    caps_to(eff, client)
        .into_iter()
        .filter(|m| m.op == CEPH_CAP_OP_FLUSH_ACK && m.flush_tid == tid)
        .collect()
}

/// Size of `ino` in the journaled after-image of the CapUpdate record that
/// carries flush `tid` of `client` (what the WAL persists).
fn journaled_size(e: &Engine<MemJournal>, client: ClientId, tid: u64, ino: Ino) -> Option<u64> {
    e.journal().records().iter().rev().find_map(|(_, r)| {
        let cf = r.client_flush?;
        if r.kind == RecordKind::CapUpdate && cf.client == client && cf.tid == tid {
            r.inodes.iter().find(|i| i.ino == ino).map(|i| i.size)
        } else {
            None
        }
    })
}

/// Probe 1, compatibility API. `truncate -s 0 f; truncate -s N f; fsync`.
#[test]
fn ur003_setattr_shrink_then_fx_extend_is_acked_but_not_applied() {
    let mut fs = Fs::new();
    let f = fs.create(C1, ROOT, "f", CEPH_O_RDWR).unwrap();
    // C1 writes N bytes and flushes them (dirty Fw): the MDS size is N.
    fs.cap_update(C1, flush_msg(&fs.e, f, 1, FW, N));
    assert_eq!(fs.stat(f).size, N);
    // `truncate -s 0 f`: SETATTR size 0, old_size N.
    fs.setattr(
        C1,
        f,
        SetattrArgs {
            mask: CEPH_SETATTR_SIZE,
            size: 0,
            old_size: N,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(fs.stat(f).size, 0);
    assert_eq!(fs.stat(f).truncate_from, N);
    // The truncate is finished. The MDS gave Fx back to the sole writer, so
    // a later extension is local to the client.
    let issued = fs.issued(f, C1);
    assert_eq!(
        issued & (FX | FW | FB),
        FX | FW | FB,
        "precondition: C1 holds Fx after the truncate: {}",
        cap_string(issued)
    );
    // `truncate -s N f` under Fx, then fsync: FLUSH dirty=Fx size=N, current seq.
    let eff = fs.cap_update(C1, flush_msg(&fs.e, f, 2, FX, N));
    let acks = flush_acks(&eff, C1, 2);
    let mds_size = fs.stat(f).size;
    let wal_size = journaled_size(&fs.e, C1, 2, f);
    let truncate_from = fs.stat(f).truncate_from;
    // Another client stats the file after the ack.
    let c2_size = fs.getattr(C2, f, CEPH_STAT_CAP_INODE_ALL).unwrap().size;
    eprintln!(
        "UR-003 probe 1: FLUSH_ACKs for tid 2 = {}, MDS size = {mds_size}, \
         journaled image size = {wal_size:?}, truncate_from = {truncate_from}, \
         size seen by C2 = {c2_size}",
        acks.len()
    );
    assert_eq!(acks.len(), 1, "the MDS acknowledges the Fx flush once");
    assert_eq!(acks[0].dirty, FX);
    assert_eq!(
        (mds_size, wal_size, c2_size),
        (N, Some(N), N),
        "UR-003: FLUSH_ACK (tid 2, dirty Fx) was sent for size {N}, but the MDS \
         keeps size {mds_size}, journals size {wal_size:?} and shows size {c2_size} \
         to C2 (truncate_from = {truncate_from})"
    );
}

/// Control (passes at HEAD): the same sequence with an Fx-only flush to
/// N + 1 is applied. The drop depends only on `size == truncate_from`.
#[test]
fn ur003_control_fx_extend_to_another_size_is_applied() {
    let mut fs = Fs::new();
    let f = fs.create(C1, ROOT, "g", CEPH_O_RDWR).unwrap();
    fs.cap_update(C1, flush_msg(&fs.e, f, 1, FW, N));
    fs.setattr(
        C1,
        f,
        SetattrArgs {
            mask: CEPH_SETATTR_SIZE,
            size: 0,
            old_size: N,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(fs.stat(f).truncate_from, N);
    assert_eq!(fs.issued(f, C1) & FX, FX);
    let eff = fs.cap_update(C1, flush_msg(&fs.e, f, 2, FX, N + 1));
    assert_eq!(flush_acks(&eff, C1, 2).len(), 1);
    assert_eq!(fs.stat(f).size, N + 1);
    assert_eq!(journaled_size(&fs.e, C1, 2, f), Some(N + 1));
}

/// Probe 2, compatibility API. `open(O_RDWR|O_TRUNC)` of an existing file,
/// then `ftruncate(fd, N)` under Fx and fsync (for example
/// `qemu-img create -f raw img <N>` over an existing image of size N).
#[test]
fn ur003_o_trunc_open_then_fx_extend_is_acked_but_not_applied() {
    let mut fs = Fs::new();
    let f = fs.create(C1, ROOT, "img", CEPH_O_RDWR).unwrap();
    fs.cap_update(C1, flush_msg(&fs.e, f, 1, FW, N));
    assert_eq!(fs.stat(f).size, N);
    fs.try_call(
        C1,
        Op::Open {
            path: FilePath::ino(f),
            flags: CEPH_O_RDWR | CEPH_O_TRUNC,
            mode: 0,
            mask: 0,
            old_size: N,
        },
    )
    .unwrap();
    assert_eq!(fs.stat(f).size, 0);
    assert_eq!(fs.stat(f).truncate_from, N);
    let issued = fs.issued(f, C1);
    assert_eq!(
        issued & FX,
        FX,
        "precondition: C1 holds Fx after the O_TRUNC open: {}",
        cap_string(issued)
    );
    let eff = fs.cap_update(C1, flush_msg(&fs.e, f, 2, FX, N));
    let acks = flush_acks(&eff, C1, 2);
    let mds_size = fs.stat(f).size;
    let wal_size = journaled_size(&fs.e, C1, 2, f);
    eprintln!(
        "UR-003 probe 2: FLUSH_ACKs for tid 2 = {}, MDS size = {mds_size}, \
         journaled image size = {wal_size:?}",
        acks.len()
    );
    assert_eq!(acks.len(), 1, "the MDS acknowledges the Fx flush once");
    assert_eq!(
        (mds_size, wal_size),
        (N, Some(N)),
        "UR-003: FLUSH_ACK (tid 2, dirty Fx) was sent for size {N} after O_TRUNC, \
         but the MDS keeps size {mds_size} and journals size {wal_size:?}"
    );
}

// ----------------------------------------------------------------------
// Probe 3: the production calling model (`Engine::step`, one permit per
// record, explicit commit events, lifecycle completion).

const KEY: SessionKey = SessionKey {
    client: C1,
    incarnation: 1,
};

fn permit() -> Option<RecordPermit> {
    Some(RecordPermit {
        max_record_bytes: 1 << 20,
    })
}

/// Revoke acknowledgements of a well-behaved client (see `Fs::ack`).
fn revoke_acks(eff: &[Effect]) -> Vec<EngineInput> {
    revokes(eff)
        .into_iter()
        .filter(|m| m.client == KEY.client)
        .map(|m| EngineInput::CapUpdate {
            key: KEY,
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
        })
        .collect()
}

/// Feed `input` through `Engine::step` as the daemon does: commit every
/// record, acknowledge every REVOKE, run admission until quiescent.
fn drive(e: &mut Engine<MemJournal>, input: EngineInput) -> Vec<Effect> {
    let mut all = Vec::new();
    let mut queue = VecDeque::from([input]);
    for _ in 0..500 {
        let step = if e.uncommitted_records() != 0 {
            e.journal_mut().commit_all();
            let seq = e.journal().last_seq();
            e.journal_event(JournalEvent::Committed(seq))
        } else if let Some(input) = queue.pop_front() {
            match e.step(Some(input), permit()) {
                Ok(s) => s,
                Err(StepError::Busy {
                    input: Some(input), ..
                }) => {
                    queue.push_front(input);
                    e.step(None, permit()).unwrap()
                }
                Err(err) => panic!("step failed: {err}"),
            }
        } else if e.is_quiescent() {
            return all;
        } else {
            e.step(None, permit()).unwrap()
        };
        queue.extend(revoke_acks(&step.effects));
        all.extend(step.effects);
    }
    panic!("drive did not finish: {all:#?}");
}

#[test]
fn ur003_step_path_fx_extend_after_completed_truncate_is_acked_but_not_applied() {
    let mut e = Engine::new(config(), MemJournal::manual());
    e.journal_mut().commit_all();
    e.journal_event(JournalEvent::Committed(1));
    e.install_session_key(KEY).unwrap();
    let mut create = Request::new(
        1,
        Op::Create {
            path: FilePath::child(ROOT, "f"),
            flags: CEPH_O_CREAT | CEPH_O_RDWR,
            mode: 0o644,
            layout: LayoutOverride::default(),
            xattrs: XattrMap::new(),
            ino: 0,
        },
    );
    create.stamp = ts(2001);
    let eff = drive(
        &mut e,
        EngineInput::Request {
            key: KEY,
            request: create,
        },
    );
    let f = reply_for(&eff, C1, 1)
        .expect("create reply")
        .target
        .as_ref()
        .unwrap()
        .ino;
    // C1 writes N bytes and flushes them (dirty Fw).
    let m = flush_msg(&e, f, 1, FW, N);
    drive(&mut e, EngineInput::CapUpdate { key: KEY, update: m });
    assert_eq!(e.inode(f).unwrap().size, N);
    // `truncate -s 0 f`: SETATTR size 0, old_size N.
    let mut shrink = Request::new(
        2,
        Op::Setattr {
            path: FilePath::ino(f),
            args: SetattrArgs {
                mask: CEPH_SETATTR_SIZE,
                size: 0,
                old_size: N,
                ..Default::default()
            },
        },
    );
    shrink.stamp = ts(2002);
    let eff = drive(
        &mut e,
        EngineInput::Request {
            key: KEY,
            request: shrink,
        },
    );
    assert_eq!(reply_for(&eff, C1, 2).expect("setattr reply").result, 0);
    assert_eq!(e.inode(f).unwrap().size, 0);
    let job = eff
        .iter()
        .find_map(|x| match x {
            Effect::Lifecycle(j)
                if j.ino == f && matches!(j.kind, LifecycleKind::Truncate { .. }) =>
            {
                Some(j.clone())
            }
            _ => None,
        })
        .expect("the shrink starts a Truncate lifecycle job");
    // The daemon's data worker truncates the RADOS objects and reports Done.
    drive(
        &mut e,
        EngineInput::LifecycleCompleted {
            id: job.id,
            result: LifecycleResult::Done,
        },
    );
    assert!(e.pending_jobs().is_empty(), "the Truncate job is complete");
    let truncate_from_after_job = e.inode(f).unwrap().truncate_from;
    let issued = e.cap(f, C1).unwrap().issued();
    assert_eq!(
        issued & FX,
        FX,
        "precondition: C1 holds Fx after the truncate: {}",
        cap_string(issued)
    );
    // `truncate -s N f` under Fx, then fsync: FLUSH dirty=Fx size=N, current seq.
    let m = flush_msg(&e, f, 2, FX, N);
    let eff = drive(&mut e, EngineInput::CapUpdate { key: KEY, update: m });
    let acks = flush_acks(&eff, C1, 2);
    let mds_size = e.inode(f).unwrap().size;
    let wal_size = journaled_size(&e, C1, 2, f);
    let ckpt = e.checkpoint().ok();
    let checkpoint = ckpt
        .as_ref()
        .and_then(|c| c.inodes.iter().find(|i| i.core.ino == f))
        .map(|i| (i.core.size, i.core.truncate_from));
    // Restart from that checkpoint (what a cold restart loads).
    let restored = ckpt.and_then(|c| {
        Engine::restore(config(), MemJournal::at_seq(c.covered_seq, false), c)
            .ok()
            .and_then(|r| r.inode(f).map(|i| (i.size, i.truncate_from)))
    });
    eprintln!(
        "UR-003 probe 3 (Engine::step): truncate_from after the completed Truncate \
         job = {truncate_from_after_job}, FLUSH_ACKs for tid 2 = {}, MDS size = \
         {mds_size}, journaled image size = {wal_size:?}, checkpoint (size, \
         truncate_from) = {checkpoint:?}, restored (size, truncate_from) = \
         {restored:?}",
        acks.len()
    );
    assert_eq!(acks.len(), 1, "the MDS acknowledges the Fx flush once");
    assert_eq!(
        (
            mds_size,
            wal_size,
            checkpoint.map(|c| c.0),
            restored.map(|r| r.0)
        ),
        (N, Some(N), Some(N), Some(N)),
        "UR-003 (Engine::step): FLUSH_ACK (tid 2, dirty Fx) was sent for size {N} \
         after the Truncate job completed, but the MDS keeps size {mds_size}, \
         journals size {wal_size:?}, checkpoints (size, truncate_from) \
         {checkpoint:?} and restores (size, truncate_from) {restored:?}"
    );
}
