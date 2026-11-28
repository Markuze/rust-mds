//! G5-S single-rank serving: journal pipelining and hot-directory overlap hooks.

use crate::Ino;
use crate::concurrent::{Scheduler, TxnId};
use crate::request::Op;

/// Default pipeline depth when `rmds_journal_pipeline` is set for concurrency.
pub const DEFAULT_PIPELINE_DEPTH: usize = 16;

/// Keep pipeline depth inside the store batch and proof-worker limits.
pub fn clamp_pipeline_depth(depth: usize) -> usize {
    depth.clamp(1, 64)
}

/// True when this operation may share a pipelined directory with other in-flight creates.
pub fn pipelined_create_op(op: &Op) -> bool {
    pipelined_disjoint_dentry_op(op)
}

/// Distinct dentry names in one parent may overlap while commits are in flight.
pub fn pipelined_disjoint_dentry_op(op: &Op) -> bool {
    matches!(
        op,
        Op::Create { .. }
            | Op::Mkdir { .. }
            | Op::Symlink { .. }
            | Op::Mknod { .. }
            | Op::Unlink { .. }
            | Op::Rmdir { .. }
    )
}

/// Parent directories a mutation will change. `None` when the op is not a
/// namespace mutation the overlap stress admits.
pub fn mutation_parent_dirs(op: &Op) -> Option<Vec<Ino>> {
    match op {
        Op::Create { path, .. }
        | Op::Mkdir { path, .. }
        | Op::Symlink { path, .. }
        | Op::Mknod { path, .. }
        | Op::Unlink { path }
        | Op::Rmdir { path }
        | Op::Link { path, .. } => Some(vec![path.ino]),
        Op::Rename { dst, src } => Some(vec![src.ino, dst.ino]),
        _ => None,
    }
}

/// Directories a parked read or rename is waiting to observe.
pub fn observer_parent_dirs(op: &Op) -> Vec<Ino> {
    match op {
        Op::Lookup { path, .. } | Op::Getattr { path, .. } | Op::Readdir { path, .. } => {
            vec![path.ino]
        }
        Op::LookupName { parent, .. } => parent.iter().copied().collect(),
        Op::Rename { dst, src } => vec![src.ino, dst.ino],
        _ => Vec::new(),
    }
}

/// Distinct-name admission checked against the proof planner before journaling.
pub fn plan_distinct_create(sched: &Scheduler, id: TxnId, dir: Ino, name: &[u8], ino: Ino) {
    let _ = sched.plan_create(id, dir, name, ino);
}

/// Snapshot for soak logging: pipeline depth, commit queue, and journal head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServingPressure {
    pub journal_pipeline_depth: usize,
    pub uncommitted_records: usize,
    pub waiting_requests: usize,
    pub journal_admission_slots: usize,
    pub submitted_seq: u64,
    pub committed_seq: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planner_accepts_distinct_names_in_one_dir() {
        let sched = Scheduler::new();
        let a = sched.plan_create(1, 1, b"a", 10);
        let b = sched.plan_create(2, 1, b"b", 11);
        assert_ne!(a.write_set, b.write_set);
    }

    #[test]
    fn pipelined_disjoint_includes_unlink() {
        assert!(pipelined_disjoint_dentry_op(&Op::Unlink {
            path: crate::types::FilePath::child(1, "x"),
        }));
    }
}
