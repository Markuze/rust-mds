//! UR-001 probe: a RecoverSize completion must keep the acknowledged size
//! and mtime of a file.
//!
//! C++ applies the probe result through
//! `Locker::check_inode_max_size(in, true, 0, size, mtime)` (src/mds/Locker.cc,
//! called from `RecoveryQueue::_recovered`): a probe size of 0 changes
//! nothing; otherwise size = max(recorded, probed) and
//! mtime = max(recorded, probed).
//!
//! The daemon reports `Recovered { size: 0, mtime: 0 }` when no data object
//! exists, and the end of the last existing object for a sparse tail
//! (crates/mds/src/rados.rs:284-299).
mod common;
use common::*;
use engine::consts::*;
use engine::journal::RecordKind;
use engine::*;

const SIZE: u64 = 8 << 20;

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

/// C1 creates f O_RDWR and grows it to 8 MiB with a SETATTR that commits
/// and gets a reply. Then C1, the only writer, is evicted (kill = true).
/// Returns the harness, f, the acknowledged mtime and the RecoverSize job.
fn evicted_writer_of_8mib_file() -> (Fs, Ino, Timestamp, LifecycleIntent) {
    let mut fs = Fs::new();
    let f = fs.create(C1, ROOT, "f", CEPH_O_RDWR).unwrap();
    let st = fs
        .setattr(
            C1,
            f,
            SetattrArgs {
                mask: CEPH_SETATTR_SIZE,
                size: SIZE,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(st.size, SIZE, "the client got the 8 MiB size in its reply");
    assert_eq!(
        fs.e.journal().uncommitted(),
        0,
        "the SETATTR record committed"
    );
    let acked = fs.e.inode(f).unwrap().clone();
    assert_eq!(acked.size, SIZE);
    assert!(!acked.mtime.is_zero());
    assert!(
        acked.client_ranges[&C1] >= SIZE,
        "C1 holds a writable range"
    );
    fs.e.journal_mut().set_auto_commit(false);
    let key1 = SessionKey {
        client: C1,
        incarnation: fs.e.session(C1).unwrap().epoch,
    };
    let mut input = Some(EngineInput::CloseSession {
        key: key1,
        kill: true,
    });
    for _ in 0..30 {
        fs.e.step(input.take(), permit()).unwrap();
        if fs.e.uncommitted_records() > 0 {
            commit(&mut fs.e);
        }
        if fs.e.session_cleanup_seq(key1).is_some() {
            break;
        }
    }
    assert!(
        fs.e.session_cleanup_seq(key1).is_some(),
        "eviction finished"
    );
    drain(&mut fs.e);
    let job =
        fs.e.pending_jobs()
            .into_iter()
            .find(|j| j.ino == f && matches!(j.kind, LifecycleKind::RecoverSize { .. }))
            .expect("the eviction of the writer queues RecoverSize");
    assert_eq!(fs.e.inode(f).unwrap().size, SIZE);
    (fs, f, acked.mtime, job)
}

/// Deliver the probe result through `Engine::step`, commit the completion
/// and return the journaled LifecycleComplete record.
fn complete(
    fs: &mut Fs,
    job: &LifecycleIntent,
    size: u64,
    mtime: Timestamp,
) -> (JournalSeq, JournalRecord) {
    fs.e.step(
        Some(EngineInput::LifecycleCompleted {
            id: job.id,
            result: LifecycleResult::Recovered { size, mtime },
        }),
        permit(),
    )
    .unwrap();
    commit(&mut fs.e);
    drain(&mut fs.e);
    // The completion applied and the job retired. A correct fix also retires
    // the job for a zero probe.
    assert!(fs.e.lifecycle_intent(job.id).is_none(), "job retired");
    assert!(fs.e.pending_jobs().is_empty());
    fs.e.journal()
        .records()
        .iter()
        .rev()
        .find(|(_, r)| {
            r.kind == RecordKind::LifecycleComplete && r.completed_jobs.contains(&job.id)
        })
        .cloned()
        .expect("journaled completion record")
}

/// Image of `f` in the record; no image means the record did not change f.
fn image(rec: &JournalRecord, f: Ino, kept: (u64, Timestamp)) -> (u64, Timestamp) {
    rec.inodes
        .iter()
        .find(|i| i.ino == f)
        .map_or(kept, |i| (i.size, i.mtime))
}

#[test]
fn ur_001_zero_probe_keeps_acknowledged_size_and_mtime() {
    let (mut fs, f, t, job) = evicted_writer_of_8mib_file();
    // Durable image before the completion: size 8 MiB, job pending.
    let before = fs.e.checkpoint().unwrap();
    // No data object exists: the daemon reports size 0 and mtime 0.
    let (seq, rec) = complete(&mut fs, &job, 0, Timestamp::ZERO);
    let i = fs.e.inode(f).unwrap();
    let live = (i.size, i.mtime);
    let journaled = image(&rec, f, (SIZE, t));
    // Restart: restore the earlier checkpoint and replay the WAL record.
    let mut r = Engine::restore(
        config(),
        MemJournal::at_seq(before.covered_seq, false),
        before,
    )
    .unwrap();
    r.replay_record(seq, &rec).unwrap();
    let i = r.inode(f).unwrap();
    let replayed = (i.size, i.mtime);
    eprintln!(
        "UR-001 zero probe: acknowledged (size, mtime) = ({SIZE}, {t:?}); \
         live = {live:?}; journaled = {journaled:?}; restore+replay = {replayed:?}"
    );
    assert_eq!(
        [live, journaled, replayed],
        [(SIZE, t); 3],
        "UR-001: Recovered{{size: 0, mtime: 0}} must leave the acknowledged \
         size and mtime unchanged [live, journaled record, restore+replay]"
    );
}

#[test]
fn ur_001_sparse_tail_probe_keeps_acknowledged_size_and_mtime() {
    let (mut fs, f, t, job) = evicted_writer_of_8mib_file();
    // Only object 0 exists (4 KiB written); its mtime is older than t.
    let older = Timestamp::new(t.sec - 100, 0);
    complete(&mut fs, &job, 4096, older);
    let i = fs.e.inode(f).unwrap();
    let live = (i.size, i.mtime);
    eprintln!(
        "UR-001 sparse tail: acknowledged (size, mtime) = ({SIZE}, {t:?}); \
         probe = (4096, {older:?}); live = {live:?}"
    );
    assert_eq!(
        live,
        (SIZE, t),
        "UR-001: Recovered{{size: 4096, older mtime}} must keep \
         max(recorded, probed) for size and mtime"
    );
}
