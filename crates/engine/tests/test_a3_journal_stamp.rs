//! A3.1: journal records carry metadata txn id and plan digest under EnforcePlan.

mod common;

use common::{C1, config};
use engine::consts::CEPH_INO_ROOT;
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
fn enforce_plan_stamps_submitted_record() {
    let mut cfg = config();
    cfg.metadata_txn_mode = MetadataTxnMode::EnforcePlan;
    cfg.journal_pipeline_depth = 2;
    let mut engine = Engine::new(cfg, MemJournal::manual());
    commit_tail(&mut engine);
    engine.open_session(C1);
    let tid = 4242_u64;
    let step = engine
        .step(
            Some(EngineInput::Request {
                key: SessionKey {
                    client: C1,
                    incarnation: engine.session(C1).unwrap().epoch,
                },
                request: Request::new(
                    tid,
                    Op::Mkdir {
                        path: FilePath::child(CEPH_INO_ROOT, "stamped"),
                        mode: 0o755,
                        xattrs: XattrMap::new(),
                        ino: 0,
                    },
                ),
            }),
            Some(permit()),
        )
        .expect("mkdir step");
    assert!(matches!(step.state, StepState::WaitingCommit(_)));
    let (_, rec) = engine.journal().records().last().expect("journaled");
    assert_eq!(rec.metadata_txn_id, Some(tid));
    assert!(rec.metadata_plan_digest.is_some());
}
