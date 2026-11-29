use engine::shard::{Actor, Actors, ShardId};
use engine::*;

fn permit() -> Option<RecordPermit> { Some(RecordPermit { max_record_bytes: 1 << 20 }) }

fn config() -> EngineConfig {
    let mut c = EngineConfig::default();
    c.data_pools = vec![2];
    c
}

fn engine() -> Engine<MemJournal> {
    let mut e = Engine::new(config(), MemJournal::new());
    let seq = e.journal().last_seq();
    e.journal_mut().commit_upto(seq);
    e.journal_committed();
    e
}

fn drive(e: &mut Engine<MemJournal>, mut s: EngineStep) {
    for _ in 0..64 {
        match s.state {
            StepState::WaitingCommit(seq) => s = e.journal_event(JournalEvent::Committed(seq)),
            StepState::NeedsAdmission => s = e.step(None, permit()).unwrap(),
            _ => break,
        }
    }
}

fn checked(label: &str, cp: &EngineCheckpoint, recs: &[(JournalSeq, JournalRecord)]) {
    let mut e = match Engine::restore(config(), MemJournal::at_seq(cp.covered_seq, false), cp.clone()) {
        Ok(e) => e,
        Err(err) => { println!("{label}: restore of the pre-move checkpoint failed: {err:?}"); return; }
    };
    for (seq, rec) in recs.iter().filter(|(s, _)| *s > cp.covered_seq) {
        match e.replay_record(*seq, rec) {
            Ok(()) => println!("{label}: replay_record seq {seq} {:?}: Ok", rec.kind),
            Err(err) => { println!("{label}: replay_record seq {seq} {:?}: Err({err:?})", rec.kind); return; }
        }
    }
}

fn actor(id: u32, e: Engine<MemJournal>) -> Actor<MemJournal> {
    Actor { id: ShardId(id), engine: e, budget: 1 << 20, used: 0, cache_budget: u64::MAX, cache_used: 0, serving: true }
}

fn main() {
    // Shard 0 gets real files through the normal request path (allocator inode numbers).
    let mut e0 = engine();
    e0.open_session(4101);
    let k = SessionKey { client: 4101, incarnation: e0.session(4101).unwrap().epoch };
    for (tid, name) in [(1u64, "a"), (2, "src")] {
        let mut r = Request::new(tid, Op::Mknod { path: FilePath::child(1, name), mode: 0o100644, rdev: 0, xattrs: Default::default(), ino: 0 });
        r.oldest_client_tid = tid;
        let s = e0.step(Some(EngineInput::Request { key: k, request: r }), permit()).unwrap();
        drive(&mut e0, s);
    }
    let a = e0.lookup_name(1, b"a").unwrap();
    let src = e0.lookup_name(1, b"src").unwrap();
    // Close the session so the checkpoint has no runtime caps to worry about.
    let s = e0.step(Some(EngineInput::CloseSession { key: k, kill: false }), permit()).unwrap();
    drive(&mut e0, s);
    let cp0 = e0.checkpoint().expect("shard 0 checkpoint");
    let mut e1 = engine();
    e1.open_session(4102);
    let cp1 = e1.checkpoint().expect("shard 1 checkpoint");
    println!("seeded a={a:#x} src={src:#x}; cp0 covered {} cp1 covered {}", cp0.covered_seq, cp1.covered_seq);
    let mut actors = Actors::new(vec![actor(0, e0), actor(1, e1)]);
    println!("rename_across: {:?}", actors.rename_across(a, ShardId(0), 1, b"a", ShardId(1), 1, b"b", 4, 4));
    println!("link_across: {:?}", actors.link_across(src, ShardId(0), ShardId(1), 1, b"dst", 4, 4));
    let shards = actors.actors_for_check();
    println!("live: shard0 lookup a={:?} src={:?}; shard1 lookup b={:?} dst={:?}; shard0 nlink(src)={:?}",
        shards[0].engine.lookup_name(1, b"a"), shards[0].engine.lookup_name(1, b"src"),
        shards[1].engine.lookup_name(1, b"b"), shards[1].engine.lookup_name(1, b"dst"),
        shards[0].engine.inode(src).map(|i| i.nlink));
    checked("shard 0 (source)", &cp0, shards[0].engine.journal().records());
    checked("shard 1 (destination)", &cp1, shards[1].engine.journal().records());
    let k1 = SessionKey { client: 4102, incarnation: shards[1].engine.session(4102).unwrap().epoch };
    let mut un = Request::new(1, Op::Unlink { path: FilePath::child(1, "dst") });
    un.oldest_client_tid = 1;
    let shards_len = shards.len();
    let _ = shards_len;
    // Restore of the post-move in-memory states (what checkpoint() would publish).
    for (i, sh) in shards.iter().enumerate() {
        match sh.engine.checkpoint() {
            Ok(cp) => match Engine::restore(config(), MemJournal::at_seq(cp.covered_seq, false), cp) {
                Ok(_) => println!("shard {i}: post-move checkpoint restores Ok"),
                Err(err) => println!("shard {i}: post-move checkpoint restore Err({err:?})"),
            },
            Err(err) => println!("shard {i}: checkpoint() Err({err:?})"),
        }
    }
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        actors.step(ShardId(1), Some(EngineInput::Request { key: k1, request: un }), permit()).map(|s| s.state)
    }));
    match r {
        Ok(v) => println!("shard 1 UNLINK /dst through Engine::step: {:?}", v.map_err(|e| format!("{e:?}"))),
        Err(_) => println!("shard 1 UNLINK /dst through Engine::step: PANIC (engine task would die)"),
    }
}
