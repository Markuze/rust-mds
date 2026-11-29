//! UR-019 probe: a CloseSession continuation re-arms forever when
//! `Session::lock_inos` names an inode that a purge removed.
//!
//! Every input goes through the production step API (`Engine::step`,
//! `JournalEvent::Committed`) with a manual-commit journal, like the daemon
//! pump. The tests assert the correct behaviour, so they fail at HEAD.
mod common;

use common::*;
use engine::consts::*;
use engine::*;

/// The probe bound from the canonical issue.
const BOUND: usize = 1_000;

fn permit() -> Option<RecordPermit> {
    Some(RecordPermit {
        max_record_bytes: 1 << 20,
    })
}

fn key(e: &Engine<MemJournal>, client: ClientId) -> SessionKey {
    SessionKey {
        client,
        incarnation: e.session(client).unwrap().epoch,
    }
}

#[derive(Default)]
struct Pump {
    effects: Vec<Effect>,
    notices: Vec<EngineNotice>,
    steps: usize,
    last: Option<StepState>,
}

/// Drive like the daemon pump: offer `input` once, commit every submitted
/// record, and resume with `step(None)` while the engine reports
/// NeedsAdmission. Stop after `bound` steps.
fn pump(e: &mut Engine<MemJournal>, input: Option<EngineInput>, bound: usize) -> Pump {
    let mut input = input;
    let mut p = Pump::default();
    while p.steps < bound {
        p.steps += 1;
        let s = e
            .step(input.take(), permit())
            .unwrap_or_else(|err| panic!("step refused: {err}"));
        p.effects.extend(s.effects);
        p.notices.extend(s.notices);
        let mut state = s.state;
        if let StepState::WaitingCommit(_) = state {
            let before = e.journal().last_seq();
            e.journal_mut().commit_all();
            let c = e.journal_event(JournalEvent::Committed(before));
            p.effects.extend(c.effects);
            p.notices.extend(c.notices);
            state = c.state;
        }
        p.last = Some(state);
        if state != StepState::NeedsAdmission {
            break;
        }
    }
    p
}

/// Acknowledge every REVOKE in `eff` like a well-behaved client.
fn settle(e: &mut Engine<MemJournal>, eff: &[Effect]) -> Vec<Effect> {
    let mut all = Vec::new();
    let mut todo = revokes(eff);
    while let Some(m) = todo.pop() {
        let update = CapUpdate {
            op: CEPH_CAP_OP_UPDATE,
            ino: m.ino,
            cap_id: m.cap_id,
            seq: m.seq,
            issue_seq: m.issue_seq,
            mseq: m.mseq,
            caps: m.caps,
            wanted: m.wanted,
            ..Default::default()
        };
        let k = key(e, m.client);
        let p = pump(e, Some(EngineInput::CapUpdate { key: k, update }), BOUND);
        todo.extend(revokes(&p.effects));
        all.extend(p.effects);
    }
    all
}

/// Send one request through the step API and return its reply.
fn request(e: &mut Engine<MemJournal>, client: ClientId, tid: u64, op: Op) -> Reply {
    let mut req = Request::new(tid, op)
        .with_flags(CEPH_MDS_FLAG_WANT_DENTRY)
        .with_owner(1000, 1000)
        .with_stamp(Timestamp::new(3000 + tid as u32, 0));
    // The client has every earlier reply: its floor retires them.
    req.oldest_client_tid = tid;
    let k = key(e, client);
    let p = pump(
        e,
        Some(EngineInput::Request {
            key: k,
            request: req,
        }),
        BOUND,
    );
    let mut all = p.effects;
    if reply_for(&all, client, tid).is_none() {
        let more = settle(e, &all);
        all.extend(more);
    }
    reply_for(&all, client, tid)
        .unwrap_or_else(|| panic!("no reply for client {client} tid {tid}: {all:#?}"))
        .clone()
}

/// Finish every data-purge job of `ino` that the effects started.
fn finish_purge_jobs(e: &mut Engine<MemJournal>, eff: &[Effect], ino: Ino) {
    for job in eff.iter().filter_map(|x| match x {
        Effect::Lifecycle(j) if j.ino == ino => Some(j.clone()),
        _ => None,
    }) {
        let p = pump(
            e,
            Some(EngineInput::LifecycleCompleted {
                id: job.id,
                result: LifecycleResult::Done,
            }),
            BOUND,
        );
        assert_ne!(p.last, Some(StepState::Failed), "purge job completion");
    }
}

/// C2 holds an flock on /f, with no cap on f unless `holder_cap`. With
/// `purge`, C1 then releases its creator cap and unlinks /f, so the engine
/// purges f (or keeps it as a stray while C2 holds a cap).
fn setup(purge: bool, holder_cap: bool) -> (Fs, Ino) {
    let mut fs = Fs::manual();
    let e = &mut fs.e;
    let mut c2_tid = 1;
    // C1 creates /f. MKNOD gives the creator a cap (ops_ns.rs:553).
    let r = request(
        e,
        C1,
        1,
        Op::Mknod {
            path: FilePath::child(ROOT, "f"),
            mode: S_IFREG | 0o644,
            rdev: 0,
            xattrs: XattrMap::new(),
            ino: 0,
        },
    );
    assert_eq!(r.result, 0, "mknod /f");
    let f = r.target.as_ref().expect("mknod reply target").ino;
    if holder_cap {
        // Like an unmodified client: C2 holds a cap on f while it locks.
        let r = request(
            e,
            C2,
            c2_tid,
            Op::Getattr {
                path: FilePath::ino(f),
                mask: 0,
            },
        );
        assert_eq!(r.result, 0);
        assert!(e.cap(f, C2).is_some(), "C2 holds a cap on f");
        c2_tid += 1;
    }
    // C2 locks f by inode number. Without `holder_cap` it never opened f and
    // holds no cap on it.
    let r = request(
        e,
        C2,
        c2_tid,
        Op::SetFileLock {
            path: FilePath::ino(f),
            lock: FileLockArgs {
                rule: CEPH_LOCK_FLOCK,
                ltype: CEPH_LOCK_EXCL,
                owner: 1 | (1 << 63),
                pid: 101,
                start: 0,
                length: 0,
                wait: false,
            },
        },
    );
    assert_eq!(r.result, 0, "SETFILELOCK is granted");
    assert!(r.target.is_none(), "the lock reply carries no cap target");
    assert_eq!(e.cap(f, C2).is_some(), holder_cap, "C2 cap on f");
    assert_eq!(
        e.session(C2)
            .unwrap()
            .lock_inos
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        vec![f]
    );
    assert_eq!(e.file_locks(f, true).len(), 1);
    if purge {
        // C1 releases its creator cap on f.
        let cap = e.cap(f, C1).expect("creator cap").clone();
        let k1 = key(e, C1);
        let p = pump(
            e,
            Some(EngineInput::CapRelease {
                key: k1,
                items: vec![CapReleaseItem {
                    ino: f,
                    cap_id: cap.cap_id,
                    mseq: cap.mseq,
                    issue_seq: cap.last_issue,
                }],
            }),
            BOUND,
        );
        assert_ne!(p.last, Some(StepState::Failed));
        assert_eq!(
            e.caps_of(f).iter().map(|(c, _)| *c).collect::<Vec<_>>(),
            if holder_cap { vec![C2] } else { vec![] },
            "cap holders of f after C1's release"
        );
        // C1 unlinks /f. Its floor (oldest tid 2) retires the MKNOD retry
        // reference at commit, and the purge queue then purges f.
        let k1 = key(e, C1);
        let mut unlink = Request::new(
            2,
            Op::Unlink {
                path: FilePath::child(ROOT, "f"),
            },
        )
        .with_flags(CEPH_MDS_FLAG_WANT_DENTRY)
        .with_owner(1000, 1000)
        .with_stamp(Timestamp::new(3002, 0));
        unlink.oldest_client_tid = 2;
        let p = pump(
            e,
            Some(EngineInput::Request {
                key: k1,
                request: unlink,
            }),
            BOUND,
        );
        let mut eff = p.effects;
        if reply_for(&eff, C1, 2).is_none() {
            let more = settle(e, &eff);
            eff.extend(more);
        }
        assert_eq!(
            reply_for(&eff, C1, 2).map(|r| r.result),
            Some(0),
            "unlink /f"
        );
        // Run the remaining owned work (purge queue) to quiescence.
        let p = pump(e, None, BOUND);
        eff.extend(p.effects);
        finish_purge_jobs(e, &eff, f);
        if holder_cap {
            let core = e.inode(f).expect("C2's cap keeps f as a stray");
            assert_eq!(core.nlink, 0, "f is unlinked");
        } else {
            assert!(e.inode(f).is_none(), "precondition: the engine purged f");
        }
    }
    assert!(e.is_quiescent(), "no owned work before the close");
    let kinds: Vec<_> = e
        .journal()
        .records()
        .iter()
        .map(|(seq, r)| {
            format!(
                "{seq}:{:?}{}",
                r.kind,
                if r.purged.is_empty() { "" } else { "+purged" }
            )
        })
        .collect();
    eprintln!("UR-019 setup purge={purge} holder_cap={holder_cap}: records {kinds:?}");
    (fs, f)
}

/// Close the lock holder's session through the step API and require the
/// terminal receipt within BOUND steps. Afterwards C3 must be admitted.
fn close_holder_and_require_progress(purge: bool, kill: bool, holder_cap: bool) {
    let (mut fs, f) = setup(purge, holder_cap);
    let e = &mut fs.e;
    let holder = key(e, C2);
    let seq_before = e.journal().last_seq();
    let p = pump(
        e,
        Some(EngineInput::CloseSession { key: holder, kill }),
        BOUND,
    );
    let records = e.journal().last_seq() - seq_before;
    let receipt = e.session_cleanup_seq(holder);
    let noticed = p
        .notices
        .iter()
        .any(|n| matches!(n, EngineNotice::SessionCleanupCommitted { key, .. } if *key == holder));
    let stale = e
        .session(C2)
        .map(|s| s.lock_inos.iter().copied().collect::<Vec<_>>());
    let inode_present = e.inode(f).is_some();
    let quiescent = e.is_quiescent();
    // Another tenant's request after the close was offered.
    let k3 = key(e, C3);
    let probe = Request::new(
        1,
        Op::Getattr {
            path: FilePath::ino(ROOT),
            mask: CEPH_STAT_CAP_INODE,
        },
    )
    .with_owner(1000, 1000)
    .with_stamp(Timestamp::new(4000, 0));
    let other = match e.step(
        Some(EngineInput::Request {
            key: k3,
            request: probe,
        }),
        permit(),
    ) {
        Ok(s) => format!("admitted ({:?})", s.state),
        Err(StepError::Busy { .. }) => "Busy".to_string(),
        Err(err) => format!("refused: {err}"),
    };
    eprintln!(
        "UR-019 purge={purge} kill={kill} holder_cap={holder_cap}: steps={} last={:?} records={records} \
         effects={} receipt={receipt:?} notice={noticed} C2.lock_inos={stale:?} \
         inode_f_present={inode_present} quiescent={quiescent} C3_request={other}",
        p.steps,
        p.last,
        p.effects.len()
    );
    assert!(
        receipt.is_some() && noticed && p.last != Some(StepState::NeedsAdmission),
        "CloseSession for C2 (kill={kill}) did not finish within {BOUND} steps: \
         last state {:?}, {records} journal records, receipt {receipt:?}, \
         C2.lock_inos {stale:?}, inode f present {inode_present}, \
         quiescent {quiescent}; C3 request afterwards: {other}",
        p.last
    );
    assert!(
        other.starts_with("admitted"),
        "C3 request after the close: {other}"
    );
}

/// Control: the locked inode still exists. The close ends in a few steps.
#[test]
fn ur019_control_close_with_live_locked_inode_finishes() {
    close_holder_and_require_progress(false, false, false);
}

/// Control: C2 holds a cap on f while it locks, as unmodified clients do.
/// The cap keeps f as a stray, and close drops the lock with the cap.
#[test]
fn ur019_control_cap_holder_close_after_unlink_finishes() {
    close_holder_and_require_progress(true, false, true);
}

/// Defect: REQUEST_CLOSE of the lock holder after f was purged.
#[test]
fn ur019_request_close_after_purge_finishes() {
    close_holder_and_require_progress(true, false, false);
}

/// Defect: eviction (kill) of the lock holder after f was purged.
#[test]
fn ur019_evict_after_purge_finishes() {
    close_holder_and_require_progress(true, true, false);
}
