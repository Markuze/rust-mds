//! A3.3: parked dentry-exclusive wait does not block unrelated mkdir admission.

mod common;

use common::{C1, C2, C3, config};
use engine::consts::{CEPH_INO_ROOT, CEPH_O_CREAT, CEPH_O_EXCL};
use engine::journal::MemJournal;
use engine::types::FilePath;
use engine::{
    Engine, EngineInput, MetadataTxnMode, Op, RecordPermit, Request, SessionKey, StepState,
    XattrMap,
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
fn parked_rename_does_not_block_unrelated_mkdir() {
    let mut cfg = config();
    cfg.metadata_txn_mode = MetadataTxnMode::ExecuteCreates;
    cfg.journal_pipeline_depth = 16;
    let mut engine = Engine::new(cfg, MemJournal::manual());
    commit_tail(&mut engine);
    for c in [C1, C2, C3] {
        engine.open_session(c);
    }
    let src = FilePath::child(CEPH_INO_ROOT, "src-a");
    engine
        .step(
            Some(EngineInput::Request {
                key: SessionKey {
                    client: C1,
                    incarnation: engine.session(C1).unwrap().epoch,
                },
                request: Request::new(
                    1,
                    Op::Create {
                        path: src.clone(),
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
        .expect("seed src");
    commit_tail(&mut engine);

    engine
        .step(
            Some(EngineInput::Request {
                key: SessionKey {
                    client: C2,
                    incarnation: engine.session(C2).unwrap().epoch,
                },
                request: Request::new(
                    2,
                    Op::Mkdir {
                        path: FilePath::child(CEPH_INO_ROOT, "inflight"),
                        mode: 0o755,
                        xattrs: XattrMap::new(),
                        ino: 0,
                    },
                ),
            }),
            Some(permit()),
        )
        .expect("pipelined mkdir");
    assert_eq!(engine.uncommitted_records(), 1);

    engine
        .step(
            Some(EngineInput::Request {
                key: SessionKey {
                    client: C1,
                    incarnation: engine.session(C1).unwrap().epoch,
                },
                request: Request::new(
                    3,
                    Op::Rename {
                        src,
                        dst: FilePath::child(CEPH_INO_ROOT, "dst-a"),
                    },
                ),
            }),
            Some(permit()),
        )
        .expect("rename pass");
    assert_eq!(engine.waiting_requests(), 0, "disjoint rename is admitted");
    assert_eq!(engine.uncommitted_records(), 2);

    let mkdir = engine
        .step(
            Some(EngineInput::Request {
                key: SessionKey {
                    client: C3,
                    incarnation: engine.session(C3).unwrap().epoch,
                },
                request: Request::new(
                    4,
                    Op::Mkdir {
                        path: FilePath::child(CEPH_INO_ROOT, "other-hot"),
                        mode: 0o755,
                        xattrs: XattrMap::new(),
                        ino: 0,
                    },
                ),
            }),
            Some(permit()),
        )
        .expect("unrelated mkdir admitted");
    assert!(matches!(mkdir.state, StepState::WaitingCommit(_)));
}
