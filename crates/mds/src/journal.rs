//! Reserved WAL slots and a pending queue. Submission encodes without I/O.
//! Completion advances only a contiguous OSD-confirmed prefix on stream 0.

use std::collections::{BTreeMap, VecDeque};

use denc::Bytes;
use engine::{Journal, JournalError, JournalRecord, RecordPermit, g5_serve};

#[derive(Debug)]
pub struct Write {
    pub seq: u64,
    pub body: Bytes,
}

pub struct DaemonJournal {
    submitted: u64,
    committed: u64,
    trimmed: u64,
    max_body: usize,
    max_keys: u64,
    /// Group commit bounds: records and framed bytes in one store append.
    batch_records: usize,
    batch_bytes: usize,
    /// Holds reserved but not yet submitted.
    reserved: usize,
    pipeline_depth: usize,
    enabled: bool,
    failed: Option<JournalError>,
    pending: VecDeque<Write>,
    in_flight: bool,
    /// Last sequence of the batch now in flight.
    in_flight_last: u64,
    flush_requested: bool,
    /// Committed sequence of every stream other than 0. Stream 0 is `committed`.
    receipts: BTreeMap<u32, u64>,
}

impl DaemonJournal {
    pub fn closed(covered: u64, limits: &store::Limits) -> Self {
        Self {
            submitted: covered,
            committed: covered,
            trimmed: 0,
            max_body: limits.max_record_bytes - store::framing::OVERHEAD,
            max_keys: limits
                .max_wal_keys
                .min((limits.max_wal_bytes / limits.max_record_bytes) as u64),
            batch_records: limits.max_batch_records.max(1),
            batch_bytes: limits.max_batch_bytes,
            reserved: 0,
            pipeline_depth: 1,
            enabled: false,
            failed: None,
            pending: VecDeque::new(),
            in_flight: false,
            in_flight_last: 0,
            flush_requested: false,
            receipts: BTreeMap::new(),
        }
    }

    pub fn set_pipeline_depth(&mut self, depth: usize) {
        self.pipeline_depth = g5_serve::clamp_pipeline_depth(depth);
    }

    /// A pipelined journal admits new requests while records are uncommitted.
    pub fn can_admit_while_waiting(&self) -> bool {
        self.pipeline_depth > 1 && self.admission_slots() > 0
    }

    fn outstanding(&self) -> usize {
        self.reserved
            + self
                .submitted
                .saturating_sub(self.committed)
                .min(usize::MAX as u64) as usize
    }

    pub fn enable(&mut self, tail: u64, trimmed: u64) -> Result<(), JournalError> {
        if self.outstanding() > 0
            || self.in_flight
            || !self.pending.is_empty()
            || tail < self.submitted
            || trimmed > tail
        {
            return Err(JournalError::Corrupt);
        }
        self.submitted = tail;
        self.committed = tail;
        self.trimmed = trimmed;
        self.enabled = true;
        Ok(())
    }

    pub fn reserve(&mut self) -> Option<RecordPermit> {
        if !self.enabled
            || self.failed.is_some()
            || self.outstanding() >= self.pipeline_depth
            || self.submitted.saturating_sub(self.trimmed) >= self.max_keys
        {
            return None;
        }
        self.reserved += 1;
        Some(RecordPermit {
            max_record_bytes: self.max_body,
        })
    }

    pub fn release(&mut self, permit: Option<RecordPermit>) {
        if permit.is_some() {
            self.reserved = self.reserved.saturating_sub(1);
        }
    }

    pub fn take_write(&mut self) -> Option<Write> {
        if self.in_flight || self.pending.is_empty() {
            return None;
        }
        let write = self.pending.pop_front()?;
        self.in_flight = true;
        self.in_flight_last = write.seq;
        Some(write)
    }

    /// Group commit. Take every queued record, in order, up to the store batch
    /// bounds, as one write. Only one batch is in flight. Records that arrive
    /// while it is in flight form the next batch, so the batch grows with load
    /// and a lone request is not delayed.
    pub fn take_writes(&mut self) -> Vec<Write> {
        if self.in_flight || self.pending.is_empty() {
            return Vec::new();
        }
        let mut batch = Vec::new();
        let mut bytes = 0usize;
        while let Some(next) = self.pending.front() {
            let framed = next.body.len() + store::framing::OVERHEAD;
            if !batch.is_empty()
                && (batch.len() >= self.batch_records || bytes + framed > self.batch_bytes)
            {
                break;
            }
            bytes += framed;
            let Some(write) = self.pending.pop_front() else {
                break;
            };
            batch.push(write);
        }
        if let Some(last) = batch.last() {
            self.in_flight = true;
            self.in_flight_last = last.seq;
        }
        batch
    }

    /// Mark the in-flight batch durable. `seq` is its last record.
    pub fn complete(&mut self, seq: u64) -> Result<(), JournalError> {
        if self.failed.is_some()
            || !self.in_flight
            || seq != self.in_flight_last
            || seq <= self.committed
            || seq > self.submitted
        {
            return Err(JournalError::Corrupt);
        }
        self.committed = seq;
        self.in_flight = false;
        self.flush_requested = false;
        Ok(())
    }

    pub fn fail(&mut self, error: JournalError) {
        self.failed = Some(error);
        self.pending.clear();
        self.reserved = 0;
        self.in_flight = false;
        self.in_flight_last = 0;
        self.enabled = false;
    }

    pub fn trimmed(&mut self, through: u64) -> Result<(), JournalError> {
        if through < self.trimmed || through > self.committed {
            return Err(JournalError::Corrupt);
        }
        self.trimmed = through;
        Ok(())
    }

    /// Stream 0 stays on `complete`. Another stream advances without it.
    #[cfg(test)]
    pub fn complete_stream(&mut self, stream: u32, seq: u64) -> Result<(), JournalError> {
        if stream == 0 || self.failed.is_some() || !self.enabled {
            return Err(if stream == 0 {
                JournalError::Corrupt
            } else {
                JournalError::Unavailable
            });
        }
        let current = self.receipts.get(&stream).copied().unwrap_or(0);
        if seq != current && seq != current.saturating_add(1) {
            return Err(JournalError::Corrupt);
        }
        self.receipts.insert(stream, seq);
        Ok(())
    }

    #[cfg(test)]
    pub fn receipt(&self, stream: u32) -> u64 {
        if stream == 0 {
            self.committed
        } else {
            self.receipts.get(&stream).copied().unwrap_or(0)
        }
    }

    /// Stream 0 is the scalar tail. Other streams are present only after `complete_stream`.
    pub fn coverage(&self) -> BTreeMap<u32, u64> {
        let mut coverage = self.receipts.clone();
        coverage.insert(0, self.committed);
        coverage
    }

    pub fn retained(&self) -> u64 {
        self.submitted - self.trimmed
    }

    pub fn busy(&self) -> bool {
        self.outstanding() > 0 || self.in_flight
    }

    pub fn max_keys(&self) -> u64 {
        self.max_keys
    }
}

impl Journal for DaemonJournal {
    fn submit(&mut self, record: JournalRecord) -> Result<u64, JournalError> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        if !self.enabled || self.reserved == 0 {
            return Err(JournalError::Capacity);
        }
        self.reserved -= 1;
        let body = store::record::encode_record_bounded(&record, self.max_body)
            .map_err(|_| JournalError::RecordTooLarge)?;
        let seq = self.submitted.checked_add(1).ok_or(JournalError::Corrupt)?;
        self.submitted = seq;
        self.pending.push_back(Write { seq, body });
        Ok(seq)
    }

    fn committed_seq(&self) -> u64 {
        self.committed
    }

    fn flush(&mut self) {
        self.flush_requested = true;
    }

    fn admission_slots(&self) -> usize {
        self.pipeline_depth.saturating_sub(self.outstanding())
    }
}

/// Used only to construct the deterministic initial materialized bootstrap seed.
/// No seed record can enter the production journal or receive a client reply.
pub struct SeedJournal(u64);
impl SeedJournal {
    pub fn new() -> Self {
        Self(0)
    }
}
impl Journal for SeedJournal {
    fn submit(&mut self, _: JournalRecord) -> Result<u64, JournalError> {
        self.0 += 1;
        Ok(self.0)
    }
    fn committed_seq(&self) -> u64 {
        self.0
    }
    fn flush(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reservation_recovered_sequence_and_completion_are_not_submission() {
        let limits = store::Limits::default();
        let mut journal = DaemonJournal::closed(7, &limits);
        assert!(journal.reserve().is_none());
        journal.enable(9, 7).unwrap();
        assert!(
            journal
                .submit(JournalRecord::new(engine::journal::RecordKind::Setattr))
                .is_err()
        );
        let _permit = journal.reserve().unwrap();
        assert_eq!(journal.admission_slots(), 0);
        assert_eq!(
            journal
                .submit(JournalRecord::new(engine::journal::RecordKind::Setattr))
                .unwrap(),
            10
        );
        assert_eq!(journal.committed_seq(), 9);
        let write = journal.take_write().unwrap();
        assert_eq!(write.seq, 10);
        assert!(journal.reserve().is_none());
        journal.complete(10).unwrap();
        assert_eq!(journal.committed_seq(), 10);
        assert_eq!(journal.admission_slots(), 1);
        assert!(journal.reserve().is_some());
        assert!(journal.reserve().is_none());
        journal.fail(JournalError::Fenced);
        assert!(journal.take_write().is_none());
        assert!(journal.complete(10).is_err());
        assert!(journal.reserve().is_none());
    }

    #[test]
    fn pipeline_queues_multiple_submits_before_completion() {
        let limits = store::Limits::default();
        let mut journal = DaemonJournal::closed(0, &limits);
        journal.set_pipeline_depth(3);
        journal.enable(0, 0).unwrap();
        let record = || JournalRecord::new(engine::journal::RecordKind::Setattr);
        for _ in 0..3 {
            journal.reserve().unwrap();
        }
        assert!(journal.reserve().is_none());
        assert_eq!(journal.submit(record()).unwrap(), 1);
        assert_eq!(journal.submit(record()).unwrap(), 2);
        assert_eq!(journal.submit(record()).unwrap(), 3);
        assert_eq!(journal.pending.len(), 3);
        assert_eq!(journal.committed_seq(), 0);
        assert_eq!(journal.take_write().unwrap().seq, 1);
        journal.complete(1).unwrap();
        assert_eq!(journal.take_write().unwrap().seq, 2);
        journal.complete(2).unwrap();
        assert_eq!(journal.take_write().unwrap().seq, 3);
        journal.complete(3).unwrap();
        assert_eq!(journal.committed_seq(), 3);
    }

    #[test]
    fn group_commit_takes_every_queued_record_as_one_write_and_completes_together() {
        let limits = store::Limits::default();
        let mut journal = DaemonJournal::closed(0, &limits);
        journal.set_pipeline_depth(8);
        journal.enable(0, 0).unwrap();
        let record = || JournalRecord::new(engine::journal::RecordKind::Setattr);
        for _ in 0..5 {
            journal.reserve().unwrap();
        }
        for _ in 0..3 {
            journal.submit(record()).unwrap();
        }
        let first = journal.take_writes();
        assert_eq!(first.iter().map(|w| w.seq).collect::<Vec<_>>(), [1, 2, 3]);
        // Records that arrive while a batch is in flight wait for the next one.
        for _ in 0..2 {
            journal.submit(record()).unwrap();
        }
        assert!(journal.take_writes().is_empty());
        assert!(
            journal.complete(2).is_err(),
            "only the batch tail completes"
        );
        journal.complete(3).unwrap();
        assert_eq!(journal.committed_seq(), 3);
        let second = journal.take_writes();
        assert_eq!(second.iter().map(|w| w.seq).collect::<Vec<_>>(), [4, 5]);
        journal.complete(5).unwrap();
        assert_eq!(journal.committed_seq(), 5);
        assert!(journal.take_writes().is_empty());
    }

    #[test]
    fn group_commit_respects_the_record_and_byte_bounds() {
        let limits = store::Limits {
            max_batch_records: 2,
            ..store::Limits::default()
        };
        let mut journal = DaemonJournal::closed(0, &limits);
        journal.set_pipeline_depth(8);
        journal.enable(0, 0).unwrap();
        for _ in 0..5 {
            journal.reserve().unwrap();
            journal
                .submit(JournalRecord::new(engine::journal::RecordKind::Setattr))
                .unwrap();
        }
        let sizes: Vec<_> = (0..3)
            .map(|_| {
                let batch = journal.take_writes();
                let last = batch.last().map(|w| w.seq).unwrap();
                journal.complete(last).unwrap();
                batch.len()
            })
            .collect();
        assert_eq!(sizes, [2, 2, 1]);
        let limits = store::Limits {
            max_batch_bytes: 1,
            ..store::Limits::default()
        };
        let mut journal = DaemonJournal::closed(0, &limits);
        journal.set_pipeline_depth(8);
        journal.enable(0, 0).unwrap();
        for _ in 0..2 {
            journal.reserve().unwrap();
            journal
                .submit(JournalRecord::new(engine::journal::RecordKind::Setattr))
                .unwrap();
        }
        // One record always goes, even above the byte bound, so a large record
        // cannot stall the journal.
        assert_eq!(journal.take_writes().len(), 1);
    }

    #[test]
    fn a_flush_stream_receipt_does_not_complete_the_namespace_stream() {
        use engine::concurrent::{STREAM_FLUSH, STREAM_NAMESPACE, Scheduler};

        let limits = store::Limits::default();
        let mut journal = DaemonJournal::closed(0, &limits);
        journal.enable(0, 0).unwrap();
        assert!(journal.complete_stream(0, 1).is_err());
        journal.complete_stream(STREAM_FLUSH, 1).unwrap();
        journal.complete_stream(STREAM_FLUSH, 1).unwrap();
        assert!(journal.complete_stream(STREAM_FLUSH, 3).is_err());
        assert_eq!(journal.committed_seq(), 0);
        assert_eq!(journal.receipt(STREAM_FLUSH), 1);
        let mut sched = Scheduler::new();
        sched.submit(sched.plan_create(1, 1, b"a", 10));
        sched.submit(sched.plan_flush(2, 50));
        assert_eq!(sched.executing(), 2);
        sched.journal_executing();
        sched.pull_coverage(&journal.coverage());
        assert!(sched.published(2));
        assert!(!sched.published(1));
        assert_eq!(sched.dir(1).unwrap().rfiles, 0);
        let _permit = journal.reserve().unwrap();
        let seq = journal
            .submit(JournalRecord::new(engine::journal::RecordKind::Create))
            .unwrap();
        assert_eq!(seq, 1);
        assert_eq!(journal.take_write().unwrap().seq, seq);
        journal.complete(seq).unwrap();
        sched.pull_coverage(&journal.coverage());
        assert!(sched.published(1));
        assert_eq!(journal.coverage().get(&STREAM_NAMESPACE), Some(&1));
        assert_eq!(journal.coverage().get(&STREAM_FLUSH), Some(&1));
    }
}
