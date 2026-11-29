use engine::inode::InodeCore;
use engine::journal::{DentryLink, DentryUpdate, RecordKind};
use engine::*;
use std::time::Instant;

fn build(n: u64) -> Engine<MemJournal> {
    let mut recs = Vec::new();
    let mut rec = JournalRecord::new(RecordKind::Create);
    for k in 0..n {
        let ino = 0x10_0000 + k;
        rec.inodes.push(InodeCore::new(ino, 0o100644, 0, 0, Timestamp::new(1, 0)));
        rec.dentries.push(DentryUpdate {
            dir: 1,
            name: format!("f{k}").into_bytes(),
            link: Some(DentryLink { ino, primary: true }),
        });
        if rec.inodes.len() == 1000 {
            recs.push(std::mem::replace(&mut rec, JournalRecord::new(RecordKind::Create)));
        }
    }
    if !rec.inodes.is_empty() {
        recs.push(rec);
    }
    let mut e = Engine::replay(EngineConfig::default(), MemJournal::new(), recs.iter());
    e.open_session(4101);
    e
}

fn main() {
    for n in [1_000u64, 10_000, 100_000, 160_000] {
        let mut e = build(n);
        let key = SessionKey { client: 4101, incarnation: e.session(4101).unwrap().epoch };
        let iters = 200u64;
        let t = Instant::now();
        let mut ok = 0;
        for i in 0..iters {
            let mut r = Request::new(i + 1, Op::Getattr { path: FilePath::ino(1), mask: 0 });
            r.oldest_client_tid = i + 1;
            match e.step(Some(EngineInput::Request { key, request: r }), Some(RecordPermit { max_record_bytes: 1 << 20 })) {
                Ok(s) => { if s.effects.iter().any(|x| matches!(x, Effect::Reply(_))) { ok += 1; } }
                Err(err) => { eprintln!("n={n} step error {err:?}"); break; }
            }
        }
        let el = t.elapsed();
        println!("inodes={n} getattr_steps={iters} replies={ok} total={:?} per_step={:?} steps_per_s={:.0}", el, el / iters as u32, iters as f64 / el.as_secs_f64());
    }
}
