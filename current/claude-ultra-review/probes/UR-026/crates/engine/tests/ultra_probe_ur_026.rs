//! UR-026 engine mechanism probe, through the public `Engine::step` API.
//!
//! This test documents the engine half of the defect and PASSES at HEAD:
//! a new GETATTR with tid=10 and oldest_client_tid=11 returns
//! `StepError::InvalidRetryIdentity` with the exact input, before any state
//! change, and the engine itself latches no failure. The same engine still
//! serves both clients afterwards. The rank stop therefore comes only from the
//! daemon mapping (`crates/mds/src/server/runtime.rs:1197-1217`), which the
//! rmds probe `server::runtime::tests::ultra_probe_ur_026` shows.
mod common;
use common::*;
use engine::*;

fn permit() -> Option<RecordPermit> {
    Some(RecordPermit {
        max_record_bytes: 16 << 20,
    })
}

fn getattr(tid: u64, floor: u64) -> Request {
    let mut r = Request::new(
        tid,
        Op::Getattr {
            path: FilePath::ino(ROOT),
            mask: 0,
        },
    );
    r.oldest_client_tid = floor;
    r
}

fn input(e: &Engine<MemJournal>, client: ClientId, request: Request) -> EngineInput {
    EngineInput::Request {
        key: SessionKey {
            client,
            incarnation: e.session(client).unwrap().epoch,
        },
        request,
    }
}

#[test]
fn ur026_mechanism_engine_returns_invalid_retry_identity_without_latching() {
    let mut fs = Fs::new();
    let seq = fs.e.journal().last_seq();
    let bad = getattr(10, 11);
    match fs.e.step(Some(input(&fs.e, C1, bad.clone())), permit()) {
        Err(StepError::InvalidRetryIdentity {
            input: Some(EngineInput::Request { request, .. }),
            permit: p,
        }) => {
            assert_eq!(request, bad);
            assert_eq!(p, permit());
        }
        other => panic!("expected InvalidRetryIdentity, got {other:?}"),
    }
    eprintln!(
        "UR-026 engine: tid=10 oldest_client_tid=11 -> InvalidRetryIdentity; \
         engine.is_failed()={} failure()={:?} session floor={}",
        fs.e.is_failed(),
        fs.e.failure(),
        fs.e.session(C1).unwrap().oldest_client_tid
    );
    assert!(!fs.e.is_failed());
    assert_eq!(fs.e.failure(), None);
    assert_eq!(fs.e.session(C1).unwrap().oldest_client_tid, 0);
    assert_eq!(fs.e.journal().last_seq(), seq);
    let step = fs.e.step(Some(input(&fs.e, C2, getattr(1, 1))), permit());
    assert_eq!(reply_for(&step.unwrap().effects, C2, 1).unwrap().result, 0);
    let step = fs.e.step(Some(input(&fs.e, C1, getattr(10, 10))), permit());
    assert_eq!(reply_for(&step.unwrap().effects, C1, 10).unwrap().result, 0);
}
