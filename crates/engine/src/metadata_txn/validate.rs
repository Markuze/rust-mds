//! Invariant checks on planned transactions.

use crate::concurrent::{LockResource, MetadataTxn, ObjectRef, WriteIntent};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxnValidationError {
    EmptyTxnId,
    UnorderedLock {
        before: LockResource,
        after: LockResource,
    },
    ExclusiveCommutativeOverlap {
        exclusive: ObjectRef,
        dir: crate::Ino,
    },
}

fn lock_rank(resource: &LockResource) -> u8 {
    match resource {
        LockResource::Shard => 0,
        LockResource::Dir(_) => 1,
        LockResource::Dentry { .. } => 2,
        LockResource::Field { .. } => 3,
    }
}

/// Locks must follow coarse-to-fine order (shard → dir → dentry → field).
pub fn validate_lock_order(txn: &MetadataTxn) -> Result<(), TxnValidationError> {
    if txn.id == 0 {
        return Err(TxnValidationError::EmptyTxnId);
    }
    let mut last = None::<&LockResource>;
    for lock in &txn.locks {
        let rank = lock_rank(&lock.resource);
        if let Some(prev) = last {
            if lock_rank(prev) > rank {
                return Err(TxnValidationError::UnorderedLock {
                    before: prev.clone(),
                    after: lock.resource.clone(),
                });
            }
            if lock_rank(prev) == rank {
                if prev > &lock.resource {
                    return Err(TxnValidationError::UnorderedLock {
                        before: prev.clone(),
                        after: lock.resource.clone(),
                    });
                }
            }
        }
        last = Some(&lock.resource);
        let _ = lock.mode; // X/IX/S/IS all allowed at this layer
    }
    Ok(())
}

pub fn validate_txn(txn: &MetadataTxn) -> Result<(), TxnValidationError> {
    validate_lock_order(txn)?;
    for intent in &txn.write_set {
        if let WriteIntent::Exclusive(ObjectRef::Name { dir, name }) = intent {
            let commutative_on_name = txn.write_set.iter().any(|other| {
                matches!(
                    other,
                    WriteIntent::Commutative { dir: d, .. } if *d == *dir
                )
            });
            if commutative_on_name && name.is_empty() {
                return Err(TxnValidationError::ExclusiveCommutativeOverlap {
                    exclusive: ObjectRef::Name {
                        dir: *dir,
                        name: name.clone(),
                    },
                    dir: *dir,
                });
            }
        }
    }
    Ok(())
}

/// Two namespace creates conflict only when they claim the same dentry exclusively.
pub fn dentry_exclusive_conflict(a: &MetadataTxn, b: &MetadataTxn) -> bool {
    for wa in &a.write_set {
        let WriteIntent::Exclusive(ObjectRef::Name { dir: da, name: na }) = wa else {
            continue;
        };
        for wb in &b.write_set {
            if let WriteIntent::Exclusive(ObjectRef::Name { dir: db, name: nb }) = wb {
                if da == db && na == nb {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::concurrent::TxnId;

    fn sample_create(id: TxnId) -> MetadataTxn {
        crate::concurrent::Scheduler::new().plan_create(id, 1, b"x", 10)
    }

    #[test]
    fn ordered_create_plan_passes() {
        validate_txn(&sample_create(1)).expect("create plan");
    }

    #[test]
    fn shuffled_locks_fail() {
        let mut txn = sample_create(2);
        if txn.locks.len() >= 2 {
            txn.locks.swap(0, 2);
            assert!(matches!(
                validate_lock_order(&txn),
                Err(TxnValidationError::UnorderedLock { .. })
            ));
        }
    }

    #[test]
    fn distinct_creates_do_not_conflict() {
        let sched = crate::concurrent::Scheduler::new();
        let a = sched.plan_create(1, 5, b"a", 10);
        let b = sched.plan_create(2, 5, b"b", 11);
        assert!(!dentry_exclusive_conflict(&a, &b));
    }
}
