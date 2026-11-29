use engine::*;

fn permit() -> Option<RecordPermit> { Some(RecordPermit { max_record_bytes: 1 << 20 }) }

fn fresh() -> Engine<MemJournal> {
    let mut c = EngineConfig::default();
    c.data_pools = vec![2];
    let mut e = Engine::new(c, MemJournal::new());
    let seq = e.journal().last_seq();
    e.journal_mut().commit_upto(seq);
    e.journal_committed();
    e.open_session(4101);
    e
}

fn key(e: &Engine<MemJournal>) -> SessionKey {
    SessionKey { client: 4101, incarnation: e.session(4101).unwrap().epoch }
}

fn report(label: &str, e: &Engine<MemJournal>, r: Result<EngineStep, StepError>) {
    match r {
        Ok(s) => {
            let replies: Vec<_> = s.effects.iter().filter_map(|x| if let Effect::Reply(r) = x { Some((r.tid, r.result)) } else { None }).collect();
            println!("{label}: Ok state={:?} replies={replies:?} last_seq={}", s.state, e.journal().last_seq());
        }
        Err(StepError::RetryCapacity { .. }) => println!("{label}: Err(RetryCapacity) last_seq={} waiting={}", e.journal().last_seq(), e.waiting_requests()),
        Err(other) => println!("{label}: Err({other})"),
    }
}

fn main() {
    // 1. ceph.quota value of 28,000 spaces on the root (kernel-reachable with the 'p' flag).
    let mut e = fresh();
    let mut r = Request::new(10, Op::Setxattr { path: FilePath::ino(1), name: b"ceph.quota".to_vec(), value: vec![b' '; 28_000], flags: 0 });
    r.oldest_client_tid = 10;
    let k = key(&e);
    let res = e.step(Some(EngineInput::Request { key: k, request: r }), permit());
    report("ceph.quota 28000 spaces", &e, res);

    // 1b. Control: a short invalid value of 3 spaces.
    let mut e = fresh();
    let mut r = Request::new(10, Op::Setxattr { path: FilePath::ino(1), name: b"ceph.quota".to_vec(), value: vec![b' '; 3], flags: 0 });
    r.oldest_client_tid = 10;
    let k = key(&e);
    let res = e.step(Some(EngineInput::Request { key: k, request: r }), permit());
    report("ceph.quota 3 spaces (control)", &e, res);

    // 2. A create gives the client a cap; a later request repeats one valid release 13,108 times.
    let mut e = fresh();
    let mut c = Request::new(1, Op::Mknod { path: FilePath::child(1, "f"), mode: 0o100644, rdev: 0, xattrs: Default::default(), ino: 0 });
    c.oldest_client_tid = 1;
    let k = key(&e);
    let res = e.step(Some(EngineInput::Request { key: k, request: c }), permit());
    report("mknod f", &e, res);
    let seq = e.journal().last_seq();
    let s2 = e.journal_event(JournalEvent::Committed(seq));
    println!("commit event: state={:?} effects={}", s2.state, s2.effects.len());
    let ino = e.lookup_name(1, b"f").unwrap();
    let cap = e.cap(ino, 4101).cloned();
    println!("cap on f: {:?}", cap.as_ref().map(|c| (c.cap_id, c.issued(), c.mseq)));
    if let Some(cap) = cap {
        let rel = RequestRelease { ino, cap_id: cap.cap_id, caps: cap.issued(), wanted: cap.wanted(), seq: cap.last_sent, issue_seq: cap.last_issue, mseq: cap.mseq, dname: None };
        println!("size_of Capability={} (u64,Capability)={} ((u64,u64),(u32,u32))={}", std::mem::size_of::<engine::caps::Capability>(), std::mem::size_of::<(u64, engine::caps::Capability)>(), std::mem::size_of::<((u64,u64),(u32,u32))>());
        for n in [4usize, 13_108, 14_000, 16_000, 20_000, 65_535] {
            let mut g = Request::new(2 + n as u64, Op::Getattr { path: FilePath::ino(1), mask: 0 });
            g.oldest_client_tid = 2 + n as u64;
            g.releases = vec![rel.clone(); n];
            let k = key(&e);
            let res = e.step(Some(EngineInput::Request { key: k, request: g }), permit());
            report(&format!("getattr with {n} copies of one valid release"), &e, res);
        }
    }
}
