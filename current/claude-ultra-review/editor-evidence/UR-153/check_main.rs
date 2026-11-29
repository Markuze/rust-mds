use engine::consts::*;
use engine::*;

fn permit() -> Option<RecordPermit> { Some(RecordPermit { max_record_bytes: 1 << 20 }) }

fn key(e: &Engine<MemJournal>, c: ClientId) -> SessionKey {
    SessionKey { client: c, incarnation: e.session(c).unwrap().epoch }
}

fn replies(s: &EngineStep) -> Vec<(ClientId, u64, i32, bool)> {
    s.effects.iter().filter_map(|x| if let Effect::Reply(r) = x { Some((r.client, r.tid, r.result, r.target.is_some())) } else { None }).collect()
}

fn drive(e: &mut Engine<MemJournal>, mut s: EngineStep, log: &mut Vec<(ClientId, u64, i32, bool)>) -> StepState {
    for _ in 0..64 {
        log.extend(replies(&s));
        match s.state {
            StepState::WaitingCommit(seq) => { s = e.journal_event(JournalEvent::Committed(seq)); }
            StepState::NeedsAdmission => { s = match e.step(None, permit()) { Ok(s) => s, Err(err) => { println!("drive step error: {err}"); return StepState::Failed; } }; }
            other => return other,
        }
    }
    s.state
}

fn main() {
    let mut c = EngineConfig::default();
    c.data_pools = vec![2];
    let mut e = Engine::new(c, MemJournal::new());
    let seq = e.journal().last_seq();
    e.journal_mut().commit_upto(seq);
    e.journal_committed();
    e.open_session(4101);
    e.open_session(4102);
    let mut log = Vec::new();
    let k = key(&e, 4101);
    let ino: Ino = 1;
    // SETATTR tid 7 commits and records a completion without a reply target.
    let args = SetattrArgs { mask: CEPH_SETATTR_MODE, mode: 0o040700, uid: 0, gid: 0, mtime: Timestamp::default(), atime: Timestamp::default(), btime: Timestamp::default(), size: 0, old_size: 0 };
    let mut sa = Request::new(7, Op::Setattr { path: FilePath::ino(ino), args });
    sa.oldest_client_tid = 7;
    let s = e.step(Some(EngineInput::Request { key: k, request: sa.clone() }), permit()).unwrap();
    let st = drive(&mut e, s, &mut log);
    let done = e.session(4101).unwrap().completed_requests.get(&7).cloned();
    println!("setattr tid 7: state={st:?} completion={:?}", done.as_ref().map(|d| (d.op, d.reply_target_ino)));
    log.clear();
    // Resend tid 7 without a permit: the engine keeps a captured continuation.
    let mut resend = sa.clone();
    resend.retry_attempt = 1;
    let s = e.step(Some(EngineInput::Request { key: k, request: resend }), None).unwrap();
    println!("resend without permit: state={:?} replies={:?}", s.state, replies(&s));
    // A protected control from client 2 preempts the continuation into pressure wait.
    let k2 = key(&e, 4102);
    let s = e.step(Some(EngineInput::CapRelease { key: k2, items: Vec::new() }), permit()).unwrap();
    let st = drive(&mut e, s, &mut log);
    println!("after preemption and drive: state={st:?} replies for tid 7={:?} waiting_requests={}", log.iter().filter(|r| r.1 == 7).collect::<Vec<_>>(), e.waiting_requests());
    // A later ordinary request of another client.
    let mut g = Request::new(1, Op::Getattr { path: FilePath::ino(1), mask: 0 });
    g.oldest_client_tid = 1;
    match e.step(Some(EngineInput::Request { key: k2, request: g }), permit()) {
        Ok(s) => println!("later GETATTR of client 4102: Ok replies={:?}", replies(&s)),
        Err(err) => println!("later GETATTR of client 4102: Err({err})"),
    }
}
