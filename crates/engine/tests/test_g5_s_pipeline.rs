//! G5-S phase 1–2: `journal_pipeline_depth` bounds uncommitted engine records.

mod common;

use common::{C1, C2, config};
use engine::consts::*;
use engine::journal::MemJournal;
use engine::types::*;
use engine::{Engine, EngineInput, Journal, Op, RecordPermit, Request, SessionKey, StepState};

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
fn depth_two_allows_two_uncommitted_creates() {
    let mut config = config();
    config.journal_pipeline_depth = 2;
    let mut engine = Engine::new(config, MemJournal::manual());
    commit_tail(&mut engine);
    engine.open_session(C1);
    engine.open_session(C2);
    let base = engine.journal().last_seq();
    for (client, tid, name) in [(C1, 1_u64, "x"), (C2, 2, "y")] {
        let step = engine
            .step(
                Some(EngineInput::Request {
                    key: SessionKey {
                        client,
                        incarnation: engine.session(client).unwrap().epoch,
                    },
                    request: Request::new(
                        tid,
                        Op::Mkdir {
                            path: FilePath::child(CEPH_INO_ROOT, name),
                            mode: 0o755,
                            xattrs: XattrMap::new(),
                            ino: 0,
                        },
                    ),
                }),
                Some(permit()),
            )
            .unwrap();
        assert!(matches!(step.state, StepState::WaitingCommit(_)));
    }
    assert_eq!(engine.journal().last_seq(), base + 2);
    assert_eq!(engine.journal().committed_seq(), base);
    let blocked = engine.step(
        Some(EngineInput::Request {
            key: SessionKey {
                client: C1,
                incarnation: engine.session(C1).unwrap().epoch,
            },
            request: Request::new(
                3,
                Op::Mkdir {
                    path: FilePath::child(CEPH_INO_ROOT, "z"),
                    mode: 0o755,
                    xattrs: XattrMap::new(),
                    ino: 0,
                },
            ),
        }),
        Some(permit()),
    );
    assert!(matches!(blocked, Err(engine::StepError::Busy { .. })));
}
