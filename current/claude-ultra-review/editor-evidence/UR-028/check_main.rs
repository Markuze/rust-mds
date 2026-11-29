use engine::*;

fn permit() -> Option<RecordPermit> { Some(RecordPermit { max_record_bytes: 1 << 20 }) }
fn key(e: &Engine<MemJournal>, c: ClientId) -> SessionKey { SessionKey { client: c, incarnation: e.session(c).unwrap().epoch } }

fn drive(e: &mut Engine<MemJournal>, mut s: EngineStep) -> Vec<(u64, i32)> {
    let mut out = Vec::new();
    for _ in 0..64 {
        out.extend(s.effects.iter().filter_map(|x| if let Effect::Reply(r) = x { Some((r.tid, r.result)) } else { None }));
        match s.state {
            StepState::WaitingCommit(seq) => s = e.journal_event(JournalEvent::Committed(seq)),
            StepState::NeedsAdmission => s = e.step(None, permit()).unwrap(),
            _ => break,
        }
    }
    out
}

fn mknod(tid: u64, floor: u64, name: &str) -> Request {
    let mut r = Request::new(tid, Op::Mknod { path: FilePath::child(1, name), mode: 0o100644, rdev: 0, xattrs: Default::default(), ino: 0 });
    r.oldest_client_tid = floor;
    r
}

fn send(e: &mut Engine<MemJournal>, c: ClientId, r: Request) -> String {
    let k = key(e, c);
    match e.step(Some(EngineInput::Request { key: k, request: r }), permit()) {
        Ok(s) => format!("Ok replies={:?}", drive(e, s)),
        Err(StepError::RetryCapacity { .. }) => "Err(RetryCapacity)".to_string(),
        Err(other) => format!("Err({other})"),
    }
}

fn main() {
    let mut c = EngineConfig::default();
    c.data_pools = vec![2];
    c.retry_limits = RetryLimits { max_completions: 64, max_bytes: 64 << 20 };
    let mut e = Engine::new(c, MemJournal::new());
    let seq = e.journal().last_seq();
    e.journal_mut().commit_upto(seq);
    e.journal_committed();
    e.open_session(4101);
    e.open_session(4102);
    // Client 4101 pins its floor at 1 (tid 1 never completes) and creates 64 files.
    let mut last = String::new();
    for tid in 2..=65u64 {
        last = send(&mut e, 4101, mknod(tid, 1, &format!("a{tid}")));
    }
    println!("4101 tids 2..=65 floor 1: last={last} retained={}", e.session(4101).unwrap().completed_requests.len());
    println!("4101 MKNOD tid 66 floor 1: {}", send(&mut e, 4101, mknod(66, 1, "a66")));
    println!("4102 MKNOD tid 1 floor 1 (other session): {}", send(&mut e, 4102, mknod(1, 1, "b1")));
    let epoch = e.retry_capacity_epoch();
    // The pin clears: a read from 4101 advertises floor 66 (tid 66 is now its oldest).
    let mut g = Request::new(67, Op::Getattr { path: FilePath::ino(1), mask: 0 });
    g.oldest_client_tid = 66;
    println!("4101 GETATTR tid 67 floor 66: {} epoch_changed={}", send(&mut e, 4101, g), e.retry_capacity_epoch() != epoch);
    println!("4101 MKNOD tid 66 floor 1 re-step (daemon retry_wait copy): {}", send(&mut e, 4101, mknod(66, 1, "a66")));
    println!("4102 MKNOD tid 1 re-step: {}", send(&mut e, 4102, mknod(1, 1, "b1")));
    // Only a new completion-bearing request with the advanced floor retires the backlog.
    println!("4101 MKNOD tid 68 floor 66 (new mutation): {} retained={}", send(&mut e, 4101, mknod(68, 66, "a68")), e.session(4101).unwrap().completed_requests.len());
    println!("4102 MKNOD tid 1 re-step: {}", send(&mut e, 4102, mknod(1, 1, "b1")));
}
