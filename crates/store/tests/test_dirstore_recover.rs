//! Directory-object store stage 4 (`design/dirstore.md` section 5).
//!
//! Startup folds the WAL tail after the expiry point into the objects
//! again, then decodes them. A crash may stop a flush after any subset of
//! its objects. Recovery must still give the engine's state at the tail,
//! and the engine restored from it must equal the engine that wrote it.

mod dirstore;

use dirstore::*;
use engine::journal::{JournalRecord, MemJournal};
use engine::{Engine, EngineConfig};
use store::dirimage::{self, Fold, ObjectSet};

struct Run {
    engine: Engine<MemJournal>,
    /// Objects as conversion wrote them at the start.
    base: ObjectSet,
    records: Vec<(u64, JournalRecord)>,
}

fn run() -> Run {
    let mut e = engine();
    quiet(&mut e);
    let cp0 = e.checkpoint().unwrap();
    let base = dirimage::encode_image(&cp0, 0, MAX).unwrap();
    workload(&mut e);
    quiet(&mut e);
    let records = e
        .journal()
        .records()
        .iter()
        .filter(|(seq, _)| *seq > cp0.covered_seq)
        .cloned()
        .collect();
    Run {
        engine: e,
        base,
        records,
    }
}

/// The checkpoint at the tail, with the cap id floor the fold cannot see.
fn expected(run: &Run, last_cap_id: u64) -> engine::EngineCheckpoint {
    let mut cp = run.engine.checkpoint().unwrap();
    cp.last_cap_id = last_cap_id;
    cp
}

fn last_cap_id(set: &ObjectSet) -> u64 {
    let meta = &set[&store::dirobj::meta_object(0)];
    store::dirobj::decode_seq(&meta.omap[b"last_cap_id".as_slice()]).unwrap()
}

/// Restore an engine from the recovered state and compare it with the one
/// that wrote the records.
fn restores_to_the_writer(run: &Run, cp: engine::EngineCheckpoint) {
    let seq = cp.covered_seq;
    let restored = Engine::restore(EngineConfig::default(), MemJournal::at_seq(seq, true), cp)
        .expect("restore from objects");
    restored
        .namespace_eq(&run.engine)
        .expect("restored namespace equals the writer");
}

/// Name the first field or inode that differs.
fn same(got: &engine::EngineCheckpoint, want: &engine::EngineCheckpoint, what: &str) {
    if got == want {
        return;
    }
    for (a, b) in got.inodes.iter().zip(&want.inodes) {
        assert_eq!(a, b, "{what}: inode {:#x}", b.core.ino);
    }
    let inos =
        |c: &engine::EngineCheckpoint| c.inodes.iter().map(|i| i.core.ino).collect::<Vec<_>>();
    assert_eq!(inos(got), inos(want), "{what}: inode set");
    assert_eq!(got.sessions, want.sessions, "{what}: sessions");
    assert_eq!(got.jobs, want.jobs, "{what}: jobs");
    assert_eq!(
        got.cleanup_receipts, want.cleanup_receipts,
        "{what}: cleanup"
    );
    assert_eq!(got.ino_alloc, want.ino_alloc, "{what}: alloc");
    assert_eq!(got.next_job_id, want.next_job_id, "{what}: next job");
    assert_eq!(got, want, "{what}");
}

#[test]
fn startup_with_nothing_flushed_replays_the_whole_tail() {
    let r = run();
    let mut set = r.base.clone();
    let cap = last_cap_id(&set);
    let rec = dirimage::recover(&mut set, 0, &r.records, MAX).unwrap();
    assert_eq!(rec.checkpoint, expected(&r, cap));
    restores_to_the_writer(&r, rec.checkpoint);
}

#[test]
fn startup_skips_records_at_or_below_the_expiry_point() {
    let r = run();
    let mut set = r.base.clone();
    let mut fold = Fold::new(&dirimage::decode_image(&set, 0).unwrap(), 0, MAX);
    let half = r.records.len() / 2;
    for (seq, rec) in &r.records[..half] {
        fold.fold(*seq, rec).unwrap();
    }
    fold.take().apply(&mut set);
    dirimage::advance_expiry(&mut set, 0, r.records[half - 1].0);
    let cap = last_cap_id(&set);
    // The WAL still holds the flushed half; trim has not run.
    let rec = dirimage::recover(&mut set, 0, &r.records, MAX).unwrap();
    assert_eq!(rec.checkpoint, expected(&r, cap));
}

/// Flush the first `cut` records fully, then crash in the middle of the
/// flush of the rest: only the objects `keep` selects were written, and
/// the expiry point stayed at `cut`.
fn crash_mid_flush(r: &Run, cut: usize, keep: impl Fn(usize, &str) -> bool) {
    let mut set = r.base.clone();
    let mut fold = Fold::new(&dirimage::decode_image(&set, 0).unwrap(), 0, MAX);
    for (seq, rec) in &r.records[..cut] {
        fold.fold(*seq, rec).unwrap();
    }
    fold.take().apply(&mut set);
    if cut > 0 {
        dirimage::advance_expiry(&mut set, 0, r.records[cut - 1].0);
    }
    for (seq, rec) in &r.records[cut..] {
        fold.fold(*seq, rec).unwrap();
    }
    let delta = fold.take();
    let mut partial = delta.clone();
    let names: Vec<String> = delta.objects().into_iter().collect();
    for (i, name) in names.iter().enumerate() {
        if !keep(i, name) {
            partial.puts.remove(name);
            partial.removes.remove(name);
            partial.deleted.remove(name);
        }
    }
    partial.apply(&mut set);
    let cap = last_cap_id(&set);
    let rec = dirimage::recover(&mut set, 0, &r.records, MAX)
        .unwrap_or_else(|e| panic!("recover after cut {cut}: {e}"));
    same(&rec.checkpoint, &expected(r, cap), &format!("cut {cut}"));
    restores_to_the_writer(r, rec.checkpoint);
    // A second startup over the recovered objects changes nothing.
    let again = dirimage::recover(&mut set.clone(), 0, &r.records, MAX).unwrap();
    assert_eq!(
        again.checkpoint,
        expected(r, cap),
        "second startup, cut {cut}"
    );
}

#[test]
fn a_crash_in_the_middle_of_a_flush_recovers_the_tail_state() {
    let r = run();
    let n = r.records.len();
    for cut in [0, 1, n / 3, n / 2, n - 1] {
        crash_mid_flush(&r, cut, |i, _| i % 2 == 0);
        crash_mid_flush(&r, cut, |i, _| i % 2 == 1);
        crash_mid_flush(&r, cut, |_, name| name.starts_with("rmds.dir."));
        crash_mid_flush(&r, cut, |_, name| !name.starts_with("rmds.dir."));
        crash_mid_flush(&r, cut, |_, _| true);
    }
}

#[test]
fn a_gap_in_the_tail_is_refused() {
    let r = run();
    let mut set = r.base.clone();
    let mut tail = r.records.clone();
    tail.remove(3);
    assert!(matches!(
        dirimage::recover(&mut set, 0, &tail, MAX),
        Err(dirimage::FoldError::OutOfOrder { .. })
    ));
}
