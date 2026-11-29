//! UR-004 probe (claude-ultra-review), store byte path. The engine state from
//! a near-u64::MAX reconnect cap_id passes the store checkpoint encoder
//! (record.rs:64, used by stable.rs:466 `write_checkpoint`) and the decoder
//! (record.rs:1073, used by stable.rs:423 `load`). The daemon then calls
//! `Engine::restore` (crates/mds/src/server/runtime.rs:306-307). The test
//! asserts the correct behaviour: the decoded durable checkpoint must load.
#[path = "../../engine/tests/common/mod.rs"]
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

fn drain(e: &mut Engine<MemJournal>, mut step: EngineStep) -> Vec<Effect> {
    let mut out = Vec::new();
    for _ in 0..256 {
        out.extend(step.effects);
        step = match step.state {
            StepState::NeedsAdmission => e.step(None, permit()).unwrap(),
            StepState::WaitingCommit(_) => {
                let seq = e.journal().last_seq();
                e.journal_mut().commit_all();
                e.journal_event(JournalEvent::Committed(seq))
            }
            StepState::Idle | StepState::WaitingInput => return out,
            StepState::Failed => panic!("engine failed"),
        };
    }
    panic!("unbounded drain");
}

fn call(e: &mut Engine<MemJournal>, tid: u64, op: Op) {
    let request = Request::new(tid, op).with_flags(CEPH_MDS_FLAG_WANT_DENTRY);
    let step = e
        .step(Some(EngineInput::Request { key: KEY, request }), permit())
        .unwrap();
    let eff = drain(e, step);
    assert_eq!(reply_for(&eff, C1, tid).expect("reply").result, 0);
}

fn mknod(name: &str) -> Op {
    Op::Mknod {
        path: FilePath::child(ROOT, name),
        mode: S_IFREG | 0o644,
        rdev: 0,
        xattrs: XattrMap::new(),
        ino: 0,
    }
}

#[test]
fn ur004_store_round_trip_of_near_max_reconnect_checkpoint_loads() {
    let mut e = Engine::new(config(), MemJournal::manual());
    e.journal_mut().commit_all();
    e.journal_event(JournalEvent::Committed(1));
    e.install_session_key(KEY).unwrap();
    call(&mut e, 1, mknod("f"));
    let cp = e.checkpoint().unwrap();
    let mut e = Engine::restore(config(), MemJournal::at_seq(cp.covered_seq, false), cp).unwrap();
    let cap = ReconnectCap {
        ino: ROOT,
        cap_id: u64::MAX - 1,
        wanted: 0,
        issued: P,
        realm: ROOT,
        snap_follows: 0,
        fcntl_locks: Vec::new(),
        flock_locks: Vec::new(),
    };
    if e.reconnect_chunk(KEY, &[cap], &[], false).is_err() {
        e.reconnect_chunk(KEY, &[], &[], false).unwrap();
    }
    let step = e.finish_reconnect(&[KEY]).unwrap();
    drain(&mut e, step);
    let step = e
        .step(Some(EngineInput::RecoveryControlsDrained), permit())
        .unwrap();
    drain(&mut e, step);
    call(
        &mut e,
        10,
        Op::Lookup {
            path: FilePath::child(ROOT, "f"),
            mask: 0,
        },
    );
    call(&mut e, 11, mknod("h"));
    let cp = e.checkpoint().unwrap();
    let bytes = store::record::encode_checkpoint_bounded(&cp, 1 << 20)
        .expect("store encoder accepts the engine checkpoint");
    let loaded = store::record::decode_checkpoint(&bytes).expect("store decoder accepts it");
    assert_eq!(loaded, cp, "store bytes preserve the engine state");
    eprintln!(
        "store checkpoint: {} bytes, covered_seq = {}, last_cap_id = {:#x}",
        bytes.len(),
        loaded.covered_seq,
        loaded.last_cap_id
    );
    if let Err(err) = Engine::restore(config(), MemJournal::at_seq(loaded.covered_seq, false), loaded)
    {
        panic!("UR-004: the decoded durable checkpoint does not load: {err:?}");
    }
}
