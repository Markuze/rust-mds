//! Reads and renames overlap uncommitted creates when the dentry names differ.

mod common;

use common::{C1, config};
use engine::consts::CEPH_INO_ROOT;
use engine::journal::MemJournal;
use engine::types::FilePath;
use engine::{
    Effect, Engine, EngineInput, MetadataTxnMode, Op, RecordPermit, Request, SessionKey, StepState,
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

fn req(engine: &Engine<MemJournal>, client: u64, tid: u64, op: Op) -> EngineInput {
    EngineInput::Request {
        key: SessionKey {
            client,
            incarnation: engine.session(client).unwrap().epoch,
        },
        request: Request::new(tid, op),
    }
}

#[test]
fn lookup_and_rename_overlap_unrelated_create() {
    let mut cfg = config();
    cfg.metadata_txn_mode = MetadataTxnMode::ExecuteCreates;
    cfg.journal_pipeline_depth = 4;
    let mut engine = Engine::new(cfg, MemJournal::manual());
    commit_tail(&mut engine);
    engine.open_session(C1);
    let stable = engine
        .step(
            Some(req(
                &engine,
                C1,
                1,
                Op::Mkdir {
                    path: FilePath::child(CEPH_INO_ROOT, "stable"),
                    mode: 0o755,
                    xattrs: XattrMap::new(),
                    ino: 0,
                },
            )),
            Some(permit()),
        )
        .expect("stable");
    assert!(matches!(stable.state, StepState::WaitingCommit(_)));
    commit_tail(&mut engine);

    let inflight = engine
        .step(
            Some(req(
                &engine,
                C1,
                2,
                Op::Mkdir {
                    path: FilePath::child(CEPH_INO_ROOT, "inflight"),
                    mode: 0o755,
                    xattrs: XattrMap::new(),
                    ino: 0,
                },
            )),
            Some(permit()),
        )
        .expect("inflight");
    assert!(matches!(inflight.state, StepState::WaitingCommit(_)));
    assert_eq!(engine.uncommitted_records(), 1);

    let lookup = engine
        .step(
            Some(req(
                &engine,
                C1,
                3,
                Op::Lookup {
                    path: FilePath::child(CEPH_INO_ROOT, "stable"),
                    mask: 0,
                },
            )),
            Some(permit()),
        )
        .expect("lookup stable");
    assert!(
        lookup.effects.iter().any(|fx| matches!(
            fx,
            Effect::Reply(r) if r.result == 0 && r.tid == 3
        )),
        "lookup of a stable name must reply while another create is uncommitted"
    );
    assert_eq!(engine.waiting_requests(), 0);

    let rename = engine
        .step(
            Some(req(
                &engine,
                C1,
                4,
                Op::Rename {
                    src: FilePath::child(CEPH_INO_ROOT, "stable"),
                    dst: FilePath::child(CEPH_INO_ROOT, "stable-renamed"),
                },
            )),
            Some(permit()),
        )
        .expect("rename");
    assert!(matches!(rename.state, StepState::WaitingCommit(_)));
    assert_eq!(engine.uncommitted_records(), 2);
}

#[test]
fn readdir_parks_and_blocks_new_creates_in_that_directory() {
    let mut cfg = config();
    cfg.metadata_txn_mode = MetadataTxnMode::ExecuteCreates;
    cfg.journal_pipeline_depth = 4;
    let mut engine = Engine::new(cfg, MemJournal::manual());
    commit_tail(&mut engine);
    engine.open_session(C1);
    engine
        .step(
            Some(req(
                &engine,
                C1,
                1,
                Op::Mkdir {
                    path: FilePath::child(CEPH_INO_ROOT, "inflight"),
                    mode: 0o755,
                    xattrs: XattrMap::new(),
                    ino: 0,
                },
            )),
            Some(permit()),
        )
        .expect("inflight");
    let readdir = engine
        .step(
            Some(req(
                &engine,
                C1,
                2,
                Op::Readdir {
                    path: FilePath::ino(CEPH_INO_ROOT),
                    frag: 0,
                    max_entries: 64,
                    max_bytes: 4096,
                    last_name: None,
                    offset_hash: 0,
                    flags: 0,
                },
            )),
            Some(permit()),
        )
        .expect("readdir parks");
    assert!(matches!(
        readdir.state,
        StepState::WaitingCommit(_) | StepState::WaitingInput | StepState::NeedsAdmission
    ));
    assert_eq!(engine.waiting_requests(), 1);
    let blocked = engine.step(
        Some(req(
            &engine,
            C1,
            3,
            Op::Mkdir {
                path: FilePath::child(CEPH_INO_ROOT, "later"),
                mode: 0o755,
                xattrs: XattrMap::new(),
                ino: 0,
            },
        )),
        Some(permit()),
    );
    assert!(matches!(blocked, Err(engine::StepError::Busy { .. })));
}
