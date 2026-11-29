//! Production `MetadataTxn` planning for client [`crate::request::Op`] values.
//!
//! Phase 1 validates every op against `design/transactions.md` before execute.
//! Phase 2+ routes mutations through the concurrent scheduler.

mod admission;
mod mode;
mod planner;
pub mod runtime;
mod validate;

pub use admission::parked_blocks_new_request;
pub use mode::MetadataTxnMode;
pub use planner::{ClientOpPlanner, PlanContext, PlanError};
pub use validate::{
    TxnValidationError, dentry_exclusive_conflict, validate_lock_order, validate_txn,
};
