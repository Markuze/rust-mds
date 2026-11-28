//! A3.4: serving pressure snapshot for soak logging.

mod common;

use common::config;
use engine::journal::MemJournal;
use engine::{Engine, Journal, MetadataTxnMode};

#[test]
fn serving_pressure_reflects_pipeline_config() {
    let mut cfg = config();
    cfg.metadata_txn_mode = MetadataTxnMode::ExecuteCreates;
    cfg.journal_pipeline_depth = 16;
    let mut engine = Engine::new(cfg, MemJournal::manual());
    let tail = engine.journal().last_seq();
    engine.journal_mut().commit_upto(tail);
    engine.journal_committed();
    let pressure = engine.serving_pressure();
    assert_eq!(pressure.journal_pipeline_depth, 16);
    assert_eq!(pressure.uncommitted_records, 0);
    assert_eq!(pressure.waiting_requests, 0);
    assert_eq!(pressure.submitted_seq, engine.journal().last_seq());
    assert_eq!(pressure.committed_seq, engine.journal().committed_seq());
}
