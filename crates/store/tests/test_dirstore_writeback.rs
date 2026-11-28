//! Directory-object store stage 3 (`design/dirstore.md` sections 3–4).
//!
//! The objects are another form of the engine checkpoint. Folding the
//! committed records after a checkpoint into its objects must give the
//! objects of the later checkpoint, for every flush cadence.

mod dirstore;

use dirstore::*;
use store::dirimage::{self, Fold, ObjectSet};

/// Omap contents by object name.
type Omaps = Vec<(String, Vec<(Vec<u8>, Vec<u8>)>)>;

/// Omap contents of every object; a missing object equals an empty one.
fn omaps(set: &ObjectSet) -> Omaps {
    set.iter()
        .filter(|(_, o)| !o.omap.is_empty())
        .map(|(name, o)| {
            (
                name.clone(),
                o.omap
                    .iter()
                    .map(|(k, v)| {
                        // The root value embeds the sequence that wrote it;
                        // conversion and the fold choose different ones.
                        if name.starts_with("rmds.root.") {
                            let root = store::dirobj::decode_root(v).unwrap();
                            (k.clone(), format!("{:?}", root.inode).into_bytes())
                        } else {
                            (k.clone(), v.to_vec())
                        }
                    })
                    .collect(),
            )
        })
        .collect()
}

#[test]
fn image_round_trips_the_checkpoint() {
    let mut e = engine();
    workload(&mut e);
    quiet(&mut e);
    let cp = e.checkpoint().expect("quiescent");
    // The workload reaches every table, so the fold proof below is not empty.
    assert!(!cp.cleanup_receipts.is_empty(), "closed session");
    assert!(cp.sessions.iter().any(|s| !s.completed_requests.is_empty()));
    assert!(
        cp.sessions.iter().any(|s| !s.completed_flushes.is_empty()),
        "cap flush"
    );
    let records = e.journal().records();
    assert!(records.iter().any(|(_, r)| !r.lifecycle_intents.is_empty()));
    assert!(records.iter().any(|(_, r)| !r.completed_jobs.is_empty()));
    assert!(records.iter().any(|(_, r)| {
        r.dentries
            .iter()
            .any(|d| d.link.is_some_and(|l| !l.primary))
    }));
    assert!(records.iter().any(|(_, r)| !r.purged.is_empty()));
    let set = dirimage::encode_image(&cp, 0, MAX).unwrap();
    assert_eq!(dirimage::decode_image(&set, 0).unwrap(), cp);
    // Removed directories leave no object behind.
    assert!(set.keys().any(|k| k.starts_with("rmds.dir.")));
    let strays = e.journal().records().iter().any(|(_, r)| {
        r.inode_locations
            .contains(&engine::journal::InodeLocation::Stray)
    });
    assert!(strays, "an unlinked inode stayed alive as a stray");
}

fn fold_with_cadence(every: usize) {
    let mut e = engine();
    quiet(&mut e);
    let cp0 = e.checkpoint().unwrap();
    let mut set = dirimage::encode_image(&cp0, 0, MAX).unwrap();
    let mut fold = Fold::new(&cp0, 0, MAX);
    workload(&mut e);
    quiet(&mut e);
    let records: Vec<_> = e
        .journal()
        .records()
        .iter()
        .filter(|(seq, _)| *seq > cp0.covered_seq)
        .cloned()
        .collect();
    assert!(records.len() > 20, "{} records", records.len());
    for (n, (seq, rec)) in records.iter().enumerate() {
        fold.fold(*seq, rec).unwrap();
        if (n + 1) % every == 0 {
            fold.take().apply(&mut set);
            dirimage::advance_expiry(&mut set, 0, *seq);
        }
    }
    fold.set_last_cap_id(e.checkpoint().unwrap().last_cap_id);
    let last = fold.last_seq();
    fold.take().apply(&mut set);
    dirimage::advance_expiry(&mut set, 0, last);

    let cp = e.checkpoint().unwrap();
    let decoded = dirimage::decode_image(&set, 0).unwrap();
    assert_eq!(decoded.inodes, cp.inodes, "namespace, every {every}");
    assert_eq!(decoded.jobs, cp.jobs, "jobs, every {every}");
    assert_eq!(decoded.sessions, cp.sessions, "sessions, every {every}");
    assert_eq!(decoded, cp, "every {every}");
    let expected = dirimage::encode_image(&cp, 0, MAX).unwrap();
    let (got, want) = (omaps(&set), omaps(&expected));
    if got != want {
        let flat = |v: &Omaps| {
            v.iter()
                .flat_map(|(o, kv)| {
                    kv.iter()
                        .map(move |(k, v)| (o.clone(), k.clone(), v.clone()))
                })
                .collect::<std::collections::BTreeSet<_>>()
        };
        let (g, w) = (flat(&got), flat(&want));
        let extra: Vec<_> = g
            .difference(&w)
            .map(|(o, k, _)| (o, String::from_utf8_lossy(k)))
            .collect();
        let missing: Vec<_> = w
            .difference(&g)
            .map(|(o, k, _)| (o, String::from_utf8_lossy(k)))
            .collect();
        panic!("objects differ, every {every}: extra {extra:?} missing {missing:?}");
    }
}

#[test]
fn folded_records_give_the_objects_of_the_later_checkpoint() {
    for every in [1, 2, 3, 7, usize::MAX] {
        fold_with_cadence(every);
    }
}

#[test]
fn records_must_be_folded_in_order() {
    let mut e = engine();
    quiet(&mut e);
    let cp0 = e.checkpoint().unwrap();
    let mut fold = Fold::new(&cp0, 0, MAX);
    let rec = engine::JournalRecord::new(engine::journal::RecordKind::Create);
    assert!(fold.fold(cp0.covered_seq + 2, &rec).is_err());
    assert!(fold.fold(cp0.covered_seq + 1, &rec).is_ok());
}

#[test]
fn an_image_without_a_location_is_refused() {
    let mut e = engine();
    quiet(&mut e);
    let cp0 = e.checkpoint().unwrap();
    let mut fold = Fold::new(&cp0, 0, MAX);
    let mut rec = engine::JournalRecord::new(engine::journal::RecordKind::Setattr);
    rec.inodes = cp0.inodes.iter().map(|i| i.core.clone()).take(1).collect();
    assert!(matches!(
        fold.fold(cp0.covered_seq + 1, &rec),
        Err(dirimage::FoldError::Unlocated(_))
    ));
}
