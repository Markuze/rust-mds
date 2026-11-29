//! Admission helpers: dentry conflict for overlap and parked waiters.

use crate::concurrent::MetadataTxn;
use crate::request::{Op, Request};

use super::{ClientOpPlanner, PlanContext, dentry_exclusive_conflict};

fn try_plan(tid: u64, req: &Request) -> Option<MetadataTxn> {
    let ctx = PlanContext::new(tid, |_| 0);
    ClientOpPlanner::plan_request(&ctx, req).ok()
}

/// True when a new client request must wait for a parked waiter.
///
/// File-lock waits never block unrelated traffic. With journal pipelining,
/// parked mutations block only when dentry exclusive plans conflict.
pub fn parked_blocks_new_request(
    parked: &[(u64, &Request)],
    incoming: &Request,
    pipeline_depth: usize,
) -> bool {
    let Some(incoming_txn) = try_plan(incoming.tid, incoming) else {
        return parked
            .iter()
            .any(|(_, r)| !matches!(r.op, Op::SetFileLock { .. }));
    };
    for (tid, preq) in parked {
        if matches!(preq.op, Op::SetFileLock { .. }) {
            continue;
        }
        if pipeline_depth > 1 {
            if let Some(parked_txn) = try_plan(*tid, preq) {
                if !dentry_exclusive_conflict(&incoming_txn, &parked_txn) {
                    continue;
                }
            }
        }
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::FilePath;
    use crate::{Op, Request};

    #[test]
    fn parked_rename_does_not_block_unrelated_create() {
        let parked = [(
            1_u64,
            &Request::new(
                1,
                Op::Rename {
                    dst: FilePath::child(20, "dst"),
                    src: FilePath::child(10, "src"),
                },
            ),
        )];
        let incoming = Request::new(
            2,
            Op::Mkdir {
                path: FilePath::child(50, "hot"),
                mode: 0o755,
                xattrs: Default::default(),
                ino: 0,
            },
        );
        assert!(!parked_blocks_new_request(&parked, &incoming, 16));
    }

    #[test]
    fn parked_create_same_name_blocks() {
        let parked = [(
            1_u64,
            &Request::new(
                1,
                Op::Create {
                    path: FilePath::child(5, "x"),
                    flags: 0,
                    mode: 0o644,
                    layout: Default::default(),
                    xattrs: Default::default(),
                    ino: 0,
                },
            ),
        )];
        let incoming = Request::new(
            2,
            Op::Create {
                path: FilePath::child(5, "x"),
                flags: 0,
                mode: 0o644,
                layout: Default::default(),
                xattrs: Default::default(),
                ino: 0,
            },
        );
        assert!(parked_blocks_new_request(&parked, &incoming, 16));
    }
}
