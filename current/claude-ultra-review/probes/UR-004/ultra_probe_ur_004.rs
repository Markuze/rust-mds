//! UR-004 probe (claude-ultra-review). A client reconnect cap_id near
//! u64::MAX raises `last_cap_id` (client_caps.rs:623). One new non-creator cap
//! then drives the counter to u64::MAX (caps_eval.rs:216). `checkpoint()`
//! emits that state, and `Engine::restore` rejects it as "exhausted counter"
//! (durable.rs:541-547). A second new cap overflows `+= 1` in a debug build.
//!
//! The red tests assert the correct behaviour: every checkpoint that the
//! engine emits in normal operation must load, and no client value may make
//! the engine panic. The control test uses a small reconnect cap_id.
mod common;
use common::*;
use engine::consts::*;
use engine::*;

const KEY: SessionKey = SessionKey {
    client: C1,
    incarnation: 1,
};
const NEAR_MAX: u64 = u64::MAX - 1;

fn permit() -> Option<RecordPermit> {
    Some(RecordPermit {
        max_record_bytes: 1 << 20,
    })
}

fn commit(e: &mut Engine<MemJournal>) -> EngineStep {
    let seq = e.journal().last_seq();
    e.journal_mut().commit_all();
    e.journal_event(JournalEvent::Committed(seq))
}

fn drain(e: &mut Engine<MemJournal>, mut step: EngineStep) -> Vec<Effect> {
    let mut out = Vec::new();
    for _ in 0..256 {
        out.extend(step.effects);
        step = match step.state {
            StepState::NeedsAdmission => e.step(None, permit()).unwrap(),
            StepState::WaitingCommit(_) => commit(e),
            StepState::Idle | StepState::WaitingInput => return out,
            StepState::Failed => panic!("engine failed"),
        };
    }
    panic!("unbounded drain");
}

fn call(e: &mut Engine<MemJournal>, tid: u64, op: Op) -> Reply {
    let request = Request::new(tid, op).with_flags(CEPH_MDS_FLAG_WANT_DENTRY);
    let step = e
        .step(Some(EngineInput::Request { key: KEY, request }), permit())
        .unwrap();
    let eff = drain(e, step);
    let r = reply_for(&eff, C1, tid)
        .unwrap_or_else(|| panic!("no reply for tid {tid}"))
        .clone();
    assert_eq!(r.result, 0, "tid {tid} failed");
    r
}

/// A regular file without an open writer, so restore leaves no writer range.
fn mknod(name: &str) -> Op {
    Op::Mknod {
        path: FilePath::child(ROOT, name),
        mode: S_IFREG | 0o644,
        rdev: 0,
        xattrs: XattrMap::new(),
        ino: 0,
    }
}

fn lookup(name: &str) -> Op {
    Op::Lookup {
        path: FilePath::child(ROOT, name),
        mask: 0,
    }
}

fn cap_id_of(r: &Reply) -> u64 {
    r.target.as_ref().expect("traced reply").cap.cap_id
}

/// Build files "f" and "g", checkpoint, restart, reconnect the surviving
/// session with one cap on the root directory (inode 1) and `cap_id`, finish
/// the reconnect gather and release recovery grants.
fn restarted_with_root_cap(cap_id: u64) -> Engine<MemJournal> {
    let mut e = Engine::new(config(), MemJournal::manual());
    e.journal_mut().commit_all();
    e.journal_event(JournalEvent::Committed(1));
    e.install_session_key(KEY).unwrap();
    call(&mut e, 1, mknod("f"));
    call(&mut e, 2, mknod("g"));
    let cp = e.checkpoint().unwrap();
    eprintln!("pre-restart checkpoint last_cap_id = {:#x}", cp.last_cap_id);
    let mut e = Engine::restore(config(), MemJournal::at_seq(cp.covered_seq, false), cp).unwrap();
    let cap = ReconnectCap {
        ino: ROOT,
        cap_id,
        wanted: 0,
        issued: P,
        realm: ROOT,
        snap_follows: 0,
        fcntl_locks: Vec::new(),
        flock_locks: Vec::new(),
    };
    match e.reconnect_chunk(KEY, &[cap], &[], false) {
        Ok(_) => eprintln!("reconnect_chunk accepted root cap_id {cap_id:#x}"),
        Err(err) => {
            // A fixed engine may refuse an id that it never issued. The
            // session then reconnects without that cap; the checks still hold.
            eprintln!("reconnect_chunk refused root cap_id {cap_id:#x}: {err:?}");
            e.reconnect_chunk(KEY, &[], &[], false).unwrap();
        }
    }
    let step = e.finish_reconnect(&[KEY]).unwrap();
    drain(&mut e, step);
    let step = e
        .step(Some(EngineInput::RecoveryControlsDrained), permit())
        .unwrap();
    drain(&mut e, step);
    e
}

/// Issue one new non-creator cap ("f"), then commit one ordinary mutation
/// ("h"). The daemon timer wants a checkpoint only after a durable record
/// (crates/mds/src/server/runtime.rs:2149-2150). Return the next checkpoint.
fn checkpoint_after_one_new_cap(cap_id: u64) -> EngineCheckpoint {
    let mut e = restarted_with_root_cap(cap_id);
    let f = call(&mut e, 10, lookup("f"));
    eprintln!("LOOKUP f issued cap_id {:#x}", cap_id_of(&f));
    let before = e.durable_seq();
    call(&mut e, 11, mknod("h"));
    assert!(e.durable_seq() > before, "the mutation is durable");
    let cp = e.checkpoint().expect("quiescent engine must checkpoint");
    eprintln!(
        "post-reconnect checkpoint covered_seq = {}, last_cap_id = {:#x}",
        cp.covered_seq, cp.last_cap_id
    );
    cp
}

fn assert_loads(cp: EngineCheckpoint) {
    let last_cap_id = cp.last_cap_id;
    match Engine::restore(config(), MemJournal::at_seq(cp.covered_seq, false), cp) {
        Ok(_) => eprintln!("restore accepted the checkpoint"),
        Err(err) => panic!(
            "UR-004: checkpoint() emitted a state that Engine::restore rejects: \
             {err:?} (last_cap_id = {last_cap_id:#x})"
        ),
    }
}

#[test]
fn ur004_near_max_reconnect_cap_id_keeps_next_checkpoint_loadable() {
    assert_loads(checkpoint_after_one_new_cap(NEAR_MAX));
}

#[test]
fn ur004_second_new_cap_after_near_max_reconnect_does_not_panic() {
    let mut e = restarted_with_root_cap(NEAR_MAX);
    let f = call(&mut e, 10, lookup("f"));
    eprintln!("LOOKUP f issued cap_id {:#x}", cap_id_of(&f));
    let second = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cap_id_of(&call(&mut e, 11, lookup("g")))
    }));
    match second {
        Ok(id) => eprintln!("LOOKUP g issued cap_id {id:#x}"),
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            panic!("UR-004: the second new cap panicked the engine: {msg}");
        }
    }
}

#[test]
fn ur004_control_small_reconnect_cap_id_round_trips() {
    let cp = checkpoint_after_one_new_cap(100);
    assert_eq!(cp.last_cap_id, 101);
    assert_loads(cp);
}
