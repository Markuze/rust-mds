//! G5 namespace bodies survive the WAL codec.
//!
//! This test does not append `rmds.wal.1.0` and does not replace `Engine::step`.

use engine::concurrent::{STREAM_NAMESPACE, Scheduler, StreamJournals};
use store::record;

#[test]
fn test_g5_namespace_bodies_round_trip() {
    let mut sched = Scheduler::new();
    let mut logs = StreamJournals::new();
    sched.submit(sched.plan_create(1, 1, b"a", 10));
    sched.submit(sched.plan_create(2, 1, b"b", 11));
    sched.journal_with(&mut logs);
    let records = logs.records(STREAM_NAMESPACE);
    assert_eq!(records.len(), 2);
    let mut recovered = Scheduler::new();
    for (index, record) in records.iter().enumerate() {
        let body = record::encode_record(record);
        let back = record::decode_record(&body).expect("wal body");
        assert_eq!(&back, record);
        recovered.replay_record((index + 1) as u64, STREAM_NAMESPACE, &back);
    }
    assert_eq!(recovered.dir(1).unwrap().rfiles, 2);
    assert_eq!(recovered.dir(1).unwrap().names.len(), 2);
    let again = record::decode_record(&record::encode_record(&records[0])).expect("wal body");
    recovered.replay_record(1, STREAM_NAMESPACE, &again);
    assert_eq!(recovered.dir(1).unwrap().rfiles, 2);
}
