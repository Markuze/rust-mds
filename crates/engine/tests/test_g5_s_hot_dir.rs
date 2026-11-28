//! G5-S phase 2: distinct-name creates in one directory overlap in the journal.

mod common;

use common::{C1, C2, C3, config};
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
fn three_distinct_names_same_directory_pipeline() {
    let mut config = config();
    config.journal_pipeline_depth = 3;
    let mut engine = Engine::new(config, MemJournal::manual());
    commit_tail(&mut engine);
    for c in [C1, C2, C3] {
        engine.open_session(c);
    }
    let base = engine.journal().last_seq();
    let names = ["a", "b", "c"];
    let clients = [C1, C2, C3];
    for (i, name) in names.into_iter().enumerate() {
        let step = engine
            .step(
                Some(EngineInput::Request {
                    key: SessionKey {
                        client: clients[i],
                        incarnation: engine.session(clients[i]).unwrap().epoch,
                    },
                    request: Request::new(
                        i as u64 + 1,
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
            .unwrap_or_else(|e| panic!("mkdir {name}: {e:?}"));
        assert!(matches!(step.state, StepState::WaitingCommit(_)));
        assert_eq!(engine.waiting_requests(), 0, "mkdir {name}");
    }
    assert_eq!(engine.journal().last_seq(), base + 3);
    assert_eq!(engine.journal().committed_seq(), base);
    let root = engine.inode(CEPH_INO_ROOT).unwrap();
    assert_eq!(root.rstat.rsubdirs, 1 + names.len() as i64);
    for name in names {
        assert!(
            engine.lookup_name(CEPH_INO_ROOT, name.as_bytes()).is_some(),
            "dentry {name}"
        );
    }
    let blocked = engine.step(
        Some(EngineInput::Request {
            key: SessionKey {
                client: C1,
                incarnation: engine.session(C1).unwrap().epoch,
            },
            request: Request::new(
                10,
                Op::Mkdir {
                    path: FilePath::child(CEPH_INO_ROOT, "d"),
                    mode: 0o755,
                    xattrs: XattrMap::new(),
                    ino: 0,
                },
            ),
        }),
        Some(permit()),
    );
    assert!(matches!(blocked, Err(engine::StepError::Busy { .. })));
    commit_tail(&mut engine);
}
