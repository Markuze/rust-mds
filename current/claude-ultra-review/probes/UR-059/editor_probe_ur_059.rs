//! UR-059 reproduction (scratch only, not a repository test): after one
//! unlock, how many grantable flock waiters does the production step path
//! wake without a Tick or a commit?
mod common;

use common::*;
use engine::consts::*;
use engine::*;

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

/// Offer one input, commit every record, resume while NeedsAdmission.
fn drive(e: &mut Engine<MemJournal>, input: EngineInput) -> (Vec<Effect>, StepState) {
    let mut input = Some(input);
    let mut out = Vec::new();
    for _ in 0..1_000 {
        let s = e.step(input.take(), permit()).expect("step");
        out.extend(s.effects);
        let mut state = s.state;
        if let StepState::WaitingCommit(_) = state {
            let before = e.journal().last_seq();
            e.journal_mut().commit_all();
            let c = e.journal_event(JournalEvent::Committed(before));
            out.extend(c.effects);
            state = c.state;
        }
        if state != StepState::NeedsAdmission {
            return (out, state);
        }
    }
    panic!("no progress");
}

fn flock(e: &Engine<MemJournal>, client: ClientId, tid: u64, f: Ino, ltype: u8, wait: bool) -> EngineInput {
    let mut req = Request::new(
        tid,
        Op::SetFileLock {
            path: FilePath::ino(f),
            lock: FileLockArgs {
                rule: CEPH_LOCK_FLOCK,
                ltype,
                owner: 1 << 63 | client,
                pid: client,
                start: 0,
                length: 0,
                wait,
            },
        },
    );
    req.oldest_client_tid = tid;
    EngineInput::Request {
        key: key(e, client),
        request: req,
    }
}

#[test]
fn ur059_one_unlock_wakes_every_grantable_waiter() {
    let mut fs = Fs::new();
    fs.check = false;
    let f = fs.mkfile(C1, ROOT, "f").unwrap();
    fs.retire_completed(C1);
    fs.e.journal_mut().set_auto_commit(false);
    let i = flock(&fs.e, C1, 1000, f, CEPH_LOCK_EXCL, false);
    let (eff, _) = drive(&mut fs.e, i);
    assert_eq!(reply_for(&eff, C1, 1000).unwrap().result, 0);
    let i = flock(&fs.e, C2, 2000, f, CEPH_LOCK_SHARED, true);
    let (eff, _) = drive(&mut fs.e, i);
    assert!(reply_for(&eff, C2, 2000).is_none());
    let i = flock(&fs.e, C3, 3000, f, CEPH_LOCK_SHARED, true);
    let (eff, _) = drive(&mut fs.e, i);
    assert!(reply_for(&eff, C3, 3000).is_none());
    // C1 unlocks. No Tick and no commit follow.
    let i = flock(&fs.e, C1, 1001, f, CEPH_LOCK_UNLOCK, false);
    let (eff, state) = drive(&mut fs.e, i);
    let c2 = reply_for(&eff, C2, 2000).map(|r| r.result);
    let c3 = reply_for(&eff, C3, 3000).map(|r| r.result);
    eprintln!("UR-059 after one unlock: C2 reply {c2:?}, C3 reply {c3:?}, final state {state:?}");
    // One Tick, as the daemon queues once per second.
    let (eff, state) = drive(&mut fs.e, EngineInput::Tick);
    let c3_tick = reply_for(&eff, C3, 3000).map(|r| r.result);
    eprintln!("UR-059 after one Tick: C3 reply {c3_tick:?}, final state {state:?}");
    assert_eq!(
        (c2, c3),
        (Some(0), Some(0)),
        "C++ wakes every WAIT_FLOCK waiter on unlock (Server.cc:5491)"
    );
}
