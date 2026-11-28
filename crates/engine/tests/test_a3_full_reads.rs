//! A3.5: Full mode still admits read-only client ops through `Engine::step`.

mod common;

use common::{C1, config};
use engine::consts::CEPH_INO_ROOT;
use engine::journal::MemJournal;
use engine::types::FilePath;
use engine::{
    Engine, EngineInput, MetadataTxnMode, Op, RecordPermit, Request, SessionKey, StepState,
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
fn full_mode_lookup_via_step() {
    let mut cfg = config();
    cfg.metadata_txn_mode = MetadataTxnMode::Full;
    let mut engine = Engine::new(cfg, MemJournal::manual());
    commit_tail(&mut engine);
    engine.open_session(C1);
    let step = engine
        .step(
            Some(EngineInput::Request {
                key: SessionKey {
                    client: C1,
                    incarnation: engine.session(C1).unwrap().epoch,
                },
                request: Request::new(
                    1,
                    Op::Lookup {
                        path: FilePath::child(CEPH_INO_ROOT, "."),
                        mask: 0,
                    },
                ),
            }),
            Some(permit()),
        )
        .expect("lookup step");
    assert!(matches!(
        step.state,
        StepState::Idle | StepState::NeedsAdmission
    ));
    assert!(
        step.effects.iter().any(|fx| matches!(
            fx,
            engine::Effect::Reply(r) if r.result == 0
        )),
        "lookup reply missing"
    );
}
