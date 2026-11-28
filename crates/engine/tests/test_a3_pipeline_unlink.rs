//! A3.2: distinct-name create and unlink in one directory may pipeline.

mod common;

use common::{C1, C2, config};
use engine::consts::{CEPH_INO_ROOT, CEPH_O_CREAT, CEPH_O_EXCL};
use engine::journal::MemJournal;
use engine::types::FilePath;
use engine::{
    Engine, EngineInput, Journal, MetadataTxnMode, Op, RecordPermit, Request, SessionKey,
    StepState, XattrMap,
};

fn permit() -> RecordPermit {
    RecordPermit {
        max_record_bytes: 1 << 20,
    }
}

fn commit_tail(engine: &mut Engine<MemJournal>) {
    let tail = engine.journal().last_seq();
    engine.journal_mut().commit_upto(tail);
    engine.journal_committed();
}

#[test]
fn create_and_unlink_same_parent_pipeline() {
    let mut cfg = config();
    cfg.metadata_txn_mode = MetadataTxnMode::ExecuteCreates;
    cfg.journal_pipeline_depth = 3;
    let mut engine = Engine::new(cfg, MemJournal::manual());
    commit_tail(&mut engine);
    for c in [C1, C2] {
        engine.open_session(c);
    }
    let victim = FilePath::child(CEPH_INO_ROOT, "victim");
    let prep = engine
        .step(
            Some(EngineInput::Request {
                key: SessionKey {
                    client: C1,
                    incarnation: engine.session(C1).unwrap().epoch,
                },
                request: Request::new(
                    1,
                    Op::Create {
                        path: victim.clone(),
                        flags: CEPH_O_CREAT | CEPH_O_EXCL,
                        mode: 0o644,
                        layout: Default::default(),
                        xattrs: XattrMap::new(),
                        ino: 0,
                    },
                ),
            }),
            Some(permit()),
        )
        .expect("seed victim");
    assert!(matches!(prep.state, StepState::WaitingCommit(_)));
    commit_tail(&mut engine);

    let base = engine.journal().last_seq();
    let create = engine
        .step(
            Some(EngineInput::Request {
                key: SessionKey {
                    client: C1,
                    incarnation: engine.session(C1).unwrap().epoch,
                },
                request: Request::new(
                    2,
                    Op::Create {
                        path: FilePath::child(CEPH_INO_ROOT, "fresh"),
                        flags: CEPH_O_CREAT | CEPH_O_EXCL,
                        mode: 0o644,
                        layout: Default::default(),
                        xattrs: XattrMap::new(),
                        ino: 0,
                    },
                ),
            }),
            Some(permit()),
        )
        .expect("create fresh");
    assert!(matches!(create.state, StepState::WaitingCommit(_)));
    assert_eq!(engine.waiting_requests(), 0);
    let after_create = engine.journal().last_seq();
    assert_eq!(after_create, base + 1);

    let unlink = engine
        .step(
            Some(EngineInput::Request {
                key: SessionKey {
                    client: C2,
                    incarnation: engine.session(C2).unwrap().epoch,
                },
                request: Request::new(3, Op::Unlink { path: victim }),
            }),
            Some(permit()),
        )
        .expect("unlink victim");
    assert!(matches!(unlink.state, StepState::WaitingCommit(_)));
    assert_eq!(engine.journal().last_seq(), base + 2);
    assert_eq!(engine.journal().committed_seq(), base);
    assert_eq!(engine.uncommitted_records(), 2);
}
