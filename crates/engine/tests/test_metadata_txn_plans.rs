//! Track A: every client op produces a valid `MetadataTxn` plan (when applicable).

use engine::concurrent::TxnId;
use engine::metadata_txn::{ClientOpPlanner, PlanContext, PlanError, validate_txn};
use engine::types::FilePath;
use engine::{Op, Request};

fn ctx(id: TxnId) -> PlanContext {
    PlanContext::new(id, |_| 1)
}

fn plan(op: Op, id: TxnId) -> Result<engine::concurrent::MetadataTxn, PlanError> {
    ClientOpPlanner::plan(&ctx(id), &op)
}

#[test]
fn all_namespace_mutators_plan_and_validate() {
    let parent = FilePath::child(1, "dir");
    let cases = vec![
        Op::Create {
            path: FilePath::child(parent.ino, "c"),
            flags: 0,
            mode: 0o644,
            layout: Default::default(),
            xattrs: Default::default(),
            ino: 100,
        },
        Op::Mkdir {
            path: FilePath::child(parent.ino, "d"),
            mode: 0o755,
            xattrs: Default::default(),
            ino: 101,
        },
        Op::Mknod {
            path: FilePath::child(parent.ino, "n"),
            mode: 0o644,
            rdev: 0,
            xattrs: Default::default(),
            ino: 102,
        },
        Op::Symlink {
            path: FilePath::child(parent.ino, "s"),
            target: b"tgt".to_vec(),
            xattrs: Default::default(),
            ino: 103,
        },
        Op::Unlink {
            path: FilePath::child(parent.ino, "u"),
        },
        Op::Rmdir {
            path: FilePath::child(parent.ino, "r"),
        },
        Op::Link {
            path: FilePath::child(parent.ino, "l"),
            target: FilePath::ino(50),
        },
        Op::Rename {
            src: FilePath::child(parent.ino, "a"),
            dst: FilePath::child(parent.ino, "b"),
        },
    ];
    for (i, op) in cases.into_iter().enumerate() {
        let txn = plan(op.clone(), i as u64 + 1).expect("plan");
        validate_txn(&txn).unwrap_or_else(|e| panic!("validate {:?}: {e:?}", op.code()));
    }
}

#[test]
fn cross_dir_rename_plan_validates_when_source_ino_is_higher() {
    let txn = plan(
        Op::Rename {
            src: FilePath::child(50, "fa"),
            dst: FilePath::child(10, "fa2"),
        },
        7,
    )
    .expect("plan");
    validate_txn(&txn).expect("locks are ordered");
}

#[test]
fn enforce_plan_rename_across_directories_replies() {
    use engine::{Engine, EngineConfig, MemJournal, MetadataTxnMode};
    let mut cfg = EngineConfig::default();
    cfg.metadata_txn_mode = MetadataTxnMode::EnforcePlan;
    let mut e = Engine::new(cfg, MemJournal::new());
    let seq = e.journal().last_seq();
    e.journal_mut().commit_upto(seq);
    e.journal_committed();
    e.open_session(1);
    let mut mk = |name: &str, tid: u64| {
        e.handle_request(
            1,
            Request::new(
                tid,
                Op::Mkdir {
                    path: FilePath::child(1, name),
                    mode: 0o755,
                    xattrs: Default::default(),
                    ino: 0,
                },
            ),
        )
    };
    let a = reply_ino(&mk("a", 1));
    let b = reply_ino(&mk("b", 2));
    assert!(b > a);
    let made = e.handle_request(
        1,
        Request::new(
            3,
            Op::Mknod {
                path: FilePath::child(b, "fa"),
                mode: 0o644,
                rdev: 0,
                xattrs: Default::default(),
                ino: 0,
            },
        ),
    );
    assert_eq!(reply_result(&made), 0);
    let renamed = e.handle_request(
        1,
        Request::new(
            4,
            Op::Rename {
                src: FilePath::child(b, "fa"),
                dst: FilePath::child(a, "fa2"),
            },
        ),
    );
    assert_eq!(reply_result(&renamed), 0, "rename must not park");
    assert_eq!(e.waiting_requests(), 0);
}

fn reply_result(effects: &[engine::Effect]) -> i32 {
    effects
        .iter()
        .find_map(|fx| match fx {
            engine::Effect::Reply(r) => Some(r.result),
            _ => None,
        })
        .unwrap_or(-1)
}

fn reply_ino(effects: &[engine::Effect]) -> engine::Ino {
    effects
        .iter()
        .find_map(|fx| match fx {
            engine::Effect::Reply(r) => r.target.as_ref().map(|t| t.ino),
            _ => None,
        })
        .expect("inode in reply")
}

#[test]
fn read_only_ops_plan_without_mutations() {
    for (i, op) in [
        Op::Lookup {
            path: FilePath::child(1, "x"),
            mask: 0xffff,
        },
        Op::Getattr {
            path: FilePath::ino(2),
            mask: 0xffff,
        },
        Op::Readdir {
            path: FilePath::ino(1),
            frag: 0,
            max_entries: 10,
            max_bytes: 4096,
            last_name: None,
            offset_hash: 0,
            flags: 0,
        },
    ]
    .into_iter()
    .enumerate()
    {
        let txn = plan(op, i as u64 + 100).expect("plan");
        assert!(txn.mutations.is_empty(), "read op mutations");
        validate_txn(&txn).expect("validate");
    }
}

#[test]
fn enforce_plan_mode_runs_create() {
    use engine::{Engine, EngineConfig, MemJournal, MetadataTxnMode};
    let mut cfg = EngineConfig::default();
    cfg.metadata_txn_mode = MetadataTxnMode::EnforcePlan;
    let mut e = Engine::new(cfg, MemJournal::new());
    e.open_session(1);
    let req = Request::new(
        1,
        Op::Mkdir {
            path: FilePath::child(1, "txn-enforce"),
            mode: 0o755,
            xattrs: Default::default(),
            ino: 200,
        },
    );
    let effects = e.handle_request(1, req);
    let reply = effects
        .iter()
        .find_map(|fx| match fx {
            engine::Effect::Reply(r) => Some(r.result),
            _ => None,
        })
        .unwrap_or(-1);
    assert_eq!(reply, 0, "mkdir under EnforcePlan");
}

#[test]
fn txn_id_matches_wire_tid() {
    let op = Op::Mkdir {
        path: FilePath::child(1, "tid-match"),
        mode: 0o755,
        xattrs: Default::default(),
        ino: 300,
    };
    let tid = 4242u64;
    let txn = plan(op, tid).unwrap();
    assert_eq!(txn.id, tid);
}

#[test]
fn creates_mode_with_pipeline_depth() {
    use engine::{Engine, EngineConfig, MemJournal, MetadataTxnMode};
    let mut cfg = EngineConfig::default();
    cfg.metadata_txn_mode = MetadataTxnMode::ExecuteCreates;
    cfg.journal_pipeline_depth = 3;
    let mut e = Engine::new(cfg, MemJournal::manual());
    e.open_session(1);
    for (tid, name) in [(1u64, "p0"), (2, "p1")] {
        let req = engine::Request::new(
            tid,
            Op::Create {
                path: FilePath::child(1, name),
                flags: engine::consts::CEPH_O_CREAT,
                mode: 0o644,
                layout: Default::default(),
                xattrs: Default::default(),
                ino: 400 + tid,
            },
        );
        let _ = e.handle_request(1, req);
    }
}

#[test]
fn full_mode_rejects_unplanned_write_shape() {
    use engine::{Engine, EngineConfig, MemJournal, MetadataTxnMode};
    let mut cfg = EngineConfig::default();
    cfg.metadata_txn_mode = MetadataTxnMode::Full;
    let _engine = Engine::new(cfg, MemJournal::new());
    let ctx = PlanContext::new(9, |_| 0);
    let op = Op::Other { op: 0x9999 };
    let plan = ClientOpPlanner::plan(&ctx, &op);
    assert!(matches!(plan, Err(PlanError::Unsupported(_))));
}
